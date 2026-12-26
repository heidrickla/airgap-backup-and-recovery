//! Where restores, native bundles and prepared downloads are kept: beside the working store.
//! That is the backup disk at `/var/backups/vmimages`, unless the Console put the first store on
//! a share, on another disk, or beside other data on this server.

use crate::{
    enrolled::{Enrolled, Mount, MountSource},
    reconnect::{self, Machine},
    repository::{self, Selection, capacity},
};
use std::{
    ffi::CString,
    fs, io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

#[derive(Debug, PartialEq)]
enum Place {
    /// The backup disk that every server without the Console's own destinations uses.
    Standard,
    /// A disk or share the Console mounted, also one at the standard path.
    Destination(Mount),
    /// A folder on a filesystem that holds other data too.
    Shared,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Workspace {
    pub base: PathBuf,
    /// The permission bits its private folders may not have.
    pub closed: u32,
    place: Place,
}

impl Workspace {
    pub fn standard() -> Self {
        Self {
            base: repository::LOCAL_MOUNT.into(),
            closed: 0o077,
            place: Place::Standard,
        }
    }

    fn choose(enrolled: &Enrolled, selection: Option<&Selection>) -> Self {
        // Nothing was ever connected in the Console.
        if enrolled.revision.is_empty() {
            return Self::standard();
        }
        let destination = |saved: &Mount| Self {
            base: saved.path.clone(),
            // A Windows share has one set of permissions for all it holds. The Console mounts
            // it so that only root and the Console's own account can look inside.
            closed: if matches!(saved.from, MountSource::Smb { .. }) {
                0o027
            } else {
                0o077
            },
            place: Place::Destination(saved.clone()),
        };
        if let Some((_, saved)) = reconnect::working(enrolled, selection) {
            return destination(saved);
        }
        if let Some(s) = selection
            && repository::beside_other_data(s)
        {
            return Self {
                base: s.location.clone(),
                closed: 0o077,
                place: Place::Shared,
            };
        }
        let standard = Self::standard();
        let mut enrolled = enrolled.mounts.values();
        match enrolled.find(|saved| saved.path == standard.base) {
            Some(saved) => destination(saved),
            None => standard,
        }
    }

    /// Where the files belong, whether or not the storage is there now.
    pub fn current() -> Result<Self, String> {
        let enrolled = Enrolled::load()?;
        if enrolled.revision.is_empty() {
            return Ok(Self::standard());
        }
        Ok(Self::choose(&enrolled, repository::selection()?.as_ref()))
    }

    /// The same, once its storage is there. Without that check the files would fill the system
    /// disk under an empty mount point, or go to a disk that took the place of the chosen one.
    pub fn ready() -> Result<Self, String> {
        let found = Self::current()?;
        found.check(&reconnect::Server)?;
        Ok(found)
    }

    /// For what never asked for a mount at the standard path. A folder there will do, unless the
    /// Console connected a disk to it.
    pub fn in_place() -> Result<Self, String> {
        let found = Self::current()?;
        if found.is_standard() {
            Ok(found)
        } else {
            Self::ready()
        }
    }

    fn check(&self, on: &dyn Machine) -> Result<(), String> {
        let base = self.base.to_str().unwrap_or_default();
        let mounted = reconnect::mounted_at(&on.mounts()?, base).is_some();
        match &self.place {
            Place::Standard if !mounted => Err(format!(
                "Mount the backup disk at {base} first, then try again."
            )),
            Place::Destination(saved) if !mounted => Err(format!(
                "{} is not connected. Check that it is switched on, then try again.",
                saved.name
            )),
            Place::Destination(saved) => reconnect::check(on, base, &reconnect::source(saved)),
            Place::Shared if !self.base.is_dir() => Err(format!(
                "The working copy at {} is missing. Check this server's disks, then try again.",
                self.base.display()
            )),
            _ => Ok(()),
        }
    }

    pub fn is_standard(&self) -> bool {
        self.place == Place::Standard
    }

    /// Private to root.
    pub fn restore(&self) -> PathBuf {
        self.base.join("restore")
    }

    /// Readable by the Console's web service.
    pub fn downloads(&self) -> PathBuf {
        self.base.join("airgap-downloads")
    }

    /// Whether its filesystem also holds other data, such as the operating system.
    pub fn beside_other_data(&self) -> bool {
        self.place == Place::Shared
    }

    /// The permission bits and the free space to keep at `path`, which can be any folder. Only
    /// the restore folder has rules of its own.
    pub fn rules_at(path: &Path) -> Result<(u32, u64), String> {
        Self::current()?.rules(path)
    }

    fn rules(&self, path: &Path) -> Result<(u32, u64), String> {
        if path.starts_with(self.restore()) {
            Ok((self.closed, self.reserve()?))
        } else {
            Ok((0o077, 0))
        }
    }

    /// What has to stay free for the other data there, above what each use keeps free itself.
    pub fn reserve(&self) -> Result<u64, String> {
        if !self.beside_other_data() {
            return Ok(0);
        }
        let dir = fs::File::open(&self.base)
            .map_err(|e| format!("Cannot open {}: {e}", self.base.display()))?;
        Ok(capacity::shared_reserve(capacity::space_of(&dir)?.1))
    }
}

/// Gives a finished file or folder its name, unless something already has that name.
pub(crate) fn rename_new(source: &Path, target: &Path) -> io::Result<()> {
    let from = CString::new(source.as_os_str().as_bytes())?;
    let to = CString::new(target.as_os_str().as_bytes())?;
    // SAFETY: both names live through the call. musl has no wrapper for it.
    let status = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if status == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        // NFS has no such rename.
        Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP) => rename_in_steps(source, target),
        _ => Err(error),
    }
}

/// Takes the name first, with a call that fails when it is taken.
fn rename_in_steps(source: &Path, target: &Path) -> io::Result<()> {
    if fs::symlink_metadata(source)?.is_dir() {
        fs::create_dir(target)?;
        // This replaces a folder only while it is empty.
        fs::rename(source, target).inspect_err(|_| {
            let _ = fs::remove_dir(target);
        })
    } else {
        fs::hard_link(source, target)?;
        fs::remove_file(source)
    }
}

#[cfg(test)]
#[path = "workspace_tests.rs"]
mod tests;
