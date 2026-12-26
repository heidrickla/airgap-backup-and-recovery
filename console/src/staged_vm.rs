//! Read-only guest files from a completed VM export.

use crate::act::{self, ActResult};
use crate::browse::{self, Listing};
use crate::destinations::recovery::stage_lock;
use crate::model::Inventory;
use crate::paths::{DOWNLOADS, WORK};
use crate::validate::{self, RecoveryPoint};
use crate::workspace::Workspace;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::ffi::{CStr, CString};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

const SECTOR: u64 = 512;
const MAX_DESCRIPTOR: u64 = 64 * 1024;
const MAX_OVF: u64 = 1024 * 1024;
const MAX_ENTRIES: usize = 1024;
const GIB: u64 = 1 << 30;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct VmImage {
    pub vm: String,
    pub point: String,
    pub disks: Vec<String>,
}

#[derive(Clone, Copy)]
pub struct Target<'a> {
    pub stage: &'a str,
    pub vm: &'a str,
    pub point: &'a str,
    pub disk: &'a str,
    pub path: &'a str,
}

impl Target<'_> {
    pub fn validate(self, inv: &Inventory, fetch: bool) -> Result<(), String> {
        if !validate::id_ok(self.stage)
            || !validate::name_ok(self.vm, 64)
            || !crate::parse::is_stamp(self.point)
            || !disk_name(self.disk)
            || !browse::guest_path_ok(self.path)
            || (fetch && self.path == "/")
        {
            return Err("Choose a staged VM disk and a plain absolute guest path.".into());
        }
        if inv.disk.stages.iter().any(|stage| {
            stage.id == self.stage
                && stage.vm_image.as_ref().is_some_and(|image| {
                    image.vm == self.vm
                        && image.point == self.point
                        && image.disks.iter().any(|disk| disk == self.disk)
                })
        }) {
            Ok(())
        } else {
            Err("This disk is unavailable in the selected VM stage.".into())
        }
    }
}

pub fn inspect(id: &str) -> Option<VmImage> {
    let (vm, point) = receipt(id)?;
    let stage = stage_lock(id, false).ok()?;
    let closed = Workspace::current().ok()?.closed;
    let disks = Export::open(&stage, 0, closed)?.disks();
    (!disks.is_empty()).then_some(VmImage { vm, point, disks })
}

fn receipt(id: &str) -> Option<(String, String)> {
    if !validate::id_ok(id) {
        return None;
    }
    let file = open_file(Path::new(&act::result_path(id)), 0, None)?;
    let result: ActResult = serde_json::from_str(&bounded_text(file, MAX_DESCRIPTOR)?).ok()?;
    stage_identity(&result, id).map(|(vm, point)| (vm.to_owned(), point.to_owned()))
}

fn stage_identity<'a>(result: &'a ActResult, id: &str) -> Option<(&'a str, &'a str)> {
    if result.id != id
        || result.stage.as_deref() != Some(id)
        || result.kind != "stage-vm"
        || result.state != "ok"
        || result.finished.is_none()
        || result.refused
    {
        return None;
    }
    let RecoveryPoint::Vm(key) = result.recovery_point.as_ref()? else {
        return None;
    };
    let (vm, point) = key.split_once('|')?;
    (validate::name_ok(vm, 64) && crate::parse::is_stamp(point)).then_some((vm, point))
}

fn fd_path(fd: RawFd) -> PathBuf {
    PathBuf::from(format!("/proc/{}/fd/{fd}", std::process::id()))
}

fn owned(metadata: &fs::Metadata, uid: u32) -> bool {
    metadata.uid() == uid && metadata.mode() & 0o022 == 0
}

fn open_file(path: &Path, uid: u32, dev: Option<u64>) -> Option<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    (owned(&metadata, uid)
        && metadata.is_file()
        && metadata.nlink() == 1
        && dev.is_none_or(|dev| dev == metadata.dev()))
    .then_some(file)
}

fn open_folder(path: &Path, uid: u32, dev: u64) -> Option<File> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let metadata = dir.metadata().ok()?;
    (owned(&metadata, uid) && metadata.dev() == dev).then_some(dir)
}

fn bounded_text(file: File, max: u64) -> Option<String> {
    let mut text = String::new();
    file.take(max + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= max).then_some(text)
}

fn disk_name(name: &str) -> bool {
    name.ends_with(".vmdk") && validate::name_ok(name, 255)
}

struct Export {
    dir: File,
    references: BTreeSet<String>,
    uid: u32,
    dev: u64,
}

impl Export {
    fn open(stage: &File, uid: u32, closed: u32) -> Option<Self> {
        let metadata = stage.metadata().ok()?;
        if !owned(&metadata, uid) || metadata.mode() & closed != 0 {
            return None;
        }
        let dev = metadata.dev();
        let mut found = None;
        let mut remaining = MAX_ENTRIES;
        let mut scan = |dir: &File, collect_subdirs: bool| -> Option<Vec<File>> {
            let mut subdirs = Vec::new();
            for entry in fs::read_dir(fd_path(dir.as_raw_fd())).ok()? {
                remaining = remaining.checked_sub(1)?;
                let entry = entry.ok()?;
                let typ = entry.file_type().ok()?;
                if entry.path().extension().is_some_and(|ext| ext == "ovf") {
                    if found.is_some() {
                        return None;
                    }
                    let file = open_file(&entry.path(), uid, Some(dev))?;
                    let text = bounded_text(file, MAX_OVF)?;
                    found = Some(Self {
                        dir: dir.try_clone().ok()?,
                        references: ovf_disks(&text)?,
                        uid,
                        dev,
                    });
                } else if collect_subdirs && typ.is_dir() {
                    subdirs.push(open_folder(&entry.path(), uid, dev)?);
                }
            }
            Some(subdirs)
        };
        // govc exports are staged either directly or under the export's own directory.
        for subdir in scan(stage, true)? {
            scan(&subdir, false)?;
        }
        found
    }

    fn disk(&self, name: &str) -> Option<File> {
        if !self.references.contains(name) {
            return None;
        }
        let file = open_file(
            &fd_path(self.dir.as_raw_fd()).join(name),
            self.uid,
            Some(self.dev),
        )?;
        stream_optimized(&file, name).then_some(file)
    }

    fn disks(&self) -> Vec<String> {
        self.references
            .iter()
            .filter(|name| self.disk(name).is_some())
            .cloned()
            .collect()
    }
}

fn ovf_disks(ovf: &str) -> Option<BTreeSet<String>> {
    let mut clean = String::with_capacity(ovf.len());
    let mut rest = ovf;
    while let Some((before, comment)) = rest.split_once("<!--") {
        clean.push_str(before);
        rest = comment.split_once("-->")?.1;
    }
    clean.push_str(rest);
    if clean.contains("<!") {
        return None;
    }
    let (mut files, tag_prefix) = ["", "ovf:"].into_iter().find_map(|prefix| {
        let (_, start) = clean.split_once(&format!("<{prefix}References>"))?;
        let (files, _) = start.split_once(&format!("</{prefix}References>"))?;
        Some((files, prefix))
    })?;
    let open = format!("<{tag_prefix}File");
    let close = format!("</{tag_prefix}File>");
    let mut disks = BTreeSet::new();
    while !files.trim().is_empty() {
        let (tag, tail) = files.trim_start().strip_prefix(&open)?.split_once('>')?;
        if !tag.starts_with(char::is_whitespace) {
            return None;
        }
        files = if tag.ends_with('/') {
            tail
        } else {
            tail.trim_start().strip_prefix(&close)?
        };
        let href = ovf_href(tag.trim_end_matches('/').trim())?;
        if disk_name(href) && !disks.insert(href.to_owned()) {
            return None;
        }
    }
    Some(disks)
}

fn ovf_href(mut attributes: &str) -> Option<&str> {
    let mut href = None;
    while !attributes.is_empty() {
        let (name, value) = attributes.split_once('=')?;
        let name = name.trim_end();
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b":_-.".contains(&b))
        {
            return None;
        }
        let value = value.trim_start();
        let quote = value.chars().next().filter(|c| *c == '"' || *c == '\'')?;
        let (value, tail) = value[1..].split_once(quote)?;
        if !tail.is_empty() && !tail.starts_with(char::is_whitespace) {
            return None;
        }
        if name == "ovf:href" && href.replace(value).is_some() {
            return None;
        }
        attributes = tail.trim_start();
    }
    href
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Descriptor {
    capacity: u64,
    offset: u64,
    size: u64,
}

fn sparse_header(header: &[u8; 512]) -> Option<(Descriptor, u64)> {
    let u32_at =
        |offset| u32::from_le_bytes(header[offset..offset + 4].try_into().expect("header field"));
    let u64_at =
        |offset| u64::from_le_bytes(header[offset..offset + 8].try_into().expect("header field"));
    let flags = u32_at(8);
    let descriptor = Descriptor {
        capacity: u64_at(12),
        offset: u64_at(28).checked_mul(SECTOR)?,
        size: u64_at(36).checked_mul(SECTOR)?,
    };
    (&header[..4] == b"KDMV"
        && matches!(u32_at(4), 1..=3)
        && flags & 0x30000 == 0x30000
        && header[77..79] == [1, 0]
        && descriptor.capacity > 0
        && descriptor.offset == SECTOR
        && (SECTOR..=MAX_DESCRIPTOR).contains(&descriptor.size))
    .then_some((descriptor, u64_at(56)))
}

fn stream_optimized(file: &File, name: &str) -> bool {
    let parsed = || {
        let len = file.metadata().ok()?.len();
        let mut header = [0; 512];
        file.read_exact_at(&mut header, 0).ok()?;
        let (descriptor, directory) = sparse_header(&header)?;
        let limit = if directory == u64::MAX {
            let footer = len.checked_sub(2 * SECTOR)?;
            file.read_exact_at(&mut header, footer).ok()?;
            let (copy, directory) = sparse_header(&header)?;
            if copy != descriptor || directory.checked_mul(SECTOR)? >= footer {
                return None;
            }
            footer
        } else {
            if directory.checked_mul(SECTOR)? >= len {
                return None;
            }
            len
        };
        if descriptor.offset.checked_add(descriptor.size)? > limit {
            return None;
        }
        let mut bytes = vec![0; descriptor.size as usize];
        file.read_exact_at(&mut bytes, descriptor.offset).ok()?;
        let end = bytes.iter().position(|byte| *byte == 0)?;
        if bytes[end..].iter().any(|byte| *byte != 0) {
            return None;
        }
        let text = std::str::from_utf8(&bytes[..end]).ok()?;
        Some(self_contained(text, name, descriptor.capacity))
    };
    parsed() == Some(true)
}

fn self_contained(text: &str, name: &str, capacity: u64) -> bool {
    // QEMU looks for the backing-file marker in the raw descriptor, including comments.
    if text.contains("parentFileNameHint") {
        return false;
    }
    let mut fields = BTreeSet::new();
    let mut extent = false;
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            let (key, value) = (key.trim(), value.trim());
            if !fields.insert(key) {
                return false;
            }
            let quoted = || {
                value
                    .strip_prefix('"')
                    .and_then(|v| v.strip_suffix('"'))
                    .is_some_and(|v| {
                        !v.contains('"') && v.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
                    })
            };
            let valid = match key {
                "version" => value == "1",
                "encoding" => quoted(),
                // qemu-img emits the 32-bit CID without leading zeroes.
                "CID" => {
                    (1..=8).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_hexdigit())
                }
                "parentCID" => value == "ffffffff",
                "createType" => value == "\"streamOptimized\"",
                k => {
                    k.strip_prefix("ddb.")
                        .is_some_and(|k| validate::name_ok(k, 96))
                        && quoted()
                }
            };
            if !valid {
                return false;
            }
        } else {
            let tokens: Vec<_> = line.split_ascii_whitespace().collect();
            let [access, sectors, "SPARSE", filename] = tokens.as_slice() else {
                return false;
            };
            // ESXi's single-file export calls its embedded extent generated-stream.vmdk.
            // The OVF carries the real filename. Never open the descriptor's label.
            let embedded = match *access {
                "RW" => name,
                "RDONLY" => "generated-stream.vmdk",
                _ => return false,
            };
            if extent
                || sectors.parse::<u64>().ok() != Some(capacity)
                || filename.strip_prefix('"').and_then(|v| v.strip_suffix('"')) != Some(embedded)
            {
                return false;
            }
            extent = true;
        }
    }
    extent
        && ["version", "CID", "parentCID", "createType"]
            .iter()
            .all(|key| fields.contains(key))
}

pub(crate) fn with_guest<T>(
    target: Target<'_>,
    read: impl FnOnce(&Path) -> Result<T, String>,
) -> Result<T, String> {
    let stage = stage_lock(target.stage, false)?;
    let (vm, point) = receipt(target.stage).ok_or("No completed VM export at this stage.")?;
    if vm != target.vm || point != target.point {
        return Err("The staged VM or recovery point changed.".into());
    }
    let closed = Workspace::current()?.closed;
    let disk = Export::open(&stage, 0, closed)
        .and_then(|image| image.disk(target.disk))
        .ok_or("This stage has no verified self-contained disk with that name.")?;
    let mount = GuestMount::open(&disk)?;
    read(&mount.root)
}

pub fn execute(
    id: &str,
    target: Target<'_>,
    fetch: bool,
    result: &mut ActResult,
) -> Result<String, String> {
    with_guest(target, |root| {
        execute_in_guest(id, target, fetch, result, root)
    })
}

fn execute_in_guest(
    id: &str,
    target: Target<'_>,
    fetch: bool,
    result: &mut ActResult,
    root: &Path,
) -> Result<String, String> {
    if !fetch {
        let (entries, truncated) = browse::list(root, target.path)?;
        let count = entries.len();
        result.listing = Some(Listing {
            snapshot: target.stage.into(),
            disk: target.disk.into(),
            path: target.path.into(),
            entries,
            truncated,
        });
        return Ok(format!(
            "{count} entries in {}:{}",
            target.disk, target.path
        ));
    }

    let free = crate::sys::df(DOWNLOADS).map_or(0, |(_, free)| free);
    let max = crate::engine_act::FETCH_MAX.min(free.saturating_sub(GIB));
    let filename = format!("{id}.file");
    let dest = format!("{DOWNLOADS}/{filename}");
    let size = browse::copy_out(root, target.path, Path::new(&dest), max)?;
    if let Err(error) = act::finish_download(&dest) {
        let _ = fs::remove_file(&dest);
        return Err(error);
    }
    result.download = Some(filename);
    result.download_name = Some(browse::base_name(target.path));
    Ok(format!(
        "{}:{} ready for download, {size} bytes",
        target.disk, target.path
    ))
}

struct GuestMount {
    root: PathBuf,
    child: Child,
}

impl GuestMount {
    fn open(disk: &File) -> Result<Self, String> {
        let work = CString::new(WORK).expect("work path");
        // The private namespace and its tmpfs vanish with the action and its unit, even on kill.
        let mount = |target: &CStr, kind: &CStr, flags, data: &CStr| unsafe {
            libc::mount(
                std::ptr::null(),
                target.as_ptr(),
                kind.as_ptr(),
                flags,
                data.as_ptr().cast(),
            )
        };
        if unsafe { libc::unshare(libc::CLONE_NEWNS) } != 0
            || mount(c"/", c"", libc::MS_REC | libc::MS_PRIVATE, c"") != 0
            || mount(
                &work,
                c"tmpfs",
                libc::MS_NODEV | libc::MS_NOSUID | libc::MS_NOEXEC,
                c"size=64k,mode=0700",
            ) != 0
        {
            return Err(format!(
                "Create the private guest mount: {}",
                std::io::Error::last_os_error()
            ));
        }
        let root = Path::new(WORK).join("staged-guest");
        fs::create_dir(&root)
            .map_err(|error| format!("Create the guest mount directory: {error}"))?;
        let image = fd_path(disk.as_raw_fd());
        let child = crate::sys::cmd("guestmount")?
            .args(["--no-fork", "--ro", "-i", "--format=vmdk", "-a"])
            .arg(image)
            .arg(&root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("Start the read-only guest mount: {error}"))?;
        let mut guest = Self { root, child };
        let deadline = Instant::now() + Duration::from_secs(240);
        while Instant::now() < deadline {
            if guest
                .child
                .try_wait()
                .map_err(|error| error.to_string())?
                .is_some()
            {
                return Err("The disk could not be mounted read-only.".into());
            }
            if fs::read_to_string("/proc/self/mountinfo").is_ok_and(|text| {
                crate::engine::is_mount_point(&text, guest.root.to_str().expect("mount path"))
            }) {
                return Ok(guest);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err("The read-only guest mount timed out.".into())
    }
}

impl Drop for GuestMount {
    fn drop(&mut self) {
        if let Ok(path) = CString::new(self.root.as_os_str().as_encoded_bytes()) {
            unsafe { libc::umount2(path.as_ptr(), libc::MNT_DETACH) };
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if self.child.try_wait().is_ok_and(|state| state.is_some()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;
    use crate::validate::{Action, Request};
    use serde_json::json;
    use std::os::unix::fs::{PermissionsExt, symlink};

    const ID: &str = "20261213T040000-123abc";
    const VM: &str = "example";
    const POINT: &str = "20261213-020000";
    const DISK: &str = "example-disk-0.vmdk";

    fn success() -> ActResult {
        ActResult {
            id: ID.into(),
            kind: "stage-vm".into(),
            stage: Some(ID.into()),
            state: "ok".into(),
            finished: Some(1),
            recovery_point: Some(RecoveryPoint::Vm(format!("{VM}|{POINT}"))),
            ..Default::default()
        }
    }

    #[test]
    fn only_exact_successful_stage_receipts_supply_an_identity() {
        assert_eq!(stage_identity(&success(), ID), Some((VM, POINT)));
        for result in [
            ActResult {
                recovery_point: None,
                ..success()
            },
            ActResult {
                refused: true,
                ..success()
            },
            ActResult {
                finished: None,
                ..success()
            },
            ActResult {
                stage: None,
                ..success()
            },
            ActResult {
                state: "failed".into(),
                ..success()
            },
            ActResult {
                kind: "stage-vcenter".into(),
                ..success()
            },
            ActResult {
                recovery_point: Some(RecoveryPoint::Vm("example|latest".into())),
                ..success()
            },
        ] {
            assert_eq!(stage_identity(&result, ID), None);
        }
        assert_eq!(stage_identity(&success(), "different"), None);
    }

    #[test]
    fn browse_and_fetch_use_exact_inventory_stage_and_guest_path() {
        let mut inventory = Inventory::default();
        inventory.disk.stages.push(crate::model::Stage {
            id: ID.into(),
            vm_image: Some(VmImage {
                vm: VM.into(),
                point: POINT.into(),
                disks: vec![DISK.into()],
            }),
            ..Default::default()
        });
        let action = |kind, vm, point, disk, path| {
            let action: Action = serde_json::from_value(json!({
                "kind": kind, "stage": ID, "vm": vm, "point": point, "disk": disk, "path": path
            }))
            .unwrap();
            Request {
                id: ID.into(),
                action,
                requested_by: "test".into(),
                actor: None,
                requested_at: 1,
            }
        };
        let valid = Some(RecoveryPoint::Vm(format!("{VM}|{POINT}")));
        for (kind, path) in [
            ("staged-vm-browse", "/"),
            ("staged-vm-fetch", "/etc/hostname"),
        ] {
            assert_eq!(
                action(kind, VM, POINT, DISK, path).validated_recovery_point(&inventory),
                Ok(valid.clone())
            );
        }
        for (kind, vm, point, disk, path) in [
            ("staged-vm-browse", "other", POINT, DISK, "/"),
            ("staged-vm-browse", VM, "20261213-030000", DISK, "/"),
            ("staged-vm-browse", VM, POINT, "missing.vmdk", "/"),
            ("staged-vm-browse", VM, POINT, "./example-disk-0.vmdk", "/"),
            ("staged-vm-browse", VM, POINT, DISK, "/some/../file"),
            ("staged-vm-fetch", VM, POINT, DISK, "/"),
        ] {
            assert!(
                action(kind, vm, point, disk, path)
                    .validated_recovery_point(&inventory)
                    .is_err()
            );
        }
    }

    fn write_image(path: &Path, name: &str, parent: &str) {
        let mut image = vec![0; 2048];
        image[..4].copy_from_slice(b"KDMV");
        image[4..8].copy_from_slice(&3u32.to_le_bytes());
        image[8..12].copy_from_slice(&0x30003u32.to_le_bytes());
        image[12..20].copy_from_slice(&128u64.to_le_bytes());
        image[28..36].copy_from_slice(&1u64.to_le_bytes());
        image[36..44].copy_from_slice(&1u64.to_le_bytes());
        image[56..64].copy_from_slice(&2u64.to_le_bytes());
        image[77] = 1;
        let desc = format!(
            "# Disk DescriptorFile\nversion=1\nCID=aaaaaaaa\nparentCID={parent}\ncreateType=\"streamOptimized\"\nRW 128 SPARSE \"{name}\"\n"
        );
        image[512..512 + desc.len()].copy_from_slice(desc.as_bytes());
        fs::write(path, image).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn qemu_content_ids_can_omit_leading_zeroes_but_must_fit_u32() {
        let check = |cid: &str| {
            let descriptor = format!(
                "version=1\nCID={cid}\nparentCID=ffffffff\ncreateType=\"streamOptimized\"\nRW 128 SPARSE \"{DISK}\"\n"
            );
            self_contained(&descriptor, DISK, 128)
        };
        for id in ["0", "ca25c34", "00000001", "FFabcdeF"] {
            assert!(check(id), "{id}");
        }
        for id in ["", "0x123", "-1", "+1", "xyz", "000000000", "123456789"] {
            assert!(!check(id), "{id}");
        }
    }

    #[test]
    fn vmware_exports_have_one_read_only_embedded_stream_with_a_fixed_label() {
        let descriptor = concat!(
            "# Disk DescriptorFile\nversion=1\nCID=aaaa0000 \nparentCID=ffffffff\n",
            "createType=\"streamOptimized\" \n",
            "RDONLY 83886080 SPARSE \"generated-stream.vmdk\"\n",
            "ddb.adapterType = \"lsilogic\"\n"
        );
        let check = |s: &str| self_contained(s, DISK, 83_886_080);
        assert!(check(descriptor));
        for change in [
            descriptor.replace("generated-stream.vmdk", "unrelated.vmdk"),
            descriptor.replace("RDONLY", "RW"),
            descriptor.replace("SPARSE", "FLAT"),
            descriptor.replace("83886080", "83886079"),
            format!("{descriptor}RDONLY 83886080 SPARSE \"generated-stream.vmdk\"\n"),
            format!("{descriptor}parentFileNameHint = \"another.vmdk\"\n"),
        ] {
            assert!(!check(&change));
        }
    }

    #[test]
    fn inspection_lists_only_private_unlinked_self_contained_ovf_disks() {
        let base = TempDir::new("staged-vm");
        fs::set_permissions(&*base, fs::Permissions::from_mode(0o700)).unwrap();
        let dir = base.join("example-export");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let ovf = |files: &[&str]| {
            let files = files
                .iter()
                .map(|file| format!(r#"<File ovf:href="{file}"/>"#))
                .collect::<String>();
            format!("<Envelope><References>{files}</References></Envelope>")
        };
        fs::write(
            dir.join("example.ovf"),
            ovf(&[
                DISK,
                "linked.vmdk",
                "hardlinked.vmdk",
                "parent.vmdk",
                "wrong-format.vmdk",
                "missing.vmdk",
            ]),
        )
        .unwrap();
        fs::set_permissions(dir.join("example.ovf"), fs::Permissions::from_mode(0o600)).unwrap();
        write_image(&dir.join(DISK), DISK, "ffffffff");
        write_image(&dir.join("extra.vmdk"), "extra.vmdk", "ffffffff");
        write_image(&dir.join("parent.vmdk"), "parent.vmdk", "aaaaaaaa");
        write_image(&dir.join("hardlinked.vmdk"), "hardlinked.vmdk", "ffffffff");
        fs::hard_link(
            dir.join("hardlinked.vmdk"),
            dir.join("hardlinked-alias.vmdk"),
        )
        .unwrap();
        write_image(&dir.join("linked-target.vmdk"), "linked.vmdk", "ffffffff");
        symlink(dir.join("linked-target.vmdk"), dir.join("linked.vmdk")).unwrap();
        fs::write(dir.join("wrong-format.vmdk"), b"unsupported image").unwrap();
        let root = File::open(&*base).unwrap();
        let uid = root.metadata().unwrap().uid();
        let export = Export::open(&root, uid, 0o077).unwrap();
        assert_eq!(export.disks(), [DISK]);
        assert!(export.disk("extra.vmdk").is_none());
        fs::set_permissions(dir.join(DISK), fs::Permissions::from_mode(0o666)).unwrap();
        assert!(export.disks().is_empty());
        // On a Windows share the Console's own account can look inside too, and nobody else.
        fs::set_permissions(&*base, fs::Permissions::from_mode(0o750)).unwrap();
        assert!(Export::open(&root, uid, 0o077).is_none());
        assert!(Export::open(&root, uid, 0o027).is_some());
    }

    #[test]
    fn qemu_stream_optimized_image_is_accepted_when_qemu_img_is_installed() {
        let dir = TempDir::new("qemu-vmdk");
        let raw = dir.join("source.raw");
        let data = File::create(&raw).unwrap();
        data.set_len(8 * 1024 * 1024).unwrap();
        data.write_all_at(b"fixture guest data", 1024 * 1024)
            .unwrap();
        let path = dir.join(DISK);
        let command = std::process::Command::new("qemu-img")
            .args([
                "convert",
                "-q",
                "-f",
                "raw",
                "-O",
                "vmdk",
                "-o",
                "subformat=streamOptimized",
            ])
            .arg(&raw)
            .arg(&path)
            .status();
        match command {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            result => assert!(result.unwrap().success()),
        }
        assert!(stream_optimized(&File::open(path).unwrap(), DISK));
    }
}
