//! Logins kept for systems and destinations that were connected in the Console, one file each:
//! `/etc/airgap/credentials.d/<id>`, root 0600 in a root 0700 directory, `NAME=value` per line.
//! A value is everything after the first `=`, taken as it is: no quoting, no shell.
//!
//! `creds.env` stays first. The Console reads its environment and the engine reads the file,
//! as before, and only a name neither sets is looked up here. With no directory every lookup
//! answers "not set". A damaged file stops only the names no other place sets: the backups
//! that do not need it keep running.
use crate::operation_lock::OperationLock;
use std::{
    collections::BTreeSet,
    fs::{self, DirBuilder, File, OpenOptions, Permissions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

pub const DIRECTORY: &str = "/etc/airgap/credentials.d";
const MAX_FILE: u64 = 64 * 1024;
const MAX_VALUE: usize = 8 * 1024;
/// Parts of a login a person may see. Redacting `root` or a bucket name would blank ordinary
/// words in the log of every job.
const PLAIN: [&str; 4] = ["_USERNAME", "_BUCKET", "_FQDN", "_ADDRESS"];

type Res<T> = Result<T, String>;

/// Whether `id` is one the Console generates: `sys-` or `dst-` and 8 hex digits. It is also a
/// file name, so nothing else is accepted.
pub fn id_ok(id: &str) -> bool {
    id.strip_prefix("sys-")
        .or_else(|| id.strip_prefix("dst-"))
        .is_some_and(|hex| {
            hex.len() == 8
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

/// The credential family of an id, `SYS_1A2B3C4D` for `sys-1a2b3c4d`: the value of a
/// connection's `credential`, and the start of its names (`SYS_1A2B3C4D_PASSWORD`).
pub fn family(id: &str) -> String {
    id.replace('-', "_").to_ascii_uppercase()
}

fn name_ok(name: &str) -> bool {
    name.len() <= 128
        && name.contains('_')
        && name.bytes().next().is_some_and(|b| b.is_ascii_uppercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// Whether a value fits on one line and in one file.
pub fn value_ok(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_VALUE && !value.chars().any(char::is_control)
}

struct Entry {
    id: String,
    name: String,
    value: String,
}

/// The stored logins as they were when read. No Debug: it would print the values.
#[derive(Default)]
pub struct Loaded {
    entries: Vec<Entry>,
    broken: Vec<String>,
}

impl Loaded {
    /// The value of `name`, or None when nothing sets it. An error when a damaged file might
    /// have set it, or when two files do.
    pub fn get(&self, name: &str) -> Res<Option<&str>> {
        let mut found = self.entries.iter().filter(|e| e.name == name);
        match (found.next(), found.next()) {
            (Some(entry), None) => Ok(Some(&entry.value)),
            (Some(a), Some(b)) => Err(format!(
                "{name} is saved for both {} and {}. Remove one of them.",
                a.id, b.id
            )),
            (None, _) => self.broken.first().map_or(Ok(None), |e| Err(e.clone())),
        }
    }

    pub fn names(&self) -> BTreeSet<&str> {
        self.entries.iter().map(|e| e.name.as_str()).collect()
    }

    /// The values to take out of any text a person can read.
    pub fn secrets(&self) -> impl Iterator<Item = &str> {
        self.entries
            .iter()
            .filter(|e| !PLAIN.iter().any(|suffix| e.name.ends_with(suffix)))
            .map(|e| e.value.as_str())
    }

    /// What is wrong with the files that could not be read. Never holds their contents.
    pub fn problems(&self) -> &[String] {
        &self.broken
    }
}

pub struct Store {
    directory: PathBuf,
    owner: u32,
}

impl Store {
    pub fn system() -> Self {
        #[cfg(test)]
        if let Some(path) = std::env::var_os("AIRGAP_CREDENTIALS_DIR") {
            return Self::at(path.into());
        }
        Self {
            directory: DIRECTORY.into(),
            owner: 0,
        }
    }

    /// A store in a test's own directory, owned by the test's user.
    #[cfg(test)]
    pub fn at(directory: PathBuf) -> Self {
        // SAFETY: geteuid takes no arguments and cannot fail.
        let owner = unsafe { libc::geteuid() };
        Self { directory, owner }
    }

    fn unsafe_directory(&self) -> String {
        format!(
            "Check {}. It must be a real directory that only root can open. sudo airgap-console setup repairs it.",
            self.directory.display()
        )
    }

    fn open_directory(&self) -> std::io::Result<Option<File>> {
        let directory = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&self.directory)
        {
            Ok(directory) => directory,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let m = directory.metadata()?;
        if m.uid() != self.owner || m.mode() & 0o077 != 0 {
            return Err(ErrorKind::PermissionDenied.into());
        }
        Ok(Some(directory))
    }

    /// Reads every file. The web process runs as its own user and cannot open the directory:
    /// for it, as for a server with nothing connected, there is nothing here.
    pub fn load(&self) -> Loaded {
        let mut loaded = Loaded::default();
        // SAFETY: geteuid takes no arguments and cannot fail.
        if unsafe { libc::geteuid() } != self.owner {
            return loaded;
        }
        let ids = match self.open_directory() {
            Ok(None) => return loaded,
            Ok(Some(_)) => self.ids(),
            Err(_) => Err(self.unsafe_directory()),
        };
        match ids {
            Ok(ids) => {
                for id in ids {
                    match self.read(&id) {
                        Ok(entries) => loaded.entries.extend(entries),
                        Err(e) => loaded.broken.push(e),
                    }
                }
            }
            Err(e) => loaded.broken.push(e),
        }
        loaded
    }

    fn ids(&self) -> Res<Vec<String>> {
        let mut ids: Vec<_> = fs::read_dir(&self.directory)
            .and_then(|entries| {
                entries
                    .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
                    .collect::<std::io::Result<Vec<_>>>()
            })
            .map_err(|e| format!("Cannot list {}: {e}", self.directory.display()))?;
        ids.retain(|id| id_ok(id));
        ids.sort();
        Ok(ids)
    }

    fn read(&self, id: &str) -> Res<Vec<Entry>> {
        let path = self.directory.join(id);
        let shown = path.display();
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .map_err(|e| format!("Cannot open {shown}: {e}"))?;
        let m = file
            .metadata()
            .map_err(|e| format!("Cannot inspect {shown}: {e}"))?;
        if !m.is_file()
            || m.uid() != self.owner
            || m.nlink() != 1
            || m.mode() & 0o077 != 0
            || m.len() > MAX_FILE
        {
            return Err(format!(
                "Check {shown}. It must be a small regular file that only root can read."
            ));
        }
        let mut text = String::new();
        Read::by_ref(&mut file)
            .take(MAX_FILE)
            .read_to_string(&mut text)
            .map_err(|_| format!("{shown} is not readable text."))?;
        let mut entries = Vec::new();
        for (i, line) in text.lines().enumerate() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            // The error names the line, never its text, which may be a value.
            let (name, value) = line
                .split_once('=')
                .filter(|(name, value)| name_ok(name) && value_ok(value))
                .ok_or_else(|| format!("{shown}: line {} is not NAME=value.", i + 1))?;
            entries.push(Entry {
                id: id.into(),
                name: name.into(),
                value: value.into(),
            });
        }
        Ok(entries)
    }

    /// Creates the directory where an upgrade found none, takes the writers' lock on it and
    /// clears what an interrupted write left. The lock lasts as long as the returned file.
    fn prepare(&self) -> Res<OperationLock> {
        match DirBuilder::new().mode(0o700).create(&self.directory) {
            Err(e) if e.kind() != ErrorKind::AlreadyExists => {
                return Err(format!("Cannot create {}: {e}", self.directory.display()));
            }
            _ => {}
        }
        let directory = self
            .open_directory()
            .ok()
            .flatten()
            .ok_or_else(|| self.unsafe_directory())?;
        let failed = |e: std::io::Error| format!("Cannot use {}: {e}", self.directory.display());
        let directory = OperationLock::of(directory);
        directory.lock().map_err(failed)?;
        for entry in fs::read_dir(&self.directory).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            let name = entry.file_name();
            if name
                .to_str()
                .is_some_and(|n| n.starts_with('.') && n.ends_with(".tmp"))
            {
                fs::remove_file(entry.path()).map_err(failed)?;
            }
        }
        Ok(directory)
    }

    /// Saves the login of `id`, replacing what was saved for it. Names use the id's `family`,
    /// or are ones the engine already asks for (`VCENTER_USERNAME`).
    pub fn write(&self, id: &str, values: &[(&str, &str)]) -> Res<()> {
        if !id_ok(id) || values.is_empty() {
            return Err("Cannot save a login without its system or destination.".into());
        }
        let mut names = BTreeSet::new();
        for (name, value) in values {
            if !name_ok(name) || !names.insert(*name) {
                return Err("Cannot save a login under an invalid name.".into());
            }
            if !value_ok(value) {
                return Err(format!(
                    "The value for {name} is empty, too long or contains a line break."
                ));
            }
        }
        let size: usize = values.iter().map(|(n, v)| n.len() + v.len() + 2).sum();
        if size as u64 > MAX_FILE {
            return Err("This login is too long to save.".into());
        }
        let directory = self.prepare()?;
        if let Some(entry) = self
            .load()
            .entries
            .iter()
            .find(|e| e.id != id && names.contains(e.name.as_str()))
        {
            return Err(format!("{} is already saved for {}.", entry.name, entry.id));
        }
        self.publish(id, values, || directory.sync_all())
    }

    fn publish(
        &self,
        id: &str,
        values: &[(&str, &str)],
        sync: impl FnOnce() -> std::io::Result<()>,
    ) -> Res<()> {
        let path = self.directory.join(id);
        let temp = self.directory.join(format!(".{id}.tmp"));
        let new = fs::symlink_metadata(&path).is_err();
        fill(&temp, values)
            .and_then(|()| fs::rename(&temp, &path))
            .and_then(|()| {
                // Whoever asked is told that nothing was saved, so nothing may stay.
                sync().inspect_err(|_| {
                    if new {
                        let _ = fs::remove_file(&path);
                    }
                })
            })
            .map_err(|e| {
                let _ = fs::remove_file(&temp);
                format!("Cannot save {}: {e}", path.display())
            })
    }

    /// Forgets the login of `id`. Repeating it is not an error.
    pub fn remove(&self, id: &str) -> Res<()> {
        if !id_ok(id) {
            return Err("Unknown system or destination.".into());
        }
        let failed =
            |e: std::io::Error| format!("Cannot remove {}: {e}", self.directory.join(id).display());
        let directory = match self.open_directory() {
            Ok(None) => return Ok(()),
            Ok(Some(directory)) => OperationLock::of(directory),
            Err(_) => return Err(self.unsafe_directory()),
        };
        directory.lock().map_err(failed)?;
        match fs::remove_file(self.directory.join(id)) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(failed(e)),
            _ => directory.sync_all().map_err(failed),
        }
    }
}

/// The mode is set before the first byte of a value is written, whatever the umask, and each
/// value goes to the file from the caller's own copy.
fn fill(temp: &Path, values: &[(&str, &str)]) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(temp)?;
    file.set_permissions(Permissions::from_mode(0o600))?;
    for (name, value) in values {
        for part in [name, "=", value, "\n"] {
            file.write_all(part.as_bytes())?;
        }
    }
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;

    const ID: &str = "sys-1a2b3c4d";
    const MARKER: &str = "marker = \"quoted\" # 'and' $HOME";

    fn store(tag: &str) -> (TempDir, Store) {
        let base = TempDir::new(tag);
        let store = Store::at(base.join("credentials.d"));
        (base, store)
    }

    fn mode(path: &Path, mode: u32) {
        fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_login_is_read_back_exactly_and_only_its_owner_can_open_it() {
        let (_base, store) = store("credentials-write");
        assert!(store.load().get("SYS_1A2B3C4D_PASSWORD").unwrap().is_none());
        store
            .write(
                ID,
                &[
                    ("SYS_1A2B3C4D_USERNAME", "root"),
                    ("SYS_1A2B3C4D_PASSWORD", MARKER),
                ],
            )
            .unwrap();
        let loaded = store.load();
        assert_eq!(loaded.get("SYS_1A2B3C4D_PASSWORD"), Ok(Some(MARKER)));
        assert_eq!(loaded.get("SYS_1A2B3C4D_USERNAME"), Ok(Some("root")));
        assert_eq!(loaded.get("SYS_OTHER"), Ok(None));
        // A user name is not a secret; blanking "root" in every log would be.
        assert_eq!(loaded.secrets().collect::<Vec<_>>(), [MARKER]);
        let of = |p: &Path| fs::metadata(p).unwrap().mode() & 0o7777;
        assert_eq!(of(&store.directory), 0o700);
        assert_eq!(of(&store.directory.join(ID)), 0o600);
        store
            .write(ID, &[("SYS_1A2B3C4D_PASSWORD", "second")])
            .unwrap();
        let loaded = store.load();
        assert_eq!(loaded.get("SYS_1A2B3C4D_PASSWORD"), Ok(Some("second")));
        assert_eq!(loaded.get("SYS_1A2B3C4D_USERNAME"), Ok(None));
        assert_eq!(fs::read_dir(&store.directory).unwrap().count(), 1);
        store.remove(ID).unwrap();
        store.remove(ID).unwrap();
        assert_eq!(fs::read_dir(&store.directory).unwrap().count(), 0);
    }

    #[test]
    fn a_login_that_could_not_be_saved_does_not_stay() {
        let (_base, store) = store("credentials-sync");
        store
            .write("sys-00000001", &[("LAB_PASSWORD", "a")])
            .unwrap();
        let fails = || Err(std::io::Error::other("no sync"));
        let first = [("SYS_1A2B3C4D_PASSWORD", MARKER)];
        assert!(store.publish(ID, &first, fails).is_err());
        assert_eq!(fs::read_dir(&store.directory).unwrap().count(), 1);
        // One that was there before is still a login someone relies on.
        store.write(ID, &first).unwrap();
        assert!(store.publish(ID, &first, fails).is_err());
        assert!(store.load().get("SYS_1A2B3C4D_PASSWORD").unwrap().is_some());
    }

    /// The file is private before it holds anything, so no other user can open it in between.
    #[test]
    fn the_file_is_private_before_the_first_value_is_written() {
        let (base, _store) = store("credentials-mode");
        let path = base.join("probe");
        // With nothing to write, the file stays as it was created.
        fill(&path, &[]).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o600);
        // A file that is already there is never written into.
        assert_eq!(
            fill(&path, &[("A_B", MARKER)]).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&path).unwrap(), b"");
    }

    #[test]
    fn a_login_that_would_break_the_file_is_refused_without_quoting_it() {
        let (_base, store) = store("credentials-refuse");
        for (id, name, value) in [
            ("../sys-1a2b3c4d", "SYS_A", "marker"),
            ("sys-1A2B3C4D", "SYS_A", "marker"),
            (ID, "PATH", "marker"),
            (ID, "SYS_A=B", "marker"),
            (ID, "sys_a", "marker"),
            (ID, "SYS_A", ""),
            (ID, "SYS_A", "marker\nVCENTER_PASSWORD=other"),
            (ID, "SYS_A", "marker\0"),
        ] {
            let e = store.write(id, &[(name, value)]).unwrap_err();
            assert!(!e.contains("marker"), "{e}");
        }
        assert!(!store.directory.exists());
        let long = "x".repeat(MAX_VALUE + 1);
        assert!(store.write(ID, &[("SYS_A", &long)]).is_err());
    }

    #[test]
    fn one_name_belongs_to_one_id() {
        let (_base, store) = store("credentials-shared");
        store.write(ID, &[("VCENTER_PASSWORD", "one")]).unwrap();
        let other = "sys-00000001";
        let e = store
            .write(other, &[("VCENTER_PASSWORD", "two")])
            .unwrap_err();
        assert_eq!(e, format!("VCENTER_PASSWORD is already saved for {ID}."));
        // Placed there by hand, neither is used, and both are still redacted.
        fs::write(store.directory.join(other), "VCENTER_PASSWORD=two\n").unwrap();
        mode(&store.directory.join(other), 0o600);
        let loaded = store.load();
        assert!(loaded.get("VCENTER_PASSWORD").is_err());
        assert_eq!(loaded.secrets().count(), 2);
    }

    /// A damaged file fails only what it might have set, and its text stays out of the error.
    #[test]
    fn a_damaged_file_never_hides_the_others_or_shows_its_text() {
        let (_base, store) = store("credentials-damaged");
        store
            .write(ID, &[("SYS_1A2B3C4D_PASSWORD", "kept")])
            .unwrap();
        let bad = store.directory.join("dst-00000002");
        for (text, permissions) in [
            ("marker\n", 0o600),
            ("lower=marker\n", 0o600),
            ("DST_KEY=marker\n", 0o640),
        ] {
            fs::write(&bad, text).unwrap();
            mode(&bad, permissions);
            let loaded = store.load();
            assert_eq!(loaded.get("SYS_1A2B3C4D_PASSWORD"), Ok(Some("kept")));
            let e = loaded.get("DST_KEY").unwrap_err();
            assert!(e.contains("dst-00000002") && !e.contains("marker"), "{e}");
            assert_eq!(loaded.problems().len(), 1);
        }
        fs::remove_file(&bad).unwrap();
        std::os::unix::fs::symlink(store.directory.join(ID), &bad).unwrap();
        assert!(store.load().get("DST_KEY").is_err());
    }

    #[test]
    fn a_directory_others_can_open_is_neither_read_nor_written() {
        let (_base, store) = store("credentials-directory");
        store
            .write(ID, &[("SYS_1A2B3C4D_PASSWORD", MARKER)])
            .unwrap();
        mode(&store.directory, 0o750);
        let loaded = store.load();
        assert_eq!(loaded.names().len(), 0);
        assert!(loaded.get("SYS_1A2B3C4D_PASSWORD").is_err());
        assert!(
            store
                .write(ID, &[("SYS_1A2B3C4D_PASSWORD", "new")])
                .is_err()
        );
        assert!(store.remove(ID).is_err());
        mode(&store.directory, 0o700);
        assert_eq!(store.load().get("SYS_1A2B3C4D_PASSWORD"), Ok(Some(MARKER)));
    }

    #[test]
    fn an_interrupted_write_leaves_no_copy_behind() {
        let (_base, store) = store("credentials-interrupted");
        store
            .write(ID, &[("SYS_1A2B3C4D_PASSWORD", "one")])
            .unwrap();
        let left = store.directory.join(format!(".{ID}.tmp"));
        fs::write(&left, "SYS_1A2B3C4D_PASSWORD=two\n").unwrap();
        assert_eq!(store.load().get("SYS_1A2B3C4D_PASSWORD"), Ok(Some("one")));
        store
            .write("dst-00000001", &[("DST_00000001_KEY_ID", "k")])
            .unwrap();
        assert!(!left.exists());
    }

    #[test]
    fn a_family_is_a_valid_name_prefix() {
        assert_eq!(family(ID), "SYS_1A2B3C4D");
        assert!(name_ok(&format!("{}_PASSWORD", family(ID))));
    }
}
