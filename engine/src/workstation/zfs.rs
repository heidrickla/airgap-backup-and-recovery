mod incremental;
pub(super) use incremental::{Reuse, Sources};

use std::ffi::CString;
use std::fs::File;
use std::os::fd::FromRawFd;
use std::os::unix::ffi::OsStrExt;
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
        let anchor = unsafe { File::from_raw_fd(fd) };
        let path = Path::new(".zfs/snapshot").join(name).join(rel);
        Self::beneath(
            &anchor,
            &path,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOATIME,
        )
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
                "snapshot root is not confined: {}",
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
