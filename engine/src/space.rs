//! Free space on the backups VM's three disks, their thresholds, and the preflight that refuses a
//! write before it can fill a disk. Every refusal names the disk and starts with `SPACE_MARK`, so a
//! caller can tell "the disk is full" from any other failure and stop instead of retrying.

use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::util::{Res, gb};

/// Every space refusal starts with this.
pub const SPACE_MARK: &str = "no space:";

/// One disk the engine writes to, with its thresholds.
#[derive(Debug, Clone, Copy)]
pub struct Disk {
    pub key: &'static str,
    pub label: &'static str,
    /// A path on the disk, used for statvfs.
    pub path: &'static str,
    /// Below this much free space, writes of bulk data are refused (`full`).
    pub floor: u64,
    /// Below this much free space the disk is reported `low`.
    pub warn: u64,
}

const GB: u64 = 1_000_000_000;

/// The store disk (`/dev/sdb`, about 316 GB): new packs are refused below 15 GB free; low below 30 GB.
pub const STORE: Disk = Disk {
    key: "store",
    label: "store disk /var/backups/vmimages",
    path: "/var/backups/vmimages",
    floor: 15 * GB,
    warn: 30 * GB,
};

/// The root disk (about 19.7 GB), which holds `/var/lib/airgap-engine`: full below 512 MB, low
/// below 2 GB. A state file write needs its own size plus 4 MiB.
pub const ROOT: Disk = Disk {
    key: "root",
    label: "root disk / (holds /var/lib/airgap-engine)",
    path: "/",
    floor: 512_000_000,
    warn: 2 * GB,
};

/// The scratch disk (`/dev/sdc`, 256 GiB): `instant` refuses below 20 GB free; low below 40 GB.
pub const SCRATCH: Disk = Disk {
    key: "scratch",
    label: "scratch disk /srv/airgap-scratch",
    path: crate::paths::SCRATCH_DIR,
    floor: 20 * GB,
    warn: 40 * GB,
};

pub const DISKS: [Disk; 3] = [STORE, ROOT, SCRATCH];

/// What a state-file write needs beyond its own size.
pub const STATE_SLACK: u64 = 4 << 20;

/// The disk a path lives on, for naming it in an error.
pub fn disk_of(path: &Path) -> Disk {
    let p = path.to_string_lossy();
    if p.starts_with(STORE.path) {
        STORE
    } else if p.starts_with(SCRATCH.path) {
        SCRATCH
    } else {
        ROOT
    }
}

/// (free bytes for an unprivileged writer, total bytes) of the file system holding `path`, or of
/// its nearest existing ancestor.
pub fn usage(path: &Path) -> Res<(u64, u64)> {
    let mut p = path;
    while !p.exists() {
        p = p
            .parent()
            .ok_or_else(|| format!("statvfs {}: no such path", path.display()))?;
    }
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    // SAFETY: a valid C string and a zeroed statvfs the call fills.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return Err(format!(
            "statvfs {}: {}",
            p.display(),
            std::io::Error::last_os_error()
        ));
    }
    let f = s.f_frsize as u64;
    Ok((s.f_bavail as u64 * f, s.f_blocks as u64 * f))
}

pub fn free_bytes(path: &Path) -> Res<u64> {
    usage(path).map(|(f, _)| f)
}

/// How free space is read; tests replace it with a quota.
pub type FreeFn = Arc<dyn Fn(&Path) -> Res<u64> + Send + Sync>;

pub fn statvfs_free() -> FreeFn {
    Arc::new(free_bytes)
}

/// Refuses unless `need` bytes fit with `floor` left free afterwards.
pub fn require(label: &str, free: u64, need: u64, floor: u64) -> Res<()> {
    if free >= need.saturating_add(floor) {
        return Ok(());
    }
    Err(format!(
        "{SPACE_MARK} the {label} has {} free; this write needs {} and leaves at least {} free",
        human(free),
        human(need),
        human(floor)
    ))
}

/// `ok`, `low` (under the warning level) or `full` (under the floor).
pub fn level(d: &Disk, free: u64) -> &'static str {
    if free < d.floor {
        "full"
    } else if free < d.warn {
        "low"
    } else {
        "ok"
    }
}

/// Whether an error came from a full disk: our own refusal or the kernel's ENOSPC.
pub fn is_space_error(msg: &str) -> bool {
    msg.contains(SPACE_MARK) || msg.contains("No space left on device")
}

/// An I/O error on `path`, with the disk named when it is ENOSPC.
pub fn explain(path: &Path, what: &str, e: &std::io::Error) -> String {
    if e.raw_os_error() == Some(libc::ENOSPC) {
        format!(
            "{SPACE_MARK} the {} is full: {what} {}: {e}",
            disk_of(path).label,
            path.display()
        )
    } else {
        format!("{what} {}: {e}", path.display())
    }
}

fn human(b: u64) -> String {
    if b >= GB {
        format!("{} GB", gb(b))
    } else {
        format!("{} MB", b / 1_000_000)
    }
}

/// Each disk's free space, thresholds and level, for `backups.json`.
pub fn report() -> Value {
    let mut out = serde_json::Map::new();
    for d in DISKS {
        let p = Path::new(d.path);
        let r = if d.key == STORE.key {
            match crate::repository::selection() {
                Ok(None) if is_mounted(p) => disk_report(&d, usage(p)),
                Ok(None) => unmounted_report(&d),
                Ok(Some(selection)) => {
                    let path = selection.location.join(selection.generation);
                    let mut row = match crate::repository::pin_active() {
                        Ok(root) => {
                            let d = Disk {
                                floor: root.reserve_bytes,
                                warn: root.reserve_bytes + (d.warn - d.floor),
                                ..d
                            };
                            disk_report(&d, usage(&root.io_path()))
                        }
                        Err(error) => {
                            let mut row = unmounted_report(&d);
                            row["error"] = json!(error);
                            row
                        }
                    };
                    row["path"] = json!(path);
                    row["label"] = json!(crate::reconnect::label(&path));
                    row
                }
                Err(error) => disk_report(&d, Err(error)),
            }
        } else if is_mounted(p) {
            disk_report(&d, usage(p))
        } else {
            unmounted_report(&d)
        };
        out.insert(d.key.into(), r);
    }
    Value::Object(out)
}

/// Whether `path` is its own file system: `/`, or a directory on another device than its parent.
/// A store or scratch disk that is not mounted would otherwise read as the root disk's space.
pub fn is_mounted(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(parent) = path.parent() else {
        return true;
    };
    match (std::fs::metadata(path), std::fs::metadata(parent)) {
        (Ok(a), Ok(b)) => a.dev() != b.dev(),
        _ => false,
    }
}

pub fn disk_report(d: &Disk, u: Res<(u64, u64)>) -> Value {
    match u {
        Ok((free, total)) => json!({
            "label": d.label, "path": d.path, "mounted": true, "free_bytes": free,
            "total_bytes": total, "floor_bytes": d.floor, "warn_bytes": d.warn,
            "level": level(d, free),
        }),
        Err(e) => json!({"label": d.label, "path": d.path, "level": "unreadable", "error": e,
                         "floor_bytes": d.floor, "warn_bytes": d.warn}),
    }
}

pub fn unmounted_report(d: &Disk) -> Value {
    json!({"label": d.label, "path": d.path, "mounted": false, "level": "unmounted",
           "floor_bytes": d.floor, "warn_bytes": d.warn})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thresholds_refuse_below_the_floor_and_name_the_disk() {
        // 20 GB free, a 64 MiB pack, the store's 15 GB floor: allowed.
        assert!(require(STORE.label, 20 * GB, 64 << 20, STORE.floor).is_ok());
        // 15 GB free exactly: the pack would leave less than the floor.
        let e = require(STORE.label, 15 * GB, 64 << 20, STORE.floor).unwrap_err();
        assert!(e.starts_with(SPACE_MARK), "{e}");
        assert!(e.contains("store disk /var/backups/vmimages"), "{e}");
        assert!(is_space_error(&e));
        assert!(!is_space_error("chunk abc is missing"));
        assert!(is_space_error(
            "write x: No space left on device (os error 28)"
        ));
        // A floor of nothing still needs the bytes themselves.
        assert!(require("x", 10, 11, 0).is_err());
        assert!(require("x", 11, 11, 0).is_ok());
    }

    #[test]
    fn levels() {
        assert_eq!(level(&STORE, 14 * GB), "full");
        assert_eq!(level(&STORE, 29 * GB), "low");
        assert_eq!(level(&STORE, 240 * GB), "ok");
        assert_eq!(level(&ROOT, 400_000_000), "full");
        assert_eq!(level(&ROOT, GB), "low");
        assert_eq!(level(&SCRATCH, 19 * GB), "full");
        assert_eq!(level(&SCRATCH, 39 * GB), "low");
        let r = disk_report(&ROOT, Err("statvfs /: denied".into()));
        assert_eq!(r["level"], "unreadable");
    }

    #[test]
    fn disks_are_named_by_path() {
        assert_eq!(
            disk_of(Path::new("/var/backups/vmimages/airgap-store/tmp")).key,
            "store"
        );
        assert_eq!(
            disk_of(Path::new("/srv/airgap-scratch/secrets")).key,
            "scratch"
        );
        assert_eq!(
            disk_of(Path::new("/var/lib/airgap-engine/x.json")).key,
            "root"
        );
        let e = std::io::Error::from_raw_os_error(libc::ENOSPC);
        let m = explain(Path::new("/var/lib/airgap-engine/a.json"), "write", &e);
        assert!(m.starts_with(SPACE_MARK) && m.contains("root disk"), "{m}");
    }

    #[test]
    fn a_disk_that_is_not_mounted_is_not_read_as_its_parent() {
        assert!(is_mounted(Path::new("/")));
        let d = crate::testdir::TempDir::new("mnt");
        let t = d.join("plain");
        std::fs::create_dir_all(&t).unwrap();
        assert!(!is_mounted(&t), "a plain directory is not a mount");
        std::fs::remove_dir(&t).unwrap();
        assert!(!is_mounted(&t), "a missing path is not a mount");
        assert_eq!(unmounted_report(&SCRATCH)["level"], "unmounted");
    }

    #[test]
    fn usage_reads_the_nearest_existing_ancestor() {
        let (free, total) = usage(&std::env::temp_dir().join("no/such/dir")).unwrap();
        assert!(total > 0 && free <= total);
    }
}
