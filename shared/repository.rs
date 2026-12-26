//! Primary repository selection and Linux mount identity shared by the engine and Console.

#[path = "capacity.rs"]
pub(crate) mod capacity;
use crate::reconnect;
use capacity::Extent;
use ring::digest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

pub(crate) const DEFAULT_ROOT: &str = "/var/backups/vmimages/airgap-store";
pub(crate) const DEFAULT_PACK_BYTES: u64 = 256 << 20;
pub(crate) const SETUP_STAGE: &str = ".airgap-setup";
pub(crate) const LOCAL_MOUNT: &str = "/var/backups/vmimages";
pub(crate) const SCRATCH_DIR: &str = "/srv/airgap-scratch";
pub(crate) const LOCAL_ID: &str = "local";
pub(crate) const SELECTION_PATH: &str = "/var/lib/airgap-console/primary.json";
/// Each disk or share the Console mounts itself has its own directory here.
pub(crate) const DESTINATIONS: &str = "/srv/airgap-destinations";
/// The directory of a store that shares its filesystem with other data.
const WORKING: &str = "airgap-working";
const DIRECTORY: i32 = 0o200000;
const NOFOLLOW: i32 = 0o400000;
const NONBLOCK: i32 = 0o4000;
const MAX_RECORD: u64 = 16 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Selection {
    pub version: u8,
    pub id: String,
    pub generation: String,
    pub config_digest: String,
    pub location: PathBuf,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extents: Vec<Extent>,
}

#[derive(Clone, Debug)]
pub(crate) struct Target {
    pub id: String,
    pub mount: PathBuf,
    pub base: PathBuf,
    kind: String,
    mount_id: String,
    writable: bool,
    /// The filesystem also holds other data, such as the operating system.
    pub shared: bool,
    /// The address and port of the server behind a share that the Console connected.
    server: Option<(String, u16)>,
}

pub(crate) struct Pinned {
    file: Option<File>,
    pub path: PathBuf,
    pub mount_id: Option<String>,
    pub reserve_bytes: u64,
    pub enabled: bool,
}

impl Pinned {
    pub fn io_path(&self) -> PathBuf {
        self.file.as_ref().map_or_else(
            || self.path.clone(),
            |f| PathBuf::from(format!("/proc/self/fd/{}", f.as_raw_fd())),
        )
    }

    pub fn directory(&self, child: &str) -> Result<Self, String> {
        if child.is_empty() || child.contains('/') || matches!(child, "." | "..") {
            return Err("invalid primary repository directory".into());
        }
        let path = self.path.join(child);
        let file = open_directory(&self.io_path().join(child), &path, self.mount_id.as_deref())?;
        Ok(Self {
            file: Some(file),
            path,
            mount_id: self.mount_id.clone(),
            reserve_bytes: self.reserve_bytes,
            enabled: self.enabled,
        })
    }
}

type Result<T, E = String> = std::result::Result<T, E>;

pub(crate) fn checksum(bytes: &[u8]) -> String {
    let mut result = String::with_capacity(64);
    for b in digest::digest(&digest::SHA256, bytes).as_ref() {
        use std::fmt::Write as _;
        let _ = write!(&mut result, "{b:02x}");
    }
    result
}

fn safe_hex(s: &str, length: usize) -> bool {
    s.len() == length
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn absolute(path: &Path) -> bool {
    path.is_absolute()
        && path.as_os_str().len() <= 768
        && path
            .components()
            .all(|p| matches!(p, Component::RootDir | Component::Normal(_)))
}

fn read_small(file: File) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("expected a regular repository record".into());
    }
    file.take(MAX_RECORD + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_RECORD {
        return Err("repository record exceeds its size limit".into());
    }
    Ok(bytes)
}

pub(crate) fn config_digest(root: &Path) -> Result<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(NOFOLLOW | NONBLOCK)
        .open(root.join("config.json"))
        .map_err(|e| format!("read primary repository identity: {e}"))?;
    Ok(checksum(&read_small(file)?))
}

pub(crate) fn selection() -> Result<Option<Selection>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(NOFOLLOW | NONBLOCK)
        .open(SELECTION_PATH)
    {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("open primary repository selection: {e}")),
    };
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if meta.uid() != 0 || meta.mode() & 0o777 != 0o640 {
        return Err("primary repository selection requires root ownership and mode 0640".into());
    }
    let entry: Selection = serde_json::from_slice(&read_small(file)?)
        .map_err(|_| "primary repository selection is malformed")?;
    validate_selection(&entry)?;
    Ok(Some(entry))
}

pub(crate) fn validate_selection(entry: &Selection) -> Result<()> {
    let legacy_root = entry.id == LOCAL_ID
        && entry.generation.is_empty()
        && entry.location == Path::new(DEFAULT_ROOT);
    if (entry.id != LOCAL_ID && !safe_hex(&entry.id, 64))
        || !absolute(&entry.location)
        || !(safe_hex(&entry.generation, 32) || (legacy_root && entry.version == 2))
        || !safe_hex(&entry.config_digest, 64)
        || !capacity::valid_members(entry)
    {
        return Err("primary repository selection is invalid".into());
    }
    Ok(())
}

fn unescape(s: &str) -> Option<String> {
    let mut out = String::new();
    let mut parts = s.split('\\');
    out.push_str(parts.next()?);
    for rest in parts {
        let (code, tail) = rest.split_at_checked(3)?;
        out.push(match code {
            "040" => ' ',
            "134" => '\\',
            _ => return None,
        });
        out.push_str(tail);
    }
    (!out.chars().any(char::is_control)).then_some(out)
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Purpose {
    Primary,
    Setup,
    /// Resolve a saved identity, never authorize a new destination.
    ExistingPrimary,
    Enrolled,
}

fn is_root() -> bool {
    // SAFETY: geteuid takes no arguments and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

struct Mounted<'a> {
    id: &'a str,
    device: &'a str,
    target: PathBuf,
    kind: &'a str,
    source: &'a str,
    writable: bool,
}

fn parse_mounts(text: &str) -> impl Iterator<Item = Mounted<'_>> {
    text.lines().filter_map(|line| {
        let (info, fs) = line.split_once(" - ")?;
        let fields: Vec<_> = info.split_whitespace().collect();
        let mut fs = fs.split_whitespace();
        let (kind, source) = (fs.next()?, fs.next()?);
        let options = fs.next().unwrap_or_default();
        if kind == "nfs" && options.split(',').any(|opt| opt == "vers=2") {
            return None;
        }
        let target = PathBuf::from(unescape(fields.get(4)?)?);
        if !absolute(&target) || fields.len() < 6 {
            return None;
        }
        // The Console service has a separate, read-only mount namespace.
        // Its view of the backing filesystem is advisory. The root writer
        // checks its own mount flags and runs a durable write probe.
        let writable = options.split(',').any(|o| o == "rw")
            && (fields[5].split(',').any(|o| o == "rw") || !is_root());
        Some(Mounted {
            id: fields[0],
            device: fields[2],
            target,
            kind,
            source,
            writable,
        })
    })
}

/// The configured filesystem is still reserved when its normal mount is down.
pub(crate) fn scratch_uuid(fstab: &str) -> Option<&str> {
    fstab.lines().find_map(|line| {
        let mut fields = line.split('#').next()?.split_whitespace();
        let source = fields.next()?;
        if Path::new(fields.next()?) != Path::new(SCRATCH_DIR) {
            return None;
        }
        source
            .strip_prefix("UUID=")
            .or_else(|| source.strip_prefix(reconnect::BY_UUID))
            .filter(|id| !id.is_empty())
    })
}

/// Instant recovery needs its own writable space. Check the whole mount table
/// before offering storage, since a bind alias can precede the scratch mount.
/// Keep existing repositories readable even if they predate this reservation.
fn repository_mounts(text: &str, purpose: Purpose) -> impl Iterator<Item = Mounted<'_>> {
    let fstab = fs::read_to_string("/etc/fstab").unwrap_or_default();
    eligible_mounts(text, purpose, scratch_uuid(&fstab), |device| {
        fs::read_to_string(reconnect::known_path(device)).ok()
    })
}

fn eligible_mounts<'a, F: Fn(&str) -> Option<String>>(
    text: &'a str,
    purpose: Purpose,
    uuid: Option<&str>,
    known: F,
) -> impl Iterator<Item = Mounted<'a>> + use<'a, F> {
    let mounts: Vec<_> = parse_mounts(text).collect();
    let existing = matches!(purpose, Purpose::ExistingPrimary | Purpose::Enrolled);
    let mut reserved: std::collections::HashSet<_> = mounts
        .iter()
        .filter(|m| m.target == Path::new(SCRATCH_DIR))
        .map(|m| m.device)
        .collect();
    if !existing && let Some(uuid) = uuid {
        let id = format!("E:ID_FS_UUID={uuid}");
        for m in &mounts {
            if m.source.starts_with("/dev/")
                && !reserved.contains(m.device)
                && known(m.device).is_some_and(|text| text.lines().any(|line| line == id))
            {
                reserved.insert(m.device);
            }
        }
    }
    mounts.into_iter().filter(move |m| {
        existing || !(m.target.starts_with(SCRATCH_DIR) || reserved.contains(m.device))
    })
}

/// The server in `//server/share` or `server:/export`.
fn server_of(source: &str) -> Option<(String, u16)> {
    let (address, port) = match source.strip_prefix("//") {
        Some(share) => (share.split_once('/')?.0, reconnect::SMB_PORT),
        None => (source.split_once(":/")?.0, reconnect::NFS_PORT),
    };
    Some((address.trim_matches(['[', ']']).into(), port))
}

fn parse_targets(text: &str, purpose: Purpose) -> Vec<Target> {
    let mut targets = Vec::new();
    for mounted in repository_mounts(text, purpose) {
        let Mounted {
            target,
            kind,
            source,
            ..
        } = mounted;
        let (id, base) = if target == Path::new(LOCAL_MOUNT)
            && !matches!(kind, "nfs" | "nfs4" | "cifs" | "smb3")
        {
            (LOCAL_ID.into(), target.join("airgap-store.primary"))
        } else if matches!(kind, "nfs" | "nfs4" | "cifs" | "smb3")
            && target != Path::new(LOCAL_MOUNT)
        {
            let id = checksum(format!("{kind}\0{source}\0{}", target.display()).as_bytes());
            (id, target.join("airgap-store"))
        } else if target.parent() == Some(Path::new(DESTINATIONS)) && matches!(kind, "ext4" | "xfs")
        {
            // The kernel can name a disk differently after a restart. The directory is this
            // disk's alone, and the store is checked by its own identity.
            let id = checksum(format!("disk\0{}", target.display()).as_bytes());
            (id, target.join("airgap-store"))
        } else if matches!(purpose, Purpose::Setup | Purpose::Enrolled)
            && (target.starts_with("/mnt") || target.starts_with("/srv"))
            && target != Path::new("/mnt")
            && target != Path::new("/srv")
            && matches!(kind, "ext4" | "xfs" | "btrfs" | "zfs")
        {
            let id = checksum(format!("setup\0{kind}\0{source}\0{}", target.display()).as_bytes());
            (id, target.join("airgap-repository-setup"))
        } else {
            continue;
        };
        targets.push(Target {
            server: (target.parent() == Some(Path::new(DESTINATIONS)))
                .then(|| server_of(source))
                .flatten(),
            id,
            mount: target,
            base,
            kind: kind.into(),
            mount_id: mounted.id.into(),
            writable: mounted.writable,
            shared: false,
        });
    }
    targets
}

/// Filesystems that can keep a working store beside other data, when no disk or share does.
/// One filesystem mounted at several places is offered once, at its shortest path.
fn parse_shared(text: &str, purpose: Purpose) -> Vec<Target> {
    const OTHER_USE: [&str; 12] = [
        LOCAL_MOUNT,
        DESTINATIONS,
        SCRATCH_DIR,
        "/boot",
        "/dev",
        "/media",
        "/mnt",
        "/run",
        "/snap",
        "/tmp",
        "/var/lib",
        "/var/tmp",
    ];
    let mut found: Vec<_> = repository_mounts(text, purpose)
        .filter(|m| {
            matches!(m.kind, "ext4" | "xfs" | "btrfs" | "zfs")
                && !OTHER_USE.iter().any(|used| m.target.starts_with(used))
        })
        .collect();
    found.sort_by_key(|m| m.target.as_os_str().len());
    let mut devices = std::collections::HashSet::new();
    found.retain(|m| devices.insert(m.device));
    found
        .into_iter()
        .map(|m| Target {
            id: checksum(
                // Without the device, whose name can change at a restart.
                format!("shared\0{}", m.target.display()).as_bytes(),
            ),
            base: if m.target == Path::new("/") {
                Path::new("/var/lib").join(WORKING)
            } else {
                m.target.join(WORKING)
            },
            mount: m.target,
            kind: m.kind.into(),
            mount_id: m.id.into(),
            writable: m.writable,
            shared: true,
            server: None,
        })
        .collect()
}

fn mount_table() -> Result<String> {
    fs::read_to_string("/proc/self/mountinfo").map_err(|e| format!("read mount table: {e}"))
}

fn mounts(purpose: Purpose) -> Result<Vec<Target>> {
    Ok(parse_targets(&mount_table()?, purpose))
}

pub(crate) fn mount_id(fd: i32) -> Result<String> {
    fs::read_to_string(format!("/proc/self/fdinfo/{fd}"))
        .map_err(|e| e.to_string())?
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:").map(str::trim))
        .map(str::to_owned)
        .ok_or_else(|| "repository directory has no kernel mount ID".into())
}

fn open_directory(path: &Path, logical: &Path, expected_mount: Option<&str>) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(DIRECTORY | NOFOLLOW)
        .open(path)
        .map_err(|e| format!("open repository directory {}: {e}", logical.display()))?;
    let descriptor = file.as_raw_fd();
    let resolved =
        fs::read_link(format!("/proc/self/fd/{descriptor}")).map_err(|e| e.to_string())?;
    if resolved != logical
        || expected_mount.is_some_and(|id| mount_id(descriptor).as_deref() != Ok(id))
    {
        return Err("repository directory resolved to a different path or mount".into());
    }
    Ok(file)
}

impl Target {
    pub fn pin_mount(&self) -> Result<Pinned> {
        if !self.writable {
            return Err("the primary target is mounted read-only".into());
        }
        self.pin_for_inspection()
    }

    pub fn pin_for_inspection(&self) -> Result<Pinned> {
        // The files of a share whose server is off make every reader wait until it is back. The
        // web service would not even show its sign-in page meanwhile.
        if let Some((address, port)) = &self.server {
            reconnect::awake(address, *port)?;
        }
        let file = open_directory(&self.mount, &self.mount, Some(&self.mount_id))?;
        let mut pinned = Pinned {
            file: Some(file),
            path: self.mount.clone(),
            mount_id: Some(self.mount_id.clone()),
            reserve_bytes: capacity::PRIMARY_RESERVE,
            enabled: true,
        };
        if self.shared {
            pinned.reserve_bytes = capacity::shared_reserve(capacity::space(&pinned)?.1);
        }
        Ok(pinned)
    }

    pub fn local_disk(&self) -> bool {
        !matches!(self.kind.as_str(), "nfs" | "nfs4" | "cifs" | "smb3")
    }

    /// The directories from the mount down to the one that holds the store's generations.
    pub fn base_names(&self) -> Result<Vec<&str>> {
        self.base
            .strip_prefix(&self.mount)
            .ok()
            .and_then(|rest| rest.iter().map(|name| name.to_str()).collect())
            .ok_or_else(|| "invalid primary target path".into())
    }

    fn open_base(&self, mount: Pinned) -> Result<Pinned> {
        self.base_names()?
            .into_iter()
            .try_fold(mount, |dir, name| dir.directory(name))
    }
}

pub(crate) fn find(id: &str) -> Result<Target> {
    find_for(id, Purpose::Primary)
}

pub(crate) fn find_for(id: &str, purpose: Purpose) -> Result<Target> {
    only(mounts(purpose)?, id)
}

/// The target of a store: a disk or share of its own, or a filesystem it shares.
pub(crate) fn find_any(id: &str, purpose: Purpose) -> Result<Target> {
    let text = mount_table()?;
    let mut found = parse_targets(&text, purpose);
    found.extend(parse_shared(&text, purpose));
    only(found, id)
}

/// The filesystems a working store could share, with free and total bytes, roomiest first.
#[allow(dead_code)] // Only the Console offers this choice.
pub(crate) fn shared_targets() -> Result<Vec<(Target, u64, u64)>> {
    let mut found: Vec<_> = parse_shared(&mount_table()?, Purpose::Primary)
        .into_iter()
        .filter(|target| target.writable)
        .filter_map(|target| {
            let (free, total) = capacity::space(&target.pin_for_inspection().ok()?).ok()?;
            Some((target, free, total))
        })
        .collect();
    found.sort_by_key(|(_, free, _)| std::cmp::Reverse(*free));
    Ok(found)
}

/// The store target mounted at `path`.
pub(crate) fn find_at(path: &Path, purpose: Purpose) -> Result<Target> {
    mounts(purpose)?
        .into_iter()
        .rfind(|target| target.mount == path)
        .ok_or_else(|| format!("no backup storage is mounted at {}", path.display()))
}

fn only(found: Vec<Target>, id: &str) -> Result<Target> {
    let mut matching = found.into_iter().filter(|item| item.id == id);
    let target = matching
        .next()
        .ok_or("the selected storage target is not mounted")?;
    if matching.next().is_some() {
        return Err("the selected storage target has overlapping mounts".into());
    }
    Ok(target)
}

pub(crate) fn pin_active() -> Result<Pinned> {
    pin_all()?
        .into_iter()
        .next()
        .ok_or_else(|| "missing primary repository".into())
}

fn swapped(entry: &Selection, why: &str) -> String {
    format!(
        "The backups of this server are missing at {}, or another folder took their place. Nothing was read from it. Put the original folder back, then try again. ({why})",
        entry.location.join(&entry.generation).display()
    )
}

fn pin_primary(selection: Option<&Selection>) -> Result<Pinned> {
    let Some(entry) = selection else {
        return Ok(Pinned {
            file: None,
            path: PathBuf::from(DEFAULT_ROOT),
            mount_id: None,
            reserve_bytes: capacity::PRIMARY_RESERVE,
            enabled: true,
        });
    };
    validate_selection(entry)?;
    let target = find_any(&entry.id, Purpose::ExistingPrimary)?;
    let mount = target.pin_mount()?;
    let root = if entry.generation.is_empty() {
        // Enrolling extra capacity must not rename the original local store.
        mount.directory("airgap-store")?
    } else {
        if target.base != entry.location {
            return Err("the selected primary target mount identity changed".into());
        }
        target
            .open_base(mount)
            .and_then(|base| base.directory(&entry.generation))
            .map_err(|e| swapped(entry, &e))?
    };
    if config_digest(&root.io_path()).map_err(|e| swapped(entry, &e))? != entry.config_digest {
        return Err(swapped(
            entry,
            "the selected primary repository identity changed",
        ));
    }
    for name in ["packs", "snapshots", "tmp"] {
        root.directory(name)?;
    }
    Ok(root)
}

pub(crate) fn pin_all() -> Result<Vec<Pinned>> {
    let current = selection()?;
    capacity::pins(current.as_ref())
}

#[cfg(test)]
pub(crate) fn pin_test(path: &Path) -> Result<Pinned> {
    let path = fs::canonicalize(path).map_err(|e| e.to_string())?;
    let file = open_directory(&path, &path, None)?;
    Ok(Pinned {
        mount_id: Some(mount_id(file.as_raw_fd())?),
        file: Some(file),
        path,
        reserve_bytes: capacity::PRIMARY_RESERVE,
        enabled: true,
    })
}

/// Whether the store is in a folder of a filesystem that also holds other data.
pub(crate) fn beside_other_data(entry: &Selection) -> bool {
    entry.location.ends_with(WORKING)
}

pub(crate) fn configured_path() -> Result<PathBuf> {
    Ok(selection()?.map_or_else(
        || PathBuf::from(DEFAULT_ROOT),
        |s| s.location.join(s.generation),
    ))
}

pub fn root() -> Result<PathBuf> {
    Ok(pin_active()?.path)
}

/// A missing config alone could indicate a damaged or inaccessible repository.
pub(crate) fn unused_store(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(true),
        Ok(metadata) if metadata.is_dir() => fs::read_dir(path)
            .and_then(|mut entries| entries.next().transpose())
            .map(|entry| entry.is_none())
            .map_err(|e| format!("inspect store {}: {e}", path.display())),
        Ok(_) => Err(format!("{} must be a real directory", path.display())),
        Err(e) => Err(format!("inspect store {}: {e}", path.display())),
    }
}

pub fn choices() -> Result<Value> {
    let selection = selection()?;
    let current = selection.as_ref().map_or(LOCAL_ID, |s| s.id.as_str());
    let mut candidates = mounts(Purpose::Primary)?;
    if !candidates.iter().any(|target| target.id == current)
        && let Ok(target) = find_any(current, Purpose::ExistingPrimary)
    {
        candidates.push(target);
    }
    let active = root();
    let mut targets = vec![];
    for target in &candidates {
        let local = target.id == LOCAL_ID;
        let live = target.id == current;
        targets.push(json!({
            "id": target.id,
            "label": capacity::label(target),
            "path": if live { active.as_deref().unwrap_or(target.base.as_path()) } else { target.base.as_path() },
            "kind": if local { "local" } else if target.local_disk() { "disk" } else { target.kind.as_str() },
            "available": if live { active.is_ok() } else { target.writable },
        }));
    }
    if !targets.iter().any(|t| t["id"] == LOCAL_ID) {
        targets.insert(0, json!({"id": LOCAL_ID, "label": "Local backup disk", "path": DEFAULT_ROOT, "kind": "local", "available": false}));
    }
    if !targets.iter().any(|t| t["id"] == current)
        && let Some(s) = &selection
    {
        let ours = s.location.starts_with(DESTINATIONS) || beside_other_data(s);
        let label = if ours {
            "Selected storage"
        } else {
            "Selected network storage"
        };
        targets.push(json!({"id": s.id, "label": label, "path": configured_path()?, "kind": "network", "available": false}));
    }
    let setup_targets: Vec<_> = mounts(Purpose::Setup)?
        .into_iter()
        .map(|target| {
            let label = format!(
                "{} at {}",
                target.kind.to_uppercase(),
                target.mount.display()
            );
            json!({"id":target.id, "label":label, "writable":target.writable})
        })
        .collect();
    Ok(
        json!({"current": current, "selected": selection.is_some(), "targets": targets, "setup_targets": setup_targets, "error": active.err(),
            "capacity": capacity::view(selection.as_ref())}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_storage_is_never_offered_for_new_backups() {
        let text = "\
10 1 8:16 / /var/backups/vmimages rw - ext4 /dev/sdb rw
11 1 8:32 /work /mnt/other rw - ext4 /dev/sdc rw
12 1 8:32 / /srv/airgap-scratch ro - ext4 /dev/sdc rw
13 12 0:50 / /srv/airgap-scratch/vm rw - nfs4 nas:/vm rw
14 1 8:32 / /data rw - ext4 /dev/sdc rw
15 1 8:48 / /srv/airgap-scratch-extra rw - xfs /dev/sdd rw
16 1 0:52 / /mnt/nas rw - nfs4 nas:/backups rw";
        let paths = |targets: Vec<Target>| targets.into_iter().map(|t| t.mount).collect::<Vec<_>>();
        let local = Path::new(LOCAL_MOUNT);
        let extra = Path::new("/srv/airgap-scratch-extra");
        let nas = Path::new("/mnt/nas");
        assert_eq!(
            paths(parse_targets(text, Purpose::Setup)),
            [local, extra, nas]
        );
        assert_eq!(paths(parse_targets(text, Purpose::Primary)), [local, nas]);
        assert_eq!(paths(parse_shared(text, Purpose::Primary)), [extra]);
        let old = parse_targets(text, Purpose::Enrolled);
        let scratch = old
            .iter()
            .find(|t| t.mount == Path::new(SCRATCH_DIR))
            .unwrap();
        let id = scratch.id.clone();
        assert!(only(parse_targets(text, Purpose::Setup), &id).is_err());
        assert_eq!(only(old, &id).unwrap().mount, Path::new(SCRATCH_DIR));
    }

    #[test]
    fn a_saved_primary_remains_resolvable_but_not_a_new_target() {
        let text = "10 1 8:16 / /srv/airgap-scratch rw - ext4 /dev/sdb rw\n11 1 8:16 / /srv/airgap-destinations/old rw - ext4 /dev/sdb rw";
        let id = checksum(b"disk\0/srv/airgap-destinations/old");
        assert!(only(parse_targets(text, Purpose::Primary), &id).is_err());
        let found = parse_targets(text, Purpose::ExistingPrimary);
        assert_eq!(found.len(), 1);
        assert_eq!(
            only(found, &id).unwrap().mount,
            Path::new("/srv/airgap-destinations/old")
        );
    }

    #[test]
    fn the_configured_recovery_disk_is_reserved_even_when_mounted_only_elsewhere() {
        let text = "10 1 8:16 / /mnt/other rw - ext4 /dev/sdb rw\n11 1 8:32 / /mnt/extra rw - ext4 /dev/sdc rw";
        let uuid = scratch_uuid(
            "# UUID=old /srv/airgap-scratch ext4 defaults\nUUID=disk /srv/airgap-scratch/ ext4 nofail",
        );
        assert_eq!(uuid, Some("disk"));
        let known = |device: &str| {
            Some(match device {
                "8:16" => "E:ID_FS_UUID=disk\n".to_string(),
                _ => "E:ID_FS_UUID=disk2\n".to_string(),
            })
        };
        let found: Vec<_> = eligible_mounts(text, Purpose::Setup, uuid, known)
            .map(|m| m.target)
            .collect();
        assert_eq!(found, [Path::new("/mnt/extra")]);
        assert_eq!(
            eligible_mounts(text, Purpose::Enrolled, uuid, known).count(),
            2
        );
    }

    #[test]
    fn discovered_mounts_have_stable_ids_without_exposing_source() {
        let nfs = "31 12 0:45 / /mnt/My\\040Backup rw - nfs4 vault.example:/export rw,vers=4.2";
        let smb = "40 12 0:47 / /mnt/smb rw - cifs //remote/data rw,username=very-secret";
        let other = "50 12 8:7 / /mnt/usb rw - ext4 /dev/sdd rw";
        let parts = format!("{nfs}\n{smb}\n{other}");
        let first = parse_targets(&parts, Purpose::Primary);
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].base, Path::new("/mnt/My Backup/airgap-store"));
        assert_eq!(
            first[0].id,
            parse_targets(&nfs.replace("31 12", "99 12"), Purpose::Primary)[0].id
        );
        assert_ne!(
            first[0].id,
            parse_targets(
                &nfs.replace("vault.example", "another.example"),
                Purpose::Primary
            )[0]
            .id
        );
        let setup = parse_targets(&parts, Purpose::Setup);
        assert_eq!(setup.len(), 3);
        assert_eq!(setup[2].mount, Path::new("/mnt/usb"));
        assert_eq!(setup[2].base, Path::new("/mnt/usb/airgap-repository-setup"));
    }

    #[test]
    fn a_disk_the_console_mounted_can_hold_the_store_and_other_disks_cannot() {
        let ours = "60 12 8:16 / /srv/airgap-destinations/dst-0a1b2c3d rw - ext4 /dev/sdb rw";
        let below = "61 60 8:17 / /srv/airgap-destinations/dst-0a1b2c3d/x rw - ext4 /dev/sdc rw";
        let theirs = "62 12 8:18 / /srv/data rw - ext4 /dev/sdd rw";
        let text = format!("{ours}\n{below}\n{theirs}");
        let primary = parse_targets(&text, Purpose::Primary);
        assert_eq!(primary.len(), 1);
        assert_eq!(
            primary[0].base,
            Path::new("/srv/airgap-destinations/dst-0a1b2c3d/airgap-store")
        );
        let renamed = parse_targets(&text.replace("/dev/sdb", "/dev/sdf"), Purpose::Primary);
        assert_eq!(renamed[0].id, primary[0].id);
        // The same disk keeps its identity where capacity volumes are listed.
        let setup = parse_targets(&text, Purpose::Setup);
        assert!(setup.iter().any(|target| target.id == primary[0].id));
    }

    #[test]
    fn a_share_whose_server_is_off_is_not_opened() {
        let at = "/srv/airgap-destinations/dst-0a1b2c3d";
        let text = format!(
            "60 12 0:50 / {at} rw - nfs4 nas.example:/export rw\n\
             61 12 0:51 / {at}b rw - cifs //10.0.0.5/Back\\040ups rw\n\
             62 12 0:52 / {at}c rw - nfs4 [fd00::5]:/export rw\n\
             63 12 0:53 / /mnt/nas rw - nfs4 other.example:/export rw\n\
             64 12 8:16 / {at}d rw - ext4 /dev/sdb rw\n"
        );
        let mut found = parse_targets(&text, Purpose::Primary);
        let servers: Vec<_> = found.iter().map(|t| t.server.clone()).collect();
        let nfs = |address: &str| Some((address.to_string(), 2049));
        let smb = Some(("10.0.0.5".to_string(), 445));
        // A share that someone mounted by hand is read as before.
        assert_eq!(
            servers,
            [nfs("nas.example"), smb, nfs("fd00::5"), None, None]
        );

        let mut target = found.remove(0);
        target.server = Some(("127.0.0.1".into(), 1));
        let error = target.pin_for_inspection().err().unwrap();
        assert!(error.starts_with("127.0.0.1 does not answer."), "{error}");
    }

    #[test]
    fn a_shared_filesystem_is_offered_once_and_never_as_a_dedicated_target() {
        let text = "\
22 1 8:2 / / rw - ext4 /dev/sda2 rw
23 22 8:2 /home /home rw - ext4 /dev/sda2 rw
24 22 8:3 / /data rw - xfs /dev/sda3 rw
25 22 8:1 / /boot rw - ext4 /dev/sda1 rw
26 22 8:32 / /var/backups/vmimages rw - ext4 /dev/sdc rw
27 22 8:48 / /srv/airgap-destinations/dst-0a1b2c3d rw - ext4 /dev/sdd rw
28 22 8:64 / /mnt/usb rw - ext4 /dev/sde rw
29 22 0:50 / /nas rw - nfs4 nas:/export rw,vers=4.2
30 22 0:51 / /tmp rw - tmpfs tmpfs rw";
        let shared = parse_shared(text, Purpose::Primary);
        assert_eq!(
            shared.iter().map(|t| t.mount.as_path()).collect::<Vec<_>>(),
            [Path::new("/"), Path::new("/data")]
        );
        assert_eq!(shared[0].base, Path::new("/var/lib/airgap-working"));
        assert_eq!(
            shared[0].base_names().unwrap(),
            ["var", "lib", "airgap-working"]
        );
        assert_eq!(shared[1].base, Path::new("/data/airgap-working"));
        let renamed = parse_shared(&text.replace("/dev/sda", "/dev/sdb"), Purpose::Primary);
        assert_eq!(renamed[0].id, shared[0].id);
        for purpose in [Purpose::Primary, Purpose::Setup] {
            assert!(
                parse_targets(text, purpose)
                    .iter()
                    .all(|target| shared.iter().all(|s| s.id != target.id))
            );
        }
    }
}
