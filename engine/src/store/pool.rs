//! Repository volume ownership, path resolution, and pack placement.
use super::{PackInfo, Repo, Space, pack::PackWriter};
use crate::{
    repository::Pinned,
    util::{Res, log},
};
use std::{
    collections::HashSet,
    ffi::CString,
    fs::{self, File, OpenOptions},
    io,
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::{Component, Path, PathBuf},
};

pub(super) struct Volume {
    pub(super) root: PathBuf,
    pub(super) logical: PathBuf,
    reserve_bytes: u64,
    enabled: bool,
    pin: Option<Pinned>,
    _root_handle: Option<File>,
}

impl Volume {
    pub(super) fn direct(root: &Path) -> Self {
        Self {
            root: root.into(),
            logical: root.into(),
            reserve_bytes: 0,
            enabled: true,
            pin: None,
            _root_handle: None,
        }
    }

    pub(super) fn pinned(pin: Pinned) -> Res<Self> {
        let io_path = pin.io_path();
        let root_handle = if io_path == pin.path {
            Some(directory(&io_path)?)
        } else {
            None
        };
        Ok(Self {
            root: root_handle.as_ref().map_or(io_path, fd_path),
            logical: pin.path.clone(),
            reserve_bytes: pin.reserve_bytes,
            enabled: pin.enabled,
            pin: Some(pin),
            _root_handle: root_handle,
        })
    }

    pub(super) fn check(&self, names: &[&str]) -> Res<()> {
        for name in names {
            if let Some(pin) = &self.pin {
                pin.directory(name)?;
            } else {
                child_directory(&directory(&self.root)?, Path::new(name))?;
            }
        }
        Ok(())
    }
}

pub(super) fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

pub(super) fn directory(root: &Path) -> Res<File> {
    // A pinned root may itself be a procfs descriptor link. Its children may not be links.
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(root)
        .map_err(|e| format!("open repository directory {}: {e}", root.display()))
}

pub(super) fn child_directory(root: &File, relative: &Path) -> Res<File> {
    let device = root.metadata().map_err(|e| e.to_string())?.dev();
    let mut dir = root.try_clone().map_err(|e| e.to_string())?;
    for part in relative.components() {
        let Component::Normal(name) = part else {
            return Err("invalid repository directory path".into());
        };
        dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(fd_path(&dir).join(name))
            .map_err(|e| format!("open repository directory {}: {e}", relative.display()))?;
        if dir.metadata().map_err(|e| e.to_string())?.dev() != device {
            return Err("repository directory crosses a volume boundary".into());
        }
    }
    Ok(dir)
}

pub(super) fn regular(dir: &File, basename: &Path) -> Res<File> {
    if basename.components().count() != 1
        || !matches!(basename.components().next(), Some(Component::Normal(_)))
    {
        return Err("invalid repository file name".into());
    }
    let path = fd_path(dir).join(basename);
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("open repository file {}: {e}", basename.display()))?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.dev() != dir.metadata().map_err(|e| e.to_string())?.dev() {
        return Err("repository object is not a regular file on its volume".into());
    }
    Ok(file)
}

pub(super) fn ensure_directory(root: &File, relative: &Path) -> Res<File> {
    match fs::create_dir(fd_path(root).join(relative)) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => {
            return Err(format!(
                "create repository directory {}: {e}",
                relative.display()
            ));
        }
    }
    child_directory(root, relative)
}

pub(crate) fn rename_new(from_dir: &File, from: &Path, to_dir: &File, to: &Path) -> Res<()> {
    let src = CString::new(from.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    let dst = CString::new(to.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    // SAFETY: the directories and both NUL-terminated names live through the syscall.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            from_dir.as_raw_fd(),
            src.as_ptr(),
            to_dir.as_raw_fd(),
            dst.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    let error = (result != 0).then(io::Error::last_os_error);
    finish_move(from_dir, from, to_dir, to, error)
}

fn finish_move(
    from_dir: &File,
    from: &Path,
    to_dir: &File,
    to: &Path,
    error: Option<io::Error>,
) -> Res<()> {
    let mut unlink = None;
    if let Some(e) = error {
        // Some filesystems implement the enrollment probe's exclusive hard links
        // but cannot rename with flags. Never fall back on collision or I/O errors.
        match e.raw_os_error() {
            Some(libc::EOPNOTSUPP | libc::ENOSYS | libc::EINVAL) => {}
            _ => return Err(format!("rename repository file: {e}")),
        }
        let source = fd_path(from_dir).join(from);
        fs::hard_link(&source, fd_path(to_dir).join(to))
            .map_err(|e| format!("publish repository file: {e}"))?;
        unlink = Some(source);
    }
    // A crash during fallback may leave a second link. Make the destination
    // durable before removing the source, including during quarantine.
    to_dir
        .sync_all()
        .map_err(|e| format!("sync destination directory: {e}"))?;
    if let Some(path) = unlink {
        fs::remove_file(path).map_err(|e| format!("unlink repository source: {e}"))?;
    }
    from_dir
        .sync_all()
        .map_err(|e| format!("sync source directory: {e}"))
}

impl Repo {
    pub(crate) fn open_active(master: &[u8; 32]) -> Res<Self> {
        crate::reconnect::store()?;
        Self::open_pinned(crate::repository::pin_all()?, master)
    }

    pub(crate) fn open_pinned(roots: Vec<Pinned>, master: &[u8; 32]) -> Res<Self> {
        let mut names = HashSet::new();
        for root in &roots {
            if !names.insert(&root.path) {
                return Err("duplicate repository volume".into());
            }
        }
        let volumes = roots
            .into_iter()
            .map(Volume::pinned)
            .collect::<Res<Vec<_>>>()?;
        let primary = volumes
            .first()
            .ok_or("the primary repository is unavailable")?;
        let mut repo = Self::open_manifests(&primary.root, master)?;
        repo.space = active_space(primary);
        repo.volumes = volumes;
        repo.check_pack_layout()?;
        repo.load_packs()?;
        Ok(repo)
    }

    pub fn logical_root(&self) -> &Path {
        &self.volumes[0].logical
    }

    pub(crate) fn roots(&self) -> Vec<PathBuf> {
        self.volumes.iter().map(|v| v.root.clone()).collect()
    }

    pub(crate) fn relative(&self, path: &Path) -> Res<PathBuf> {
        self.location(path).map(|(_, relative)| relative.into())
    }

    pub(super) fn location<'a>(&self, path: &'a Path) -> Res<(&Volume, &'a Path)> {
        self.volumes
            .iter()
            .filter_map(|volume| {
                let rest = path.strip_prefix(&volume.root).ok()?;
                (!rest.as_os_str().is_empty()
                    && rest
                        .components()
                        .all(|part| matches!(part, Component::Normal(_))))
                .then_some((volume, rest))
            })
            .max_by_key(|(volume, _)| volume.root.components().count())
            .ok_or_else(|| "path is outside the repository volumes".into())
    }

    pub(crate) fn temporary_directories(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.volumes.iter().map(|v| v.logical.join("tmp"))
    }

    pub(super) fn check_pack_layout(&self) -> Res<()> {
        self.volumes[0].check(&["snapshots"])?;
        for volume in &self.volumes {
            volume.check(&["packs", "tmp"])?;
        }
        Ok(())
    }

    pub(super) fn pack_parent(&self, path: &Path) -> Res<(&Volume, File)> {
        let (volume, relative) = self.location(path)?;
        let parent = relative.parent().ok_or("pack lacks a directory")?;
        Ok((volume, child_directory(&directory(&volume.root)?, parent)?))
    }

    pub(super) fn open_pack(&self, path: &Path) -> Res<File> {
        let (_, parent) = self.pack_parent(path)?;
        regular(
            &parent,
            Path::new(path.file_name().ok_or("pack lacks a name")?),
        )
    }

    pub(super) fn unlink_pack(&self, pack: &PackInfo) -> Res<()> {
        let (_, parent) = self.pack_parent(&pack.path)?;
        let name = pack.path.file_name().ok_or("pack lacks a name")?;
        let path = fd_path(&parent).join(name);
        if !fs::symlink_metadata(&path)
            .map_err(|e| e.to_string())?
            .is_file()
        {
            return Err("refusing to remove a non-file pack".into());
        }
        fs::remove_file(path).map_err(|e| e.to_string())
    }

    /// Standalone GC keeps its existing headroom policy; pooled rewrites honor each reserve.
    fn packing_volume(&self, need: u64, writing_backup: bool) -> Res<(&Volume, u64)> {
        let primary = &self.volumes[0];
        let floor = self.space.ingest_floor;
        if self.volumes.len() == 1 {
            let usable =
                self.space
                    .require(&primary.root, need, if writing_backup { floor } else { 0 })?;
            return Ok((primary, usable));
        }
        let mut best: Option<(&Volume, u64)> = None;
        let mut available = 0;
        for (index, volume) in self.volumes.iter().enumerate() {
            if index != 0 && !volume.enabled {
                continue;
            }
            let free = match (self.space.free)(&volume.root) {
                Ok(free) => free,
                Err(error) => {
                    log(&format!(
                        "free space of {} not read: {error}",
                        volume.logical.display()
                    ));
                    continue;
                }
            };
            let reserve = if index == 0 {
                floor
            } else {
                volume.reserve_bytes
            };
            let usable = free.saturating_sub(reserve);
            available = available.max(usable);
            if free >= reserve && usable >= need && best.is_none_or(|(_, old)| usable > old) {
                best = Some((volume, usable));
            }
        }
        if let Some(placement) = best {
            return Ok(placement);
        }
        crate::space::require(
            "roomiest enabled repository volume after reserve",
            available,
            need,
            0,
        )?;
        Err("no enabled repository volume has measurable free space".into())
    }

    pub(crate) fn preflight_pack(&self) -> Res<()> {
        self.packing_volume(self.cfg.pack_target, true).map(|_| ())
    }

    pub(super) fn create_pack(&self, need: u64, writing_backup: bool) -> Res<PackWriter> {
        let (volume, usable) = self.packing_volume(need, writing_backup)?;
        volume.check(&["packs", "tmp"])?;
        let writer = PackWriter::create(&volume.root, usable)?;
        let name = writer.name();
        if self.packs.iter().any(|pack| pack.name == name)
            || self.bad_packs.iter().any(|pack| pack.name == name)
        {
            let error = format!("duplicate repository pack ID {name}");
            writer.abandon();
            return Err(error);
        }
        Ok(writer)
    }

    #[cfg(test)]
    pub(crate) fn add_test_volume(&mut self, root: &Path, reserve_bytes: u64, enabled: bool) {
        fs::create_dir_all(root.join("packs")).unwrap();
        fs::create_dir_all(root.join("tmp")).unwrap();
        let mut target = Volume::direct(root);
        target.reserve_bytes = reserve_bytes;
        target.enabled = enabled;
        self.volumes.push(target);
        self.reload().unwrap();
    }
}

#[cfg(test)]
mod tests;

fn active_space(primary: &Volume) -> Space {
    let path = &primary.logical;
    let mut space = Space::new(path);
    if path == Path::new(crate::repository::DEFAULT_ROOT) {
        space.label = crate::space::STORE.label.into();
    } else {
        space.label = crate::reconnect::label(path);
    }
    space.ingest_floor = primary.reserve_bytes;
    space
}
