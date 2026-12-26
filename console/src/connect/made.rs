//! What Airgap makes on a system it connects, written down before it is made.
//!
//! The record is in the connection's own folder and outlives a step that fails, an action that
//! is killed and a removal that could not reach the system. Connecting the same system again
//! takes the same id, so everything made there has the same names: it is replaced or taken off,
//! and nothing is left behind under a name that nobody knows.
use super::{Res, SystemKind, registry::Enrolled};
use crate::operation_lock::OperationLock;
use crate::sources::connected;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const FILE: &str = "made.json";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Made {
    pub kind: SystemKind,
    pub address: String,
    pub fingerprint: String,
    /// Airgap's own user and role, both named after the connection.
    #[serde(default)]
    pub account: bool,
    /// Tokens on a login that a person entered: `user@realm!token`.
    #[serde(default)]
    pub tokens: Vec<String>,
    /// The Proxmox nodes that may have Airgap's program, and the SSH name of each it answers by.
    #[serde(default)]
    pub nodes: BTreeMap<String, Option<String>>,
}

impl Made {
    pub fn new(kind: SystemKind, address: &str, fingerprint: &str) -> Self {
        Self {
            kind,
            address: address.into(),
            fingerprint: fingerprint.into(),
            account: false,
            tokens: vec![],
            nodes: BTreeMap::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.account && self.tokens.is_empty() && self.nodes.is_empty()
    }

    fn read(folder: &Path) -> Res<Option<Self>> {
        let path = folder.join(FILE);
        let unreadable = |e: String| format!("Cannot read {}: {e}", path.display());
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| unreadable(e.to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(unreadable(e.to_string())),
        }
    }

    pub fn save(&self, folder: &Path) -> Res<()> {
        let new = folder.join("made.new");
        let bytes = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        let _ = fs::remove_file(&new);
        private(&new, &bytes)
            .and_then(|()| fs::rename(&new, folder.join(FILE)))
            // What follows on the other side must not be the only trace of it.
            .and_then(|()| fs::File::open(folder)?.sync_all())
            .map_err(|e| format!("Cannot write down what Airgap makes there: {e}"))
    }
}

fn private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// The id of an earlier try at this system that left something there.
pub(super) fn earlier(
    listed: &Enrolled,
    kind: SystemKind,
    address: &str,
    fingerprint: &str,
) -> Option<String> {
    let systems = connected::folder("");
    earlier_in(&systems, listed, kind, address, fingerprint)
}

fn earlier_in(
    systems: &Path,
    listed: &Enrolled,
    kind: SystemKind,
    address: &str,
    fingerprint: &str,
) -> Option<String> {
    let mut found: Vec<_> = fs::read_dir(systems)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let id = entry.file_name().into_string().ok()?;
            let ours = id.starts_with("sys-") && crate::credentials::id_ok(&id);
            let made = Made::read(&entry.path()).ok()??;
            let same = made.kind == kind
                && (made.fingerprint == fingerprint || made.address.eq_ignore_ascii_case(address));
            (ours && same && !listed.sources.contains_key(&id)).then_some(id)
        })
        .collect();
    found.sort();
    found.into_iter().next()
}

/// The files of one connection. No other action works with them meanwhile. Unless it is kept,
/// they go again, all but the record of what is still on the other side.
pub(super) struct Folder {
    pub path: PathBuf,
    pub made: Made,
    pub keep: bool,
    _lock: OperationLock,
}

impl Folder {
    /// The folder of a connected system as it is. `made` counts if it has no record.
    pub fn open(path: PathBuf, made: Made) -> Res<Self> {
        let failed = |e: std::io::Error| format!("Cannot make {}: {e}", path.display());
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&path)
            .map_err(failed)?;
        let lock = OperationLock::of(fs::File::open(&path).map_err(failed)?);
        lock.try_lock().map_err(|_| {
            "Another action is working on this system now. Wait until it is done, then try again."
        })?;
        let made = Made::read(&path)?.unwrap_or(made);
        Ok(Self {
            path,
            made,
            keep: true,
            _lock: lock,
        })
    }

    /// An empty folder for a new connection. What an earlier try left stays on record.
    pub fn make(path: PathBuf, now: Made) -> Res<Self> {
        let mut folder = Self::open(path, now.clone())?;
        folder.keep = false;
        folder.clear()?;
        folder.note(|made| {
            made.address = now.address;
            made.fingerprint = now.fingerprint;
            // The key those names worked with is gone.
            made.nodes.values_mut().for_each(|alias| *alias = None);
        })?;
        Ok(folder)
    }

    /// Writes down a change of what is there. Call it before something is made, and after it is
    /// gone.
    pub fn note(&mut self, change: impl FnOnce(&mut Made)) -> Res<()> {
        change(&mut self.made);
        self.made.save(&self.path)
    }

    pub fn write(&self, name: &str, text: &str) -> Res<()> {
        private(&self.path.join(name), text.as_bytes())
            .map_err(|e| format!("Cannot save the settings of this system: {e}"))
    }

    /// Deletes everything but the record.
    pub fn clear(&self) -> Res<()> {
        let failed = |e: std::io::Error| format!("Cannot clear {}: {e}", self.path.display());
        for entry in fs::read_dir(&self.path).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            if entry.file_name() == FILE {
                continue;
            }
            if entry.file_type().map_err(failed)?.is_dir() {
                fs::remove_dir_all(entry.path()).map_err(failed)?;
            } else {
                fs::remove_file(entry.path()).map_err(failed)?;
            }
        }
        Ok(())
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        let _ = if self.made.is_empty() {
            fs::remove_dir_all(&self.path).map_err(|e| e.to_string())
        } else {
            self.clear()
        };
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::testdir::TempDir;
    use std::os::unix::fs::MetadataExt;

    pub fn made() -> Made {
        Made::new(SystemKind::Proxmox, "pve.example", &"0a".repeat(32))
    }

    fn names(path: &Path) -> Vec<String> {
        let mut all: Vec<_> = fs::read_dir(path)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        all.sort();
        all
    }

    #[test]
    fn a_folder_goes_again_unless_it_is_kept() {
        let base = TempDir::new("made-folder");
        let path = base.join("systems/sys-1a2b3c4d");
        let folder = Folder::make(path.clone(), made()).unwrap();
        folder.write("certificate.pem", "x").unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().mode() & 0o777;
        assert_eq!(mode(&path), 0o700);
        assert_eq!(mode(&path.join("certificate.pem")), 0o600);
        assert_eq!(mode(&path.join(FILE)), 0o600);
        drop(folder);
        assert!(!path.exists());
        let mut folder = Folder::make(path.clone(), made()).unwrap();
        folder.keep = true;
        drop(folder);
        assert!(path.exists());
    }

    #[test]
    fn what_is_still_there_outlives_a_failure_and_nothing_else_does() {
        let base = TempDir::new("made-record");
        let path = base.join("sys-1a2b3c4d");
        let mut folder = Folder::make(path.clone(), made()).unwrap();
        folder.write("key", "x").unwrap();
        folder
            .note(|m| {
                m.account = true;
                m.nodes.insert("pve1".into(), Some("sys-1a2b3c4d.0".into()));
            })
            .unwrap();
        // On disk before anything is made, for an action that is killed.
        assert!(Made::read(&path).unwrap().unwrap().account);
        drop(folder);
        assert_eq!(names(&path), [FILE]);
        let mut again = made();
        again.address = "192.0.2.1".into();
        let mut folder = Folder::make(path.clone(), again).unwrap();
        assert!(folder.made.account);
        assert_eq!(folder.made.address, "192.0.2.1");
        assert_eq!(folder.made.nodes["pve1"], None);
        folder
            .note(|m| {
                m.account = false;
                m.nodes.clear();
            })
            .unwrap();
        drop(folder);
        assert!(!path.exists());
    }

    #[test]
    fn a_second_try_finds_the_first_and_never_a_connected_system() {
        let base = TempDir::new("made-earlier");
        let id = "sys-1a2b3c4d";
        let mut folder = Folder::make(base.join(id), made()).unwrap();
        folder.note(|m| m.account = true).unwrap();
        drop(folder);
        let mut listed = Enrolled::default();
        let other = "0b".repeat(32);
        let find = |listed: &Enrolled, kind, address: &str, print: &str| {
            earlier_in(&base, listed, kind, address, print)
        };
        let pve = SystemKind::Proxmox;
        let same = made().fingerprint;
        assert_eq!(
            find(&listed, pve, "PVE.example", &other).as_deref(),
            Some(id)
        );
        assert_eq!(find(&listed, pve, "192.0.2.9", &same).as_deref(), Some(id));
        assert_eq!(find(&listed, pve, "192.0.2.9", &other), None);
        assert_eq!(find(&listed, SystemKind::Esxi, "pve.example", &same), None);
        listed.sources.insert(
            id.into(),
            super::super::registry::System {
                name: "Lab".into(),
                fingerprint: same.clone(),
                profile: serde_json::Value::Null,
            },
        );
        assert_eq!(find(&listed, pve, "pve.example", &same), None);
    }

    #[test]
    fn a_record_that_cannot_be_read_is_not_taken_for_an_empty_one() {
        let base = TempDir::new("made-broken");
        let path = base.join("sys-1a2b3c4d");
        fs::create_dir(&path).unwrap();
        fs::write(path.join(FILE), "{").unwrap();
        assert!(Folder::make(path.clone(), made()).is_err());
        assert_eq!(names(&path), [FILE]);
    }

    #[test]
    fn two_actions_never_share_a_folder() {
        let base = TempDir::new("made-lock");
        let path = base.join("sys-1a2b3c4d");
        let mut first = Folder::make(path.clone(), made()).unwrap();
        // It stays then, and a second try locks the same folder.
        first.note(|m| m.account = true).unwrap();
        let e = Folder::make(path.clone(), made()).err().unwrap();
        assert!(e.contains("Another action"), "{e}");
        assert!(path.join(FILE).exists());
        let child = first._lock.inherited_descriptor();
        drop(first);
        assert!(Folder::make(path, made()).is_ok());
        drop(child);
    }
}
