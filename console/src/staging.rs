//! The folders where root prepares restores, native bundles and downloads.

use crate::{
    inventory::mount_below, operation_lock::OperationLock, sys, validate::id_ok,
    workspace::Workspace,
};
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, ErrorKind},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

type Res<T> = Result<T, String>;

/// Whoever prepares files in the restore folder holds this lock there until they are gone or
/// finished. It ends with the process, also when the power fails.
pub(crate) const LOCK: &str = ".media.lock";
const NATIVE: &str = "native-";
const ENGINE: &str = "engine-";
const ABANDONED: &str = ".abandoned-";

/// The workspace with its storage connected and a restore folder that nobody else can read.
pub(crate) fn open() -> Res<Workspace> {
    crate::reconnect::store()?;
    let place = Workspace::ready()?;
    prepare(&place)?;
    check_root(&place.restore(), place.closed)?;
    Ok(place)
}

/// The same for copies of archives, which can also go to a plain folder at the standard path.
pub(crate) fn open_plain() -> Res<Workspace> {
    crate::reconnect::store()?;
    let place = Workspace::in_place()?;
    if !place.is_standard() {
        prepare(&place)?;
        check_root(&place.restore(), place.closed)?;
    }
    Ok(place)
}

/// The inventory makes the restore folder on the standard backup disk.
fn prepare(place: &Workspace) -> Res<()> {
    if place.is_standard() {
        return Ok(());
    }
    let restore = place.restore();
    let path = restore
        .to_str()
        .ok_or("The restore folder has no usable name.")?;
    sys::ensure_dir(path, 0o700, 0, Some(0))
}

/// `closed` holds the permission bits that the folder may not have.
pub(crate) fn check_root(root: &Path, closed: u32) -> Res<()> {
    let metadata =
        fs::symlink_metadata(root).map_err(|error| format!("recovery staging: {error}"))?;
    if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & closed != 0 {
        return Err("recovery staging root must be a private root-owned directory".into());
    }
    protected_above(root)
}

/// Fails when somebody besides root could swap a folder on the way to `path`. Restores refuse
/// to work below such a folder.
pub(crate) fn protected_above(path: &Path) -> Res<()> {
    for parent in path.ancestors().skip(1) {
        let metadata = fs::symlink_metadata(parent)
            .map_err(|error| format!("recovery staging parent: {error}"))?;
        if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            return Err(format!(
                "Restores need {}, but another account owns it or may write to it. Make root its owner and let nobody else write to it, then try again.",
                parent.display()
            ));
        }
    }
    Ok(())
}

/// What a use of the workspace may fill, once `keep` bytes stay free there.
pub(crate) fn room(place: &Workspace, keep: u64) -> Res<u64> {
    let path = place.restore();
    let (_, free) = path
        .to_str()
        .and_then(sys::df)
        .ok_or("cannot read free space on the backup disk")?;
    Ok(free.saturating_sub(place.reserve()?.max(keep)))
}

/// The folder of one native run, from random hexadecimal digits.
pub(crate) fn native_folder(random: &str) -> String {
    format!("{NATIVE}{}", &random[..24])
}

fn is_native(name: &str) -> bool {
    name.strip_prefix(NATIVE).is_some_and(|id| {
        id.len() == 24
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// The folder in which the engine prepares files for one action.
pub(crate) fn engine_folder(action: &str) -> String {
    format!("{ENGINE}{action}")
}

fn is_engine(name: &str) -> bool {
    name.strip_prefix(ENGINE).is_some_and(id_ok)
}

/// What a run leaves behind when it is cut off. A restored file that is complete is in `files`,
/// and stays when only its publication failed: the message of that action names it.
fn cut_off(path: &Path, name: &str) -> bool {
    is_native(name)
        || is_engine(name)
            && match fs::read_dir(path.join("files")) {
                Ok(mut files) => files.next().is_none(),
                Err(e) => e.kind() == ErrorKind::NotFound,
            }
}

fn is_abandoned(_: &Path, name: &str) -> bool {
    name.strip_prefix(ABANDONED)
        .is_some_and(|name| is_native(name) || is_engine(name))
}

fn folders(root: &Path, wanted: fn(&Path, &str) -> bool) -> Res<Vec<PathBuf>> {
    let failed = |e| {
        format!(
            "Cannot look for unfinished backups in {}: {e}",
            root.display()
        )
    };
    let owner = fs::symlink_metadata(root).map_err(failed)?;
    let mounts = fs::read_to_string("/proc/self/mountinfo").map_err(failed)?;
    let mut found = Vec::new();
    for entry in fs::read_dir(root).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        if entry
            .metadata()
            .is_ok_and(|m| m.is_dir() && (m.uid(), m.dev()) == (owner.uid(), owner.dev()))
            && !mount_below(&mounts, &entry.path())
            && (entry.file_name().to_str()).is_some_and(|name| wanted(&entry.path(), name))
        {
            found.push(entry.path());
        }
    }
    Ok(found)
}

/// Removes the native bundles and unfinished restores of runs that were cut off. They are not
/// encrypted. Every run holds the lock as long as it works in its folder, so whoever holds it now
/// finds only folders without an owner.
pub(crate) fn clear_abandoned(root: &Path, _lock: &File) -> Res<()> {
    set_aside(root)?;
    remove_set_aside(root)
}

/// A large file can take a while to remove, and the lock would refuse other work meanwhile.
fn set_aside(root: &Path) -> Res<()> {
    for path in folders(root, cut_off)? {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        fs::rename(&path, root.join(format!("{ABANDONED}{name}"))).map_err(|e| {
            format!(
                "Cannot remove the unfinished backup {}: {e}",
                path.display()
            )
        })?;
    }
    Ok(())
}

fn remove_set_aside(root: &Path) -> Res<()> {
    for path in folders(root, is_abandoned)? {
        match fs::remove_dir_all(&path) {
            // Another pass was faster.
            Err(e) if e.kind() != ErrorKind::NotFound => {
                return Err(format!(
                    "Cannot remove the unfinished backup {}: {e}",
                    path.display()
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

/// The same when nobody asked for a backup. Leaves everything alone while a run is busy.
pub(crate) fn sweep() -> Res<()> {
    let Ok(place) = Workspace::ready() else {
        return Ok(());
    };
    let root = place.restore();
    if check_root(&root, place.closed).is_err() {
        return Ok(());
    }
    sweep_at(&root)
}

fn sweep_at(root: &Path) -> Res<()> {
    if !folders(root, cut_off)?.is_empty() {
        let lock = open_lock(root)?;
        match lock.try_lock() {
            Ok(()) => set_aside(root)?,
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(no_lock(e)),
        }
    }
    remove_set_aside(root)
}

fn no_lock(e: io::Error) -> String {
    format!("Cannot open the backup disk staging lock: {e}")
}

fn open_lock(root: &Path) -> Res<OperationLock> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join(LOCK))
        .map(OperationLock::of)
        .map_err(no_lock)
}

/// For the spool of a provider's host, where several requests can run at once: clears what
/// earlier ones left, then shares the lock. Keep it as long as the request runs.
pub(crate) fn enter_spool(root: &Path) -> Res<OperationLock> {
    // A folder that cannot go is no reason to refuse this request.
    if let Err(e) = sweep_at(root) {
        eprintln!("airgap native: {e}");
    }
    let lock = open_lock(root)?;
    // Another request that clears the spool holds the lock for a moment.
    for _ in 0..20 {
        match lock.try_lock_shared() {
            Ok(()) => return Ok(lock),
            Err(TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(TryLockError::Error(e)) => return Err(no_lock(e)),
        }
    }
    // Only a run of this server's own Console holds it longer, when both use the same folder. As
    // long as it does, nobody can clear anything.
    Ok(lock)
}

#[cfg(test)]
#[path = "staging_tests.rs"]
mod tests;
