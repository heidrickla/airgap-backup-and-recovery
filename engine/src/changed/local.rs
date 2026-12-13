//! Native local LVM thin-volume and ZFS filesystem capture.

use super::{cephfs, lvm};
use crate::exec::{self, Spec};
use crate::paths::valid_vm_name;
use crate::store::{self, crypto, snapshot::Snapshot};
use crate::util::{self, Res};
use serde_json::json;
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const OWNER: &str = "org.airgap:transient-owner";
const PREFIX: &str = "airgap-local-";
const TOKEN_BYTES: usize = 12;

pub fn probe(kind: &str, target: &str) -> Res<String> {
    match kind {
        "lvm" => lvm::probe_online(target),
        "zfs" => {
            let source = zfs_source(&zfs, target)?;
            mounted_root(target, &source)?;
            Ok(source.guid)
        }
        _ => Err("expected an LVM thin volume or ZFS filesystem".into()),
    }
}

pub fn capture(kind: &str, name: &str, target: &str, expected: &str) -> Res<()> {
    if expected.is_empty() {
        return Err("the selected storage source has no recorded identity".into());
    }
    match kind {
        "lvm" => lvm::online_checked(name, target, Some(expected)),
        "zfs" => backup_zfs(name, target, expected),
        _ => Err("expected an LVM thin volume or ZFS filesystem".into()),
    }
}

fn zfs(args: &[&str]) -> Res<String> {
    let spec = if matches!(args[0], "snapshot" | "destroy") {
        Spec::change("ZFS snapshot", Duration::from_secs(60))
    } else {
        Spec::read("ZFS inventory", Duration::from_secs(30))
    };
    let out = exec::run_once(
        Command::new("/usr/sbin/zfs").args(args).env("LC_ALL", "C"),
        None,
        &spec,
    )?;
    if out.code != Some(0) || out.killed.is_some() {
        return Err(format!("zfs {} failed", args[0]));
    }
    String::from_utf8(out.stdout).map_err(|_| "ZFS output was not UTF-8".into())
}

#[derive(Debug)]
struct ZfsSource {
    guid: String,
    mountpoint: Option<String>,
}

fn valid_dataset(name: &str) -> bool {
    name.len() + 1 + PREFIX.len() + 2 * TOKEN_BYTES <= 255
        && name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && name.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
        })
}

fn guid(s: &str) -> Res<String> {
    s.parse::<u64>()
        .ok()
        .filter(|n| *n != 0 && n.to_string() == s)
        .map(|n| n.to_string())
        .ok_or("ZFS did not report a valid GUID".into())
}

fn zfs_source(call: &impl Fn(&[&str]) -> Res<String>, target: &str) -> Res<ZfsSource> {
    if !valid_dataset(target) {
        return Err("expected an exact ZFS dataset name".into());
    }
    let output = call(&[
        "list",
        "-Hp",
        "-o",
        "name,type,guid,mounted,mountpoint",
        target,
    ])?;
    let fields: Vec<_> = output.trim_end_matches('\n').split('\t').collect();
    let [name, kind, id, mounted, mountpoint] = fields.as_slice() else {
        return Err("expected exactly one ZFS dataset".into());
    };
    if *name != target || *kind != "filesystem" {
        return Err(
            "only ZFS filesystem datasets are supported; zvols require a block backup adapter"
                .into(),
        );
    }
    Ok(ZfsSource {
        guid: guid(id)?,
        mountpoint: (*mounted == "yes" && Path::new(mountpoint).is_absolute())
            .then(|| (*mountpoint).to_owned()),
    })
}

fn check_mount(info: &str, id: &str, name: &str, readonly: bool) -> bool {
    info.lines().any(|line| {
        let Some((left, right)) = line.split_once(" - ") else {
            return false;
        };
        let fields: Vec<_> = left.split_whitespace().collect();
        let fs: Vec<_> = right.split_whitespace().collect();
        let read_only = |opts: &str| opts.split(',').any(|opt| opt == "ro");
        fields.len() >= 6
            && fs.len() >= 3
            && fields[0] == id
            && fields[3] == "/"
            && (!readonly || read_only(fields[5]) || read_only(fs[2]))
            && fs[0] == "zfs"
            && fs[1] == name
    })
}

fn exact_mount(file: &File, name: &str, readonly: bool) -> Res<()> {
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))
        .map_err(|e| format!("read pinned ZFS descriptor: {e}"))?;
    let id = info
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .map(str::trim)
        .ok_or("ZFS descriptor has no mount ID")?;
    let mounts =
        fs::read_to_string("/proc/self/mountinfo").map_err(|e| format!("read mount table: {e}"))?;
    if !file.metadata().map_err(|e| e.to_string())?.is_dir()
        || !check_mount(&mounts, id, name, readonly)
    {
        return Err("pinned directory is not the selected ZFS mount".into());
    }
    if readonly {
        let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // OpenZFS can leave the mount writable while the snapshot superblock is read-only.
        if unsafe { libc::fstatvfs(file.as_raw_fd(), stats.as_mut_ptr()) } != 0 {
            return Err(format!(
                "read pinned ZFS filesystem flags: {}",
                std::io::Error::last_os_error()
            ));
        }
        if unsafe { stats.assume_init() }.f_flag & libc::ST_RDONLY == 0 {
            return Err("the pinned ZFS snapshot is not read-only".into());
        }
    }
    Ok(())
}

fn mounted_root(target: &str, source: &ZfsSource) -> Res<File> {
    let path = source
        .mountpoint
        .as_deref()
        .ok_or("expected a mounted ZFS filesystem with an absolute mountpoint")?;
    let root = cephfs::pin(None, path)?;
    exact_mount(&root, target, false)?;
    Ok(root)
}

fn owned_snapshot(
    call: &impl Fn(&[&str]) -> Res<String>,
    target: &str,
    full: &str,
    tag: &str,
) -> Res<Option<String>> {
    let output = call(&[
        "get",
        "-Hp",
        "-d",
        "1",
        "-t",
        "snapshot",
        "-o",
        "name,property,value,source",
        &format!("guid,{OWNER}"),
        target,
    ])?;
    let mut identity = None;
    let mut owned = false;
    for fields in output
        .lines()
        .map(|line| line.split('\t').collect::<Vec<_>>())
    {
        let [name, property, value, source] = fields.as_slice() else {
            return Err("invalid ZFS snapshot property report".into());
        };
        if *name == full {
            match *property {
                "guid" if identity.is_none() => identity = Some(guid(value)?),
                OWNER if !owned && *value == tag && *source == "local" => owned = true,
                _ => return Err("refusing an unrecognized ZFS snapshot".into()),
            }
        }
    }
    match (identity, owned) {
        (None, false) => Ok(None),
        (Some(id), true) => Ok(Some(id)),
        _ => Err("ZFS snapshot ownership could not be verified".into()),
    }
}

fn same_source(
    call: &impl Fn(&[&str]) -> Res<String>,
    target: &str,
    expected: &str,
) -> Res<ZfsSource> {
    let source = zfs_source(call, target)?;
    if source.guid != expected {
        return Err("ZFS dataset identity differs from the selected source".into());
    }
    Ok(source)
}

fn with_snapshot(
    call: &impl Fn(&[&str]) -> Res<String>,
    target: &str,
    expected: &str,
    tag: &str,
    ingest: impl FnOnce(&str) -> Res<()>,
) -> Res<()> {
    let full = format!("{target}@{tag}");
    same_source(call, target, expected)?;
    if owned_snapshot(call, target, &full, tag)?.is_some() {
        return Err("temporary ZFS snapshot name already exists".into());
    }
    eprintln!("creating temporary ZFS snapshot {full}");
    let created = call(&["snapshot", "-o", &format!("{OWNER}={tag}"), &full]);
    let mut snapshot_id = None;
    let result = (|| {
        created?;
        snapshot_id = owned_snapshot(call, target, &full, tag)?;
        let id = snapshot_id
            .as_deref()
            .ok_or("temporary ZFS snapshot was not found")?;
        ingest(id)
    })();
    let cleanup = (|| {
        same_source(call, target, expected)?;
        let Some(actual) = owned_snapshot(call, target, &full, tag)? else {
            return Ok(());
        };
        if snapshot_id.as_ref().is_some_and(|id| *id != actual) {
            return Err("ZFS snapshot identity changed".into());
        }
        call(&["destroy", &full])?;
        if owned_snapshot(call, target, &full, tag)?.is_some() {
            return Err("temporary ZFS snapshot still exists".into());
        }
        Ok::<(), String>(())
    })();
    if let Err(error) = cleanup {
        return Err(format!(
            "backup result {result:?}; check temporary snapshot {full}: {error}"
        ));
    }
    result
}

fn backup_zfs(name: &str, target: &str, expected: &str) -> Res<()> {
    let vm = format!("zfs-{name}");
    if !valid_vm_name(name) || !valid_vm_name(&vm) {
        return Err("invalid ZFS backup name".into());
    }
    let _engine = util::engine_lock()?;
    let _gc = util::gc_lock(true)?;
    let source = same_source(&zfs, target, expected)?;
    mounted_root(target, &source)?;
    let mut repo = store::open_default()?;
    let tag = format!(
        "{PREFIX}{}",
        crypto::to_hex(&crypto::random::<TOKEN_BYTES>())
    );
    let full = format!("{target}@{tag}");
    with_snapshot(&zfs, target, expected, &tag, |snapshot_guid| {
        let now = util::unix_now();
        let snapshot = Snapshot {
            vm,
            run: util::stamp(now),
            time: util::rfc3339(now),
            meta: json!({"source_kind":"zfs","source_dataset":target,"source_guid":expected,
                          "source_snapshot_guid":snapshot_guid,"read_via":"zfs","transport":"zfs"}),
            files: Vec::new(),
        };
        let saved = cephfs::capture(&mut repo, snapshot, || {
            let source = same_source(&zfs, target, expected)?;
            if owned_snapshot(&zfs, target, &full, &tag)?.as_deref() != Some(snapshot_guid) {
                return Err("ZFS snapshot identity changed while reading".into());
            }
            let anchor = mounted_root(target, &source)?;
            let control = cephfs::pin(Some(&anchor), ".zfs/snapshot")?;
            let root = cephfs::automount_snapshot(&control, &tag)?;
            exact_mount(&root, &full, true)?;
            Ok(root)
        })?;
        println!(
            "{}",
            json!({"snapshot":saved.name(),"files":saved.files.len(),"read_bytes":saved.logical_bytes()})
        );
        Ok(())
    })
}

#[cfg(test)]
mod tests;
