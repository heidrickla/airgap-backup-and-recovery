//! Every store folder has an id of its own, and so has every disk or share that is added beside
//! the first one. The same share reached under another name shows the same ids, and a real second
//! copy of a store shows another one.

use super::{checked_file, io_error, is_hex, random_name};
use crate::{repository::Pinned, store::publish_new, util::Res};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{ErrorKind, Read},
    path::Path,
};

pub(super) const FILE: &str = ".airgap-instance";
/// The folders that hold stores, on a disk or share of its own. The last one is where a share
/// has them whose top folder others can change, seen from that top folder.
const HOMES: [&[&str]; 3] = [
    &["airgap-store"],
    &["airgap-store.primary"],
    &["airgap", "airgap-store"],
];

fn read(root: &Path) -> Res<Option<String>> {
    let path = root.join(FILE);
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error(e)),
        Ok(_) => {}
    }
    let mut id = String::new();
    checked_file(&path)?
        .take(33)
        .read_to_string(&mut id)
        .map_err(io_error)?;
    if is_hex(&id, 32) {
        Ok(Some(id))
    } else {
        Err(format!(
            "{} is damaged. Delete that file, then try again",
            path.display()
        ))
    }
}

/// The id of a store, given to it now if it has none. A store gets one only when a second place
/// comes into use, so a server with one place keeps its files as they were.
pub(super) fn ensure(root: &Path) -> Res<String> {
    give(root, &root.join("tmp"))
}

/// Gives a disk or share its id when it is added. It holds no store yet, so two names for one
/// empty share would look like two places otherwise.
pub(super) fn enroll(mount: &Pinned) -> Res<()> {
    let root = mount.io_path();
    give(&root, &root).map(|_| ())
}

fn give(root: &Path, tmp: &Path) -> Res<String> {
    if let Some(id) = read(root)? {
        return Ok(id);
    }
    let dir = File::open(root).map_err(io_error)?;
    let tmp = File::open(tmp).map_err(io_error)?;
    let published = publish_new(&tmp, &dir, FILE, random_name().as_bytes());
    // Whoever was first counts.
    match read(root)? {
        Some(id) => Ok(id),
        None => Err(published
            .err()
            .unwrap_or_else(|| "the id of the storage was not saved".into())),
    }
}

pub(super) fn is(root: &Pinned, id: &str) -> bool {
    read(&root.io_path()).is_ok_and(|found| found.as_deref() == Some(id))
}

/// The ids of a disk or share and of all stores on it.
fn all(mount: &Pinned) -> Res<BTreeSet<String>> {
    let mut found = BTreeSet::new();
    for place in ["", "airgap"] {
        let folder = mount.io_path().join(place);
        if fs::symlink_metadata(&folder).is_ok_and(|m| m.is_dir() || place.is_empty()) {
            found.extend(read(&folder)?);
        }
    }
    for home in HOMES {
        let mut base = mount.io_path();
        base.extend(home);
        // A store of the first version is this folder itself.
        if !fs::symlink_metadata(&base).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        found.extend(read(&base)?);
        for entry in fs::read_dir(&base).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            if entry.file_name().to_str().is_some_and(|n| is_hex(n, 32)) {
                found.extend(read(&entry.path())?);
            }
        }
    }
    Ok(found)
}

/// Refuses a disk or share that is another way to storage in use: what is lost there is lost in
/// both places.
pub(super) fn distinct(
    name: &str,
    mount: &Pinned,
    working: &[String],
    others: &[(String, Pinned)],
) -> Res<()> {
    let here = all(mount)?;
    let same = |other: &str| {
        Err(format!(
            "{name} is the same storage as {other}, or an exact copy of it, so it would not be a second place for your backups. Choose another disk or share."
        ))
    };
    if working.iter().any(|id| here.contains(id)) {
        return same("the place where backups are written first");
    }
    for (other, mount) in others {
        if !here.is_disjoint(&all(mount)?) {
            return same(other);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{repository::pin_test, testdir::TempDir};

    fn store(place: &TempDir, home: &str, name: &str) -> std::path::PathBuf {
        let root = place.join(home).join(name);
        fs::create_dir_all(root.join("tmp")).unwrap();
        root
    }

    #[test]
    fn a_store_keeps_the_id_it_was_given() {
        let place = TempDir::new("instance-id");
        let root = store(&place, "airgap-store", &"a".repeat(32));
        assert_eq!(read(&root).unwrap(), None);
        let id = ensure(&root).unwrap();
        assert!(is_hex(&id, 32));
        assert_eq!(ensure(&root).unwrap(), id);
        assert_eq!(fs::read_dir(root.join("tmp")).unwrap().count(), 0);
        fs::write(root.join(FILE), "").unwrap();
        assert!(ensure(&root).unwrap_err().contains("damaged"));
    }

    #[test]
    fn two_names_for_one_empty_share_are_one_place() {
        let (share, other) = (
            TempDir::new("instance-share"),
            TempDir::new("instance-other"),
        );
        let place = |dir: &Path| pin_test(dir).unwrap();
        fs::create_dir(share.join("airgap")).unwrap();
        for dir in [&*share, &share.join("airgap"), &*other] {
            enroll(&place(dir)).unwrap();
        }
        let refused = |here: &Path, there: &Path| {
            let others = [("Attic".to_string(), place(there))];
            distinct("Office", &place(here), &[], &others).is_err()
        };
        assert!(refused(&share, &share));
        // One name can lead to the folder of its own that an open share gets.
        assert!(refused(&share.join("airgap"), &share));
        assert!(refused(&share, &share.join("airgap")));
        assert!(!refused(&other, &share) && !refused(&share, &other));
        // It stays the same place when it is added again.
        let id = read(&share).unwrap();
        enroll(&place(&share)).unwrap();
        assert_eq!(read(&share).unwrap(), id);
        assert_eq!(fs::read_dir(&*other).unwrap().count(), 1);
    }

    #[test]
    fn one_folder_under_two_names_is_one_place() {
        let name = "a".repeat(32);
        let first = TempDir::new("instance-first");
        let id = ensure(&store(&first, "airgap-store", &name)).unwrap();
        let place = |dir: &TempDir| pin_test(dir).unwrap();
        let working = [id.clone()];

        let same = distinct("Office", &place(&first), &working, &[]).unwrap_err();
        assert!(
            same.contains("Office is the same storage as the place"),
            "{same}"
        );
        // A cloned disk, and a share whose own folder is seen from its top.
        for home in [
            "airgap-store",
            "airgap-store.primary",
            "airgap/airgap-store",
        ] {
            let clone = TempDir::new("instance-clone");
            let root = store(&clone, home, &name);
            fs::copy(
                first.join("airgap-store").join(&name).join(FILE),
                root.join(FILE),
            )
            .unwrap();
            assert!(
                distinct("Office", &place(&clone), &working, &[]).is_err(),
                "{home}"
            );
            let others = [("Attic".to_string(), place(&clone))];
            let same = distinct("Office", &place(&first), &[], &others).unwrap_err();
            assert!(same.contains("same storage as Attic"), "{same}");
        }
        // The first version kept the store in the folder itself.
        let old = TempDir::new("instance-old");
        fs::create_dir_all(old.join("airgap-store/tmp")).unwrap();
        let old_id = ensure(&old.join("airgap-store")).unwrap();
        assert!(distinct("Office", &place(&old), &[old_id], &[]).is_err());

        // Two real copies of one store share its name and settings, not the id.
        let copy = TempDir::new("instance-copy");
        assert_ne!(ensure(&store(&copy, "airgap-store", &name)).unwrap(), id);
        let others = [("Attic".to_string(), place(&first))];
        distinct("Office", &place(&copy), &working, &others).unwrap();
        distinct(
            "Office",
            &place(&TempDir::new("instance-empty")),
            &working,
            &others,
        )
        .unwrap();
    }
}
