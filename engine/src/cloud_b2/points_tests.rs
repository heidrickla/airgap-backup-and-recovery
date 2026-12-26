//! A job's points copied to B2 on their own, and read back when B2 is all that is left.
use super::{mock::Mock, *};
use crate::{
    store::tests::{KEY, backup, disk_like, small_repo},
    testdir::TempDir,
};

const CAPS: [&str; 6] = [
    "readBucketRetentions",
    "listFiles",
    "readFiles",
    "writeFiles",
    "readFileRetentions",
    "writeFileRetentions",
];

fn archive(mock: &Mock, dir: &TempDir) -> Archive {
    if !mock.state().buckets.contains_key("fixture") {
        mock.add_bucket("fixture", true);
        mock.add_key("writer", &CAPS, Some("fixture"), Some("home/"));
    }
    let mut archive = Archive::connect(
        &mock.url,
        ("writer", "Kwritersecret"),
        "fixture",
        "home/",
        true,
        true,
    )
    .unwrap();
    archive.cache = dir.join("cache.json");
    archive
}

/// A new name for each copy, as the Console gives.
fn set() -> String {
    format!("set-{}", to_hex(&random::<6>()))
}

fn puts(mock: &Mock) -> usize {
    let mut state = mock.state();
    let n = state.calls.iter().filter(|c| *c == "PUT object").count();
    state.calls.clear();
    n
}

#[test]
fn a_point_that_is_only_in_b2_is_listed_staged_and_restored() {
    let mock = Mock::start();
    let dir = TempDir::new("b2-points");
    let work = TempDir::new("b2-points-work");
    let mut repo = small_repo(&dir);
    let (wanted, other) = (disk_like(1, 300_000), disk_like(2, 300_000));
    let point = backup(
        &mut repo,
        "mine",
        "20261201-100000",
        &[("disk.raw", &wanted)],
    );
    let foreign = backup(
        &mut repo,
        "other",
        "20261201-110000",
        &[("disk.raw", &other)],
    );
    let b2 = archive(&mock, &work);
    let asked = [&point.name(), "20261130-100000_mine"];
    let reply = b2
        .store_points(&mut repo, &set(), &asked, &KEY, TURN)
        .unwrap();
    assert_eq!(reply["status"], "online");
    assert_eq!(reply["points"], json!([point.name()]));
    assert_eq!(reply["missing"], json!(["20261130-100000_mine"]));
    drop(repo);
    fs::remove_dir_all(&dir.0).unwrap();

    // Everything from here on reads B2 alone, the way the console's archive page does.
    let listing = list_reply(b2.markers(None).unwrap(), true);
    let id = listing["sets"][0]["id"].as_str().unwrap();
    assert_eq!(reply["id"], id);
    let marker = b2.markers(Some(id)).unwrap().remove(id).unwrap();
    let commit = b2.read_commit(id, &marker, &KEY).unwrap();
    assert_eq!(b2.status(&commit).unwrap()["status"], "online");
    let private = work.join("private");
    DirBuilder::new().mode(0o700).create(&private).unwrap();
    let stage = private.join("stage");
    b2.stage(&commit, &stage).unwrap();
    let staged = Repo::open(&stage, &KEY).unwrap();
    assert_eq!(staged.list_snapshots().unwrap(), [point.name()]);
    assert_ne!(point.name(), foreign.name());
    let snapshot = staged.load_snapshot(&point.name()).unwrap();
    let mut bytes = Vec::new();
    staged.restore_file(&snapshot.files[0], &mut bytes).unwrap();
    assert!(bytes == wanted);
}

#[test]
fn jobs_share_what_is_uploaded_and_deleted_points_are_reported() {
    let mock = Mock::start();
    let dir = TempDir::new("b2-share");
    let work = TempDir::new("b2-share-work");
    let mut repo = small_repo(&dir);
    let data = disk_like(3, 200_000);
    let a = backup(&mut repo, "a", "20261201-100000", &[("d", &data)]);
    let b = backup(&mut repo, "b", "20261201-110000", &[("d", &data)]);
    let b2 = archive(&mock, &work);
    let mut copy = |name: &str| {
        b2.store_points(&mut repo, &set(), &[name], &KEY, TURN)
            .unwrap()
    };
    copy(&a.name());
    assert!(puts(&mock) >= 4, "config, a pack, the point and the commit");
    copy(&b.name());
    assert_eq!(puts(&mock), 2, "only the second point and its commit");
    // The first job's files are still remembered after the second job's copy.
    copy(&a.name());
    let reads = |mock: &Mock| {
        let calls = &mock.state().calls;
        calls.iter().filter(|c| *c == "GET object").count()
    };
    assert_eq!(reads(&mock), 1, "only the new commit is read back");
    assert_eq!(puts(&mock), 1, "only a new commit");
    let gone = copy("20261130-100000_a");
    assert_eq!(gone["status"], "nothing");
    assert_eq!(gone["missing"], json!(["20261130-100000_a"]));
    assert_eq!(puts(&mock), 0);
}

#[test]
fn an_interrupted_copy_continues_without_reading_uploads_back() {
    use super::mock::Fail;
    let mock = Mock::start();
    let dir = TempDir::new("b2-resume");
    let work = TempDir::new("b2-resume-work");
    let mut repo = small_repo(&dir);
    let point = backup(
        &mut repo,
        "vm",
        "20261201-100000",
        &[("d", &disk_like(4, 900_000))],
    );
    let b2 = archive(&mock, &work);
    let name = point.name();
    let mut plan = PointPlan::read(&repo, &[&name]).unwrap();
    // The commit is the last upload. Refusing it stops the copy after every file arrived.
    let files = plan.files(&repo).unwrap().len();
    mock.state()
        .fail
        .insert("GET object", (Fail::Refuse(403, "AccessDenied"), 1));
    assert!(
        b2.store_points(&mut repo, &set(), &[&name], &KEY, TURN)
            .is_err()
    );
    assert_eq!(puts(&mock), files + 1);
    assert!(b2.markers(None).unwrap().len() <= 1);
    b2.store_points(&mut repo, &set(), &[&name], &KEY, TURN)
        .unwrap();
    let state = mock.state();
    assert_eq!(state.calls.iter().filter(|c| *c == "PUT object").count(), 1);
    // One read of the new commit. Nothing uploaded earlier is downloaded again.
    assert_eq!(state.calls.iter().filter(|c| *c == "GET object").count(), 1);
}

#[test]
fn a_long_copy_gives_way_and_finishes_over_several_turns() {
    let mock = Mock::start();
    let dir = TempDir::new("b2-turns");
    let work = TempDir::new("b2-turns-work");
    let mut repo = small_repo(&dir);
    let point = backup(
        &mut repo,
        "vm",
        "20261201-100000",
        &[("d", &disk_like(5, 2_500_000))],
    );
    let b2 = archive(&mock, &work);
    let name = point.name();
    let mut plan = PointPlan::read(&repo, &[&name]).unwrap();
    let files = plan.files(&repo).unwrap().len();
    assert!(files > 6, "the first turn must leave work");
    let first = b2
        .store_points(&mut repo, &set(), &[&name], &KEY, Duration::ZERO)
        .unwrap();
    assert_eq!(first["status"], "continues");
    assert_eq!(first["points"], json!([]));
    assert!(
        b2.markers(None).unwrap().is_empty(),
        "no set is complete yet"
    );
    let before = puts(&mock);
    assert!(before > 0 && load_receipts(&b2.cache).unwrap().len() <= before);
    let done = b2
        .store_points(&mut repo, &set(), &[&name], &KEY, TURN)
        .unwrap();
    assert_eq!(done["points"], json!([point.name()]));
    assert_eq!(before + puts(&mock), files + 1);
}

#[test]
fn only_real_point_names_are_accepted() {
    let profile = json!({"credential":"B2_TEST","prefix":"home/"});
    for points in [&[][..], &["../../etc/passwd"][..], &["latest"][..]] {
        assert!(
            copy_points(&profile, "set", points)
                .unwrap_err()
                .contains("recovery points to copy")
        );
    }
}

/// Changes one byte in the middle of a stored chunk, as a failing disk does. The index and the
/// time of the file stay as they were.
fn damage(repo: &Repo, root: &std::path::Path, id: &crate::hash::Id) -> PathBuf {
    let (pack, offset) = repo.where_is(id);
    let path = crate::store::pack::pack_path(root, &pack);
    let time = fs::metadata(&path).unwrap().modified().unwrap();
    let mut bytes = fs::read(&path).unwrap();
    bytes[offset as usize + 30] ^= 1;
    fs::write(&path, bytes).unwrap();
    let file = File::options().write(true).open(&path).unwrap();
    file.set_modified(time).unwrap();
    path
}

#[test]
fn a_pack_that_cannot_be_restored_from_never_counts_as_copied() {
    let mock = Mock::start();
    let dir = TempDir::new("b2-damage");
    let work = TempDir::new("b2-damage-work");
    let mut repo = small_repo(&dir);
    let data = disk_like(6, 200_000);
    let point = backup(&mut repo, "vm", "20261201-100000", &[("d", &data)]);
    let b2 = archive(&mock, &work);
    let path = damage(&repo, &dir, &point.files[0].chunks[0].0);
    // The index of the pack still opens, and the file is as long as before.
    let mut repo = Repo::open(&dir, &KEY).unwrap();
    assert!(repo.bad_packs.is_empty());
    let copy = |repo: &mut Repo| b2.store_points(repo, &set(), &[&point.name()], &KEY, TURN);
    let refused = |reply: &Value| {
        assert_eq!(reply["failed"][0]["point"], json!(point.name()));
        let reason = reply["failed"][0]["reason"].as_str().unwrap();
        assert!(reason.contains("damaged"), "{reason}");
    };
    let reply = copy(&mut repo).unwrap();
    assert_eq!(reply["status"], "nothing");
    refused(&reply);
    assert!(b2.markers(None).unwrap().is_empty());
    let sent = |mock: &Mock| {
        let objects = &mock.state().objects;
        let bad = sha256_hex(&fs::read(&path).unwrap());
        objects.keys().any(|key| key.contains(&bad))
    };
    assert!(!sent(&mock), "a damaged pack is not sent");

    // The others are copied without it.
    let good = [
        backup(&mut repo, "aaa", "20261202-100000", &[("d", b"one")]).name(),
        backup(&mut repo, "zzz", "20261202-100000", &[("d", b"two")]).name(),
    ];
    let name = point.name();
    let asked = [&name, &good[0], &good[1]].map(String::as_str);
    let reply = b2
        .store_points(&mut repo, &set(), &asked, &KEY, TURN)
        .unwrap();
    assert_eq!(
        (&reply["status"], &reply["points"]),
        (&json!("online"), &json!(good))
    );
    refused(&reply);
    assert!(!sent(&mock), "nor is it sent with them");

    // The same data in another pack is as good.
    let again = TempDir::new("b2-damage-again");
    let mut other = small_repo(&again);
    let whole = backup(&mut other, "vm", "20261201-100000", &[("d", &data)]);
    assert_eq!(whole.files, point.files);
    for pack in &other.packs {
        let rel = pack.path.strip_prefix(&again.0).unwrap();
        fs::create_dir_all(dir.join(rel).parent().unwrap()).unwrap();
        fs::copy(&pack.path, dir.join(rel)).unwrap();
    }
    let mut repo = Repo::open(&dir, &KEY).unwrap();
    let reply = copy(&mut repo).unwrap();
    assert_eq!(reply["points"], json!([point.name()]));
    let id = reply["id"].as_str().unwrap();
    let marker = b2.markers(Some(id)).unwrap().remove(id).unwrap();
    let commit = b2.read_commit(id, &marker, &KEY).unwrap();
    let private = work.join("private");
    DirBuilder::new().mode(0o700).create(&private).unwrap();
    b2.stage(&commit, &private.join("stage")).unwrap();
    let staged = Repo::open(&private.join("stage"), &KEY).unwrap();
    let mut bytes = Vec::new();
    let snapshot = staged.load_snapshot(&point.name()).unwrap();
    staged.restore_file(&snapshot.files[0], &mut bytes).unwrap();
    assert!(bytes == data);
}

/// The archive of the whole store sends packs without looking into them. A job's copy does not
/// take its word for them, and looks once.
#[test]
fn an_unchecked_upload_is_checked_once() {
    let mock = Mock::start();
    let dir = TempDir::new("b2-unchecked");
    let work = TempDir::new("b2-unchecked-work");
    let mut repo = small_repo(&dir);
    let point = backup(
        &mut repo,
        "vm",
        "20261201-100000",
        &[("d", &disk_like(7, 90_000))],
    );
    let b2 = archive(&mock, &work);
    let mut receipts = BTreeMap::new();
    b2.upload(
        &closure(&repo).unwrap(),
        &BTreeMap::new(),
        util::unix_now(),
        SITE,
        None,
        |source, receipt| {
            receipts.insert(source.rel.clone(), receipt);
            Ok(())
        },
    )
    .unwrap();
    assert!(receipts.values().all(|receipt| !receipt.checked));
    save_receipts_locked(&b2.cache, &receipts).unwrap();
    puts(&mock);
    let copy = |repo: &mut Repo| b2.store_points(repo, &set(), &[&point.name()], &KEY, TURN);
    copy(&mut repo).unwrap();
    let reads = |call: &&String| *call == "GET object";
    assert_eq!(mock.state().calls.iter().filter(reads).count(), 1);
    assert_eq!(puts(&mock), 1, "what is there is not sent again");
    let known = load_receipts(&b2.cache).unwrap();
    assert!(known.len() > 2 && known.values().all(|receipt| receipt.checked));

    // A record from before says nothing about what is in the pack.
    let path = damage(&repo, &dir, &point.files[0].chunks[0].0);
    let forge = |checked: bool| {
        let mut known = load_receipts(&b2.cache).unwrap();
        for (rel, receipt) in &mut known {
            receipt.local = fingerprint(&File::open(dir.join(rel)).unwrap()).unwrap();
            receipt.checked = checked;
        }
        save_receipts_locked(&b2.cache, &known).unwrap();
    };
    forge(false);
    let reply = copy(&mut Repo::open(&dir, &KEY).unwrap()).unwrap();
    assert_eq!(reply["failed"][0]["point"], json!(point.name()));
    assert!(path.exists());
    // One that was checked and did not change is not read again.
    forge(true);
    copy(&mut Repo::open(&dir, &KEY).unwrap()).unwrap();
}

/// The answer to a finished copy can get lost. The next try must find that copy, not make another.
#[test]
fn a_copy_that_was_finished_unheard_is_found_again() {
    let mock = Mock::start();
    let dir = TempDir::new("b2-points-again");
    let work = TempDir::new("b2-points-again-work");
    let mut repo = small_repo(&dir);
    let point = backup(
        &mut repo,
        "vm",
        "20261201-100000",
        &[("d", &disk_like(1, 90_000))],
    );
    let b2 = archive(&mock, &work);
    let name = point.name();
    let first = b2
        .store_points(&mut repo, "set-1", &[&name], &KEY, TURN)
        .unwrap();
    puts(&mock);
    // Not even this server's own notes about it were saved, and the point is gone since.
    fs::remove_file(work.join("cache.json")).unwrap();
    fs::remove_file(dir.join(format!("snapshots/{name}.snap"))).unwrap();
    let again = b2
        .store_points(&mut repo, "set-1", &[&name], &KEY, TURN)
        .unwrap();
    for part in [
        "status", "id", "created", "bytes", "objects", "points", "missing",
    ] {
        assert_eq!(first[part], again[part], "{part}");
    }
    assert_eq!(puts(&mock), 0);
    assert_eq!(b2.markers(None).unwrap().len(), 1);
    assert!(
        b2.store_points(&mut repo, "set-1", &[&name], &[9; 32], TURN)
            .is_err()
    );

    // A set that lost data proves nothing.
    let marker = b2.markers(Some("set-1")).unwrap().remove("set-1").unwrap();
    let commit = b2.read_commit("set-1", &marker, &KEY).unwrap();
    let lost = b2.key(&commit.objects[1].sha256);
    mock.state().objects.retain(|key, _| !key.ends_with(&lost));
    let reply = b2
        .store_points(&mut repo, "set-1", &[&name], &KEY, TURN)
        .unwrap();
    assert_eq!(reply, json!({"status":"unavailable"}));
}

/// A set is of use only while its commit and every file it names are there.
#[test]
fn everything_a_set_needs_is_locked_until_its_one_end() {
    let mock = Mock::start();
    let dir = TempDir::new("b2-lock-end");
    let work = TempDir::new("b2-lock-end-work");
    let mut repo = small_repo(&dir);
    let data = disk_like(8, 90_000);
    let point = backup(&mut repo, "vm", "20261201-100000", &[("d", &data)]);
    let b2 = archive(&mock, &work);
    let copy = |repo: &mut Repo, set: &str, name: &str| {
        let before = util::unix_now();
        let reply = b2.store_points(repo, set, &[name], &KEY, TURN).unwrap();
        let end = reply["locked_until"].as_u64().unwrap();
        assert!(end >= before + 30 * DAY, "the person was told 30 days");
        end
    };
    let locks = |set: &str| -> Vec<u64> {
        let marker = b2.markers(Some(set)).unwrap().remove(set).unwrap();
        let commit = b2.read_commit(set, &marker, &KEY).unwrap();
        let state = mock.state();
        let named = commit.objects.iter().map(|entry| b2.key(&entry.sha256));
        (named.chain([marker.key.clone()]))
            .map(|key| {
                let found = state.objects.iter().find(|(name, _)| name.ends_with(&key));
                offsite::parse_rfc3339(&found.unwrap().1.until).unwrap()
            })
            .collect()
    };
    // As if all that is there had been locked long ago, with `days` left.
    let age = |days: u64| {
        let until = util::unix_now() + days * DAY;
        for object in mock.state().objects.values_mut() {
            object.until = util::rfc3339(until);
        }
        let mut known = load_receipts(&b2.cache).unwrap();
        for receipt in known.values_mut() {
            receipt.retain_until = until;
        }
        save_receipts_locked(&b2.cache, &known).unwrap();
    };
    let held = |set: &str, end: u64| {
        let locks = locks(set);
        assert!(locks.len() >= 4, "config, pack, point and commit");
        assert!(locks.iter().all(|until| *until >= end), "{locks:?} {end}");
    };
    held("one", copy(&mut repo, "one", &point.name()));

    // The next point shares the data, whose lock has less left than the new set needs.
    age(20);
    let next = backup(&mut repo, "vm", "20261202-100000", &[("d", &data)]);
    held("two", copy(&mut repo, "two", &next.name()));

    // A set that a try made before its answer was lost is as good as a new one.
    age(20);
    held("two", copy(&mut repo, "two", &next.name()));
}
