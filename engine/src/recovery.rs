//! Read-only recovery from already published cloud stages.

use crate::operation_lock::OperationLock;
use crate::store::{
    Repo,
    crypto::{load_key, random, to_hex},
    snapshot::{FileEntry, Snapshot, split_name},
};
use crate::util::Res;
use crate::workspace::Workspace;
use serde_json::{Value, json};
use std::ffi::{CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::os::fd::AsRawFd;
use std::os::unix::{
    ffi::OsStrExt,
    fs::{MetadataExt, OpenOptionsExt},
};
use std::path::{Component, Path, PathBuf};

const PAGE: usize = 50;
const MEMBER_NAME_MAX: usize = 4096;

pub fn run(args: &[&str]) -> Res<Value> {
    match args {
        ["list", id, offset] => {
            let offset = number(offset)?;
            with_stage(&Workspace::current()?, id, Repo::open_manifests, |repo| {
                list(repo, offset)
            })
        }
        ["files", id, name, offset] => {
            let offset = number(offset)?;
            with_stage(&Workspace::current()?, id, Repo::open_manifests, |repo| {
                let snapshot = snapshot(repo, name)?;
                let files = snapshot
                    .files
                    .iter()
                    .enumerate()
                    .skip(offset)
                    .take(PAGE)
                    .map(|(index, file)| {
                        check_name(&file.name)?;
                        Ok(json!({"index":index,"name":file.name,"bytes":file.size}))
                    })
                    .collect::<Res<Vec<_>>>()?;
                Ok(json!({"total":snapshot.files.len(),"files":files}))
            })
        }
        ["verify", id, name] => with_stage(&Workspace::current()?, id, Repo::open, |repo| {
            let snapshot = snapshot(repo, name)?;
            let mut bytes = 0u64;
            for file in &snapshot.files {
                check_name(&file.name)?;
                let result =
                    crate::backup::restore_checked(repo, &snapshot, file, &mut io::sink())?;
                bytes = bytes
                    .checked_add(result.bytes)
                    .ok_or("Recovery size overflow")?;
            }
            Ok(json!({"snapshot":name,"verified":true,"files":snapshot.files.len(),"bytes":bytes}))
        }),
        ["restore", id, name, index, dest] => {
            let index = number(index)?;
            with_stage(&Workspace::current()?, id, Repo::open, |repo| {
                restore(repo, &snapshot(repo, name)?, index, Path::new(dest))
            })
        }
        _ => Err("Invalid recovery command or arguments".into()),
    }
}

fn valid_stage(id: &str) -> bool {
    let b = id.as_bytes();
    b.len() == 22
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[8] == b'T'
        && b[9..15].iter().all(u8::is_ascii_digit)
        && b[15] == b'-'
        && b[16..]
            .iter()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
}

fn number(arg: &str) -> Res<usize> {
    if arg.is_empty() || !arg.bytes().all(|b| b.is_ascii_digit()) {
        return Err("Expected a nonnegative recovery index or offset".into());
    }
    arg.parse()
        .map_err(|_| "Recovery index or offset is outside its range".into())
}

fn directory(path: &Path, mask: u32) -> Res<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| format!("Cannot open recovery directory: {e}"))?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if metadata.uid() != 0 || metadata.mode() & mask != 0 {
        return Err("Recovery directories must be owned and protected by root".into());
    }
    Ok(file)
}

pub(crate) fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

// Open from a trusted parent one component at a time, rejecting symlinks and other writers.
pub(crate) fn trusted_path(path: &Path) -> Res<File> {
    let mut components = path.components();
    if components.next() != Some(Component::RootDir) {
        return Err("An absolute recovery path is required".into());
    }
    let mut parent = directory(Path::new("/"), 0o022)?;
    for component in components {
        let Component::Normal(name) = component else {
            return Err("A plain recovery path is required".into());
        };
        parent = directory(&fd_path(&parent).join(name), 0o022)?;
    }
    Ok(parent)
}

fn with_stage<T>(
    place: &Workspace,
    id: &str,
    open: impl FnOnce(&Path, &[u8; 32]) -> Res<Repo>,
    f: impl FnOnce(&Repo) -> Res<T>,
) -> Res<T> {
    if !valid_stage(id) {
        return Err("Invalid archive stage ID".into());
    }
    let base = trusted_path(&place.restore())?;
    if base.metadata().map_err(|e| e.to_string())?.mode() & place.closed != 0 {
        return Err("The archive stage parent must be private".into());
    }
    let stage = OperationLock::of(directory(&fd_path(&base).join(id), place.closed)?);
    stage
        .lock_shared()
        .map_err(|e| format!("Cannot lock archive stage: {e}"))?;
    let root = fd_path(&stage);
    // The private stage root gates its children. Older B2 stages used the
    // caller's umask for these two directories.
    directory(&root.join("snapshots"), 0)?;
    directory(&root.join("packs"), 0)?;
    if !fs::symlink_metadata(root.join("config.json"))
        .is_ok_and(|m| m.is_file() && m.uid() == 0 && m.mode() & 0o022 == 0)
    {
        return Err("The archived repository configuration is missing or untrusted".into());
    }
    let key = load_key(Path::new(crate::paths::STORE_KEY))?;
    let repo = open(&root, &key)?;
    f(&repo)
}

fn snapshot(repo: &Repo, name: &str) -> Res<Snapshot> {
    if split_name(name).is_none() {
        return Err("Invalid archived snapshot name".into());
    }
    // The stage is private and held under a shared lock. Refuse an unexpected link or device
    // before invoking the normal authenticated manifest reader.
    if !fs::symlink_metadata(repo.root.join("snapshots").join(format!("{name}.snap")))
        .is_ok_and(|m| m.is_file() && m.uid() == 0 && m.mode() & 0o022 == 0)
    {
        return Err("Archived snapshot is missing or untrusted".into());
    }
    let snapshot = repo.load_snapshot(name)?;
    if snapshot.name() != name {
        return Err("Archived snapshot identity differs from its authenticated name".into());
    }
    Ok(snapshot)
}

fn list(repo: &Repo, offset: usize) -> Res<Value> {
    let names = repo.list_snapshots()?;
    let points = names
        .iter()
        .rev()
        .skip(offset)
        .take(PAGE)
        .map(|name| {
            let snapshot = snapshot(repo, name)?;
            let bytes = snapshot.files.iter().try_fold(0u64, |n, file| {
                n.checked_add(file.size).ok_or("Recovery size overflow")
            })?;
            Ok(json!({"snapshot":name,"bytes":bytes,"files":snapshot.files.len()}))
        })
        .collect::<Res<Vec<_>>>()?;
    Ok(json!({"total":names.len(),"points":points}))
}

fn check_name(name: &str) -> Res<()> {
    if name.is_empty() || name.len() > MEMBER_NAME_MAX || name.as_bytes().contains(&0) {
        return Err("Invalid archived member name".into());
    }
    Ok(())
}

pub(crate) fn restore_local(
    repo: &Repo,
    snapshot: &Snapshot,
    file: &FileEntry,
    dest: &Path,
) -> Res<u64> {
    // Local CLI paths may be relative and outside the managed recovery tree.
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(parent)
        .map_err(|e| format!("open restore directory {}: {e}", parent.display()))?;
    publish(repo, snapshot, file, dest, &dir).map(|result| result.bytes)
}

fn restore(repo: &Repo, snapshot: &Snapshot, index: usize, dest: &Path) -> Res<Value> {
    let file = snapshot
        .files
        .get(index)
        .ok_or("No archived member at that index")?;
    check_name(&file.name)?;
    if dest.starts_with(Workspace::current()?.restore()) {
        return Err("Restore output must be outside the archive staging directory".into());
    }
    let parent_fd = trusted_path(dest.parent().ok_or("A restore directory is required")?)?;
    let checked = publish(repo, snapshot, file, dest, &parent_fd)?;
    Ok(json!({"bytes":checked.bytes,"name":checked.file}))
}

fn publish(
    repo: &Repo,
    snapshot: &Snapshot,
    file: &FileEntry,
    dest: &Path,
    parent_fd: &File,
) -> Res<crate::backup::Checked> {
    let leaf = dest
        .file_name()
        .ok_or("A new restore filename is required")?;
    let parent = fd_path(parent_fd);
    let target = parent.join(leaf);
    if !matches!(fs::symlink_metadata(&target), Err(e) if e.kind() == io::ErrorKind::NotFound) {
        return Err("The recovery output path already exists or is unavailable".into());
    }
    crate::space::require(
        "recovery output filesystem",
        crate::space::free_bytes(&parent)?,
        file.size,
        0,
    )?;
    let managed = Workspace::current().is_ok_and(|w| dest.parent() == Some(&w.downloads()));
    let (out, temp) = temporary_output(&parent, managed)
        .map_err(|e| format!("Cannot prepare recovery output: {e}"))?;
    let result: Res<_> = (|| {
        let mut writer = BufWriter::with_capacity(8 << 20, &out);
        let checked = crate::backup::restore_checked(repo, snapshot, file, &mut writer)?;
        writer
            .flush()
            .and_then(|()| out.sync_all())
            .map_err(|e| e.to_string())?;
        if let Some(temp) = &temp {
            let staged = temp.file_name().ok_or("Missing staged restore filename")?;
            crate::store::rename_new(parent_fd, Path::new(staged), parent_fd, Path::new(leaf))
                .map_err(|e| format!("Cannot publish new recovery output: {e}"))?;
        } else {
            link_anonymous(&out, parent_fd, leaf)
                .map_err(|e| format!("Cannot publish new recovery output: {e}"))?;
            parent_fd
                .sync_all()
                .map_err(|e| format!("Cannot sync recovery directory: {e}"))?;
        }
        Ok(checked)
    })();
    if let (Some(temp), Err(error)) = (temp, &result)
        && let Err(e) = fs::remove_file(temp)
        && e.kind() != io::ErrorKind::NotFound
    {
        return Err(format!(
            "{error}. Cannot remove temporary recovery output: {e}"
        ));
    }
    result
}

/// A private file for a restore or a streamed backup index. Some filesystems
/// (including older overlay mounts) require creating a unique name first.
fn temporary_output(parent: &Path, try_unnamed: bool) -> io::Result<(File, Option<PathBuf>)> {
    if try_unnamed {
        match OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_TMPFILE)
            .mode(0o600)
            .open(parent)
        {
            Ok(file) => return Ok((file, None)),
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::EOPNOTSUPP | libc::EISDIR | libc::EINVAL | libc::ENOSYS)
                ) => {}
            Err(error) => return Err(error),
        }
    }
    let temp = parent.join(format!(
        ".airgap-recovery-{}.partial",
        to_hex(&random::<16>())
    ));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    Ok((file, Some(temp)))
}

/// Keep the same directory open through creation and unlink. No index bytes
/// may be written until the file is nameless, even on the fallback path.
pub(crate) fn index_file(parent: &Path) -> io::Result<File> {
    let dir = File::open(parent)?;
    let (file, name) = temporary_output(&fd_path(&dir), true)?;
    unlink_index(file, name)
}

fn unlink_index(file: File, name: Option<PathBuf>) -> io::Result<File> {
    if let Some(name) = name {
        fs::remove_file(name)?;
        if file.metadata()?.nlink() != 0 {
            return Err(io::Error::other("working file still has a name"));
        }
    }
    Ok(file)
}

fn link_anonymous(file: &File, parent: &File, leaf: &OsStr) -> io::Result<()> {
    let from = CString::new(fd_path(file).as_os_str().as_bytes())?;
    let to = CString::new(leaf.as_bytes())?;
    // The live descriptor supplies the source. linkat refuses an existing destination name.
    let result = unsafe {
        libc::linkat(
            libc::AT_FDCWD,
            from.as_ptr(),
            parent.as_raw_fd(),
            to.as_ptr(),
            libc::AT_SYMLINK_FOLLOW,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_restore_never_publishes_failed_or_partial_data_and_can_retry() {
        use crate::store::tests::{backup, small_repo};
        use crate::testdir::TempDir;
        use std::os::unix::fs::FileExt;

        let t = TempDir::new("restore-target");
        let mut repo = small_repo(&t);
        let bytes = crate::hash::pseudo_random(49, 513 * 1024);
        let mut point = backup(&mut repo, "vm", "20261214-080000", &[("disk", &bytes)]);
        let out = TempDir::new("restore-output");
        let dest = out.join("disk.raw");
        let file = &point.files[0];
        assert!(file.chunks.len() > 1);
        let loc = repo.index[&file.chunks.last().unwrap().0];
        let pack = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&repo.packs[loc.pack].path)
            .unwrap();
        let mut byte = [0];
        pack.read_exact_at(&mut byte, loc.offset).unwrap();
        pack.write_all_at(&[byte[0] ^ 1], loc.offset).unwrap();
        assert!(restore_local(&repo, &point, file, &dest).is_err());
        assert_eq!(fs::read_dir(&out.0).unwrap().count(), 0);
        pack.write_all_at(&byte, loc.offset).unwrap();
        point.meta["blake3"] = json!({"disk":"wrong"});
        assert!(
            restore_local(&repo, &point, file, &dest)
                .unwrap_err()
                .contains("BLAKE3")
        );
        assert_eq!(fs::read_dir(&out.0).unwrap().count(), 0);
        point.meta["blake3"]["disk"] = json!(blake3::hash(&bytes).to_hex().as_str());
        assert_eq!(
            restore_local(&repo, &point, file, &dest).unwrap(),
            bytes.len() as u64
        );
        assert_eq!(fs::read(&dest).unwrap(), bytes);
        fs::write(&dest, b"already here").unwrap();
        assert!(restore_local(&repo, &point, file, &dest).is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"already here");
    }

    #[test]
    fn index_fallback_is_private_and_unlinked_before_use() {
        use std::io::{Read, Seek};
        let root = crate::testdir::TempDir::new("index-fallback");
        let dir = File::open(&root).unwrap();
        let (file, named) = temporary_output(&fd_path(&dir), false).unwrap();
        assert!(named.as_ref().unwrap().is_file());
        assert_eq!(file.metadata().unwrap().mode() & 0o077, 0);
        let mut output = unlink_index(file, named).unwrap();
        assert_eq!(output.metadata().unwrap().nlink(), 0);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        output.write_all(b"index").unwrap();
        output.rewind().unwrap();
        let mut data = Vec::new();
        output.read_to_end(&mut data).unwrap();
        assert_eq!(data, b"index");

        let (file, named) = temporary_output(&fd_path(&dir), false).unwrap();
        fs::hard_link(named.as_ref().unwrap(), root.join("extra")).unwrap();
        assert!(unlink_index(file, named).is_err());
        assert_eq!(fs::metadata(root.join("extra")).unwrap().len(), 0);
    }

    #[test]
    fn anonymous_output_publishes_verified_bytes_without_replacement() {
        let root = crate::testdir::TempDir::new("anonymous-recovery");
        let directory = File::open(&root.0).unwrap();
        let (mut output, named) = temporary_output(&root.0, true).unwrap();
        if let Some(path) = named {
            // The legacy path is available on filesystems that lack O_TMPFILE.
            assert!(path.is_file());
            return;
        }
        output.write_all(b"verified").unwrap();
        output.sync_all().unwrap();
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 0);
        fs::write(root.join("collision"), b"existing").unwrap();
        assert!(link_anonymous(&output, &directory, OsStr::new("collision")).is_err());
        assert_eq!(fs::read(root.join("collision")).unwrap(), b"existing");
        link_anonymous(&output, &directory, OsStr::new("published")).unwrap();
        assert_eq!(fs::read(root.join("published")).unwrap(), b"verified");
    }
}
