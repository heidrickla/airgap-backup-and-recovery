use super::*;
use crate::testdir::TempDir;

#[test]
fn a_reviewed_root_must_keep_its_path_mount_and_directory_identity() {
    let tmp = TempDir::new("primary-volume-change");
    let working = tmp.join("working");
    fs::create_dir(&working).unwrap();
    let before = [repository::pin_test(&working).unwrap()];
    same_roots(&before, &[repository::pin_test(&working).unwrap()]).unwrap();
    assert!(same_roots(&before, &[]).is_err());
    let mut changed_path = repository::pin_test(&working).unwrap();
    changed_path.path = tmp.join("other");
    assert!(same_roots(&before, &[changed_path]).is_err());
    let mut changed_mount = repository::pin_test(&working).unwrap();
    changed_mount.mount_id = None;
    assert!(same_roots(&before, &[changed_mount]).is_err());
    fs::rename(&working, tmp.join("old")).unwrap();
    fs::create_dir(&working).unwrap();
    assert!(same_roots(&before, &[repository::pin_test(&working).unwrap()]).is_err());
}

#[test]
fn transfer_verifies_and_resumes_before_publish() {
    let source = TempDir::new("primary-from");
    let target = TempDir::new("primary-to");
    fs::create_dir(target.join("tmp")).unwrap();
    fs::write(source.join("config.json"), b"cfg").unwrap();
    fs::write(source.join("other"), b"point").unwrap();
    let wanted = BTreeMap::from([
        (PathBuf::from("config.json"), 3),
        (PathBuf::from("other"), 5),
    ]);
    let present = BTreeMap::from([(PathBuf::from("config.json"), 3)]);
    let read = |name: &Path| checked_file(&source.join(name));
    fs::write(target.join("config.json"), b"cfg").unwrap();
    assert_eq!(
        transfer(read, &target.0, &wanted, &present, |_| Ok(u64::MAX)),
        Ok(5)
    );
    assert_eq!(fs::read(target.join("other")).unwrap(), b"point");
    assert_eq!(
        transfer(read, &target.0, &wanted, &wanted, |_| Ok(u64::MAX)),
        Ok(0)
    );
    fs::write(target.join("other"), b"wrong").unwrap();
    assert!(
        transfer(read, &target.0, &wanted, &wanted, |_| panic!(
            "conflict reached write preflight"
        ))
        .is_err()
    );
    assert_eq!(fs::read(target.join("other")).unwrap(), b"wrong");
    assert_eq!(fs::read(source.join("other")).unwrap(), b"point");
}

#[test]
fn a_short_copy_never_publishes_its_final_filename() {
    let source = TempDir::new("primary-short-from");
    let target = TempDir::new("primary-short-to");
    fs::create_dir(target.join("tmp")).unwrap();
    fs::write(source.join("config.json"), b"x").unwrap();
    let wanted = BTreeMap::from([(PathBuf::from("config.json"), 3)]);
    assert!(
        transfer(
            |name| checked_file(&source.join(name)),
            &target.0,
            &wanted,
            &BTreeMap::new(),
            |_| Ok(u64::MAX)
        )
        .is_err()
    );
    assert!(!target.join("config.json").exists());
    assert_eq!(fs::read_dir(target.join("tmp")).unwrap().count(), 0);
}

#[test]
fn selection_publication_uses_private_atomic_replacement() {
    let dir = TempDir::new("primary-pointer");
    let path = dir.join("primary.json");
    fs::create_dir(&path).unwrap();
    fs::write(path.join("prior"), b"retained").unwrap();
    assert!(publish(&path, b"candidate", None).is_err());
    assert_eq!(fs::read(path.join("prior")).unwrap(), b"retained");
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    let record = dir.join("selection");
    fs::write(&record, b"old").unwrap();
    publish(&record, b"new", None).unwrap();
    assert_eq!(fs::read(&record).unwrap(), b"new");
    assert_eq!(
        fs::metadata(&record).unwrap().permissions().mode() & 0o777,
        0o640
    );
}

#[test]
fn pool_consolidation_preserves_source_and_restores_packs_from_both_volumes() {
    use crate::{
        hash::Cpu,
        store::{IngestStats, snapshot::Snapshot},
    };
    let scratch = TempDir::new("capacity-consolidation");
    let primary = scratch.join("primary");
    let extra = scratch.join("extra");
    let target = scratch.join("target");
    let key = [37u8; 32];
    for path in [&primary, &extra, &target] {
        fs::create_dir(path).unwrap();
    }
    Repo::init(&primary, &key, 16 << 10, 256 << 10).unwrap();
    let mut repo = Repo::open(&primary, &key).unwrap();
    let data = [
        b"main repository data".as_slice(),
        b"data on capacity volume".as_slice(),
    ];
    let mut names = Vec::new();
    for (i, contents) in data.into_iter().enumerate() {
        let mut writer = repo.writer();
        let file = writer
            .ingest("disk0.raw", contents, &Cpu, &mut IngestStats::default())
            .unwrap();
        let snapshot = Snapshot {
            vm: format!("fixture-{i}"),
            run: "20261214-001200".into(),
            time: "2026-12-14T00:12:00Z".into(),
            meta: json!({}),
            files: vec![file],
        };
        writer.commit(&snapshot).unwrap();
        names.push(snapshot.name());
    }
    let config = repo.cfg.clone();
    drop(repo);

    let digest = repository::config_digest(&primary).unwrap();
    let primary_pin = repository::pin_test(&primary).unwrap();
    let extra_pin = repository::pin_test(&extra).unwrap();
    let target_pin = repository::pin_test(&target).unwrap();
    let first_inventory = inventory(&primary_pin, Contents::Primary).unwrap();
    let second_pack = first_inventory
        .keys()
        .find(|p| p.starts_with("packs"))
        .unwrap();
    fs::create_dir_all(extra.join(second_pack.parent().unwrap())).unwrap();
    fs::create_dir(extra.join("tmp")).unwrap();
    fs::write(extra.join(capacity::MARKER), b"synthetic extent marker").unwrap();
    fs::rename(primary.join(second_pack), extra.join(second_pack)).unwrap();

    let live = Repo::open_pinned(
        vec![
            repository::pin_test(&primary).unwrap(),
            repository::pin_test(&extra).unwrap(),
        ],
        &key,
    )
    .unwrap();
    assert_eq!(verified_config(live).unwrap(), config);

    let pinned = [primary_pin, extra_pin];
    let files = source_files(&pinned).unwrap();
    assert_eq!(sizes(&files), first_inventory);
    assert_eq!(files[second_pack].volume, 1);
    let target_name = "a".repeat(32);
    let destination = prepare_generation(&target_pin, &target_name, true).unwrap();
    let copied = copy_verified(
        &pinned,
        &files,
        &destination,
        &config,
        &digest,
        &key,
        |_| Ok(u64::MAX),
    )
    .unwrap();
    assert_eq!(copied, first_inventory.values().sum::<u64>());
    let restored = Repo::open(&destination.io_path(), &key).unwrap();
    for (name, contents) in names.iter().zip(data) {
        let snapshot = restored.load_snapshot(name).unwrap();
        let mut output = vec![];
        restored
            .restore_file(&snapshot.files[0], &mut output)
            .unwrap();
        assert_eq!(output, contents);
    }
    assert!(extra.join(second_pack).exists());
    assert!(!primary.join(second_pack).exists());
    assert!(prepare_generation(&target_pin, &target_name, true).is_err());
    fs::copy(extra.join(second_pack), primary.join(second_pack)).unwrap();
    assert_eq!(
        source_files(&pinned).err().as_deref(),
        Some("the same logical repository file exists on more than one volume"),
    );
}

#[test]
fn capacity_inventory_refuses_a_symlinked_pack_and_foreign_manifest() {
    use std::os::unix::fs::symlink;
    let scratch = TempDir::new("capacity-foreign");
    let primary = scratch.join("primary");
    let extra = scratch.join("extra");
    fs::create_dir(&primary).unwrap();
    fs::create_dir_all(extra.join("packs/bb")).unwrap();
    fs::create_dir(extra.join("snapshots")).unwrap();
    let primary = repository::pin_test(&primary).unwrap();
    let extent = repository::pin_test(&extra).unwrap();
    let roots = [primary, extent];
    assert!(source_files(&roots).is_err());
    fs::remove_dir(extra.join("snapshots")).unwrap();
    let file = scratch.join("ordinary");
    fs::write(&file, b"unrelated").unwrap();
    symlink(
        &file,
        extra.join(format!("packs/bb/{}.pack", "b".repeat(32))),
    )
    .unwrap();
    assert!(source_files(&roots).is_err());
    assert_eq!(fs::read(file).unwrap(), b"unrelated");
}
