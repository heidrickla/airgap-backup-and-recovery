mod incremental;
pub(super) use incremental::{Reuse, Sources};

use std::ffi::CString;
use std::fs::File;
use std::os::fd::FromRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::util::Res;

pub struct Owner {
    binary: PathBuf,
}

impl Owner {
    pub fn system() -> Self {
        Self {
            binary: PathBuf::from("/usr/sbin/zfs"),
        }
    }
    #[cfg(test)]
    pub fn stub(binary: &Path) -> Self {
        Self {
            binary: binary.to_path_buf(),
        }
    }

    fn call(&self, args: &[&str]) -> Res<String> {
        let out = Command::new(&self.binary)
            .args(args)
            .output()
            .map_err(|e| format!("zfs: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "zfs {}: {}",
                args[0],
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        String::from_utf8(out.stdout).map_err(|e| e.to_string())
    }

    pub fn snapshot(&self, datasets: &[String], name: &str) -> Res<()> {
        let names: Vec<_> = datasets.iter().map(|d| format!("{d}@{name}")).collect();
        let mut args = vec!["snapshot"];
        args.extend(names.iter().map(String::as_str));
        self.call(&args)?;
        Ok(())
    }

    pub fn snapshot_exists(&self, dataset: &str, name: &str) -> Res<bool> {
        let out = self.call(&["list", "-H", "-t", "snapshot", "-o", "name", "-r", dataset])?;
        Ok(out.lines().any(|line| line == format!("{dataset}@{name}")))
    }

    pub fn ensure_snapshots(&self, datasets: &[String], name: &str) -> Res<()> {
        let statuses = datasets
            .iter()
            .map(|d| self.snapshot_exists(d, name))
            .collect::<Res<Vec<_>>>()?;
        if statuses.iter().all(|s| *s) {
            return Ok(());
        }
        if statuses.iter().any(|s| *s) {
            return Err("incomplete coordinated snapshot set".into());
        }
        self.snapshot(datasets, name)
    }

    pub fn hold(&self, dataset: &str, name: &str) -> Res<()> {
        self.call(&[
            "hold",
            &format!("airgap:{name}"),
            &format!("{dataset}@{name}"),
        ])?;
        Ok(())
    }

    pub fn ensure_hold(&self, dataset: &str, name: &str) -> Res<()> {
        let id = format!("{dataset}@{name}");
        let out = self.call(&["holds", "-H", &id])?;
        if out
            .lines()
            .any(|l| l.split_whitespace().nth(1) == Some(format!("airgap:{name}").as_str()))
        {
            return Ok(());
        }
        self.hold(dataset, name)
    }

    pub fn release_owned(&self, dataset: &str, name: &str) -> Res<()> {
        if !self.snapshot_exists(dataset, name)? {
            return Ok(());
        }
        let id = format!("{dataset}@{name}");
        let out = self.call(&["holds", "-H", &id])?;
        if out
            .lines()
            .any(|l| l.split_whitespace().nth(1) == Some(format!("airgap:{name}").as_str()))
        {
            self.call(&["release", &format!("airgap:{name}"), &id])?;
        }
        Ok(())
    }

    pub fn destroy_owned(&self, dataset: &str, name: &str) -> Res<()> {
        if self.snapshot_exists(dataset, name)? {
            self.call(&["destroy", &format!("{dataset}@{name}")])?;
        }
        Ok(())
    }

    pub fn mountpoint(&self, dataset: &str) -> Res<PathBuf> {
        let s = self.call(&["get", "-H", "-o", "value", "mountpoint", dataset])?;
        let p = PathBuf::from(s.trim());
        if !p.is_absolute() || !p.is_dir() {
            return Err("ZFS mountpoint is not an absolute directory".into());
        }
        Ok(p)
    }

    pub fn snapshot_root(&self, dataset: &str, name: &str, root: &Path) -> Res<File> {
        let mount = self.mountpoint(dataset)?;
        let rel = root
            .strip_prefix(&mount)
            .map_err(|_| "backup root is outside its dataset")?;
        let anchor = Self::anchor(&mount)?;
        let path = Path::new(".zfs/snapshot").join(name).join(rel);
        Self::beneath(
            &anchor,
            &path,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOATIME,
        )
    }

    /// Opens the live directory of a root that holds copies, creating its last component.
    pub fn copy_root(&self, dataset: &str, root: &Path) -> Res<File> {
        let mount = self.mountpoint(dataset)?;
        let rel = root
            .strip_prefix(&mount)
            .map_err(|_| "backup root is outside its dataset")?;
        let anchor = Self::anchor(&mount)?;
        // An unmounted dataset leaves a plain directory here, on the wrong disk.
        Self::beneath(
            &anchor,
            Path::new(".zfs/snapshot"),
            libc::O_PATH | libc::O_DIRECTORY,
        )
        .map_err(|e| format!("dataset {dataset} is not mounted: {e}"))?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY;
        if let (Some(parent), Some(name)) = (rel.parent(), rel.file_name()) {
            let parent = Self::beneath(&anchor, &Path::new(".").join(parent), flags)?;
            let name = CString::new(name.as_bytes()).map_err(|e| e.to_string())?;
            let made = unsafe {
                libc::mkdirat(
                    std::os::fd::AsRawFd::as_raw_fd(&parent),
                    name.as_ptr(),
                    0o700,
                )
            };
            let error = std::io::Error::last_os_error();
            if made != 0 && error.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(format!("create {}: {error}", root.display()));
            }
        }
        let target = Self::beneath(&anchor, &Path::new(".").join(rel), flags)?;
        let device = |file: &File| file.metadata().map(|m| m.dev()).map_err(|e| e.to_string());
        if device(&target)? != device(&anchor)? {
            return Err(format!("{} is not on dataset {dataset}", root.display()));
        }
        Ok(target)
    }

    fn anchor(mount: &Path) -> Res<File> {
        let mount = CString::new(mount.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        let fd = unsafe {
            libc::open(
                mount.as_ptr(),
                libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn beneath(anchor: &File, path: &Path, flags: i32) -> Res<File> {
        let path = CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        #[repr(C)]
        struct OpenHow {
            flags: u64,
            mode: u64,
            resolve: u64,
        }
        let how = OpenHow {
            flags: (flags | libc::O_CLOEXEC) as u64,
            mode: 0,
            resolve: 0x08 | 0x04 | 0x02,
        };
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                std::os::fd::AsRawFd::as_raw_fd(anchor),
                path.as_ptr(),
                &how,
                std::mem::size_of::<OpenHow>(),
            )
        };
        if fd < 0 {
            return Err(format!(
                "path is not confined to its dataset: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(unsafe { File::from_raw_fd(fd as i32) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::{TempDir, stub};

    #[test]
    fn zfs_invocations_use_the_owner_binary() {
        let t = TempDir::new("zfs-owner");
        let script = t.join("zfs");
        stub(
            &script,
            "#!/bin/sh\ncase \"$1\" in list) echo 'pool/a@snap' ;; hold) : ;; *) exit 1 ;; esac\n",
        );
        let zfs = Owner::stub(&script);
        assert!(zfs.snapshot_exists("pool/a", "snap").unwrap());
        zfs.hold("pool/a", "snap").unwrap();
        assert!(zfs.destroy_owned("pool/a", "snap").is_err());
    }

    #[test]
    fn run_plan_keeps_a_zfs_inventory_failure_retryable() {
        let t = TempDir::new("zfs-inventory-error");
        let script = t.join("zfs");
        stub(&script, "#!/bin/sh\necho 'I/O error' >&2\nexit 1\n");
        let zfs = Owner::stub(&script);
        assert!(zfs.snapshot_exists("pool/a", "snap").is_err());
        assert!(zfs.release_owned("pool/a", "snap").is_err());
        assert!(zfs.destroy_owned("pool/a", "snap").is_err());
    }

    #[test]
    fn copies_go_only_into_a_mounted_dataset_and_never_through_a_link() {
        let t = TempDir::new("copy-root");
        let mount = t.join("mount");
        std::fs::create_dir_all(mount.join("a")).unwrap();
        std::fs::create_dir(t.join("outside")).unwrap();
        std::os::unix::fs::symlink(t.join("outside"), mount.join("escape")).unwrap();
        let script = t.join("zfs");
        stub(&script, &format!("#!/bin/sh\necho '{}'\n", mount.display()));
        let zfs = Owner::stub(&script);
        let open = |path: &str| zfs.copy_root("pool/a", &mount.join(path));
        assert!(open("a/system").unwrap_err().contains("not mounted"));
        assert!(!mount.join("a/system").exists());
        std::fs::create_dir_all(mount.join(".zfs/snapshot")).unwrap();
        let mode = open("a/system").unwrap().metadata().unwrap().mode();
        assert_eq!(mode & 0o7777, 0o700);
        open("a/system").unwrap();
        open("").unwrap();
        for path in ["escape", "escape/system"] {
            assert!(open(path).is_err(), "{path}");
        }
        assert!(!t.join("outside/system").exists());
        assert!(zfs.copy_root("pool/a", &t.join("outside")).is_err());
    }

    #[test]
    fn snapshot_handle_refuses_a_symlink_ancestor() {
        let t = TempDir::new("snapshot-symlink-root");
        let mount = t.join("mount");
        let snapshot = mount.join(".zfs/snapshot/snap");
        std::fs::create_dir_all(&snapshot).unwrap();
        std::fs::create_dir(t.join("outside")).unwrap();
        std::os::unix::fs::symlink(t.join("outside"), snapshot.join("escape")).unwrap();
        let script = t.join("zfs");
        stub(&script, &format!("#!/bin/sh\necho '{}'\n", mount.display()));
        let zfs = Owner::stub(&script);
        assert!(
            zfs.snapshot_root("pool/a", "snap", &mount.join("escape"))
                .is_err()
        );
        assert!(zfs.snapshot_root("pool/a", "snap", &mount).is_ok());
    }
}
