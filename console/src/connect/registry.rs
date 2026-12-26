//! The one writer of `connections.json`: the systems and destinations a person connected.
//!
//! Anyone in the Console may read it with `read`. A change happens only as root, under a lock,
//! against the revision the person was looking at, and replaces the whole file. The login that
//! belongs to an entry is saved and removed with it.
pub use crate::enrolled::{Cloud, Enrolled, Mount, MountSource, System};
use crate::operation_lock::OperationLock;
use crate::{
    cloud::Connection,
    credentials::{self, Store},
    paths::GROUP,
    serve::{random_hex, setup::files::publish},
    sys,
};
use std::{fs::OpenOptions, os::unix::fs::OpenOptionsExt, path::PathBuf};

type Res<T> = Result<T, String>;

/// One connected system or destination.
#[derive(Clone, Debug, PartialEq)]
pub enum Entry {
    System(System),
    Cloud(Cloud),
    Mount(Mount),
}

impl Entry {
    pub fn name(&self) -> &str {
        match self {
            Self::System(e) => &e.name,
            Self::Cloud(e) => &e.name,
            Self::Mount(e) => &e.name,
        }
    }
}

/// Every connected system and destination. Empty when nothing was connected.
pub fn read() -> Res<Enrolled> {
    Enrolled::load()
}

pub fn find(all: &Enrolled, id: &str) -> Option<Entry> {
    let system = all.sources.get(id).cloned().map(Entry::System);
    let cloud = || all.clouds.get(id).cloned().map(Entry::Cloud);
    let mount = || all.mounts.get(id).cloned().map(Entry::Mount);
    system.or_else(cloud).or_else(mount)
}

pub fn new_system_id() -> String {
    format!("sys-{}", random_hex(4))
}

pub fn new_destination_id() -> String {
    format!("dst-{}", random_hex(4))
}

/// Empty before the first change, then what `change` sets.
pub fn revision_ok(revision: &str) -> bool {
    revision.is_empty()
        || (revision.len() == 32
            && revision
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

/// Adds `entry` under a new id, together with its login: `login` names use
/// `credentials::family(id)`. Neither stays if the other cannot be saved.
pub fn add(revision: &str, id: &str, entry: Entry, login: &[(&str, &str)]) -> Res<()> {
    let taken = names_elsewhere(&entry)?;
    Registry::system().add(revision, id, entry, login, &taken)
}

/// Whether `add` would take an entry with this name now, for an operation that changes something
/// before it can add.
pub fn check(revision: &str, entry: &Entry) -> Res<()> {
    let registry = Registry::system();
    unused_name(
        &registry.current(revision)?,
        entry,
        &names_elsewhere(entry)?,
    )
}

/// Changes entries in place, for what `add` and `remove` do not cover. `edit` sees the current
/// registry; an error from it changes nothing.
pub fn change<T>(revision: &str, edit: impl FnOnce(&mut Enrolled) -> Res<T>) -> Res<T> {
    Registry::system().change(revision, edit)
}

/// Marks a destination as being removed and returns the new revision.
pub(super) fn mark(revision: &str, id: &str, confirm: &str) -> Res<String> {
    Registry::system().mark(revision, id, confirm)
}

/// Takes the mark off after a removal that did not happen. The page the person has open stays
/// valid if nothing else changed since.
pub(super) fn unmark(marked: &str, before: &str, id: &str) -> Res<()> {
    Registry::system().unmark(marked, before, id)
}

/// Removes an entry and its login once the person confirmed its name. Refused while a job sends
/// copies to it. It deletes no backup data and does not touch the other machine: do that first.
pub fn remove(revision: &str, id: &str, confirm: &str) -> Res<Entry> {
    crate::jobs::without_destination(id, || Registry::system().remove(revision, id, confirm))
}

/// Takes a destination whose setup was cut off and its login off the list. The page the person has
/// open stays valid, since the next setup does this on its way.
pub(super) fn unlist(id: &str) -> Res<()> {
    crate::jobs::without_destination(id, || Registry::system().unlist(id))
}

/// Names a new entry may not repeat, from the settings that this registry does not hold.
fn names_elsewhere(entry: &Entry) -> Res<Vec<String>> {
    let site = crate::site::value("console")?;
    let keys = |setting: &str| {
        site.get(setting)
            .and_then(|v| v.as_object())
            .into_iter()
            .flat_map(|v| v.keys().cloned())
            .collect::<Vec<_>>()
    };
    Ok(match entry {
        Entry::System(_) => keys("inventory_connections"),
        Entry::Cloud(_) | Entry::Mount(_) => {
            let archives = crate::cloud::Registry::load()?.profiles;
            let mut names = keys("cloud_connections");
            names.extend(archives.into_values().map(|p| p.name));
            names
        }
    })
}

fn unused_name(all: &Enrolled, entry: &Entry, taken: &[String]) -> Res<()> {
    if !super::name_ok(entry.name()) {
        return Err("Choose a name of 1 to 64 characters.".into());
    }
    let same = |name: &str| name.eq_ignore_ascii_case(entry.name());
    let used = match entry {
        Entry::System(_) => all.sources.values().any(|e| same(&e.name)),
        Entry::Cloud(_) | Entry::Mount(_) => {
            all.clouds.values().any(|e| same(&e.name)) || all.mounts.values().any(|e| same(&e.name))
        }
    };
    if used || taken.iter().any(|name| same(name)) {
        return Err(format!(
            "{} is already in use. Choose another name.",
            entry.name()
        ));
    }
    Ok(())
}

struct Registry {
    file: PathBuf,
    owner: u32,
    group: Option<u32>,
    store: Store,
}

impl Registry {
    fn system() -> Self {
        Self {
            file: crate::enrolled::FILE.into(),
            owner: 0,
            group: sys::gid_of(GROUP),
            store: Store::system(),
        }
    }

    fn lock(&self) -> Res<OperationLock> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.file.with_extension("lock"))
            .map_err(|e| format!("Cannot open the lock of the saved connections: {e}"))?;
        let file = OperationLock::of(file);
        file.lock()
            .map_err(|e| format!("Cannot lock the saved connections: {e}"))?;
        Ok(file)
    }

    /// The registry as it is now, if it is still what the person saw. Call it with the lock held.
    fn current(&self, revision: &str) -> Res<Enrolled> {
        let all = Enrolled::load_from(&self.file, self.owner)?;
        if all.revision != revision {
            return Err(
                "The systems or destinations changed meanwhile. Refresh the page and try again."
                    .into(),
            );
        }
        Ok(all)
    }

    fn save(&self, mut all: Enrolled) -> Res<()> {
        all.revision = random_hex(16);
        self.save_as(&all)
    }

    fn save_as(&self, all: &Enrolled) -> Res<()> {
        all.check()?;
        for system in all.sources.values() {
            crate::sources::check_connection(&system.profile)?;
        }
        // The engine finds a login by the credential alone, so it must name this entry's own.
        if all.clouds.iter().any(|(id, cloud)| {
            let (Connection::B2 { credential } | Connection::Azure { credential, .. }) =
                &cloud.binding;
            *credential != credentials::family(id)
        }) {
            return Err("A cloud destination must use its own login.".into());
        }
        let group = self
            .group
            .ok_or("The Console service account has not been created.")?;
        let bytes =
            serde_json::to_vec_pretty(all).map_err(|_| "Cannot encode the saved connections.")?;
        publish(&self.file, &bytes, group, 0o640, true)
            .map_err(|e| format!("Cannot save {}: {e}", self.file.display()))
    }

    fn change<T>(&self, revision: &str, edit: impl FnOnce(&mut Enrolled) -> Res<T>) -> Res<T> {
        let _lock = self.lock()?;
        let mut all = self.current(revision)?;
        let result = edit(&mut all)?;
        self.save(all)?;
        Ok(result)
    }

    fn mark(&self, revision: &str, id: &str, confirm: &str) -> Res<String> {
        let _lock = self.lock()?;
        let mut all = self.current(revision)?;
        let entry = find(&all, id).ok_or("It is no longer in the list.")?;
        if confirm != entry.name() {
            return Err(format!("Type {} to confirm.", entry.name()));
        }
        all.removing.insert(id.into());
        all.revision = random_hex(16);
        self.save_as(&all)?;
        Ok(all.revision)
    }

    fn unmark(&self, marked: &str, before: &str, id: &str) -> Res<()> {
        let _lock = self.lock()?;
        let mut all = Enrolled::load_from(&self.file, self.owner)?;
        if !all.removing.remove(id) {
            return Ok(());
        }
        all.revision = if all.revision == marked {
            before.into()
        } else {
            random_hex(16)
        };
        self.save_as(&all)
    }

    fn add(
        &self,
        revision: &str,
        id: &str,
        entry: Entry,
        login: &[(&str, &str)],
        taken: &[String],
    ) -> Res<()> {
        let _lock = self.lock()?;
        let mut all = self.current(revision)?;
        unused_name(&all, &entry, taken)?;
        if find(&all, id).is_some() {
            return Err("That identifier is already in use. Try again.".into());
        }
        match entry {
            Entry::System(e) => all.sources.insert(id.into(), e).is_none(),
            Entry::Cloud(e) => all.clouds.insert(id.into(), e).is_none(),
            Entry::Mount(e) => all.mounts.insert(id.into(), e).is_none(),
        };
        if !login.is_empty() {
            self.store.write(id, login)?;
        }
        self.save(all).map_err(|e| {
            // An entry that was not saved must not leave its login behind.
            match self.store.remove(id) {
                Ok(()) => e,
                Err(left) => format!("{e} {left}"),
            }
        })
    }

    fn unlist(&self, id: &str) -> Res<()> {
        let _lock = self.lock()?;
        let mut all = Enrolled::load_from(&self.file, self.owner)?;
        if all.clouds.remove(id).is_none() {
            return Ok(());
        }
        self.store.remove(id)?;
        self.save_as(&all)
    }

    /// The login goes first: if the rest fails, the entry is still listed and can be removed
    /// again.
    fn remove(&self, revision: &str, id: &str, confirm: &str) -> Res<Entry> {
        let _lock = self.lock()?;
        let mut all = self.current(revision)?;
        let entry = find(&all, id).ok_or("It is no longer in the list.")?;
        if confirm != entry.name() {
            return Err(format!("Type {} to confirm.", entry.name()));
        }
        all.sources.remove(id);
        all.clouds.remove(id);
        all.mounts.remove(id);
        all.removing.remove(id);
        self.store.remove(id)?;
        self.save(all)?;
        Ok(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;
    use serde_json::json;
    use std::{fs, os::unix::fs::MetadataExt};

    const LOGIN: [(&str, &str); 1] = [("DST_00000001_APP_KEY", "MARKER-55aa")];

    fn registry(tag: &str) -> (TempDir, Registry) {
        let base = TempDir::new(tag);
        // SAFETY: neither call takes arguments or can fail.
        let (owner, group) = unsafe { (libc::geteuid(), libc::getegid()) };
        let registry = Registry {
            file: base.join("connections.json"),
            owner,
            group: Some(group),
            store: Store::at(base.join("credentials.d")),
        };
        (base, registry)
    }

    fn cloud(name: &str) -> Entry {
        Entry::Cloud(Cloud {
            name: name.into(),
            binding: Connection::B2 {
                credential: credentials::family("dst-00000001"),
            },
        })
    }

    fn mount(name: &str) -> Entry {
        Entry::Mount(Mount {
            name: name.into(),
            path: "/mnt/lab".into(),
            from: MountSource::Nfs {
                address: "nas.example".into(),
                export: "/export".into(),
            },
        })
    }

    fn system(name: &str) -> Entry {
        Entry::System(System {
            name: name.into(),
            fingerprint: "SHA256:x".into(),
            profile: json!({"platform":"docker","address":"lab.example","ssh":"lab"}),
        })
    }

    fn now(registry: &Registry) -> Enrolled {
        Enrolled::load_from(&registry.file, registry.owner).unwrap()
    }

    #[test]
    fn an_entry_and_its_login_are_added_and_removed_together() {
        let (_base, r) = registry("registry-add");
        assert_eq!(now(&r), Enrolled::default());
        r.add("", "dst-00000001", cloud("Cloud"), &LOGIN, &[])
            .unwrap();
        let saved = now(&r);
        assert!(revision_ok(&saved.revision) && !saved.revision.is_empty());
        assert_eq!(find(&saved, "dst-00000001"), Some(cloud("Cloud")));
        assert_eq!(fs::metadata(&r.file).unwrap().mode() & 0o7777, 0o640);
        assert!(!fs::read_to_string(&r.file).unwrap().contains("MARKER"));
        assert_eq!(r.store.load().get(LOGIN[0].0), Ok(Some(LOGIN[0].1)));
        let e = r
            .remove(&saved.revision, "dst-00000001", "cloud")
            .unwrap_err();
        assert_eq!(e, "Type Cloud to confirm.");
        assert!(r.store.load().get(LOGIN[0].0).unwrap().is_some());
        let removed = r.remove(&saved.revision, "dst-00000001", "Cloud").unwrap();
        assert_eq!(removed, cloud("Cloud"));
        assert_eq!(r.store.load().get(LOGIN[0].0), Ok(None));
        let after = now(&r);
        assert!(after.clouds.is_empty());
        assert_ne!(after.revision, saved.revision);
    }

    #[test]
    fn a_destination_whose_setup_was_cut_off_goes_without_a_new_revision() {
        let (_base, r) = registry("registry-unlist");
        r.add("", "dst-00000001", cloud("Cloud"), &LOGIN, &[])
            .unwrap();
        let before = now(&r).revision;
        for _ in 0..2 {
            r.unlist("dst-00000001").unwrap();
            assert!(now(&r).clouds.is_empty());
            assert_eq!(r.store.load().get(LOGIN[0].0), Ok(None));
        }
        r.add(&before, "dst-00000002", mount("Office"), &[], &[])
            .unwrap();
        r.unlist("dst-00000002").unwrap();
        assert_eq!(now(&r).mounts.len(), 1, "only a cloud has such a setup");
    }

    #[test]
    fn a_destination_is_marked_while_it_is_removed() {
        let (_base, r) = registry("registry-mark");
        r.add("", "dst-00000001", mount("Office"), &[], &[])
            .unwrap();
        let before = now(&r);
        assert!(!fs::read_to_string(&r.file).unwrap().contains("removing"));
        for (revision, name, reason) in [
            ("0".repeat(32), "Office", "changed meanwhile"),
            (before.revision.clone(), "Attic", "Type Office to confirm."),
        ] {
            let error = r.mark(&revision, "dst-00000001", name).unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
        let marked = r.mark(&before.revision, "dst-00000001", "Office").unwrap();
        assert!(
            now(&r)
                .in_use("dst-00000001")
                .unwrap_err()
                .contains("Office is being removed")
        );
        // The page that is open stays valid when nothing else changed.
        r.unmark(&marked, &before.revision, "dst-00000001").unwrap();
        assert_eq!(now(&r), before);
        let marked = r.mark(&before.revision, "dst-00000001", "Office").unwrap();
        r.add(&marked, "dst-00000002", mount("Attic"), &[], &[])
            .unwrap();
        r.unmark(&marked, &before.revision, "dst-00000001").unwrap();
        assert_ne!(now(&r).revision, before.revision);
        now(&r).in_use("dst-00000001").unwrap();
        // One whose removal stopped can be removed again.
        let marked = r.mark(&now(&r).revision, "dst-00000001", "Office").unwrap();
        let marked = r.mark(&marked, "dst-00000001", "Office").unwrap();
        r.remove(&marked, "dst-00000001", "Office").unwrap();
        assert!(now(&r).removing.is_empty());
    }

    #[test]
    fn a_change_against_an_old_revision_is_refused() {
        let (_base, r) = registry("registry-revision");
        r.add("", "dst-00000001", cloud("One"), &[], &[]).unwrap();
        let before = now(&r);
        let stale = r
            .add("", "dst-00000002", mount("Two"), &[], &[])
            .unwrap_err();
        assert!(stale.contains("Refresh"), "{stale}");
        assert!(r.remove("", "dst-00000001", "One").is_err());
        assert!(r.change("", |_| Ok(())).is_err());
        assert_eq!(now(&r), before);
        // An edit that fails changes nothing either.
        let failed: Res<()> = r.change(&before.revision, |all| {
            all.clouds.clear();
            Err("no".into())
        });
        assert!(failed.is_err());
        assert_eq!(now(&r), before);
        r.change(&before.revision, |all| {
            all.clouds.clear();
            Ok(())
        })
        .unwrap();
        assert!(now(&r).clouds.is_empty());
    }

    #[test]
    fn a_name_is_used_once_here_and_in_the_site_file() {
        let (_base, r) = registry("registry-name");
        r.add("", "dst-00000001", cloud("Offsite"), &[], &[])
            .unwrap();
        let revision = now(&r).revision;
        let add =
            |id: &str, entry: Entry, taken: &[String]| r.add(&revision, id, entry, &[], taken);
        assert!(add("dst-00000002", mount("OFFSITE"), &[]).is_err());
        assert!(add("dst-00000002", mount("NAS"), &["nas".into()]).is_err());
        assert!(add("dst-00000001", cloud("Other"), &[]).is_err());
        for name in ["", " x", "x\ny", &"x".repeat(65)] {
            assert!(add("dst-00000002", mount(name), &[]).is_err(), "{name:?}");
        }
        assert_eq!(now(&r).clouds.len(), 1);
        // A system and a destination may share a name: the same machine can be both.
        add("sys-00000001", system("Offsite"), &[]).unwrap();
    }

    /// The registry is checked as a whole before it is written, and a login never outlives an
    /// entry that was refused.
    #[test]
    fn a_refused_entry_leaves_no_login() {
        let (_base, r) = registry("registry-rollback");
        for (id, entry) in [
            ("sys-00000001", cloud("Wrong kind of id")),
            ("dst-00000002", cloud("Another entry's login")),
            (
                "sys-00000001",
                Entry::System(System {
                    name: "Bad profile".into(),
                    fingerprint: String::new(),
                    profile: json!({"platform":"docker","address":"lab.example","shell":"sh"}),
                }),
            ),
        ] {
            assert!(r.add("", id, entry, &LOGIN, &[]).is_err());
            assert_eq!(r.store.load().names().len(), 0);
            assert!(!r.file.exists());
        }
    }

    #[test]
    fn a_registry_others_could_have_written_is_not_used() {
        use std::os::unix::fs::PermissionsExt;
        let (_base, r) = registry("registry-owner");
        r.add("", "dst-00000001", cloud("One"), &[], &[]).unwrap();
        let load = || Enrolled::load_from(&r.file, r.owner);
        assert!(Enrolled::load_from(&r.file, r.owner + 1).is_err());
        fs::set_permissions(&r.file, fs::Permissions::from_mode(0o660)).unwrap();
        assert!(load().is_err());
        fs::set_permissions(&r.file, fs::Permissions::from_mode(0o640)).unwrap();
        load().unwrap();
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&r.file).unwrap()).unwrap();
        value["extra"] = json!(1);
        fs::write(&r.file, value.to_string()).unwrap();
        assert!(load().is_err());
    }

    #[test]
    fn revisions_and_ids_have_one_form() {
        assert!(revision_ok("") && revision_ok(&random_hex(16)));
        assert!(!revision_ok("abc") && !revision_ok(&"G".repeat(32)));
        assert!(credentials::id_ok(&new_system_id()));
        assert!(credentials::id_ok(&new_destination_id()));
    }
}
