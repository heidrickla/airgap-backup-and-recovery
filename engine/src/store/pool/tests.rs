use super::*;
use crate::{
    hash::{Cpu, pseudo_random},
    store::{
        IngestStats, pack_name,
        snapshot::Snapshot,
        tests::{TempDir, backup, pack_of, reopen, small_repo},
    },
};
use std::{
    collections::BTreeMap,
    fs::FileTimes,
    os::unix::fs::symlink,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

type FreeSpace = Arc<Mutex<BTreeMap<PathBuf, u64>>>;

fn capacity(repo: &mut Repo, free: &[(&Path, u64)]) -> FreeSpace {
    let free = Arc::new(Mutex::new(
        free.iter()
            .map(|(p, bytes)| ((*p).to_path_buf(), *bytes))
            .collect::<BTreeMap<_, _>>(),
    ));
    let sampled = free.clone();
    repo.space.free = Arc::new(move |root| {
        sampled
            .lock()
            .unwrap()
            .get(root)
            .copied()
            .ok_or("device not measured".into())
    });
    free
}

fn set(free: &FreeSpace, path: &Path, bytes: u64) {
    free.lock().unwrap().insert(path.into(), bytes);
}

#[test]
fn publication_supports_exclusive_links_and_keeps_collisions_intact() {
    let root = TempDir::new("publish-unsupported");
    let from = root.join("tmp");
    let to = root.join("packs");
    fs::create_dir(&from).unwrap();
    fs::create_dir(&to).unwrap();
    let tmp = directory(&from).unwrap();
    let packs = directory(&to).unwrap();
    let source = Path::new("source");
    let name = Path::new("dest");
    let failed = |code| {
        finish_move(
            &tmp,
            source,
            &packs,
            name,
            Some(io::Error::from_raw_os_error(code)),
        )
    };
    fs::write(from.join(source), b"first").unwrap();
    for code in [libc::EIO, libc::EACCES, libc::EXDEV, libc::EEXIST] {
        assert!(failed(code).is_err());
        assert!(!to.join(name).exists());
        assert_eq!(fs::read(from.join(source)).unwrap(), b"first");
    }
    for code in [libc::EOPNOTSUPP, libc::ENOSYS, libc::EINVAL] {
        fs::write(from.join(source), b"first").unwrap();
        failed(code).unwrap();
        assert!(!from.join(source).exists());
        fs::write(from.join(source), b"second").unwrap();
        assert!(failed(code).is_err());
        assert!(rename_new(&tmp, source, &packs, name).is_err());
        assert_eq!(fs::read(to.join(name)).unwrap(), b"first");
        assert_eq!(fs::read(from.join(source)).unwrap(), b"second");
        fs::remove_file(to.join(name)).unwrap();
    }
    rename_new(&tmp, source, &packs, name).unwrap();
    assert!(!from.join(source).exists());
    assert_eq!(fs::read(to.join(name)).unwrap(), b"second");
}

#[test]
fn pack_opens_require_one_real_filename_inside_its_volume() {
    let root = TempDir::new("pool-basename");
    let repo = small_repo(&root);
    let packs = directory(&root.join("packs")).unwrap();
    fs::create_dir(root.join("packs/sub")).unwrap();
    fs::write(root.join("packs/sub/other"), b"other").unwrap();
    fs::write(root.join("packs/data"), b"pack").unwrap();
    symlink("data", root.join("packs/link")).unwrap();
    for name in ["link", "sub", "sub/other", "../config.json", ".", "..", ""] {
        assert!(regular(&packs, Path::new(name)).is_err(), "{name}");
    }
    assert_eq!(
        regular(&packs, Path::new("data"))
            .unwrap()
            .metadata()
            .unwrap()
            .len(),
        4
    );
    assert!(repo.relative(&root).is_err());
    assert!(repo.relative(&root.join("packs/../config.json")).is_err());
    assert!(repo.relative(Path::new("/an-unrelated-volume")).is_err());
    assert_eq!(
        repo.relative(&root.join("packs/data")).unwrap(),
        Path::new("packs/data")
    );
}

#[test]
fn pack_placement_honors_exact_reserves_and_has_stable_ties() {
    let primary = TempDir::new("primary-near-reserve");
    let second = TempDir::new("extent-near-reserve");
    let mut repo = small_repo(&primary);
    repo.space.ingest_floor = 512;
    repo.add_test_volume(&second, 128, true);
    let free = capacity(&mut repo, &[(&primary, 512 + 2048), (&second, 128 + 2048)]);
    let (volume, usable) = repo.packing_volume(2048, true).unwrap();
    assert_eq!(volume.root, primary.0);
    assert_eq!(usable, 2048);
    set(&free, &primary, 512 + 2047);
    assert_eq!(repo.packing_volume(2048, true).unwrap().0.root, second.0);
    set(&free, &second, 128 + 2047);
    assert!(repo.packing_volume(2048, true).is_err());
    set(&free, &primary, 511);
    set(&free, &second, 127);
    assert!(repo.packing_volume(0, false).is_err());
    set(&free, &primary, 512);
    assert_eq!(repo.packing_volume(0, false).unwrap().0.root, primary.0);
    set(&free, &second, 129);
    assert_eq!(repo.packing_volume(1, true).unwrap().0.root, second.0);
    repo.volumes[1].enabled = false;
    assert!(repo.packing_volume(1, true).is_err());
}

#[test]
fn placement_uses_usable_space_and_rechecks_after_pause_and_resume() {
    let root = TempDir::new("pool-primary");
    let more_usable = TempDir::new("pool-best");
    let more_raw = TempDir::new("pool-large-reserve");
    let unreadable = TempDir::new("pool-unknown-space");
    let mut repo = small_repo(&root);
    repo.space.ingest_floor = 384 << 10;
    repo.add_test_volume(&more_usable, 128 << 10, true);
    repo.add_test_volume(&more_raw, 32 << 20, false);
    repo.add_test_volume(&unreadable, 0, true);
    let free = capacity(
        &mut repo,
        &[
            (&root, 512 << 10),
            (&more_usable, 768 << 10),
            (&more_raw, (32 << 20) + (512 << 10)),
        ],
    );
    assert_eq!(
        repo.roots(),
        [
            root.0.clone(),
            more_usable.0.clone(),
            more_raw.0.clone(),
            unreadable.0.clone()
        ]
    );
    repo.preflight_pack().unwrap();

    let bytes = pseudo_random(81, 24 << 10);
    let s = backup(&mut repo, "vm", "20261214-010000", &[("disk.raw", &bytes)]);
    let member = pack_of(&repo, &s);
    assert!(member.starts_with(&more_usable.0));
    assert!(repo.relative(&member).unwrap().starts_with("packs"));
    assert!(
        root.join("snapshots")
            .join(format!("{}.snap", s.name()))
            .is_file()
    );
    assert!(!more_usable.join("snapshots").exists());

    repo.volumes[1].enabled = false;
    assert!(crate::space::is_space_error(
        &repo.preflight_pack().unwrap_err()
    ));
    let mut restored = Vec::new();
    repo.restore_file(&s.files[0], &mut restored).unwrap();
    assert_eq!(restored, bytes);

    repo.volumes[2].enabled = true;
    set(&free, &more_raw, (32 << 20) + (768 << 10));
    let snapshot = backup(
        &mut repo,
        "vm",
        "20261214-020000",
        &[("disk.raw", &pseudo_random(82, 24 << 10))],
    );
    assert!(pack_of(&repo, &snapshot).starts_with(&more_raw.0));
    set(&free, &root, 40 << 20);
    let next = backup(
        &mut repo,
        "vm",
        "20261214-030000",
        &[("disk.raw", &pseudo_random(83, 24 << 10))],
    );
    assert!(pack_of(&repo, &next).starts_with(&root.0));
}

#[test]
fn an_open_pack_stays_on_its_original_volume_through_commit() {
    let root = TempDir::new("pool-pack-primary");
    let extra = TempDir::new("pool-pack-extra");
    let mut repo = small_repo(&root);
    repo.add_test_volume(&extra, 0, true);
    let free = capacity(&mut repo, &[(&root, 64 << 10), (&extra, 20 << 20)]);
    let mut writer = repo.writer();
    let bytes = pseudo_random(84, 16 << 10);
    let file = writer
        .ingest("disk.raw", &bytes[..], &Cpu, &mut IngestStats::default())
        .unwrap();
    assert_eq!(fs::read_dir(extra.join("tmp")).unwrap().count(), 1);
    assert_eq!(fs::read_dir(root.join("tmp")).unwrap().count(), 0);
    set(&free, &extra, 0);
    set(&free, &root, 1 << 30);
    let snap = Snapshot {
        run: "20261214-040000".into(),
        vm: "vm".into(),
        time: "2026-12-14T04:00:00Z".into(),
        files: vec![file],
        meta: serde_json::json!({}),
    };
    writer.commit(&snap).unwrap();
    assert!(pack_of(&repo, &snap).starts_with(&extra.0));
    assert_eq!(fs::read_dir(extra.join("tmp")).unwrap().count(), 0);
    assert!(repo.verify().errors.is_empty());
}

#[test]
fn pooled_gc_rewrites_onto_an_enabled_volume_after_mounts_release_the_pack() {
    let root = TempDir::new("pool-gc-primary");
    let extra = TempDir::new("pool-gc-extra");
    let mut repo = small_repo(&root);
    repo.add_test_volume(&extra, 0, true);
    let free = capacity(&mut repo, &[(&root, 32 << 10), (&extra, 4 << 20)]);
    let mut writer = repo.writer();
    let live = pseudo_random(85, 12 << 10);
    let mut stats = IngestStats::default();
    let member = writer
        .ingest("keep.raw", &live[..], &Cpu, &mut stats)
        .unwrap();
    writer
        .ingest(
            "drop.raw",
            &pseudo_random(86, 100 << 10)[..],
            &Cpu,
            &mut stats,
        )
        .unwrap();
    let snap = Snapshot {
        run: "20261214-050000".into(),
        vm: "vm".into(),
        time: "2026-12-14T05:00:00Z".into(),
        files: vec![member],
        meta: serde_json::json!({}),
    };
    writer.commit(&snap).unwrap();
    let old_pack = pack_of(&repo, &snap);
    assert!(old_pack.starts_with(&extra.0));
    repo.volumes[1].enabled = false;
    set(&free, &root, 4 << 20);
    assert_eq!(repo.gc_pinned(&[snap.name()]).unwrap().pinned_packs, 1);
    assert!(old_pack.exists());
    assert_eq!(repo.gc().unwrap().compacted_packs, 1);
    assert!(!old_pack.exists());
    assert!(pack_of(&repo, &snap).starts_with(&root.0));
    let mut restored = Vec::new();
    repo.restore_file(&snap.files[0], &mut restored).unwrap();
    assert_eq!(restored, live);
}

#[test]
fn verify_notices_later_packs_and_gc_sweeps_and_quarantines_per_volume() {
    let root = TempDir::new("pool-clean-primary");
    let extra = TempDir::new("pool-clean-extra");
    let mut repo = small_repo(&root);
    repo.add_test_volume(&extra, 0, true);
    capacity(&mut repo, &[(&root, 32 << 10), (&extra, 4 << 20)]);
    let mut reader = reopen(&root);
    reader.add_test_volume(&extra, 0, false);
    let snap = backup(
        &mut repo,
        "vm",
        "20261214-060000",
        &[("disk.raw", &pseudo_random(87, 16 << 10))],
    );
    assert_eq!(reader.verify().snapshots, 1);
    assert!(reader.verify().errors.is_empty());
    let pack = pack_of(&repo, &snap);
    let name = pack_name(&pack);
    fs::write(&pack, b"broken").unwrap();
    repo.reload().unwrap();
    for volume in [&root, &extra] {
        let tmp = volume.join("tmp/old.pack");
        fs::write(&tmp, b"old").unwrap();
        let when = SystemTime::now() - Duration::from_secs(120_000);
        File::options()
            .write(true)
            .open(&tmp)
            .unwrap()
            .set_times(FileTimes::new().set_modified(when))
            .unwrap();
    }
    let blocked = repo.gc().unwrap();
    assert_eq!(blocked.blocked.unwrap().snapshot, snap.name());
    assert_eq!(blocked.tmp_swept, 0);
    assert_eq!(fs::read(&pack).unwrap(), b"broken");
    assert!(extra.join("tmp/old.pack").is_file());

    repo.delete_snapshot(&snap.name()).unwrap();
    let report = repo.gc().unwrap();
    assert_eq!(report.tmp_swept, 2);
    assert_eq!(report.quarantined, [name]);
    assert!(!pack.exists());
    assert!(!root.join("quarantine").exists());
    let record = &repo.quarantined()[0];
    assert!(Path::new(record["path"].as_str().unwrap()).starts_with(&extra.0));
}

#[test]
fn duplicate_pack_ids_and_linked_or_missing_member_directories_fail_closed() {
    let root = TempDir::new("pool-check-primary");
    let extra = TempDir::new("pool-check-extra");
    let mut repo = small_repo(&root);
    repo.add_test_volume(&extra, 0, true);
    capacity(&mut repo, &[(&root, 32 << 10), (&extra, 4 << 20)]);
    let snap = backup(
        &mut repo,
        "vm",
        "20261214-070000",
        &[("disk.raw", &pseudo_random(88, 16 << 10))],
    );
    let pack = pack_of(&repo, &snap);
    let logical = repo.relative(&pack).unwrap();
    let duplicate = root.join(&logical);
    fs::create_dir_all(duplicate.parent().unwrap()).unwrap();
    fs::write(&duplicate, b"not a valid pack but still a duplicate ID").unwrap();
    assert!(
        repo.reload()
            .unwrap_err()
            .contains("duplicate repository pack ID")
    );
    fs::remove_file(duplicate).unwrap();

    let renamed = extra.join("moved-packs");
    fs::rename(extra.join("packs"), &renamed).unwrap();
    let report = repo.gc().unwrap();
    let reason = report
        .deferred
        .expect("cleanup must stop when a volume is missing");
    assert!(reason.contains("check repository volumes"), "{reason}");
    assert!(reason.contains("packs"), "{reason}");
    assert_eq!(report.packs_deleted, 0);
    symlink(&renamed, extra.join("packs")).unwrap();
    assert!(repo.read_chunk(&snap.files[0].chunks[0].0).is_err());
    assert!(repo.reload().is_err());
    fs::remove_file(extra.join("packs")).unwrap();
    fs::rename(renamed, extra.join("packs")).unwrap();
    repo.reload().unwrap();
    assert!(repo.verify().errors.is_empty());
}

#[test]
fn space_estimates_include_the_largest_readable_pack_index() {
    use crate::store::pack::PackWriter;
    let entries = ((16 << 20) - 24 - 16) / 48;
    let payload = 41 * entries as u64;
    let bytes = 8 + payload + 16_777_192 + 20;
    assert_eq!(PackWriter::initial_size(payload, entries).unwrap(), bytes);
    assert!(PackWriter::initial_size(payload, entries + 1).is_err());
    assert!(PackWriter::initial_size(u64::MAX, 1).is_err());
}

#[test]
fn ingest_fits_sealed_bytes_and_reuses_the_first_pack_after_a_capacity_failure() {
    let first = pseudo_random(89, 1024);
    let second = pseudo_random(90, 1024);
    let files: [(&str, &[u8]); 2] = [("first.raw", &first), ("second.raw", &second)];
    let roomy = TempDir::new("pool-pack-size-control");
    let mut control = small_repo(&roomy);
    backup(&mut control, "vm", "20261214-080000", &files);
    assert_eq!(control.packs.len(), 1);
    let size = fs::metadata(&control.packs[0].path).unwrap().len();
    let last = control.packs[0].entries.last().unwrap();
    let target = last.offset + u64::from(last.sealed_len);

    for usable in [size, size - 1] {
        let root = TempDir::new("pool-pack-size-primary");
        let extra = TempDir::new("pool-pack-size-member");
        let mut repo = small_repo(&root);
        let reserve = 4096;
        repo.cfg.pack_target = target;
        repo.space.ingest_floor = reserve;
        repo.add_test_volume(&extra, reserve, true);
        let free = capacity(&mut repo, &[(&root, reserve), (&extra, reserve + usable)]);
        let quota = repo.space.free.clone();
        repo.space.free = Arc::new(move |path| {
            let used = crate::store::tests::du(&path.join("packs"));
            quota(path).map(|free| free.saturating_sub(used))
        });

        repo.preflight_pack().unwrap();
        if usable == size {
            backup(&mut repo, "vm", "20261214-080000", &files);
            assert_eq!(repo.packs.len(), 1);
            assert_eq!(fs::metadata(&repo.packs[0].path).unwrap().len(), size);
            assert_eq!((repo.space.free)(&extra).unwrap(), reserve);
            continue;
        }

        let mut writer = repo.writer();
        let mut stats = IngestStats::default();
        let entry = writer
            .ingest("first.raw", &first[..], &Cpu, &mut stats)
            .unwrap();
        let error = writer
            .ingest("second.raw", &second[..], &Cpu, &mut stats)
            .unwrap_err();
        assert!(crate::space::is_space_error(&error), "{error}");
        writer.abandon();
        assert!(repo.list_snapshots().unwrap().is_empty());
        assert_eq!(fs::read_dir(extra.join("tmp")).unwrap().count(), 0);
        assert!((repo.space.free)(&extra).unwrap() >= reserve);
        let saved = repo.packs[repo.index[&entry.chunks[0].0].pack].name.clone();

        set(&free, &extra, reserve + size * 2);
        let snapshot = backup(&mut repo, "vm", "20261214-080000", &files);
        assert_eq!(repo.packs.len(), 2);
        assert_eq!(repo.packs[repo.index[&entry.chunks[0].0].pack].name, saved);
        for (file, (_, expected)) in snapshot.files.iter().zip(files) {
            let mut restored = Vec::new();
            repo.restore_file(file, &mut restored).unwrap();
            assert_eq!(restored, expected);
        }
        assert!(repo.verify().errors.is_empty());
    }
}

#[test]
fn gc_keeps_a_legacy_source_until_its_sealed_replacement_fits() {
    let root = TempDir::new("pool-legacy-primary");
    let extra = TempDir::new("pool-legacy-member");
    let mut repo = small_repo(&root);
    let live = pseudo_random(91, 2048);
    let mut snapshot = backup(
        &mut repo,
        "vm",
        "20261214-090000",
        &[("live.raw", &live), ("dead.raw", &pseudo_random(92, 8192))],
    );
    let old = pack_of(&repo, &snapshot);
    assert_eq!(repo.packs.len(), 1);
    repo.delete_snapshot(&snapshot.name()).unwrap();
    snapshot.files.truncate(1);
    repo.save_snapshot(&snapshot).unwrap();

    let entry = repo.index[&snapshot.files[0].chunks[0].0];
    let size = PackWriter::initial_size(u64::from(entry.sealed_len), 1).unwrap();
    assert!(size > 1024);
    repo.cfg.pack_target = 512;
    let reserve = 4096;
    repo.space.ingest_floor = reserve;
    repo.add_test_volume(&extra, reserve, true);
    let free = capacity(&mut repo, &[(&root, reserve), (&extra, reserve + size - 1)]);
    let report = repo.gc().unwrap();
    assert_eq!(report.packs_written, 0);
    assert!(crate::space::is_space_error(
        &report.compaction_skipped.unwrap()
    ));
    assert!(old.is_file());
    assert_eq!(fs::read_dir(extra.join("tmp")).unwrap().count(), 0);

    set(&free, &extra, reserve + size);
    let report = repo.gc().unwrap();
    assert_eq!(report.compacted_packs, 1);
    assert!(!old.exists());
    let replacement = pack_of(&repo, &snapshot);
    assert!(replacement.starts_with(&extra.0));
    assert_eq!(fs::metadata(&replacement).unwrap().len(), size);
    let mut restored = Vec::new();
    repo.restore_file(&snapshot.files[0], &mut restored)
        .unwrap();
    assert_eq!(restored, live);
    assert!(repo.verify().errors.is_empty());
}
