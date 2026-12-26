//! Logical archive names bound to the repository volume that supplied the file.
use super::{Kind, Local, safe_rel};
use crate::{store::Repo, util::Res};
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    ffi::CString,
    fs::{self, File, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::OpenOptionsExt,
    },
    path::{Path, PathBuf},
};

impl Local {
    pub(crate) fn load(root: &Path, rel: String, kind: Kind) -> Res<Self> {
        let size = open_regular(root, &rel)?
            .metadata()
            .map_err(|e| format!("stat archive object {rel}: {e}"))?
            .len();
        Ok(Self {
            rel,
            size,
            kind,
            root: root.into(),
        })
    }

    pub(crate) fn open(&self) -> Res<File> {
        let file = open_regular(&self.root, &self.rel)?;
        if !file
            .metadata()
            .is_ok_and(|metadata| metadata.len() == self.size)
        {
            return Err(format!(
                "archive object {} changed after planning",
                self.rel
            ));
        }
        Ok(file)
    }
}

fn volume(root: &Path) -> Res<File> {
    // The root itself can be /proc/self/fd/N. Descendants are opened without following links.
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(root)
        .map_err(|e| format!("open archive volume: {e}"))
}

fn child(dir: &File, name: &str, flags: i32) -> io::Result<File> {
    let name = CString::new(name)?;
    // The name is a single component, and the directory descriptor stays open for this call.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        // openat returned a new owned descriptor.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn open_regular(root: &Path, relative: &str) -> Res<File> {
    if !safe_rel(relative) {
        return Err("invalid logical archive path".into());
    }
    let mut dir = volume(root)?;
    let mut parts = relative.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_some() {
            dir = child(&dir, part, libc::O_DIRECTORY)
                .map_err(|e| format!("open archive directory for {relative}: {e}"))?;
        } else {
            let file = child(&dir, part, libc::O_NONBLOCK)
                .map_err(|e| format!("open archive object {relative}: {e}"))?;
            if file.metadata().is_ok_and(|metadata| metadata.is_file()) {
                return Ok(file);
            }
            break;
        }
    }
    Err(format!("archive object {relative} is not a regular file"))
}

fn append(mapped: &mut BTreeMap<String, Local>, file: Local) -> Res<()> {
    match mapped.entry(file.rel.clone()) {
        Entry::Vacant(entry) => {
            entry.insert(file);
            Ok(())
        }
        Entry::Occupied(entry) => Err(format!("duplicate repository archive path {}", entry.key())),
    }
}

pub(super) fn logical(relative: &Path) -> Res<&str> {
    relative
        .to_str()
        .filter(|rel| safe_rel(rel))
        .ok_or_else(|| "invalid logical archive path".into())
}

/// Everything the store's snapshots need.
pub(crate) fn archive_closure(repo: &Repo) -> Res<Vec<Local>> {
    closure_of(repo, repo.list_snapshots()?)
}

/// Preserve the on-disk logical names while sourcing each referenced pack from its own volume.
pub(crate) fn closure_of(repo: &Repo, snapshots: Vec<String>) -> Res<Vec<Local>> {
    let roots = repo.roots();
    let mut objects = BTreeMap::new();
    append(
        &mut objects,
        Local::load(&repo.root, "config.json".into(), Kind::Config)?,
    )?;
    if snapshots.is_empty() {
        return Err("the Airgap store has no committed snapshots".into());
    }
    let mut packs = BTreeSet::new();
    for name in snapshots {
        packs.extend(snapshot_packs(repo, &name)?);
        append(
            &mut objects,
            Local::load(&repo.root, format!("snapshots/{name}.snap"), Kind::Manifest)?,
        )?;
    }
    for index in packs {
        let pack = repo
            .packs
            .get(index)
            .ok_or("archive pack index is invalid")?;
        let relative = repo.relative(&pack.path)?;
        let rel = logical(&relative)?;
        let root = pack
            .path
            .ancestors()
            .nth(relative.components().count())
            .filter(|root| roots.iter().any(|p| p.as_path() == *root))
            .ok_or("archive pack is outside the pinned repository volumes")?;
        append(&mut objects, Local::load(root, rel.into(), Kind::Pack)?)?;
    }
    Ok(objects.into_values().collect())
}

pub(crate) fn snapshot_packs(repo: &Repo, name: &str) -> Res<BTreeSet<usize>> {
    let mut packs = BTreeSet::new();
    let snapshot = repo.load_snapshot(name)?;
    if snapshot.name() != name {
        return Err(format!("snapshot {name} has a different archive identity"));
    }
    for file in snapshot.files {
        for (id, length) in file.chunks {
            let location = repo
                .index
                .get(&id)
                .filter(|loc| loc.plain_len == length)
                .ok_or_else(|| {
                    format!(
                        "Part of recovery point {name} is damaged or missing in the backup store."
                    )
                })?;
            packs.insert(location.pack);
        }
    }
    Ok(packs)
}

fn entries(directory: &File) -> Res<Vec<fs::DirEntry>> {
    let path = format!("/proc/self/fd/{}", directory.as_raw_fd());
    let mut entries = fs::read_dir(path)
        .map_err(|e| format!("scan archive directory: {e}"))?
        .collect::<io::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    entries.sort_unstable_by_key(fs::DirEntry::file_name);
    Ok(entries)
}

fn add_files(
    mapped: &mut BTreeMap<String, Local>,
    root: &Path,
    directory: &File,
    prefix: &str,
    extension: &str,
    kind: Kind,
) -> Res<()> {
    for entry in entries(directory)? {
        let name = entry.file_name();
        if Path::new(&name).extension().and_then(|s| s.to_str()) == Some(extension) {
            let name = logical(Path::new(&name))?;
            append(mapped, Local::load(root, format!("{prefix}/{name}"), kind)?)?;
        }
    }
    Ok(())
}

/// Legacy mirroring includes every pack, but only the primary owns manifests and config.
pub(super) fn scan_volumes(roots: &[PathBuf]) -> Res<Vec<Local>> {
    let primary = roots
        .first()
        .ok_or("the primary archive volume is missing")?;
    let config = Local::load(primary, "config.json".into(), Kind::Config)?;
    let mut packs = BTreeMap::new();
    for root in roots {
        let volume = volume(root)?;
        let directory = child(&volume, "packs", libc::O_DIRECTORY)
            .map_err(|e| format!("scan archive packs: {e}"))?;
        for entry in entries(&directory)? {
            let kind = entry.file_type().map_err(|e| e.to_string())?;
            if kind.is_symlink() {
                return Err("archive pack directory contains a symbolic link".into());
            }
            if kind.is_dir() {
                let name = entry.file_name();
                let shard = logical(Path::new(&name))?;
                let shard_dir = child(&directory, shard, libc::O_DIRECTORY)
                    .map_err(|e| format!("scan pack shard: {e}"))?;
                add_files(
                    &mut packs,
                    root,
                    &shard_dir,
                    &format!("packs/{shard}"),
                    "pack",
                    Kind::Pack,
                )?;
            }
        }
    }
    let directory = child(&volume(primary)?, "snapshots", libc::O_DIRECTORY)
        .map_err(|e| format!("scan archive snapshots: {e}"))?;
    let mut snapshots = BTreeMap::new();
    add_files(
        &mut snapshots,
        primary,
        &directory,
        "snapshots",
        "snap",
        Kind::Manifest,
    )?;
    Ok(std::iter::once(config)
        .chain(packs.into_values())
        .chain(snapshots.into_values())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;
    use std::io::Read;
    use std::os::unix::fs::symlink;

    fn put(root: &Path, name: &str, data: &[u8]) {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    fn pin(path: &Path) -> (File, PathBuf) {
        let held = volume(path).unwrap();
        let descriptor = PathBuf::from(format!("/proc/self/fd/{}", held.as_raw_fd()));
        (held, descriptor)
    }

    #[test]
    fn legacy_scan_pins_each_pack_volume_and_preserves_logical_keys() {
        let dir = TempDir::new("archive-pool");
        let primary = dir.join("primary");
        let secondary = dir.join("secondary");
        put(&primary, "config.json", b"primary");
        put(&primary, "snapshots/one.snap", b"manifest");
        put(&primary, "packs/aa/aa.pack", b"resident");
        put(&secondary, "packs/bb/bb.pack", b"overflow");
        put(&secondary, "config.json", b"ignored");
        put(&secondary, "snapshots/foreign.snap", b"ignored");
        let (_primary_pin, primary_path) = pin(&primary);
        let (_secondary_pin, secondary_path) = pin(&secondary);
        let roots = [primary_path, secondary_path];
        let files = scan_volumes(&roots).unwrap();
        assert_eq!(
            files
                .iter()
                .map(|file| file.rel.as_str())
                .collect::<Vec<_>>(),
            [
                "config.json",
                "packs/aa/aa.pack",
                "packs/bb/bb.pack",
                "snapshots/one.snap"
            ]
        );

        let moved = dir.join("pinned-secondary");
        fs::rename(&secondary, &moved).unwrap();
        put(&secondary, "packs/bb/bb.pack", b"impostor");
        let mut contents = Vec::new();
        files[2].open().unwrap().read_to_end(&mut contents).unwrap();
        assert_eq!(contents, b"overflow");

        put(&primary, "packs/bb/bb.pack", b"impostor");
        let error = scan_volumes(&roots).unwrap_err();
        assert!(error.contains("duplicate") && error.contains("packs/bb/bb.pack"));
        fs::remove_file(moved.join("packs/bb/bb.pack")).unwrap();
        assert!(
            files[2].open().is_err(),
            "a missing object may not move to another volume"
        );
    }

    #[test]
    fn archive_reader_refuses_symlink_directories_and_pack_files() {
        let root = TempDir::new("archive-pack-directory");
        let external = TempDir::new("archive-external");
        put(&external, "aa/aa.pack", b"foreign");
        symlink(&external.0, root.join("packs")).unwrap();
        let (_pin, path) = pin(&root);
        assert!(Local::load(&path, "packs/aa/aa.pack".into(), Kind::Pack).is_err());
        fs::remove_file(root.join("packs")).unwrap();
        fs::create_dir_all(root.join("packs/aa")).unwrap();
        symlink(external.join("aa/aa.pack"), root.join("packs/aa/aa.pack")).unwrap();
        assert!(Local::load(&path, "packs/aa/aa.pack".into(), Kind::Pack).is_err());
        assert!(Local::load(&path, "packs/../secret".into(), Kind::Pack).is_err());
    }
}
