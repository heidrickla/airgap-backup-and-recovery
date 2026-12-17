//! File-level ISO and template backups from an existing kernel CephFS snapshot.
//! The caller holds a read-only mount and keeps the snapshot until completion.

use crate::hash::Cpu;
use crate::paths::valid_vm_name;
use crate::store::{self, IngestStats, Repo, snapshot::Snapshot};
use crate::util::{self, Res};
use serde_json::json;
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

const CHANGED: &str = "file snapshot source changed during backup";

fn error(e: io::Error) -> String {
    format!("file snapshot source: {e}")
}

fn component(name: &str) -> bool {
    !matches!(name, "" | "." | ".." | ".snap")
        && !name.contains(['\\', '/', ':'])
        && !name.chars().any(char::is_control)
}

fn split(path: &Path) -> Res<(&str, &str)> {
    let (anchor, relative) = path
        .to_str()
        .and_then(|s| s.split_once("/.snap/"))
        .ok_or("expected an absolute CephFS path through .snap/<snapshot>")?;
    if !anchor.starts_with('/')
        || !anchor[1..].split('/').all(component)
        || !relative.split('/').all(component)
    {
        return Err("unsafe CephFS snapshot path".into());
    }
    Ok((anchor, relative))
}

// Open only a metadata handle until the file type is known. Refuse links at
// every level and further mount crossings once inside the CephFS mount.
pub(super) fn pin(parent: Option<&File>, path: &str) -> Res<File> {
    open_snapshot_path(parent, path, libc::O_PATH, false)
}

// The caller validates the one automount transition before handing its root to the walker.
pub(super) fn automount_snapshot(parent: &File, path: &str) -> Res<File> {
    open_snapshot_path(Some(parent), path, libc::O_RDONLY | libc::O_DIRECTORY, true)
}

fn open_snapshot_path(
    parent: Option<&File>,
    path: &str,
    flags: i32,
    mount_edge: bool,
) -> Res<File> {
    let path = CString::new(path).map_err(|e| e.to_string())?;
    // Linux openat2 requires zeroes for unused fields.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (flags | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_NO_SYMLINKS;
    if parent.is_some() {
        how.resolve |= libc::RESOLVE_BENEATH;
        if !mount_edge {
            how.resolve |= libc::RESOLVE_NO_XDEV;
        }
    }
    // Both buffers and the optional parent descriptor live through the syscall.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            parent.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd),
            path.as_ptr(),
            &how,
            size_of::<libc::open_how>(),
        )
    };
    if fd < 0 {
        return Err(error(io::Error::last_os_error()));
    }
    // Successful openat2 transfers a new descriptor.
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}

fn snapshot_root(path: &Path) -> Res<File> {
    let (anchor, relative) = split(path)?;
    let parent = pin(None, anchor)?;
    let root = pin(Some(&parent), &format!(".snap/{relative}"))?;
    let info = root.metadata().map_err(error)?;
    let mut fs = std::mem::MaybeUninit::uninit();
    let mut mount = std::mem::MaybeUninit::uninit();
    // Each call writes its output on success. The same descriptor pins both checks.
    unsafe {
        if libc::fstatfs(root.as_raw_fd(), fs.as_mut_ptr()) != 0
            || libc::fstatvfs(root.as_raw_fd(), mount.as_mut_ptr()) != 0
        {
            return Err(error(io::Error::last_os_error()));
        }
        // Linux assigns Ceph snapshots a separate st_dev within the same mount.
        if fs.assume_init().f_type != 0x00c36400
            || mount.assume_init().f_flag & libc::ST_RDONLY == 0
            || !info.is_dir()
            || info.dev() == parent.metadata().map_err(error)?.dev()
        {
            return Err("expected a snapshot on a read-only kernel CephFS mount".into());
        }
    }
    Ok(root)
}

#[derive(PartialEq, Eq)]
struct Identity {
    directory: bool,
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

fn identity(file: &File) -> Res<Identity> {
    let m = file.metadata().map_err(error)?;
    if !m.is_file() && !m.is_dir() {
        return Err("expected only regular files and directories".into());
    }
    Ok(Identity {
        directory: m.is_dir(),
        device: m.dev(),
        inode: m.ino(),
        size: m.len(),
        modified: (m.mtime(), m.mtime_nsec()),
        changed: (m.ctime(), m.ctime_nsec()),
    })
}

fn descriptor(file: &File) -> String {
    format!("/proc/self/fd/{}", file.as_raw_fd())
}

fn inventory(root: &File) -> Res<BTreeMap<String, Identity>> {
    let mut entries = BTreeMap::from([(String::new(), identity(root)?)]);
    let mut pending = vec![(String::new(), root.try_clone().map_err(error)?)];
    while let Some((prefix, directory)) = pending.pop() {
        for child in fs::read_dir(descriptor(&directory)).map_err(error)? {
            let name = child.map_err(error)?.file_name();
            let name = name
                .to_str()
                .filter(|n| component(n))
                .ok_or("unsafe file snapshot name")?;
            let path = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}/{name}")
            };
            let file = pin(Some(&directory), name)?;
            let info = identity(&file)?;
            if info.directory {
                pending.push((path.clone(), file));
            }
            if entries.insert(path, info).is_some() {
                return Err(CHANGED.into());
            }
        }
    }
    Ok(entries)
}

pub(super) fn capture(
    repo: &mut Repo,
    mut snapshot: Snapshot,
    reopen: impl Fn() -> Res<File>,
) -> Res<Snapshot> {
    if repo.list_snapshots()?.contains(&snapshot.name()) {
        return Err("snapshot already exists".into());
    }
    let root = reopen()?;
    let entries = inventory(&root)?;
    let mut writer = repo.writer();
    let mut stats = IngestStats::default();
    for (path, expected) in &entries {
        if expected.directory {
            continue;
        }
        let pinned = pin(Some(&root), path)?;
        if identity(&pinned)? != *expected {
            return Err(CHANGED.into());
        }
        let input = File::open(descriptor(&pinned)).map_err(error)?;
        let entry = writer.ingest(path, &input, &Cpu, &mut stats)?;
        if entry.size != expected.size || identity(&input)? != *expected {
            return Err(CHANGED.into());
        }
        snapshot.files.push(entry);
    }
    if snapshot.files.is_empty() {
        return Err("empty file snapshot source".into());
    }
    if inventory(&reopen()?)? != entries {
        return Err(CHANGED.into());
    }
    snapshot.meta["read_bytes"] = json!(snapshot.logical_bytes());
    if snapshot.encode()?.len() > 1 << 30 {
        return Err("file snapshot manifest exceeds the decoder limit".into());
    }
    writer.commit_checked(&snapshot, |repo, point| {
        for file in &point.files {
            repo.restore_file(file, &mut io::sink())?;
        }
        Ok(())
    })?;
    let saved = repo.load_snapshot(&snapshot.name())?;
    if saved != snapshot {
        return Err("file snapshot manifest readback mismatch".into());
    }
    Ok(saved)
}

pub fn backup(name: &str, path: &Path) -> Res<()> {
    let vm = format!("cephfs-{name}");
    if !valid_vm_name(name) || !valid_vm_name(&vm) {
        return Err("invalid CephFS source name".into());
    }
    let (_, relative) = split(path)?;
    let _engine = util::engine_lock()?;
    let _gc = util::gc_lock(true)?;
    let mut repo = store::open_default()?;
    let now = util::unix_now();
    let snapshot = Snapshot {
        vm,
        run: util::stamp(now),
        time: util::rfc3339(now),
        meta: json!({"source_kind":"cephfs", "source_snapshot":relative,"transport":"cephfs","read_via":"cephfs"}),
        files: Vec::new(),
    };
    let saved = capture(&mut repo, snapshot, || snapshot_root(path))?;
    println!(
        "{}",
        json!({"snapshot":saved.name(), "files":saved.files.len(), "read_bytes":saved.logical_bytes()})
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::small_repo;
    use crate::testdir::TempDir;
    use std::cell::Cell;
    use std::os::unix::{fs::symlink, net::UnixListener};

    fn snapshot() -> Snapshot {
        Snapshot {
            vm: "cephfs-library".into(),
            run: "20261212-120000".into(),
            time: "2026-12-12T12:00:00Z".into(),
            meta: json!({"source_kind":"cephfs"}),
            files: Vec::new(),
        }
    }

    #[test]
    fn stored_files_restore_by_relative_path_and_never_replace_a_snapshot() {
        let t = TempDir::new("cephfs-store");
        let mut repo = small_repo(&t);
        let source = TempDir::new("cephfs-library");
        fs::create_dir(source.join("iso")).unwrap();
        fs::write(source.join("iso/os.iso"), b"image").unwrap();
        fs::write(source.join("template.tar.zst"), b"template").unwrap();
        let open = || File::open(&source.0).map_err(error);
        let saved = capture(&mut repo, snapshot(), open).unwrap();
        assert_eq!(saved.files.len(), 2);
        assert_eq!(saved.meta["read_bytes"], 13);
        let mut bytes = Vec::new();
        repo.restore_file(saved.file("iso/os.iso").unwrap(), &mut bytes)
            .unwrap();
        assert_eq!(bytes, b"image");
        fs::write(source.join("iso/os.iso"), b"replacement").unwrap();
        assert!(capture(&mut repo, snapshot(), open).is_err());
        assert_eq!(repo.load_snapshot(&saved.name()).unwrap(), saved);
    }

    #[test]
    fn corrupt_reused_data_never_publishes_a_new_cephfs_map() {
        use std::os::unix::fs::FileExt;
        let t = TempDir::new("cephfs-reuse");
        let mut repo = small_repo(&t);
        let src = TempDir::new("cephfs-snapshot");
        fs::write(src.join("os.iso"), b"image").unwrap();
        let open = || File::open(&src.0).map_err(error);
        let first = capture(&mut repo, snapshot(), open).unwrap();
        let loc = repo.index[&first.files[0].chunks[0].0];
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&repo.packs[loc.pack].path)
            .unwrap();
        let mut byte = [0];
        file.read_exact_at(&mut byte, loc.offset).unwrap();
        file.write_all_at(&[byte[0] ^ 1], loc.offset).unwrap();
        let mut next = snapshot();
        next.run = "20261212-130000".into();
        assert!(capture(&mut repo, next.clone(), open).is_err());
        assert_eq!(repo.list_snapshots().unwrap(), [first.name()]);
        file.write_all_at(&byte, loc.offset).unwrap();
        capture(&mut repo, next, open).unwrap();
    }

    #[test]
    fn rejects_mutation_before_commit() {
        let t = TempDir::new("cephfs-change");
        let mut repo = small_repo(&t);
        let source = TempDir::new("cephfs-mutating");
        fs::write(source.join("os.iso"), b"image").unwrap();
        let seen = Cell::new(false);
        let result = capture(&mut repo, snapshot(), || {
            if seen.replace(true) {
                fs::write(source.join("os.iso"), b"replacement").unwrap();
            }
            File::open(&source.0).map_err(error)
        });
        assert_eq!(result.unwrap_err(), CHANGED);
        assert!(repo.list_snapshots().unwrap().is_empty());
    }

    #[test]
    fn rejects_ordinary_mounts_links_unsafe_paths_and_special_files() {
        assert!(split(Path::new("/mnt/ceph/.snap/nightly/iso")).is_ok());
        for bad in [
            "relative/.snap/s",
            "/mnt/ceph",
            "/mnt/.snap/",
            "/mnt/.snap/s/../live",
            "/mnt/.snap/s/.snap/x",
        ] {
            assert!(split(Path::new(bad)).is_err());
        }
        let t = TempDir::new("cephfs-mount");
        let fake = t.join(".snap/nightly");
        fs::create_dir_all(&fake).unwrap();
        assert!(snapshot_root(&fake).is_err());
        let source = File::open(&fake).unwrap();
        let link = fake.join("alias");
        symlink(&t.0, &link).unwrap();
        assert!(inventory(&source).is_err());
        fs::remove_file(link).unwrap();
        let _listener = UnixListener::bind(Path::new(&descriptor(&source)).join("socket")).unwrap();
        assert!(inventory(&source).is_err());
    }
}
