//! Create this server's first store directly on a chosen disk, share or shared filesystem.
//! A receipt written before the key names the one unfinished attempt, so an interrupted run
//! resumes, and a key without a receipt always belongs to an earlier store.

use super::{
    OWNER, OWNER_DATA, commit, io_error, is_hex, metadata_dir, open_new, owned, probe,
    public_directory, publish, quiescent, random_name, same_roots, sync_dir, topology_locks,
    verified_config,
};
use crate::{
    recovery::{fd_path, restore_local, trusted_path},
    repository::{
        self, DEFAULT_PACK_BYTES, DEFAULT_ROOT, Pinned, SELECTION_PATH, SETUP_STAGE, Selection,
        Target,
    },
    store::{IngestStats, Repo, crypto::random, snapshot::Snapshot},
    util::{Res, log, rfc3339, stamp, unix_now},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, DirBuilder, File},
    io::{ErrorKind, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

const RECEIPT: &str = "/etc/airgap-engine/.first-store";
const RESTORE: &str = "restore";
const WIZARD_RECEIPT: &str = "/etc/airgap-engine/.setup-disk";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    target: String,
    generation: String,
}

fn read_receipt(path: &Path) -> Res<Option<Receipt>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    serde_json::from_slice::<Receipt>(&bytes)
        .ok()
        .filter(|receipt| is_hex(&receipt.generation, 32))
        .map(Some)
        .ok_or_else(|| {
            format!(
                "The record of an unfinished storage setup at {} is damaged. Move it aside, then try again.",
                path.display()
            )
        })
}

fn remove_receipt(path: &Path) -> Res<()> {
    match fs::remove_file(path) {
        Ok(()) => sync_dir(path.parent().ok_or("receipt has no parent")?),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("remove {}: {e}", path.display())),
    }
}

/// The generation this attempt writes. The receipt is durable before a key can exist.
fn claim(target: &str, key: &Path, receipt: &Path) -> Res<String> {
    match read_receipt(receipt)? {
        Some(pending) if pending.target == target => return Ok(pending.generation),
        None if key.try_exists().map_err(io_error)? => {
            return Err(format!(
                "This server already has a backup key at {} from an earlier store. Reconnect that store's disk or share, or move the key somewhere safe, then try again.",
                key.display()
            ));
        }
        // No store was selected with the other target, so its attempt holds no backups.
        Some(_) | None => (),
    }
    let pending = Receipt {
        target: target.into(),
        generation: random_name(),
    };
    let body = serde_json::to_vec(&pending).map_err(|e| e.to_string())?;
    fs::create_dir_all(receipt.parent().ok_or("receipt has no parent")?).map_err(io_error)?;
    publish(receipt, &body, None)?;
    Ok(pending.generation)
}

/// Counts the stores other servers keep beside ours. Anything else means the folder is not ours.
fn neighbours(base: &Pinned, own: &str) -> Res<usize> {
    let mut found = 0;
    for entry in fs::read_dir(base.io_path()).map_err(io_error)? {
        let name = entry.map_err(io_error)?.file_name();
        // Beside other data, restores are prepared here too: an earlier try may have stopped.
        if name == RESTORE {
            continue;
        }
        let store = name
            .to_str()
            .filter(|name| is_hex(name, 32))
            .ok_or_else(|| "not a store".to_string())
            .and_then(|name| Ok((name, base.directory(name)?)))
            .and_then(|(name, dir)| owned(&dir.io_path()).map(|()| name))
            .map_err(|_| {
                format!(
                    "The folder {} holds files that are not Airgap backups. Rename that folder or choose other storage, then try again.",
                    base.path.display()
                )
            })?;
        found += usize::from(store != own);
    }
    Ok(found)
}

/// The folder that restores from this store use, opened under their own rules.
struct Restores {
    folder: File,
    made: Option<PathBuf>,
}

impl Restores {
    fn open(target: &Target) -> Res<Self> {
        let home = if target.shared {
            &target.base
        } else {
            &target.mount
        };
        let path = home.join(RESTORE);
        let made = match DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => true,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => false,
            Err(e) => return Err(io_error(e)),
        };
        let made = made.then(|| path.clone());
        match trusted_path(&path) {
            Ok(folder) => Ok(Self { folder, made }),
            Err(error) => {
                if let Some(path) = made {
                    let _ = fs::remove_dir(path);
                }
                Err(error)
            }
        }
    }

    /// Takes the folder away again if it was not there before. The Console makes it as it needs.
    fn close(self) {
        drop(self.folder);
        if let Some(path) = self.made {
            let _ = fs::remove_dir(path);
        }
    }
}

/// Backs up a small file to the new store and restores it as a person would, so that nobody
/// finds out on the day they need a restore.
fn test_restore(root: &Path, key: &[u8; 32], restores: &File) -> Res<()> {
    const NAME: &str = "test";
    let bytes = random::<4096>();
    let time = unix_now();
    let mut repo = Repo::open(root, key)?;
    let mut writer = repo.writer();
    let file = writer.ingest(
        NAME,
        &bytes[..],
        &crate::hash::Cpu,
        &mut IngestStats::default(),
    )?;
    let point = Snapshot {
        vm: "airgap-restore-test".into(),
        run: stamp(time),
        time: rfc3339(time),
        meta: json!({"blake3": {NAME: blake3::hash(&bytes).to_hex().as_str()}}),
        files: vec![file],
    };
    writer.commit(&point)?;
    drop(repo);

    let repo = Repo::open(root, key)?;
    let point = repo.load_snapshot(&point.name())?;
    let file = point.file(NAME).ok_or("the test file is missing")?;
    let copy = fd_path(restores).join(format!(".airgap-restore-test-{}", random_name()));
    restore_local(&repo, &point, file, &copy)?;
    let restored = fs::read(&copy).map_err(io_error);
    fs::remove_file(&copy).map_err(io_error)?;
    if restored? == bytes {
        Ok(())
    } else {
        Err("the restored file differs".into())
    }
}

/// Builds the store out of sight and renames it into place whole. Returns its directory and
/// the number of other stores beside it.
fn build(
    mount: Pinned,
    names: &[&str],
    generation: &str,
    key_path: &Path,
    restores: impl FnOnce() -> Res<Restores>,
) -> Res<(Pinned, usize)> {
    let (last, above) = names.split_last().ok_or("invalid primary target path")?;
    let parent = above
        .iter()
        .try_fold(mount, |dir, name| metadata_dir(&dir, name))?;
    let base = metadata_dir(&parent, last)?;
    let others = neighbours(&base, generation)?;
    let key = crate::ensure_key(key_path)?;
    if fs::symlink_metadata(base.io_path().join(generation)).is_err() {
        let staging = format!(".airgap-first-{generation}");
        let staged = parent.io_path().join(&staging);
        match fs::remove_dir_all(&staged) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(io_error(e)),
            _ => (),
        }
        let work = public_directory(&parent, &staging)?;
        let root = work.io_path();
        Repo::init(
            &root,
            &key,
            1 << 20,
            crate::store::pack::default_pack_target(),
        )?;
        let tested = restores().and_then(|restores| {
            let tested = test_restore(&root, &key, &restores.folder);
            restores.close();
            tested
        });
        if let Err(error) = tested {
            drop(work);
            let _ = fs::remove_dir_all(&staged);
            return Err(format!(
                "A test restore from this storage failed: {error}. Check the storage, then try again, or choose another one."
            ));
        }
        // The test leaves nothing in the store.
        for name in ["packs", "snapshots", "tmp"] {
            fs::remove_dir_all(root.join(name)).map_err(io_error)?;
            public_directory(&work, name)?;
        }
        // The Console reads the format settings, which hold no secret.
        fs::set_permissions(root.join("config.json"), fs::Permissions::from_mode(0o644))
            .map_err(io_error)?;
        let mut marker = open_new(&root.join(OWNER))?;
        marker
            .set_permissions(fs::Permissions::from_mode(0o644))
            .and_then(|()| marker.write_all(OWNER_DATA))
            .and_then(|()| marker.sync_all())
            .map_err(io_error)?;
        sync_dir(&root)?;
        // A Windows share renames no folder that has an open file in it.
        drop((marker, work));
        fs::rename(&staged, base.io_path().join(generation)).map_err(io_error)?;
        sync_dir(&base.io_path())?;
        sync_dir(&parent.io_path())?;
    }
    let store = base.directory(generation)?;
    owned(&store.io_path())?;
    verified_config(Repo::open(&store.io_path(), &key)?)?;
    Ok((store, others))
}

/// Selects the store that was just built, if its path leads to it now. The build went through an
/// open folder, which stays with a disk or share that was disconnected meanwhile. A selection
/// that does not open is taken back, so that this or another storage can be set up next.
fn select(
    store: &Pinned,
    live: impl FnOnce() -> Res<Pinned>,
    commit: impl FnOnce() -> Res<()>,
    open: impl FnOnce() -> Res<()>,
    selected: &Path,
) -> Res<()> {
    let reconnected = |e| format!("The storage was reconnected during its setup: {e}. Try again.");
    let live = live().map_err(reconnected)?;
    same_roots(std::slice::from_ref(store), std::slice::from_ref(&live)).map_err(reconnected)?;
    commit()
        .and_then(|()| open())
        .map_err(|error| match remove_receipt(selected) {
            Ok(()) => error,
            Err(undo) => format!("{error}. {undo}"),
        })
}

fn check_room(free: u64, needs: u64, reserve: u64) -> Res<()> {
    let wanted = needs
        .max(DEFAULT_PACK_BYTES)
        .checked_add(reserve)
        .ok_or("the estimate is too large")?;
    if free < wanted {
        return Err(format!(
            "This storage has {:.1} GB free. Airgap needs {:.1} GB there: room for the first backup, and {:.1} GB that always stays free. Choose larger storage.",
            free as f64 / 1e9,
            wanted as f64 / 1e9,
            reserve as f64 / 1e9
        ));
    }
    Ok(())
}

fn own_filesystem(target: &Target, mount: &Pinned) -> Res<()> {
    let device = |path: &Path| fs::metadata(path).map(|m| m.dev()).map_err(io_error);
    if !target.shared && device(&mount.io_path())? == device(Path::new("/"))? {
        return Err(
            "This folder is on the server's own disk. Choose a separate disk or a network share."
                .into(),
        );
    }
    Ok(())
}

pub(crate) fn create(id: &str, reviewed: &str, needs: u64) -> Res<Value> {
    let _locks = topology_locks()?;
    let receipt = Path::new(RECEIPT);
    if let Some(selection) = repository::selection()? {
        if selection.id != id {
            return Err(format!(
                "This server already keeps its backups at {}. Use this storage for an extra copy, or open Storage to move them.",
                selection.location.display()
            ));
        }
        crate::store::open_default()?;
        remove_receipt(receipt)?;
        return Ok(
            json!({"ok":true,"current":id,"path":repository::root()?,"created":false,"verified":true}),
        );
    }
    if !repository::unused_store(Path::new(DEFAULT_ROOT))? {
        return Err(format!(
            "This server already keeps its backups at {DEFAULT_ROOT}. Use this storage for an extra copy, or open Storage to move them."
        ));
    }
    quiescent()?;
    let target = repository::find_any(id, repository::Purpose::Primary)?;
    let mount = target.pin_mount()?;
    if mount.mount_id.as_deref() != Some(reviewed) {
        return Err("The storage was reconnected after it was checked. Try again.".into());
    }
    if Path::new(WIZARD_RECEIPT).exists() || mount.io_path().join(SETUP_STAGE).exists() {
        return Err("An earlier storage setup did not finish. Run sudo airgap-console setup --storage on this server first.".into());
    }
    own_filesystem(&target, &mount)?;
    let reserve = mount.reserve_bytes;
    let free = if target.shared {
        crate::space::free_bytes(&mount.io_path())?
    } else {
        probe(&mount)?
    };
    check_room(free, needs, reserve)?;
    let key = Path::new(crate::paths::STORE_KEY);
    let generation = claim(id, key, receipt)?;
    let names = target.base_names()?;
    let restores = || Restores::open(&target);
    let (store, others) = build(mount, &names, &generation, key, restores)?;
    let path = store.path.clone();
    let live = || {
        let mount = repository::find_any(id, repository::Purpose::Primary)?.pin_mount()?;
        let base = names
            .iter()
            .try_fold(mount, |dir, name| dir.directory(name))?;
        base.directory(&generation)
    };
    let selection = Selection {
        version: 1,
        id: id.into(),
        generation: generation.clone(),
        config_digest: repository::config_digest(&store.io_path())?,
        location: target.base.clone(),
        extents: Vec::new(),
    };
    select(
        &store,
        live,
        || commit(&selection),
        || crate::store::open_default().map(|_| ()),
        Path::new(SELECTION_PATH),
    )?;
    remove_receipt(receipt)?;
    log(&format!("first store created at {}", path.display()));
    Ok(
        json!({"ok":true,"current":id,"path":path,"created":true,"other_stores":others,
        "reserve_bytes":reserve,"verified":true}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;

    struct Server {
        dir: TempDir,
    }

    fn restores(dir: &TempDir) -> Res<Restores> {
        let path = dir.join("restore");
        fs::create_dir_all(&path).unwrap();
        Ok(Restores {
            folder: File::open(&path).map_err(io_error)?,
            made: Some(path),
        })
    }

    impl Server {
        fn new(tag: &str) -> Self {
            let dir = TempDir::new(tag);
            fs::create_dir(dir.join("disk")).unwrap();
            fs::create_dir(dir.join("etc")).unwrap();
            Self { dir }
        }
        fn key(&self) -> std::path::PathBuf {
            self.dir.join("etc/store.key")
        }
        fn receipt(&self) -> std::path::PathBuf {
            self.dir.join("etc/.first-store")
        }
        fn attempt(&self, target: &str) -> Res<(Pinned, usize)> {
            let generation = claim(target, &self.key(), &self.receipt())?;
            let mount = repository::pin_test(&self.dir.join("disk"))?;
            let restores = || restores(&self.dir);
            build(mount, &["airgap-store"], &generation, &self.key(), restores)
        }
    }

    #[test]
    fn an_interrupted_first_store_resumes_with_the_same_key_and_generation() {
        let server = Server::new("first-resume");
        let generation = claim("one", &server.key(), &server.receipt()).unwrap();
        // Power failed inside the unpublished build.
        let staged = server
            .dir
            .join(format!("disk/.airgap-first-{generation}/packs"));
        fs::create_dir_all(&staged).unwrap();
        let (store, others) = server.attempt("one").unwrap();
        assert_eq!(others, 0);
        assert!(store.path.ends_with(&generation));
        assert!(!staged.exists());
        let key = fs::read(server.key()).unwrap();
        let config = fs::read(store.path.join("config.json")).unwrap();
        // Power failed after publication and before the selection.
        let (again, _) = server.attempt("one").unwrap();
        assert_eq!(again.path, store.path);
        assert!(fs::read(server.key()).unwrap() == key);
        assert_eq!(fs::read(again.path.join("config.json")).unwrap(), config);
        let mode = |name: &str| fs::metadata(store.path.join(name)).unwrap().mode() & 0o777;
        assert_eq!((mode("config.json"), mode("snapshots")), (0o644, 0o755));
    }

    #[test]
    fn a_new_store_is_published_only_after_a_restore_from_it() {
        let server = Server::new("first-restore");
        let generation = claim("one", &server.key(), &server.receipt()).unwrap();
        let attempt = |restores: &dyn Fn() -> Res<Restores>| {
            let mount = repository::pin_test(&server.dir.join("disk"))?;
            build(
                mount,
                &["airgap-store"],
                &generation,
                &server.key(),
                restores,
            )
        };
        let gone = || {
            let folder = restores(&server.dir)?;
            fs::remove_dir(server.dir.join("restore")).unwrap();
            Ok(folder)
        };
        let refused = || Err("another account owns the folder".to_string());
        for broken in [&gone as &dyn Fn() -> Res<Restores>, &refused] {
            let error = attempt(broken).err().unwrap();
            assert!(
                error.contains("test restore from this storage failed"),
                "{error}"
            );
            let left: Vec<_> = fs::read_dir(server.dir.join("disk")).unwrap().collect();
            assert_eq!(left.len(), 1, "{left:?}");
        }
        assert_eq!(
            fs::read_dir(server.dir.join("disk/airgap-store"))
                .unwrap()
                .count(),
            0
        );

        // Beside other data the folder for restores is in the same place as the stores.
        fs::create_dir(server.dir.join("disk/airgap-store/restore")).unwrap();
        let (store, others) = attempt(&|| restores(&server.dir)).unwrap();
        assert_eq!(others, 0);
        assert!(!server.dir.join("restore").exists());
        for name in ["packs", "snapshots", "tmp"] {
            assert_eq!(
                fs::read_dir(store.path.join(name)).unwrap().count(),
                0,
                "{name}"
            );
        }
    }

    #[test]
    fn a_test_restore_reads_back_what_the_store_holds() {
        use std::os::unix::fs::FileExt;
        let server = Server::new("first-read-back");
        let (store, _) = server.attempt("one").unwrap();
        let key = crate::store::crypto::load_key(&server.key()).unwrap();
        let folder = restores(&server.dir).unwrap();
        test_restore(&store.path, &key, &folder.folder).unwrap();
        assert_eq!(fs::read_dir(server.dir.join("restore")).unwrap().count(), 0);
        // Storage that changes what it was given.
        let shard = fs::read_dir(store.path.join("packs"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        let pack = fs::read_dir(shard.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let pack = fs::OpenOptions::new().write(true).open(pack).unwrap();
        pack.write_all_at(b"another block", 200).unwrap();
        let repo = Repo::open(&store.path, &key).unwrap();
        let point = repo
            .load_snapshot(&repo.list_snapshots().unwrap()[0])
            .unwrap();
        let copy = server.dir.join("copy");
        assert!(restore_local(&repo, &point, &point.files[0], &copy).is_err());
        assert!(!copy.exists());
    }

    #[test]
    fn a_key_without_a_receipt_belongs_to_an_earlier_store() {
        let server = Server::new("first-key");
        server.attempt("one").unwrap();
        let key = fs::read(server.key()).unwrap();
        // Another choice after an interrupted attempt reuses the unused key.
        server.attempt("two").unwrap();
        assert!(fs::read(server.key()).unwrap() == key);
        remove_receipt(&server.receipt()).unwrap();
        let error = server.attempt("three").err().unwrap();
        assert!(error.contains("already has a backup key"), "{error}");
        assert!(!server.receipt().exists());
        assert!(fs::read(server.key()).unwrap() == key);
    }

    #[test]
    fn other_servers_stores_stay_and_foreign_files_stop_the_setup() {
        let first = Server::new("first-neighbour");
        let (existing, _) = first.attempt("one").unwrap();
        fs::remove_file(first.key()).unwrap();
        remove_receipt(&first.receipt()).unwrap();
        let config = fs::read(existing.path.join("config.json")).unwrap();
        let (second, others) = first.attempt("two").unwrap();
        assert_eq!(others, 1);
        assert_ne!(second.path, existing.path);
        assert_eq!(fs::read(existing.path.join("config.json")).unwrap(), config);

        let foreign = Server::new("first-foreign");
        let folder = foreign.dir.join("disk/airgap-store");
        fs::create_dir(&folder).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(folder.join("notes.txt"), "keep").unwrap();
        let error = foreign.attempt("one").err().unwrap();
        assert!(error.contains("not Airgap backups"), "{error}");
        assert!(!foreign.key().exists());
    }

    #[test]
    fn only_a_store_that_its_path_still_leads_to_is_selected() {
        let server = Server::new("first-live");
        let (store, _) = server.attempt("one").unwrap();
        let selected = server.dir.join("etc/primary.json");
        let disk = server.dir.join("disk");
        let live = || repository::pin_test(&store.path);
        let attempt = |live: &dyn Fn() -> Res<Pinned>, open: Res<()>| {
            let commit = || fs::write(&selected, "{}").map_err(io_error);
            select(&store, live, commit, || open, &selected)
        };

        // The share came back as another one, with a folder of the same name.
        fs::rename(&disk, server.dir.join("gone")).unwrap();
        let error = attempt(&live, Ok(())).unwrap_err();
        assert!(error.contains("reconnected during its setup"), "{error}");
        fs::create_dir_all(&store.path).unwrap();
        let error = attempt(&live, Ok(())).unwrap_err();
        assert!(error.contains("reconnected during its setup"), "{error}");
        assert!(!selected.exists());
        fs::remove_dir_all(&disk).unwrap();
        fs::rename(server.dir.join("gone"), &disk).unwrap();

        // It went away right after the selection.
        let error = attempt(&live, Err("not mounted".into())).unwrap_err();
        assert_eq!(error, "not mounted");
        assert!(!selected.exists());
        // The receipt stays, so the next try finishes the same store.
        let (again, _) = server.attempt("one").unwrap();
        assert_eq!(again.path, store.path);
        attempt(&live, Ok(())).unwrap();
        assert!(selected.exists());
    }

    #[test]
    fn room_covers_the_estimate_and_the_reserve() {
        check_room(16_000_000_000, 1_000_000_000, 15_000_000_000).unwrap();
        assert!(check_room(15_999_999_999, 1_000_000_000, 15_000_000_000).is_err());
        assert!(check_room(15_100_000_000, 0, 15_000_000_000).is_err());
        assert!(check_room(u64::MAX, u64::MAX, 1).is_err());
        assert_eq!(
            repository::capacity::shared_reserve(40_000_000_000),
            15_000_000_000
        );
        assert_eq!(
            repository::capacity::shared_reserve(400_000_000_000),
            40_000_000_000
        );
    }
}
