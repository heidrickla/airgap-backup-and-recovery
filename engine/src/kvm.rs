//! `airgap-engine restore-kvm <snapshot> <dir>`: a snapshot restored as raw disk images and a
//! libvirt description for a KVM host (Proxmox), and, for a VM marked for conversion at restore
//! (route b of Make ready), converted with `virt-v2v-in-place` before its first boot.
//!
//! The images are written into `<dir>/<vm>-kvm-<stamp>.work`, journaled, and renamed to
//! `<vm>-kvm-<stamp>` only once every image is written and, when marked, the conversion exited 0.
//! A conversion that fails is kept as `<vm>-kvm-<stamp>.failed` with its log and raises an alert;
//! a job that dies leaves the work directory, which reconcile deletes. So the final name only ever
//! holds a complete, converted restore, and nothing here writes to the store. Importing the images
//! into Proxmox (`qm importdisk`) is a person's step.

use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{Value, json};

use crate::exec;
use crate::govc::Hardware;
use crate::journal::{Removal, Resource};
use crate::paths::{STATE_DIR, valid_vm_name};
use crate::readyfix::Track;
use crate::restore::Zeros;
use crate::store::Repo;
use crate::store::snapshot::Snapshot;
use crate::util::{Res, gb, read_json_shaped, rfc3339, update_json, valid_stamp};
use crate::workspace::Workspace;

pub const STATE: &str = "kvm-restores.json";
/// The virtio-win ISO a Windows conversion takes its drivers from (`VIRTIO_WIN`, virt-v2v(1)).
pub const VIRTIO_WIN_ISO: &str = "/var/lib/airgap-engine/virtio-win/virtio-win.iso";
pub const V2V: &str = "virt-v2v-in-place";
/// Proxmox's default controller for a new VM is VirtIO SCSI, so a converted Windows guest is given
/// that boot driver. It has no effect on Linux guests (virt-v2v-in-place(1)).
pub const BLOCK_DRIVER: &str = "virtio-scsi";
const V2V_LIMIT: Duration = Duration::from_secs(4 * 3600);
/// virt-v2v refuses to convert with under 1 GB free where its overlays go (virt-v2v(1)).
const V2V_TMP_SPACE: u64 = 1 << 30;
const WORK: &str = ".work";
const FAILED: &str = ".failed";

pub fn state_path() -> PathBuf {
    Path::new(STATE_DIR).join(STATE)
}

/// Where the parts of one restore live and what they are run with; the live values, or a test's.
pub struct Paths {
    pub state: PathBuf,
    pub readyfix: PathBuf,
    pub virtio_win: PathBuf,
    pub v2v: PathBuf,
}

impl Paths {
    pub fn live() -> Paths {
        Paths {
            state: state_path(),
            readyfix: crate::readyfix::state_path(),
            virtio_win: PathBuf::from(VIRTIO_WIN_ISO),
            v2v: PathBuf::from(V2V),
        }
    }
}

/// `<vm>-kvm-<stamp>`: the final name of one restore.
pub fn restore_name(vm: &str, stamp: &str) -> String {
    format!("{vm}-kvm-{stamp}")
}

/// A work directory this module makes: an absolute `<vm>-kvm-<stamp>.work`. The journal's guard
/// for the one resource reconcile deletes.
pub fn is_work_dir(dir: &str) -> bool {
    let p = Path::new(dir);
    if !p.is_absolute() || p.components().any(|c| c.as_os_str() == "..") {
        return false;
    }
    p.file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(WORK))
        .and_then(|n| n.rsplit_once("-kvm-"))
        .is_some_and(|(vm, stamp)| valid_vm_name(vm) && valid_stamp(stamp))
}

// ---------------------------------------------------------------- kvm-restores.json

/// `kvm-restores.json`, read only in its exact shape: an object with a `restores` object.
pub fn read_state(path: &Path) -> Res<Option<Value>> {
    read_json_shaped(path, "an object with a restores object", |v| {
        v["restores"].is_object()
    })
}

/// Changes one restore's entry under the file's lock; an unreadable file is an error, never
/// replaced.
fn record(path: &Path, name: &str, f: impl FnOnce(&mut serde_json::Map<String, Value>)) -> Res<()> {
    update_json(path, |old| {
        let mut v = match old {
            None => json!({"schema": 1, "restores": {}}),
            Some(v) if v["restores"].is_object() => v,
            Some(_) => {
                return Err(format!(
                    "state file {} is unreadable (not an object with a restores object)",
                    path.display()
                ));
            }
        };
        let all = v["restores"].as_object_mut().ok_or("restores")?;
        let e = all.entry(name.to_string()).or_insert_with(|| json!({}));
        if !e.is_object() {
            *e = json!({});
        }
        f(e.as_object_mut().ok_or("entry")?);
        Ok(v)
    })
    .map(|_| ())
}

fn set_status(path: &Path, name: &str, status: &str, error: Option<&str>, now: u64) -> Res<()> {
    record(path, name, |e| {
        e.insert("status".into(), json!(status));
        e.insert("updated".into(), json!(rfc3339(now)));
        match error {
            Some(m) => e.insert("error".into(), json!(m)),
            None => e.remove("error"),
        };
    })
}

// ---------------------------------------------------------------- the libvirt description

/// The libvirt bus and device prefix of a disk on a VMware controller, as virt-v2v reads the
/// source: the guest's own view of its disks, which the conversion maps to virtio.
fn bus(controller: &str) -> Res<(&'static str, &'static str)> {
    match controller {
        "pvscsi" | "lsilogic" | "lsilogic-sas" | "buslogic" | "scsi" => Ok(("scsi", "sd")),
        "sata" | "ahci" => Ok(("sata", "sd")),
        "ide" => Ok(("ide", "hd")),
        other => Err(format!(
            "a disk on a {other:?} controller has no bus in virt-v2v-in-place's libvirt XML; restore without the conversion mark and convert by hand"
        )),
    }
}

/// `sda`, ..., `sdz`, `sdaa`, ... as libvirt names targets.
fn target(prefix: &str, i: usize) -> String {
    let letter = |n: usize| (b'a' + n as u8) as char;
    if i < 26 {
        format!("{prefix}{}", letter(i))
    } else {
        format!("{prefix}{}{}", letter(i / 26 - 1), letter(i % 26))
    }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\'', "&apos;")
        .replace('"', "&quot;")
}

/// The input description for `virt-v2v-in-place -i libvirtxml`, after the man page's minimal
/// template: name, memory in KiB, vCPUs, one raw file disk per image on its source bus, and each
/// NIC with its MAC. Firmware is left out: the man pages document no element for it.
pub fn domain_xml(name: &str, hw: &Hardware, dir: &Path) -> Res<String> {
    let mut disks = String::new();
    let (mut sd, mut hd) = (0, 0);
    for d in &hw.disks {
        let c = if d.controller.is_empty() {
            hw.controller.as_str()
        } else {
            d.controller.as_str()
        };
        let (b, prefix) = bus(c)?;
        let n = if prefix == "hd" { &mut hd } else { &mut sd };
        let dev = target(prefix, *n);
        *n += 1;
        let file = dir.join(format!("{}.raw", d.part));
        disks += &format!(
            "    <disk type='file' device='disk'>\n      <driver name='qemu' type='raw'/>\n      <source file='{}'/>\n      <target dev='{dev}' bus='{b}'/>\n    </disk>\n",
            esc(&file.to_string_lossy())
        );
    }
    let mut nics = String::new();
    for n in &hw.nics {
        nics += &format!(
            "    <interface type='network'>\n      <mac address='{}'/>\n      <source network='default'/>\n      <model type='{}'/>\n    </interface>\n",
            esc(&n.mac),
            esc(&n.adapter)
        );
    }
    Ok(format!(
        "<domain type='kvm'>\n  <name>{}</name>\n  <memory>{}</memory>\n  <vcpu>{}</vcpu>\n  <os>\n    <type>hvm</type>\n    <boot dev='hd'/>\n  </os>\n  <features>\n    <acpi/>\n    <apic/>\n    <pae/>\n  </features>\n  <devices>\n{disks}{nics}  </devices>\n</domain>\n",
        esc(name),
        hw.memory_mb * 1024,
        hw.cpus
    ))
}

pub fn is_windows(hw: &Hardware) -> bool {
    hw.guest_id.to_ascii_lowercase().starts_with("win")
}

/// The command line, from virt-v2v-in-place(1) and virt-v2v(1): the libvirt XML input (the only
/// one that takes several disks), `--root single` (stop on a multi-boot guest; the default asks
/// on a terminal), the Windows boot driver, and machine-readable messages.
pub fn v2v_args(xml: &Path) -> Vec<String> {
    vec![
        "-i".into(),
        "libvirtxml".into(),
        "--root".into(),
        "single".into(),
        "--block-driver".into(),
        BLOCK_DRIVER.into(),
        "--machine-readable".into(),
        xml.to_string_lossy().into_owned(),
    ]
}

// ---------------------------------------------------------------- the restore

/// Bytes the images take on disk: zero chunks are holes.
fn written_bytes(snap: &Snapshot, hw: &Hardware, zeros: &mut Zeros) -> Res<u64> {
    let mut n = 0;
    for d in &hw.disks {
        let f = snap
            .file(&format!("{}.raw", d.part))
            .ok_or_else(|| format!("{} has no {}.raw", snap.vm, d.part))?;
        n += f
            .chunks
            .iter()
            .filter(|(id, len)| !zeros.is_zero(id, *len))
            .map(|(_, len)| *len as u64)
            .sum::<u64>();
    }
    Ok(n)
}

/// One image, sparse: a zero chunk is skipped, every other chunk read from the store
/// authenticated and re-hashed. Never opens an existing file.
fn write_image(
    repo: &Repo,
    snap: &Snapshot,
    part: &str,
    path: &Path,
    zeros: &mut Zeros,
) -> Res<u64> {
    let f = snap
        .file(&format!("{part}.raw"))
        .ok_or_else(|| format!("{} has no {part}.raw", snap.vm))?;
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut pos = 0u64;
    for (id, len) in &f.chunks {
        if !zeros.is_zero(id, *len) {
            let c = repo.read_chunk(id)?;
            if c.len() != *len as usize {
                return Err(format!("{part}.raw: a chunk has the wrong length"));
            }
            out.seek(SeekFrom::Start(pos))
                .and_then(|_| out.write_all(&c))
                .map_err(|e| format!("{}: {e}", path.display()))?;
        }
        pos += *len as u64;
    }
    if pos != f.size {
        return Err(format!("{part}.raw: {pos} bytes, expected {}", f.size));
    }
    out.set_len(f.size)
        .and_then(|_| out.sync_all())
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(f.size)
}

/// The importer's notes beside the images: what to present to the guest.
fn notes(vm: &str, run: &str, hw: &Hardware, converted: bool, v2v: Option<&str>) -> Value {
    json!({
        "vm": vm,
        "run": run,
        "converted": converted,
        "virt_v2v": v2v,
        // A converted Windows guest boots from the driver it was given; Linux takes either.
        "disk_bus": if converted { BLOCK_DRIVER } else { "as on VMware: sata or ide for a first boot" },
        "firmware": hw.firmware,
        "secure_boot": hw.secure_boot,
        "cpus": hw.cpus,
        "memory_mb": hw.memory_mb,
        "disks": hw.disks.iter().map(|d| json!({"file": format!("{}.raw", d.part), "bytes": d.capacity})).collect::<Vec<_>>(),
        "nics": hw.nics,
        "import": "qm importdisk <vmid> <file> <storage> per disk, in this order, keeping each NIC's MAC",
    })
}

/// What one restore needs before anything is written: whether the VM is marked, and the
/// converter's version when it is. Refuses on an unreadable mark file, a missing converter, a
/// Windows guest without the virtio-win ISO, a disk on a bus with no libvirt name, or too little
/// space at `dest`.
fn prepare(free: u64, need: u64, vm: &str, hw: &Hardware, p: &Paths) -> Res<Option<String>> {
    let marks = crate::readyfix::read_state(&p.readyfix)?;
    let convert = marks
        .as_ref()
        .is_some_and(|v| v["vms"][vm]["mark"] == "convert");
    let mut version = None;
    let mut need = need + need / 20;
    if convert {
        domain_xml("check", hw, Path::new("/"))?;
        if is_windows(hw) && !p.virtio_win.is_file() {
            return Err(format!(
                "{vm} is a Windows guest marked for conversion and {} is missing: virt-v2v takes the virtio drivers from it",
                p.virtio_win.display()
            ));
        }
        let r = exec::run_once(
            Command::new(&p.v2v).arg("--version"),
            None,
            &exec::Spec::read("virt-v2v-in-place --version", Duration::from_secs(60)),
        )?;
        if r.code != Some(0) {
            return Err(format!(
                "{} --version failed ({}); is virt-v2v installed?",
                p.v2v.display(),
                r.why()
            ));
        }
        version = Some(String::from_utf8_lossy(&r.stdout).trim().to_string());
        need += V2V_TMP_SPACE;
    }
    if free < need {
        return Err(format!(
            "{} GB free where the images go, {} GB needed",
            gb(free),
            gb(need)
        ));
    }
    Ok(version)
}

/// Runs the converter on the work directory's images; the log is kept beside them.
fn convert(work: &Path, hw: &Hardware, p: &Paths) -> Res<()> {
    let tmp = work.join("v2v-tmp");
    fs::create_dir(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    let mut cmd = Command::new(&p.v2v);
    cmd.args(v2v_args(&work.join("domain.xml")))
        .env("VIRT_V2V_TMPDIR", &tmp)
        .env("LIBGUESTFS_CACHEDIR", &tmp);
    if is_windows(hw) {
        cmd.env("VIRTIO_WIN", &p.virtio_win);
    }
    let r = exec::run_once(
        &mut cmd,
        None,
        &exec::Spec::change("virt-v2v-in-place", V2V_LIMIT),
    );
    let _ = fs::remove_dir_all(&tmp);
    let r = r?;
    let mut log = r.stdout.clone();
    log.extend_from_slice(b"\n--- stderr\n");
    log.extend_from_slice(r.stderr.as_bytes());
    let _ = fs::write(work.join("v2v.log"), &log);
    match (r.code, &r.killed) {
        (Some(0), None) => Ok(()),
        (_, Some(k)) => Err(format!("virt-v2v-in-place was stopped: {k}")),
        (c, None) => Err(format!(
            "virt-v2v-in-place exited {}: {}",
            c.map_or("on a signal".to_string(), |c| c.to_string()),
            r.why()
        )),
    }
}

/// One restore, journaled through `t`. Returns the line to print.
pub fn restore(
    repo: &Repo,
    snap: &Snapshot,
    dest: &Path,
    stamp: &str,
    p: &Paths,
    t: &mut Track,
    now: u64,
) -> Res<String> {
    let vm = snap.vm.as_str();
    let hw: Hardware = crate::bootcheck::hardware(&snap.meta)?;
    if !dest.is_absolute() || !dest.is_dir() {
        return Err(format!("{} is not an absolute directory", dest.display()));
    }
    let name = restore_name(vm, stamp);
    let done = dest.join(&name);
    let work = dest.join(format!("{name}{WORK}"));
    let failed = dest.join(format!("{name}{FAILED}"));
    for x in [&done, &work, &failed] {
        if x.exists() {
            return Err(format!(
                "{} exists; a restore never writes over one",
                x.display()
            ));
        }
    }
    let mut zeros = Zeros::new();
    let need = written_bytes(snap, &hw, &mut zeros)?;
    let free = crate::space::free_bytes(dest)?.saturating_sub(Workspace::rules_at(dest)?.1);
    let version = prepare(free, need, vm, &hw, p)?;
    let converting = version.is_some();

    let res = Resource::KvmWork {
        dir: work.to_string_lossy().into_owned(),
    };
    let id = t.acquire(res)?;
    record(&p.state, &name, |e| {
        e.insert("vm".into(), json!(vm));
        e.insert("run".into(), json!(snap.run));
        e.insert("dir".into(), json!(done.to_string_lossy()));
        e.insert("convert".into(), json!(converting));
        e.insert("status".into(), json!("working"));
        e.insert("started".into(), json!(rfc3339(now)));
        e.insert("updated".into(), json!(rfc3339(now)));
    })?;
    // Up to here nothing exists; from here every failure leaves the work directory to its fate.
    let written = (|| -> Res<u64> {
        fs::create_dir(&work).map_err(|e| format!("{}: {e}", work.display()))?;
        let mut bytes = 0;
        for d in &hw.disks {
            bytes += write_image(
                repo,
                snap,
                &d.part,
                &work.join(format!("{}.raw", d.part)),
                &mut zeros,
            )?;
        }
        fs::write(
            work.join("hardware.json"),
            serde_json::to_vec_pretty(&hw).map_err(|e| e.to_string())?,
        )
        .map_err(|e| format!("hardware.json: {e}"))?;
        if converting {
            fs::write(work.join("domain.xml"), domain_xml(&name, &hw, &work)?)
                .map_err(|e| format!("domain.xml: {e}"))?;
        }
        Ok(bytes)
    })();
    let bytes = match written {
        Ok(b) => b,
        Err(e) => {
            let out = match fs::remove_dir_all(&work) {
                Ok(()) => Removal::Removed("the restore failed before the conversion".into()),
                Err(x) if x.kind() == std::io::ErrorKind::NotFound => Removal::Gone,
                Err(x) => Removal::Failed(format!("{}: {x}", work.display())),
            };
            t.close(id, &out);
            let _ = set_status(&p.state, &name, "failed", Some(&e), now);
            return Err(format!("restore of {vm} run {} failed: {e}", snap.run));
        }
    };
    if converting && let Err(e) = convert(&work, &hw, p) {
        // Kept for a person to read the log, under a name no import takes for a restore.
        let kept = fs::rename(&work, &failed);
        let _ = fs::write(
            failed.join("FAILED.txt"),
            format!(
                "{e}\nThe images are half-converted: never import or boot them. The backup is untouched; restore again.\n"
            ),
        );
        let out = match &kept {
            Ok(()) => Removal::Kept(format!("conversion failed; kept as {}", failed.display())),
            Err(x) => Removal::Failed(format!("rename to {}: {x}", failed.display())),
        };
        t.close(id, &out);
        let _ = set_status(&p.state, &name, "failed", Some(&e), now);
        return Err(format!(
            "{vm}: conversion failed, nothing was booted; kept as {} for its log: {e}",
            failed.display()
        ));
    }
    // The converter needed .work paths. Preserve its source hardware record
    // with paths that resolve once this directory takes its published name.
    if converting {
        fs::write(work.join("domain.xml"), domain_xml(&name, &hw, &done)?)
            .map_err(|e| format!("publish domain.xml: {e}"))?;
    }
    let n = notes(vm, &snap.run, &hw, converting, version.as_deref());
    fs::write(
        work.join("kvm.json"),
        serde_json::to_vec_pretty(&n).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("kvm.json: {e}"))?;
    fs::rename(&work, &done).map_err(|e| format!("rename to {}: {e}", done.display()))?;
    if let Ok(d) = fs::File::open(dest) {
        let _ = d.sync_all();
    }
    t.close(
        id,
        &Removal::Kept(format!("finished as {}", done.display())),
    );
    set_status(&p.state, &name, "ready", None, now)?;
    Ok(format!(
        "{vm}: run {} restored as {} ({} GB of images{}); import with qm importdisk, see kvm.json",
        snap.run,
        done.display(),
        gb(bytes),
        if converting {
            ", converted by virt-v2v-in-place"
        } else {
            ", not converted"
        }
    ))
}

/// Reconcile's undo for a work directory a dead job left: the directory is deleted (half-written
/// or half-converted images are never kept under a name an import takes), and the restore's
/// entry says what became of it.
pub fn reconcile_work(dir: &Path, state: &Path, now: u64) -> Removal {
    let name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(WORK))
        .unwrap_or_default()
        .to_string();
    let parent = dir.parent().unwrap_or(Path::new("/"));
    let (out, status, error) = match fs::remove_dir_all(dir) {
        Ok(()) => (
            Removal::Removed("the job ended before the restore finished".into()),
            "failed",
            Some("the job ended before the restore finished; its work directory was deleted"),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if parent.join(&name).is_dir() {
                (Removal::Gone, "ready", None)
            } else {
                (Removal::Gone, "failed", Some("the restore did not finish"))
            }
        }
        Err(e) => return Removal::Failed(format!("{}: {e}", dir.display())),
    };
    let finished = read_state(state)
        .ok()
        .flatten()
        .is_some_and(|v| v["restores"][&name]["status"] != "working");
    // The directory is dealt with either way; an unwritable state file is its own alert.
    if !finished && let Err(e) = set_status(state, &name, status, error, now) {
        crate::util::log(&format!("{name}: {e}"));
    }
    out
}

/// `airgap-engine restore-kvm <snapshot> <dir>`.
pub fn restore_kvm(snapshot: &str, dest: &str) -> Res<bool> {
    let (run, vm) = crate::store::snapshot::split_name(snapshot)
        .ok_or_else(|| format!("bad snapshot name {snapshot:?}"))?;
    if !valid_vm_name(vm) {
        return Err(format!("{vm:?} is not a VM name"));
    }
    let guard = crate::journal::job("restore-kvm", Some(run))?;
    let now = crate::util::unix_now();
    let r = (|| {
        let _gc = crate::util::gc_lock(true)?;
        let repo = crate::store::open_default()?;
        let snap = repo.load_snapshot(snapshot)?;
        let mut t = Track::new(crate::journal::Journal::default_path(), &guard.id);
        restore(
            &repo,
            &snap,
            Path::new(dest),
            &crate::util::stamp(now),
            &Paths::live(),
            &mut t,
            now,
        )
    })();
    match &r {
        Ok(s) => println!("{s}"),
        Err(e) => crate::util::log(e),
    }
    guard.end(r.is_ok(), r.as_ref().err().map(String::as_str));
    r.map(|_| true)
}

#[cfg(test)]
mod tests;
