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
    let target_pin = repository::pin_test(&target).unwrap();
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
        transfer(read, &target_pin, &wanted, &present, None, |_| Ok(u64::MAX)),
        Ok(5)
    );
    assert_eq!(fs::read(target.join("other")).unwrap(), b"point");
    assert_eq!(
        transfer(read, &target_pin, &wanted, &wanted, None, |_| Ok(u64::MAX)),
        Ok(0)
    );
    fs::write(target.join("other"), b"wrong").unwrap();
    assert!(
        transfer(read, &target_pin, &wanted, &wanted, None, |_| panic!(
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
    let target_pin = repository::pin_test(&target).unwrap();
    fs::write(source.join("config.json"), b"x").unwrap();
    let wanted = BTreeMap::from([(PathBuf::from("config.json"), 3)]);
    assert!(
        transfer(
            |name| checked_file(&source.join(name)),
            &target_pin,
            &wanted,
            &BTreeMap::new(),
            None,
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
fn pool_consolidation_resumes_with_only_remaining_space_and_restores_both_volumes() {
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
    let now = crate::util::unix_now();
    let capture = now - 600;
    let mut names = Vec::new();
    for (i, contents) in data.into_iter().enumerate() {
        let mut writer = repo.writer();
        let file = writer
            .ingest("disk0.raw", contents, &Cpu, &mut IngestStats::default())
            .unwrap();
        let snapshot = Snapshot {
            vm: format!("fixture-{i}"),
            run: crate::util::stamp(capture),
            time: crate::util::rfc3339(capture + 25),
            meta: json!({"source_host":"lab", "source_datastore":"disk",
                "hardware":{"disks":[{"part":"disk0","capacity":contents.len()}]}}),
            files: vec![file],
        };
        writer.commit(&snapshot).unwrap();
        names.push(snapshot.name());
    }
    let hold = PathBuf::from(format!("snapshots/{}.rollup", names[0]));
    repo.promote_rollup(&names[0], 30, now).unwrap();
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
    let attempt =
        retry::Attempt::new(None, LOCAL_ID, &target_pin, &pinned, &files, &digest).unwrap();
    let destination = prepare_generation(&target_pin, "", Some(&attempt)).unwrap();
    let read = |name: &Path| {
        if name == Path::new("config.json") {
            return source_file(&pinned[0], name);
        }
        Err("interrupted after copying config.json".into())
    };
    let error = transfer(
        read,
        &destination.root,
        &first_inventory,
        &BTreeMap::new(),
        destination.staging.as_ref(),
        |_| Ok(u64::MAX),
    )
    .unwrap_err();
    assert_eq!(error, "interrupted after copying config.json");

    let config_path = destination.root.path.join("config.json");
    let original = config_path.metadata().unwrap();
    let scratch_path = destination.root.path.join("tmp/primary-transfer");
    fs::write(&scratch_path, b"interrupted bytes").unwrap();
    let owned_generation = destination.generation;
    let destination = prepare_generation(&target_pin, "", Some(&attempt)).unwrap();
    assert_eq!(destination.generation, owned_generation);
    let remaining = first_inventory.values().sum::<u64>() - original.len();
    let config_bytes = fs::read(&config_path).unwrap();
    let mut corrupt = config_bytes.clone();
    corrupt[0] ^= 1;
    for conflicting in [&corrupt[..], &config_bytes[..1]] {
        fs::write(&config_path, conflicting).unwrap();
        assert!(
            copy_verified(
                &pinned,
                &files,
                &destination,
                &config,
                &digest,
                &key,
                |_| panic!("conflicting committed data reached the space check"),
            )
            .is_err()
        );
        assert_eq!(fs::read(&config_path).unwrap(), conflicting);
        assert_eq!(fs::read(&scratch_path).unwrap(), b"interrupted bytes");
    }
    fs::write(&config_path, &config_bytes).unwrap();
    let unexpected = destination.root.path.join("tmp/foreign");
    fs::write(&unexpected, b"untouched").unwrap();
    assert!(
        copy_verified(
            &pinned,
            &files,
            &destination,
            &config,
            &digest,
            &key,
            |_| panic!("foreign temporary data reached the space check"),
        )
        .is_err()
    );
    assert_eq!(fs::read(&unexpected).unwrap(), b"untouched");
    fs::remove_file(&unexpected).unwrap();
    assert!(matches!(
        copy_verified(
            &pinned,
            &files,
            &destination,
            &config,
            &digest,
            &key,
            |_| Ok(crate::space::STORE.floor + remaining - 1),
        ),
        Err(error) if error.starts_with(crate::space::SPACE_MARK),
    ));
    assert!(!scratch_path.exists());
    fs::write(&scratch_path, b"interrupted bytes").unwrap();
    let copied = copy_verified(
        &pinned,
        &files,
        &destination,
        &config,
        &digest,
        &key,
        |_| {
            assert!(!scratch_path.exists());
            Ok(crate::space::STORE.floor + remaining)
        },
    )
    .unwrap();
    assert_eq!(copied, remaining);
    assert_eq!(config_path.metadata().unwrap().ino(), original.ino());
    let restored = Repo::open(&destination.root.io_path(), &key).unwrap();
    assert_eq!(
        restored.rollup_until(&names[0]).unwrap(),
        Some(capture + 30 * 86400)
    );
    assert!(
        restored
            .delete_snapshot(&names[0])
            .unwrap_err()
            .contains("protected")
    );
    assert_eq!(
        fs::read(primary.join(&hold)).unwrap(),
        fs::read(destination.root.path.join(&hold)).unwrap()
    );
    assert_eq!(
        fs::metadata(destination.root.path.join(&hold))
            .unwrap()
            .mode()
            & 0o777,
        0o600
    );
    for (name, contents) in names.iter().zip(data) {
        let manifest = PathBuf::from(format!("snapshots/{name}.snap"));
        assert!(files[&manifest].hold.is_none());
        assert_eq!(
            fs::metadata(destination.root.path.join(manifest))
                .unwrap()
                .mode()
                & 0o777,
            0o644
        );
        let snapshot = restored.load_snapshot(name).unwrap();
        let mut output = vec![];
        restored
            .restore_file(&snapshot.files[0], &mut output)
            .unwrap();
        assert_eq!(output, contents);
    }
    assert!(extra.join(second_pack).exists());
    assert!(!primary.join(second_pack).exists());
    fs::hard_link(&config_path, &scratch_path).unwrap();
    assert_eq!(
        copy_verified(
            &pinned,
            &files,
            &destination,
            &config,
            &digest,
            &key,
            |_| Ok(crate::space::STORE.floor)
        ),
        Ok(0)
    );
    assert!(!scratch_path.exists());
    assert_eq!(config_path.metadata().unwrap().ino(), original.ino());
    retry::retire(&destination.root).unwrap();
    let next = prepare_generation(&target_pin, "", Some(&attempt)).unwrap();
    assert_ne!(next.generation, destination.generation);
    assert_eq!(
        inventory(&destination.root, Contents::Destination).unwrap(),
        first_inventory
    );
    fs::write(destination.root.path.join(&hold), b"bad copy").unwrap();
    assert!(
        verified_config(restored)
            .err()
            .unwrap()
            .contains(&format!("rollup hold for {}", names[0]))
    );
    fs::copy(extra.join(second_pack), primary.join(second_pack)).unwrap();
    assert_eq!(
        source_files(&pinned).err().as_deref(),
        Some("the same logical repository file exists on more than one volume"),
    );
}

#[test]
fn pooled_retry_requires_its_original_source_and_destination_and_keeps_the_active_copy() {
    let target = TempDir::new("retry-target");
    let source = TempDir::new("retry-source");
    let extra = source.join("extra");
    fs::create_dir(&extra).unwrap();
    let target = repository::pin_test(&target).unwrap();
    let roots = [
        repository::pin_test(&source).unwrap(),
        repository::pin_test(&extra).unwrap(),
    ];
    let files = SourceFiles::new();
    let attempt = retry::Attempt::new(None, "target", &target, &roots, &files, "digest").unwrap();
    let previous = prepare_generation(&target, &"a".repeat(32), None).unwrap();
    let destination = prepare_generation(&target, "", Some(&attempt)).unwrap();
    let marker = Path::new("tmp/.airgap-primary-retry");
    fs::copy(
        destination.root.path.join(marker),
        previous.root.path.join(marker),
    )
    .unwrap();
    assert!(attempt.resume(&previous.root).unwrap().is_none());
    assert_eq!(
        prepare_generation(&target, "", Some(&attempt))
            .unwrap()
            .generation,
        destination.generation
    );
    let staged_tmp = destination.root.path.join("tmp");
    let moved_tmp = source.join("original-tmp");
    fs::rename(&staged_tmp, &moved_tmp).unwrap();
    fs::create_dir(&staged_tmp).unwrap();
    let foreign_scratch = staged_tmp.join("primary-transfer");
    fs::write(&foreign_scratch, b"foreign").unwrap();
    assert!(
        transfer(
            |_| panic!("a replaced temporary directory reached the source"),
            &destination.root,
            &BTreeMap::new(),
            &BTreeMap::new(),
            destination.staging.as_ref(),
            |_| panic!("a replaced temporary directory reached the space check"),
        )
        .is_err()
    );
    assert_eq!(fs::read(&foreign_scratch).unwrap(), b"foreign");
    fs::remove_file(foreign_scratch).unwrap();
    fs::remove_dir(&staged_tmp).unwrap();
    fs::rename(moved_tmp, staged_tmp).unwrap();

    fs::rename(&extra, source.join("original-extra")).unwrap();
    fs::create_dir(&extra).unwrap();
    let roots = [
        repository::pin_test(&source).unwrap(),
        repository::pin_test(&extra).unwrap(),
    ];
    let changed = retry::Attempt::new(None, "target", &target, &roots, &files, "digest").unwrap();
    assert!(changed.resume(&destination.root).unwrap().is_none());
    assert_ne!(
        prepare_generation(&target, "", Some(&changed))
            .unwrap()
            .generation,
        destination.generation
    );

    let active = prepare_generation(&target, &"b".repeat(32), None).unwrap();
    let active_roots = [
        repository::pin_test(&active.root.path).unwrap(),
        repository::pin_test(&extra).unwrap(),
    ];
    let active_attempt =
        retry::Attempt::new(None, "target", &target, &active_roots, &files, "digest").unwrap();
    active_attempt.remember(&active.root).unwrap();
    assert!(active_attempt.resume(&active.root).unwrap().is_none());
    assert_ne!(
        prepare_generation(&target, "", Some(&active_attempt))
            .unwrap()
            .generation,
        active.generation
    );
    let unrelated = target.path.join("foreign");
    fs::write(&unrelated, b"untouched").unwrap();
    assert!(prepare_generation(&target, "", Some(&changed)).is_err());
    assert_eq!(fs::read(unrelated).unwrap(), b"untouched");
    assert!(previous.root.path.join(marker).is_file());
}

#[test]
fn metadata_permissions_follow_the_console_group_and_reject_shared_writes() {
    for (mode, group, other, unknown) in [
        (0o755, true, true, true),
        (0o750, true, false, false),
        (0o705, false, true, false),
        (0o745, false, true, false),
        (0o751, true, false, false),
        (0o775, false, false, false),
        (0o757, false, false, false),
    ] {
        for (gid, allowed) in [(Some(7), group), (Some(9), other), (None, unknown)] {
            assert_eq!(
                check_metadata_access(mode, 7, gid).is_ok(),
                allowed,
                "{mode:o} {gid:?}"
            );
        }
    }
}

#[test]
fn migrated_metadata_is_visible_to_the_console_and_existing_permissions_are_preserved() {
    let scratch = TempDir::new("primary-group-access");
    let base = repository::pin_test(&scratch).unwrap();
    let too_long = "a".repeat(300);
    let error = metadata_dir(&base, &too_long).err().unwrap();
    assert!(error.starts_with("cannot inspect repository directory"));
    assert!(fs::read_dir(&scratch).unwrap().next().is_none());
    let generation = "d".repeat(32);
    let dest = prepare_generation(&base, &generation, None).unwrap();
    for child in ["", "packs", "snapshots", "tmp"] {
        assert_eq!(
            fs::metadata(dest.root.path.join(child)).unwrap().mode() & 0o777,
            0o755
        );
    }
    fs::set_permissions(
        dest.root.path.join("snapshots"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    assert!(prepare_generation(&base, &generation, None).is_err());
    assert_eq!(
        fs::metadata(dest.root.path.join("snapshots"))
            .unwrap()
            .mode()
            & 0o777,
        0o700
    );
}

#[test]
fn same_size_renewal_invalidates_both_generation_and_retry_identity() {
    let source = TempDir::new("hold-source");
    let base = TempDir::new("hold-target");
    let dir = source.join("snapshots");
    fs::create_dir(&dir).unwrap();
    let path = dir.join("20261214-001200_sample.rollup");
    fs::write(&path, b"first").unwrap();
    let roots = [repository::pin_test(&source).unwrap()];
    let target = repository::pin_test(&base).unwrap();
    let before = source_files(&roots).unwrap();
    let attempt =
        |files| retry::Attempt::new(None, LOCAL_ID, &target, &roots, files, "cfg").unwrap();
    let copy = prepare_generation(&target, "", Some(&attempt(&before))).unwrap();
    check_holds(&roots[0], &before).unwrap();
    fs::write(&path, b"later").unwrap();
    let after = source_files(&roots).unwrap();
    assert!(check_holds(&roots[0], &before).is_err());
    assert_ne!(generation_id("cfg", &after), generation_id("cfg", &before));
    assert!(attempt(&after).resume(&copy.root).unwrap().is_none());
    assert!(attempt(&before).resume(&copy.root).unwrap().is_some());
    fs::write(&path, vec![1; crate::store::rollup::MAX_RECORD as usize]).unwrap();
    assert!(source_files(&roots).is_ok());
    fs::write(
        &path,
        vec![1; crate::store::rollup::MAX_RECORD as usize + 1],
    )
    .unwrap();
    assert!(source_files(&roots).is_err());
    fs::rename(&path, dir.join("bad.rollup")).unwrap();
    assert!(inventory(&roots[0], Contents::Primary).is_err());
    fs::remove_file(dir.join("bad.rollup")).unwrap();
    std::os::unix::fs::symlink(source.join("elsewhere"), path).unwrap();
    assert!(source_files(&roots).is_err());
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
