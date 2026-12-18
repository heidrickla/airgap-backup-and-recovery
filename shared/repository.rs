//! Primary repository selection and Linux mount identity shared by the engine and Console.

#[path = "capacity.rs"]
pub(crate) mod capacity;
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
pub(crate) const LOCAL_ID: &str = "local";
pub(crate) const SELECTION_PATH: &str = "/var/lib/airgap-console/primary.json";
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
}

fn is_root() -> bool {
    // SAFETY: geteuid takes no arguments and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

fn parse_targets(text: &str, purpose: Purpose) -> Vec<Target> {
    let mut targets = Vec::new();
    for line in text.lines() {
        let Some((info, fs)) = line.split_once(" - ") else {
            continue;
        };
        let fields: Vec<_> = info.split_whitespace().collect();
        let mut fs = fs.split_whitespace();
        let (Some(kind), Some(source)) = (fs.next(), fs.next()) else {
            continue;
        };
        let options = fs.next().unwrap_or_default();
        if kind == "nfs" && options.split(',').any(|opt| opt == "vers=2") {
            continue;
        }
        let Some(target) = fields.get(4).and_then(|s| unescape(s)).map(PathBuf::from) else {
            continue;
        };
        if !absolute(&target) || fields.len() < 6 {
            continue;
        }
        // The Console service has a separate, read-only mount namespace.
        // Its view of the backing filesystem is advisory. The root writer
        // checks its own mount flags and runs a durable write probe.
        let writable = options.split(',').any(|o| o == "rw")
            && (fields[5].split(',').any(|o| o == "rw") || !is_root());
        let (id, base) = if target == Path::new(LOCAL_MOUNT)
            && !matches!(kind, "nfs" | "nfs4" | "cifs" | "smb3")
        {
            (LOCAL_ID.into(), target.join("airgap-store.primary"))
        } else if matches!(kind, "nfs" | "nfs4" | "cifs" | "smb3")
            && target != Path::new(LOCAL_MOUNT)
        {
            let id = checksum(format!("{kind}\0{source}\0{}", target.display()).as_bytes());
            (id, target.join("airgap-store"))
        } else if purpose == Purpose::Setup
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
            id,
            mount: target,
            base,
            kind: kind.into(),
            mount_id: fields[0].into(),
            writable,
        });
    }
    targets
}

fn mounts(purpose: Purpose) -> Result<Vec<Target>> {
    let content =
        fs::read_to_string("/proc/self/mountinfo").map_err(|e| format!("read mount table: {e}"))?;
    Ok(parse_targets(&content, purpose))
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
        let file = open_directory(&self.mount, &self.mount, Some(&self.mount_id))?;
        Ok(Pinned {
            file: Some(file),
            path: self.mount.clone(),
            mount_id: Some(self.mount_id.clone()),
            reserve_bytes: capacity::PRIMARY_RESERVE,
            enabled: true,
        })
    }
}

pub(crate) fn find(id: &str) -> Result<Target> {
    find_for(id, Purpose::Primary)
}

pub(crate) fn find_for(id: &str, purpose: Purpose) -> Result<Target> {
    let found = mounts(purpose)?;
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
    let target = find(&entry.id)?;
    let mount = target.pin_mount()?;
    let root = if entry.generation.is_empty() {
        // Enrolling extra capacity must not rename the original local store.
        mount.directory("airgap-store")?
    } else {
        if target.base != entry.location {
            return Err("the selected primary target mount identity changed".into());
        }
        let base = mount.directory(
            target
                .base
                .file_name()
                .and_then(|v| v.to_str())
                .ok_or("invalid primary target path")?,
        )?;
        base.directory(&entry.generation)?
    };
    if config_digest(&root.io_path())? != entry.config_digest {
        return Err("the selected primary repository identity changed".into());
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
    let candidates = mounts(Purpose::Primary)?;
    let active = root();
    let mut targets = vec![];
    for target in &candidates {
        let local = target.id == LOCAL_ID;
        let live = target.id == current;
        targets.push(json!({
            "id": target.id,
            "label": if local { "Local backup disk".into() } else { format!("{} at {}", target.kind.to_uppercase(), target.mount.display()) },
            "path": if live { active.as_deref().unwrap_or(target.base.as_path()) } else { target.base.as_path() },
            "kind": if local { "local" } else { target.kind.as_str() },
            "available": if live { active.is_ok() } else { target.writable },
        }));
    }
    if !targets.iter().any(|t| t["id"] == LOCAL_ID) {
        targets.insert(0, json!({"id": LOCAL_ID, "label": "Local backup disk", "path": DEFAULT_ROOT, "kind": "local", "available": false}));
    }
    if !targets.iter().any(|t| t["id"] == current)
        && let Some(s) = &selection
    {
        targets.push(json!({"id": s.id, "label": "Selected network storage", "path": configured_path()?, "kind": "network", "available": false}));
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
        json!({"current": current, "targets": targets, "setup_targets": setup_targets, "error": active.err(),
            "capacity": capacity::view(selection.as_ref())}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
