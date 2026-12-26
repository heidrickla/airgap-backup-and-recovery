use super::*;
use crate::{
    copies::Record,
    store::crypto::to_hex,
    store::{
        pack::pack_path,
        tests::{KEY, backup, disk_like, reopen, small_repo},
    },
    testdir::TempDir,
};

const HOUR: Duration = Duration::from_secs(3600);

/// A store, and the folder on a second place that its copies go to.
struct Two {
    first: TempDir,
    second: TempDir,
    /// The folder of the second place that holds the one above.
    beside: TempDir,
}

impl Two {
    fn new(name: &str) -> (Self, Repo) {
        let two = Self {
            first: TempDir::new(&format!("{name}-first")),
            second: TempDir::new(&format!("{name}-second")),
            beside: TempDir::new(&format!("{name}-beside")),
        };
        let repo = small_repo(&two.first);
        (two, repo)
    }

    fn base(&self) -> Pinned {
        repository::pin_test(&self.second).unwrap()
    }

    fn open(&self, source: &Repo) -> Res<Repo> {
        let beside = repository::pin_test(&self.beside).unwrap();
        open_copy(&beside, &self.base(), source, &KEY)
    }

    /// The copy as `open_copy` leaves it, without the space rules of a real disk.
    fn copy(&self, source: &Repo) -> Repo {
        let root = self.open(source).unwrap().logical_root().to_owned();
        Repo::open(&root, &KEY).unwrap()
    }
}

/// A copy that remembers nothing of an earlier one.
fn fill(source: &Repo, copy: &mut Repo, wanted: &[&str], turn: Duration) -> Res<Value> {
    super::fill(source, copy, "set", wanted, &mut Seen::default(), turn)
}

fn restored(repo: &Repo, point: &str) -> Res<Vec<u8>> {
    let mut out = Vec::new();
    repo.restore_file(&repo.load_snapshot(point)?.files[0], &mut out)?;
    Ok(out)
}

#[test]
fn points_are_copied_once_and_restore_without_the_first_store() {
    let (two, mut source) = Two::new("second-copy");
    let disk = disk_like(1, 900_000);
    let one = backup(&mut source, "web", "20261201-100000", &[("d", &disk)]).name();
    let mut changed = disk.clone();
    changed[500_000..500_100].fill(7);
    let two_ = backup(&mut source, "web", "20261202-100000", &[("d", &changed)]).name();
    let other = backup(
        &mut source,
        "db",
        "20261202-100000",
        &[("d", b"not asked for")],
    )
    .name();

    let mut copy = two.copy(&source);
    let reply = fill(&source, &mut copy, &[&one, "20261130-100000_web"], HOUR).unwrap();
    assert_eq!(reply["status"], "online");
    assert_eq!(reply["points"], json!([one]));
    assert_eq!(reply["missing"], json!(["20261130-100000_web"]));
    let whole = reply["bytes"].as_u64().unwrap();

    let mut copy = two.copy(&source);
    let reply = fill(&source, &mut copy, &[&two_], HOUR).unwrap();
    let more = reply["bytes"].as_u64().unwrap();
    assert!(more > 0 && more < whole / 2, "{more} after {whole}");
    let reply = fill(&source, &mut copy, &[&one, &two_], HOUR).unwrap();
    assert_eq!(
        (&reply["bytes"], &reply["status"]),
        (&json!(0), &json!("online"))
    );

    drop(source);
    fs::remove_dir_all(two.first.join("packs")).unwrap();
    let copy = Repo::open(copy.logical_root(), &KEY).unwrap();
    assert_eq!(copy.list_snapshots().unwrap(), [one.clone(), two_.clone()]);
    assert!(!copy.list_snapshots().unwrap().contains(&other));
    assert!(copy.verify().errors.is_empty());
    assert_eq!(restored(&copy, &one).unwrap(), disk);
    assert_eq!(restored(&copy, &two_).unwrap(), changed);
}

#[test]
fn a_copy_that_is_too_long_for_one_turn_goes_on_where_it_stopped() {
    let (two, mut source) = Two::new("second-turns");
    let disk = crate::hash::pseudo_random(9, 700_000);
    let point = backup(&mut source, "web", "20261201-100000", &[("d", &disk)]).name();
    let mut turns = 0;
    let mut kept = 0;
    let memory = two.first.join("seen.json");
    loop {
        let mut copy = two.copy(&source);
        assert!(copy.bytes() >= kept, "a later turn lost what was there");
        kept = copy.bytes();
        let mut seen = Seen::load(&memory);
        let reply = super::fill(
            &source,
            &mut copy,
            "set",
            &[&point],
            &mut seen,
            Duration::ZERO,
        )
        .unwrap();
        seen.save(&memory, &copy).unwrap();
        turns += 1;
        if reply["status"] == "online" {
            assert_eq!(reply["points"], json!([point]));
            break;
        }
        assert_eq!(reply["status"], "continues");
        assert!(copy.list_snapshots().unwrap().is_empty());
        assert!(turns < 50, "no turn made progress");
    }
    assert!(turns > 2, "{turns}");
    assert_eq!(restored(&two.copy(&source), &point).unwrap(), disk);
}

#[test]
fn a_damaged_chunk_never_becomes_a_copied_point() {
    let (two, mut source) = Two::new("second-damage");
    let disk = crate::hash::pseudo_random(3, 200_000);
    let point = backup(&mut source, "web", "20261201-100000", &[("d", &disk)]);
    let id = point.files[0].chunks[1].0;
    let (pack, offset) = source.where_is(&id);
    let path = pack_path(&two.first, &pack);
    let mut bytes = fs::read(&path).unwrap();
    bytes[offset as usize + 30] ^= 1;
    fs::write(&path, bytes).unwrap();

    let mut copy = two.copy(&source);
    let good = [
        backup(&mut source, "aaa", "20261202-100000", &[("d", b"one")]).name(),
        backup(&mut source, "zzz", "20261202-100000", &[("d", b"two")]).name(),
    ];
    let name = point.name();
    let asked = [&name, &good[0], &good[1]].map(String::as_str);
    let reply = fill(&source, &mut copy, &asked, HOUR).unwrap();
    assert_eq!(reply["points"], json!(good), "the others are copied");
    assert_eq!(reply["failed"][0]["point"], json!(point.name()));
    let reason = reply["failed"][0]["reason"].as_str().unwrap();
    assert!(
        reason.contains("damaged") && !reason.contains(&to_hex(&id)),
        "{reason}"
    );
    assert_eq!(copy.list_snapshots().unwrap(), good);
    let alone = fill(&source, &mut copy, &[&point.name()], HOUR).unwrap();
    assert_eq!(
        (&alone["status"], &alone["points"]),
        (&json!("nothing"), &json!([]))
    );
    assert_eq!(alone["failed"].as_array().unwrap().len(), 1);
    // Nor does a point whose chunks are not here.
    let error = copy.take_point(&source, &point.name()).unwrap_err();
    assert!(error.contains("never stored"), "{error}");
}

/// The copy's own disk can go bad too. What a second point shares with the first one is read
/// there before it counts, and written again when it is damaged.
#[test]
fn a_damaged_chunk_in_the_copy_is_written_again() {
    let (two, mut source) = Two::new("second-heals");
    let disk = crate::hash::pseudo_random(5, 300_000);
    let one = backup(&mut source, "web", "20261201-100000", &[("d", &disk)]);
    let next = backup(&mut source, "web", "20261202-100000", &[("d", &disk)]).name();
    let memory = two.first.join("seen.json");
    let copy_with_memory = |point: &str| {
        let mut copy = two.copy(&source);
        let mut seen = Seen::load(&memory);
        let reply = super::fill(&source, &mut copy, "set", &[point], &mut seen, HOUR);
        seen.save(&memory, &copy).unwrap();
        (copy, reply)
    };
    let (copy, reply) = copy_with_memory(&one.name());
    reply.unwrap();
    let id = one.files[0].chunks[0].0;
    let (pack, offset) = copy.where_is(&id);
    let path = pack_path(copy.logical_root(), &pack);
    let mut bytes = fs::read(&path).unwrap();
    bytes[offset as usize + 30] ^= 1;
    let time = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&path, &bytes).unwrap();
    let touch = |time| {
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(time).unwrap();
    };

    // A pack that did not change since it was read is not read again.
    touch(time);
    let (_, reply) = copy_with_memory(&one.name());
    assert_eq!(reply.unwrap()["bytes"], json!(0));
    // One that changed is.
    touch(time + Duration::from_secs(1));
    let (copy, reply) = copy_with_memory(&next);
    let reply = reply.unwrap();
    assert!(reply["bytes"].as_u64().unwrap() > 0, "{reply}");
    assert_eq!(reply["points"], json!([next]));
    assert_eq!(restored(&copy, &next).unwrap(), disk);
    // The next copy knows which one to use without writing it a third time.
    let (copy, reply) = copy_with_memory(&next);
    assert_eq!(reply.unwrap()["bytes"], json!(0));
    assert_eq!(restored(&copy, &one.name()).unwrap(), disk);
    // Nor does it fall back on the damaged one when the good one is gone.
    let newest = copy.packs.iter().max_by_key(|pack| {
        let written = fs::metadata(&pack.path).unwrap().modified().unwrap();
        (pack.path != path, written)
    });
    fs::remove_file(&newest.unwrap().path).unwrap();
    let (copy, reply) = copy_with_memory(&next);
    assert!(reply.unwrap()["bytes"].as_u64().unwrap() > 0);
    assert_eq!(restored(&copy, &next).unwrap(), disk);

    // A pack that ends too early is written again whole.
    let (mut copy, _) = copy_with_memory(&next);
    let cut = fs::File::options()
        .write(true)
        .open(&copy.packs[0].path)
        .unwrap();
    cut.set_len(1000).unwrap();
    let reply = fill(&source, &mut copy, &[&next], HOUR).unwrap();
    assert!(reply["bytes"].as_u64().unwrap() > 0, "{reply}");
    assert_eq!(restored(&two.copy(&source), &next).unwrap(), disk);
}

#[test]
fn what_was_written_counts_once_it_was_read_back() {
    let (two, mut source) = Two::new("second-readback");
    let disk = crate::hash::pseudo_random(8, 700_000);
    let point = backup(&mut source, "web", "20261201-100000", &[("d", &disk)]);
    let mut copy = two.copy(&source);
    let packs = copy.logical_root().join("packs");
    let broken = std::cell::Cell::new(false);
    // The disk loses a byte of the first finished pack while the copy goes on.
    let over = || {
        let shards = fs::read_dir(&packs).unwrap().flatten();
        let mut files = shards.flat_map(|dir| fs::read_dir(dir.path()).unwrap().flatten());
        if !broken.get()
            && let Some(file) = files.next()
        {
            let mut bytes = fs::read(file.path()).unwrap();
            bytes[100] ^= 1;
            fs::write(file.path(), bytes).unwrap();
            broken.set(true);
        }
        false
    };
    let (mut seen, mut stats) = (Seen::default(), IngestStats::default());
    let result = take_chunks(&source, &mut copy, &point, &mut seen, &over, &mut stats);
    assert!(broken.get());
    let Err(Stop::Place(why)) = result else {
        panic!("{result:?}");
    };
    assert!(why.contains("cannot be read back"), "{why}");
}

#[test]
fn a_point_kept_longer_is_kept_longer_in_the_copy_too() {
    let (two, mut source) = Two::new("second-hold");
    let now = util::unix_now();
    let run = util::stamp(now - 86_400);
    let mut point = backup(&mut source, "vm", &run, &[("d", b"blocks")]);
    point.meta = json!({"source_host":"test","source_datastore":"test","hardware":{"disks":[{}]}});
    source.replace_fixture_snapshot(&point).unwrap();
    let name = point.name();
    let mut copy = two.copy(&source);
    fill(&source, &mut copy, &[&name], HOUR).unwrap();
    assert_eq!(copy.rollup_until(&name).unwrap(), None);
    // The person asks for it after the copy was made.
    source.promote_rollup(&name, 90, now).unwrap();
    let later = backup(&mut source, "vm", &util::stamp(now), &[("d", b"new")]).name();
    fill(&source, &mut copy, &[&later], HOUR).unwrap();
    let until = copy.rollup_until(&name).unwrap();
    assert!(until.is_some());
    assert_eq!(until, source.rollup_until(&name).unwrap());
}

#[test]
fn the_copy_is_found_by_its_identity() {
    let (two, mut source) = Two::new("second-find");
    let point = backup(&mut source, "web", "20261201-100000", &[("d", b"data")]).name();
    let digest = repository::config_digest(&two.first).unwrap();
    let find = |digest, current| {
        existing(&two.base(), digest, &KEY, current, undamaged).map(|d| d.map(|d| d.path))
    };
    assert_eq!(find(Some(&digest), None).unwrap(), None);

    // A store with another key is not ours, not even under the name of a copy.
    let place = |name: &str, key: &[u8; 32]| {
        let dir = two.second.join(name);
        for sub in ["packs", "snapshots", "tmp"] {
            fs::create_dir_all(dir.join(sub)).unwrap();
        }
        fs::write(dir.join(super::super::OWNER), super::super::OWNER_DATA).unwrap();
        Repo::init(&dir, key, 16 * 1024, 256 * 1024).unwrap();
        dir
    };
    let foreign = place(&"0".repeat(32), &[9; 32]);
    let named = own_name(&repository::config_digest(&foreign).unwrap());
    fs::rename(&foreign, two.second.join(named)).unwrap();
    assert_eq!(find(None, None).unwrap(), None);
    // Nor is a store of this server that holds something else.
    let earlier = place(&"2".repeat(32), &KEY);
    assert_eq!(find(Some(&digest), None).unwrap(), None);
    fs::remove_dir_all(earlier).unwrap();

    let mut copy = two.copy(&source);
    fill(&source, &mut copy, &[&point], HOUR).unwrap();
    let made = copy.logical_root().to_owned();
    assert_eq!(
        made.file_name().unwrap().to_str().unwrap(),
        own_name(&digest)
    );
    assert_eq!(find(Some(&digest), None).unwrap(), Some(made.clone()));
    // A server that lost its settings still finds it with its key.
    assert_eq!(find(None, None).unwrap(), Some(made.clone()));
    assert_eq!(find(Some(&digest), Some(&made)).unwrap(), None);

    // The disk of a first store that comes back holds that store under its own name. It is
    // used again instead of a second full copy, as long as it is whole.
    let old = two.second.join("1".repeat(32));
    fs::rename(&made, &old).unwrap();
    assert_eq!(find(Some(&digest), None).unwrap(), Some(old.clone()));
    let packs = old.join("packs");
    fs::rename(&packs, old.join("away")).unwrap();
    fs::create_dir(&packs).unwrap();
    assert_eq!(find(Some(&digest), None).unwrap(), None);
    drop(reopen(&two.first));
}

#[test]
fn cleanup_waits_while_another_point_is_on_its_way() {
    let dir = TempDir::new("second-waiting");
    let record = |name: &str, destination: &str, pending: &[&str]| {
        let record = Record {
            job: name.into(),
            destination: destination.into(),
            pending: pending.iter().map(|p| p.to_string()).collect(),
            ..Record::default()
        };
        fs::write(
            dir.join(format!("{name}.json")),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
    };
    record("a", "dst-00000001", &["one", "two"]);
    record("b", "dst-00000002", &["three"]);
    let waits = |asked: &[&str]| others_wait(&dir, "dst-00000001", asked).unwrap();
    assert!(!waits(&["one", "two"]));
    assert!(waits(&["one"]));
    record("c", "dst-00000001", &["four"]);
    assert!(waits(&["one", "two"]));
    // One that cannot be copied may wait for ever.
    let path = dir.join("c.json");
    let mut stuck = crate::copies::read(&path).unwrap().unwrap();
    let failed = json!({"four":{"reason":"Damaged.","attempts":1,"next":5}});
    stuck.failed = serde_json::from_value(failed).unwrap();
    fs::write(&path, serde_json::to_vec(&stuck).unwrap()).unwrap();
    assert!(!waits(&["one", "two"]));
}

#[test]
fn the_copy_drops_only_what_the_first_place_dropped_too() {
    let (two, mut source) = Two::new("second-keeps");
    let runs = ["20261201-100000", "20261201-110000", "20261201-120000"];
    let points: Vec<_> = runs
        .iter()
        .map(|run| backup(&mut source, "vm", run, &[("d", run.as_bytes())]).name())
        .collect();
    let mut copy = two.copy(&source);
    let asked: Vec<_> = points.iter().map(String::as_str).collect();
    fill(&source, &mut copy, &asked, HOUR).unwrap();
    // The schedule keeps one a day, and the first place still has all three.
    clean(&source, &mut copy, POLICY).unwrap();
    assert_eq!(copy.list_snapshots().unwrap(), points);
    source.delete_snapshot(&points[0]).unwrap();
    // The newest is lost there. The schedule keeps it, so the copy does.
    source.delete_snapshot(&points[2]).unwrap();
    clean(&source, &mut copy, POLICY).unwrap();
    assert_eq!(copy.list_snapshots().unwrap(), points[1..]);
    assert_eq!(restored(&copy, &points[2]).unwrap(), runs[2].as_bytes());
}

#[test]
fn a_first_copy_that_a_power_cut_stopped_anywhere_is_made_by_the_next_try() {
    let (two, mut source) = Two::new("second-cut");
    let point = backup(&mut source, "web", "20261201-100000", &[("d", b"data")]).name();
    let name = own_name(&repository::config_digest(&two.first).unwrap());
    let staged = two.beside.join(format!(".airgap-copy-{name}"));
    let whole = two.open(&source).unwrap().logical_root().to_owned();
    assert_eq!(whole, two.second.join(&name));
    let parts = [
        "packs",
        "snapshots",
        "tmp",
        "config.json",
        instance::FILE,
        OWNER,
    ];
    let mut made: Vec<_> = (fs::read_dir(&whole).unwrap())
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    made.sort();
    let mut all = parts.map(String::from);
    all.sort();
    assert_eq!(made, all);

    let works = || {
        let mut copy = two.copy(&source);
        fill(&source, &mut copy, &[&point], HOUR).unwrap();
        assert_eq!(restored(&copy, &point).unwrap(), b"data");
        assert!(!staged.exists());
    };
    // Stopped before each step of the preparation, and before the rename.
    for done in 0..=parts.len() {
        fs::remove_dir_all(&whole).unwrap();
        fs::create_dir(&staged).unwrap();
        for part in &parts[..done] {
            let path = staged.join(part);
            if part.contains('.') {
                // What was written and not synced can be there without its content.
                fs::write(path, "").unwrap();
            } else {
                fs::create_dir(path).unwrap();
            }
        }
        works();
    }
    // Stopped after the rename.
    works();
    // An earlier version could leave the bare folder.
    fs::remove_dir_all(&whole).unwrap();
    fs::create_dir(&whole).unwrap();
    works();
}

#[test]
fn a_place_is_compared_with_every_other_one() {
    let dir = TempDir::new("second-others");
    let mounts: BTreeMap<_, _> = ["a", "b", "c"]
        .into_iter()
        .map(|name| {
            fs::create_dir(dir.join(name)).unwrap();
            let from = crate::enrolled::MountSource::Nfs {
                address: "nas.example".into(),
                export: format!("/{name}"),
            };
            let saved = Mount {
                name: name.to_uppercase(),
                path: dir.join(name),
                from,
            };
            (format!("dst-0000000{name}"), saved)
        })
        .collect();
    let seen = |own| {
        let enrolled = Enrolled {
            mounts: mounts.clone(),
            ..Enrolled::default()
        };
        let there = others(enrolled, own, repository::pin_test);
        there.into_iter().map(|(name, _)| name).collect::<Vec<_>>()
    };
    assert_eq!(seen(None), ["A", "B", "C"]);
    assert_eq!(seen(Some("dst-0000000a")), ["B", "C"]);
    assert_eq!(seen(Some("dst-0000000b")), ["A", "C"]);
}
