use super::*;
use crate::jobs::{batch::Batch, tests::sample_job};
use crate::testdir::TempDir;

const B2: &str = "0123456789abcdef";
const ID: &str = "airgap-job@0123456789abcdef";

fn fixture() -> (Job, Batch) {
    let mut job = sample_job();
    job.destinations = vec![B2.into()];
    let mut batch = Batch::start(&job, true, 1000, None);
    for (row, point) in batch.results.iter_mut().zip([
        Point::Engine {
            id: "20261201-100000_guest-0".into(),
        },
        Point::Native {
            id: "20261201-100500_guest-1".into(),
        },
        Point::Tree { id: "tree".into() },
    ]) {
        row.complete(Ok("Done".into()));
        row.point = Some(point);
    }
    (job, batch)
}

/// What the engine does when it makes these points.
fn list(dir: &Path, destinations: &[&str], points: &[&str]) -> Res<()> {
    let owed = Owed {
        job: ID.into(),
        destinations: destinations.iter().map(|d| d.to_string()).collect(),
    };
    points
        .iter()
        .try_for_each(|p| owed.list(dir, p).map(|_| ()))
}

fn queue(dir: &Path, batch: &Batch) -> Record {
    let points: Vec<_> = batch.results.iter().filter_map(stored).collect();
    list(dir, &[B2], &points).unwrap();
    load(dir, ID, B2).unwrap()
}

fn copied(record: &Record) -> Res<Value> {
    Ok(
        json!({"status":"online","id":"20261201-120000-aabbcc","created":2000,"bytes":9,
        "objects":3,"points":record.pending,"missing":[]}),
    )
}

#[test]
fn finished_points_wait_for_each_destination_once() {
    let dir = TempDir::new("copies-queue");
    let (job, mut batch) = fixture();
    batch.results[1].update(State::Failed, "Transfer failed");
    let record = queue(&dir.0, &batch);
    assert_eq!(record.pending, ["20261201-100000_guest-0"]);
    assert_eq!(queue(&dir.0, &batch).pending.len(), 1);
    assert_eq!(
        copies::read_all(&dir.0).unwrap(),
        std::slice::from_ref(&record),
        "the engine reads the same list"
    );
    assert!(due(&dir.0, ID, &job, 5000).unwrap());

    let mut done = record.clone();
    settle(&mut done, &record.pending, &copied(&record), 2000).unwrap();
    save(&dir.0, &done).unwrap();
    assert!(!due(&dir.0, ID, &job, 5000).unwrap());
    // Seeing the same result again does not copy it again.
    assert!(queue(&dir.0, &batch).pending.is_empty());
}

#[test]
fn the_engine_hears_of_a_runs_copies_and_of_no_others() {
    let (mut job, _) = fixture();
    let told = |id: &str, job: &Job| {
        owe(id, job);
        let mut command = crate::sys::cmd("/bin/true").unwrap();
        command.env(copies::ENV, "left over");
        tell(&mut command).unwrap();
        let told = command.get_envs().find(|(name, _)| *name == copies::ENV);
        told.and_then(|(_, value)| Some(value?.to_str().unwrap().to_owned()))
    };
    let owed: Owed = serde_json::from_str(&told(ID, &job).unwrap()).unwrap();
    assert_eq!(
        (owed.job.as_str(), owed.destinations),
        (ID, vec![B2.into()])
    );
    assert_eq!(told(IMAGE, &job), None, "exports are not in the store");
    job.destinations.clear();
    assert_eq!(told(ID, &job), None);
}

#[test]
fn a_failed_copy_keeps_its_points_and_waits_longer_each_time() {
    let dir = TempDir::new("copies-fail");
    let (job, batch) = fixture();
    let mut record = queue(&dir.0, &batch);
    let asked = record.pending.clone();
    let mut waits = Vec::new();
    for _ in 0..10 {
        settle(&mut record, &asked, &Err("Offline.".into()), 1000).unwrap_err();
        waits.push(record.next - 1000);
    }
    assert_eq!(waits[..3], [300, 600, 1200]);
    assert_eq!(waits[9], 6 * 3600);
    assert_eq!(record.pending, asked);
    save(&dir.0, &record).unwrap();
    assert!(!due(&dir.0, ID, &job, record.next - 1).unwrap());
    assert!(due(&dir.0, ID, &job, record.next).unwrap());
    // The next backup tries at once.
    let mut batch = batch;
    batch.results[0].point = Some(Point::Engine {
        id: "20261202-100000_guest-0".into(),
    });
    assert_eq!(queue(&dir.0, &batch).next, 0);
}

#[test]
fn only_a_confirmed_copy_takes_a_point_off_the_list() {
    let dir = TempDir::new("copies-confirm");
    let (_, batch) = fixture();
    let start = queue(&dir.0, &batch);
    let asked = start.pending.clone();
    for reply in [
        json!({}),
        json!({"status":"online","id":"set","points":[]}),
        json!({"status":"online","id":"../set","points":asked}),
        json!({"status":"online","id":"set","points":["20261201-100000_other"]}),
        json!({"status":"nothing","missing":[]}),
        json!({"status":"offline","id":"set","points":asked}),
    ] {
        let mut record = start.clone();
        settle(&mut record, &asked, &Ok(reply.clone()), 1000).expect_err(&reply.to_string());
        assert_eq!(record.pending, asked, "{reply}");
        assert!(record.sets.is_empty());
    }
    let mut record = start.clone();
    settle(
        &mut record,
        &asked,
        &Ok(json!({"status":"continues"})),
        1000,
    )
    .unwrap();
    assert_eq!((record.pending.len(), record.next), (2, 0));
    // One copied, one that was deleted here first. Neither is waited for any longer.
    let reply = json!({"status":"online","id":"set","points":[asked[0]],"missing":[asked[1]]});
    settle(&mut record, &asked, &Ok(reply), 1000).unwrap();
    assert!(record.pending.is_empty());
    assert_eq!(record.sets[0].points, [asked[0].clone()]);
    assert!(!record.last.unwrap().ok);
}

#[test]
fn a_run_with_a_failed_copy_is_still_a_backup() {
    let dir = TempDir::new("copies-message");
    let (job, batch) = fixture();
    let mut record = queue(&dir.0, &batch);
    let shown = |record: &Record| {
        save(&dir.0, record).unwrap();
        let mut last = batch.document(1100).unwrap();
        annotate(
            &dir.0,
            ID,
            &job,
            &mut last,
            &BTreeSet::new(),
            &BTreeSet::new(),
            |_| "Backblaze".into(),
        );
        last
    };
    let last = shown(&record);
    assert_eq!(last["copies"][0]["state"], "copying");
    let asked = record.pending.clone();
    settle(&mut record, &asked, &Err("Offline.".into()), 1000).unwrap_err();
    let last = shown(&record);
    assert_eq!(last["ok"], true, "the backup is not lost");
    assert_eq!(last["copies"][0]["state"], "failed");
    let message = last["message"].as_str().unwrap();
    assert!(
        message.starts_with("3 of 3 systems backed up. Copy to Backblaze failed. Offline."),
        "{message}"
    );
    assert_eq!(last["not_copied"], json!(["guest-2"]));
    assert!(
        alerts(&dir.0, ID, &job).is_empty(),
        "one failure is retried first"
    );
    for _ in 0..2 {
        settle(&mut record, &asked, &Err("Offline.".into()), 1000).unwrap_err();
    }
    save(&dir.0, &record).unwrap();
    assert_eq!(alerts(&dir.0, ID, &job).len(), 1);
    let reply = copied(&record);
    settle(&mut record, &asked, &reply, 2000).unwrap();
    assert_eq!(shown(&record)["copies"][0]["state"], "copied");
    assert!(alerts(&dir.0, ID, &job).is_empty());
}

/// A job can go back to a destination that has copies of its older backups.
#[test]
fn a_backup_is_copied_when_its_own_point_is_there() {
    let dir = TempDir::new("copies-own-point");
    let (job, old) = fixture();
    let shown = |batch: &Batch| {
        let mut last = batch.document(1100).unwrap();
        let none = BTreeSet::new();
        annotate(&dir.0, ID, &job, &mut last, &none, &none, |_| {
            "Backblaze".into()
        });
        last
    };
    let mut record = queue(&dir.0, &old);
    let asked = record.pending.clone();
    let mut reply = copied(&record).unwrap();
    reply["locked_until"] = json!(1_800_000_000);
    settle(&mut record, &asked, &Ok(reply), 2000).unwrap();
    save(&dir.0, &record).unwrap();
    let last = shown(&old);
    assert_eq!(last["copies"][0]["state"], "copied");
    assert_eq!(last["copies"][0]["locked_until"], 1_800_000_000);
    let message = last["message"].as_str().unwrap();
    assert!(
        message.contains(
            "Copied to Backblaze. Nobody can delete that copy before 2027-01-15T08:00:00Z."
        ),
        "{message}"
    );

    // One of the two points of the next run was made while the job named another place.
    let mut new = old.clone();
    new.results[1].point = Some(Point::Native {
        id: "20261202-100500_guest-1".into(),
    });
    let last = shown(&new);
    assert_eq!(last["copies"][0]["state"], "absent");
    assert_eq!(last["copies"][0]["locked_until"], Value::Null);
    let message = last["message"].as_str().unwrap();
    assert!(
        message.contains("Not copied to Backblaze.") && !message.contains(" Copied to"),
        "{message}"
    );
    // Once it is there, the copy lasts as long as the one that is let go first.
    let reply = json!({"status":"online","id":"later","points":["20261202-100500_guest-1"],
        "locked_until":1_900_000_000});
    settle(
        &mut record,
        &["20261202-100500_guest-1".into()],
        &Ok(reply),
        3000,
    )
    .unwrap();
    save(&dir.0, &record).unwrap();
    let last = shown(&new);
    assert_eq!(last["copies"][0]["state"], "copied");
    assert_eq!(last["copies"][0]["locked_until"], 1_800_000_000);

    // The copy of another backup fails. This one is still there, and one that never went is not
    // waiting for anything.
    let other = vec!["20261203-100000_guest-0".to_string()];
    record.pending = other.clone();
    settle(&mut record, &other, &Err("Offline.".into()), 4000).unwrap_err();
    save(&dir.0, &record).unwrap();
    assert_eq!(shown(&new)["copies"][0]["state"], "copied");
    let mut never = new.clone();
    never.results[1].point = Some(Point::Native {
        id: "20261204-100000_guest-1".into(),
    });
    assert_eq!(shown(&never)["copies"][0]["state"], "absent");

    // A run that made nothing says nothing about copies.
    let mut none = old.clone();
    for row in &mut none.results {
        row.point = None;
        row.state = State::Failed;
    }
    assert_eq!(shown(&none)["copies"], json!([]));
}

#[test]
fn a_job_or_destination_that_is_gone_stops_holding_points() {
    let dir = TempDir::new("copies-release");
    let (mut job, batch) = fixture();
    let mut record = queue(&dir.0, &batch);
    let asked = record.pending.split_off(1);
    record.sets.push(Set {
        id: "kept".into(),
        created: 1,
        bytes: 1,
        points: vec!["20261130-100000_guest-0".into()],
        locked_until: None,
    });
    record.pending = asked;
    save(&dir.0, &record).unwrap();
    let mut jobs = Jobs::from([(ID.to_string(), job.clone())]);
    release(&dir.0, &jobs).unwrap();
    assert_eq!(load(&dir.0, ID, B2).unwrap(), record);
    job.destinations.clear();
    jobs.insert(ID.into(), job);
    release(&dir.0, &jobs).unwrap();
    let after = load(&dir.0, ID, B2).unwrap();
    assert!(after.pending.is_empty());
    assert_eq!(after.sets, record.sets);
}

#[test]
fn a_destination_in_use_is_kept_and_old_job_files_read_as_before() {
    let (job, _) = fixture();
    let jobs = Jobs::from([(ID.to_string(), job.clone())]);
    let error = crate::jobs::unused_destination(&jobs, B2).unwrap_err();
    assert!(error.contains("Nightly"), "{error}");
    crate::jobs::unused_destination(&jobs, "fedcba9876543210").unwrap();
    crate::jobs::validate_portable(&jobs).unwrap();

    let mut saved = json!(job);
    assert_eq!(saved["destinations"], json!([B2]));
    saved.as_object_mut().unwrap().remove("destinations");
    let old: Job = serde_json::from_value(saved.clone()).unwrap();
    assert!(old.destinations.is_empty());
    assert_eq!(
        json!(old),
        saved,
        "a job without destinations keeps its revision"
    );
    for bad in [vec!["../x".to_string()], vec![B2.into(), B2.into()]] {
        let mut job = old.clone();
        job.destinations = bad;
        assert!(crate::jobs::validate_portable(&Jobs::from([(ID.into(), job)])).is_err());
    }
}

#[test]
fn a_damaged_record_is_never_taken_for_empty() {
    let dir = TempDir::new("copies-damaged");
    let (job, batch) = fixture();
    queue(&dir.0, &batch);
    let file = dir.0.join(format!("{ID}--{B2}.json"));
    std::fs::write(file, b"{").unwrap();
    assert!(copies::read_all(&dir.0).is_err());
    assert!(list(&dir.0, &[B2], &["20261203-100000_guest-0"]).is_err());
    assert!(due(&dir.0, ID, &job, 1).is_err());
    assert_eq!(alerts(&dir.0, ID, &job).len(), 1);
    assert!(load(&dir.0, ID, "../../etc/passwd").is_err());
}

#[test]
fn only_a_cloud_among_the_destinations_gets_copies() {
    let dir = TempDir::new("copies-kinds");
    let (mut job, batch) = fixture();
    let ids = ["local", &"a".repeat(64), "dst-00000001", "dst-00000002", B2];
    job.destinations = ids.map(String::from).to_vec();
    let first = BTreeSet::from(["dst-00000001".into()]);
    let points: Vec<_> = batch.results.iter().filter_map(stored).collect();
    let chosen: Vec<_> = copied_to(&job, &first).map(String::as_str).collect();
    list(&dir.0, &chosen, &points).unwrap();
    let mut listed: Vec<_> = copies::read_all(&dir.0)
        .unwrap()
        .into_iter()
        .map(|record| record.destination)
        .collect();
    listed.sort();
    assert_eq!(listed, [B2, "dst-00000002"]);
    // The store of this server is no copy that could be due or fail.
    assert!(due(&dir.0, ID, &job, 5000).unwrap());
    assert!(alerts(&dir.0, ID, &job).is_empty());
    assert_eq!(targets(&job).len(), 3);

    // The primary archive gets every backup from the engine, under either of its names.
    let kept = |primary: &str| {
        let first = BTreeSet::from([primary.to_owned()]);
        copied_to(&job, &first).cloned().collect::<Vec<_>>()
    };
    assert_eq!(kept(B2), ["dst-00000001", "dst-00000002"]);
    assert_eq!(kept("0000000200000002"), ["dst-00000001", B2]);

    // A job that only keeps its points on this server says nothing about copies.
    job.destinations = vec!["local".into(), "dst-00000001".into()];
    let mut last = json!({"message":"Done.","results":batch.results});
    let before = last.clone();
    annotate(
        &dir.0,
        ID,
        &job,
        &mut last,
        &first,
        &BTreeSet::new(),
        |_| unreachable!(),
    );
    assert_eq!(last, before);
}

/// The page has no other way to know what is copied. The worker's own umask hides its files.
#[test]
fn the_page_can_read_every_record_and_change_none() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let base = TempDir::new("copies-modes");
    let dir = base.join("copies");
    let (job, batch) = fixture();
    let mode = |path: &Path| std::fs::metadata(path).unwrap().mode() & 0o7777;
    let hide = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let file = dir.join(format!("{ID}--{B2}.json"));
    let shown = || assert_eq!((mode(&dir), mode(&file)), (0o750, 0o640));
    queue(&dir, &batch);
    shown();
    // As an earlier version left them.
    hide(&file, 0o600);
    hide(&dir, 0o700);
    release(&dir, &Jobs::from([(ID.into(), job)])).unwrap();
    shown();
    hide(&file, 0o666);
    let mut record = load(&dir, ID, B2).unwrap();
    record.attempts = 1;
    save(&dir, &record).unwrap();
    shown();
}

/// Every other point goes on being copied, and the one that cannot be is never let go.
#[test]
fn a_point_that_cannot_be_copied_holds_up_no_other() {
    let dir = TempDir::new("copies-refused");
    let (job, batch) = fixture();
    let mut record = queue(&dir.0, &batch);
    let [bad, good] = [0, 1].map(|n| record.pending[n].clone());
    let refused = |points: &[&str]| {
        json!({"status":if points.is_empty() { "nothing" } else { "online" },"id":"set",
            "points":points,"missing":[],
            "failed":[{"point":bad,"reason":"Part of it is damaged."}]})
    };
    let asked = record.pending.clone();
    settle(&mut record, &asked, &Ok(refused(&[&good])), 1000).unwrap();
    assert_eq!(record.pending, std::slice::from_ref(&bad));
    assert_eq!((record.attempts, record.next), (0, 0), "the place works");
    save(&dir.0, &record).unwrap();
    assert!(!due(&dir.0, ID, &job, 1299).unwrap());
    assert!(due(&dir.0, ID, &job, 1300).unwrap());
    // A new point goes at once and first, without the one that waits.
    list(&dir.0, &[B2], &["20261204-100000_guest-0"]).unwrap();
    let mut record = load(&dir.0, ID, B2).unwrap();
    assert_eq!(ready(&record, 1299), ["20261204-100000_guest-0"]);
    assert_eq!(ready(&record, 1300), ["20261204-100000_guest-0", &bad]);
    assert!(due(&dir.0, ID, &job, 1000).unwrap());
    record.pending.pop();

    let mut last = batch.document(1100).unwrap();
    save(&dir.0, &record).unwrap();
    annotate(
        &dir.0,
        ID,
        &job,
        &mut last,
        &BTreeSet::new(),
        &BTreeSet::new(),
        |_| "Backblaze".into(),
    );
    assert_eq!(last["copies"][0]["state"], "failed");
    let message = last["copies"][0]["message"].as_str().unwrap();
    assert!(
        message.contains(&bad) && message.contains("Part of it is damaged."),
        "{message}"
    );
    assert!(alerts(&dir.0, ID, &job).is_empty());
    let asked = record.pending.clone();
    for _ in 0..2 {
        settle(&mut record, &asked, &Ok(refused(&[])), 2000).unwrap();
    }
    assert_eq!(
        (record.failed[&bad].attempts, record.failed[&bad].next),
        (3, 3200)
    );
    save(&dir.0, &record).unwrap();
    let alerts = alerts(&dir.0, ID, &job);
    assert!(alerts[0].detail.contains("Part of it is damaged."));
    // Repaired, or deleted by a person. Either way nothing is left to say about it.
    for reply in [
        json!({"status":"online","id":"set","points":[bad],"missing":[],"failed":[]}),
        json!({"status":"nothing","points":[],"missing":[bad]}),
    ] {
        let mut record = record.clone();
        settle(&mut record, &asked, &Ok(reply), 3000).unwrap();
        assert!(record.failed.is_empty() && record.pending.is_empty());
    }
}

/// Only the whole store can go to Azure, so such a job must not hold points for a copy that
/// nobody makes, and must say so.
#[test]
fn a_destination_without_copies_of_single_jobs_is_named_and_holds_nothing() {
    const AZURE: &str = "00000000000000a2";
    let dir = TempDir::new("copies-azure");
    let (mut job, batch) = fixture();
    job.destinations = vec![AZURE.into(), B2.into()];
    let registry: Registry =
        serde_json::from_value(json!({"primary":null,"revision":"r","profiles":{
        AZURE:{"connection":"c","name":"Azure","prefix":"a/","binding":
            {"provider":"azure","credential":"A","account":"acc","container":"con"}},
        B2:{"connection":"c","name":"Backblaze","prefix":"b/","binding":
            {"provider":"b2","credential":"B"}}}}))
        .unwrap();
    let whole_only = destinations::whole_store_only(&registry);
    assert_eq!(whole_only, BTreeSet::from([AZURE.into()]));
    assert_eq!(copied_to(&job, &whole_only).collect::<Vec<_>>(), [B2]);

    queue(&dir.0, &batch);
    let mut last = batch.document(1100).unwrap();
    annotate(
        &dir.0,
        ID,
        &job,
        &mut last,
        &BTreeSet::new(),
        &whole_only,
        |id| registry.profiles[id].name.clone(),
    );
    assert_eq!(
        (&last["ok"], &last["copies"][0]["state"]),
        (&json!(true), &json!("failed"))
    );
    let message = last["message"].as_str().unwrap();
    assert!(
        message.contains("Copy to Azure failed. Airgap cannot copy single jobs to Azure."),
        "{message}"
    );
    assert_eq!(last["copies"][1]["state"], "copying");
    let alerts = never_copied(ID, &job, &whole_only, |_| "Azure".into());
    assert_eq!(
        (alerts.len(), alerts[0].title.as_str()),
        (1, "No copy to Azure · Nightly")
    );
}

/// Each copy is settled once, under one name, whether or not its answer arrived.
#[test]
fn a_copy_whose_answer_was_lost_is_asked_for_under_the_same_name() {
    let dir = TempDir::new("copies-again");
    let (job, batch) = fixture();
    let asked = queue(&dir.0, &batch).pending;
    let begin = |t| begin(&dir.0, ID, B2, t).unwrap();
    let book = |attempt: &Attempt, reply: Res<Value>, t| {
        let mut record = load(&dir.0, ID, B2).unwrap();
        let outcome = settle(&mut record, &attempt.points, &reply, t);
        save(&dir.0, &record).unwrap();
        (outcome.is_ok(), record)
    };
    let done = |attempt: &Attempt, points: &[String]| {
        Ok(json!({"status":"online","id":attempt.id,"created":2000,"bytes":9,"points":points}))
    };
    // The worker stopped after the copy, before it could book it. Meanwhile there is a new point.
    let first = begin(1000).unwrap();
    assert_eq!(first.points, asked);
    list(&dir.0, &[B2], &["20261204-100000_guest-0"]).unwrap();
    assert_eq!(begin(1100).unwrap(), first);
    let (ok, record) = book(&first, Err("Offline.".into()), 1100);
    assert_eq!((ok, record.attempt.as_ref()), (false, Some(&first)));
    assert!(begin(1399).is_none(), "not before its time");
    let (ok, record) = book(&first, Ok(json!({"status":"continues"})), 1400);
    assert_eq!((ok, record.attempt.as_ref()), (true, Some(&first)));
    let other = json!({"status":"online","id":"other","points":asked});
    assert!(!book(&first, Ok(other), 1400).0);
    assert_eq!(begin(9000).unwrap(), first);
    let (ok, record) = book(&first, done(&first, &asked), 9000);
    assert!(ok && record.attempt.is_none());
    assert_eq!((record.sets.len(), record.pending.len()), (1, 1));
    assert_eq!(record.sets[0].id, first.id);

    let second = begin(9001).unwrap();
    assert_ne!(second.id, first.id);
    assert_eq!(second.points, ["20261204-100000_guest-0"]);
    // What is no longer whole there is made again, as another copy.
    let (ok, record) = book(&second, Ok(json!({"status":"unavailable"})), 9001);
    assert!(!ok && record.attempt.is_none() && record.pending.len() == 1);
    let third = begin(99_999).unwrap();
    assert_ne!(third.id, second.id);
    // A job that lets the destination go forgets the copy with it.
    let mut job = job;
    job.destinations.clear();
    release(&dir.0, &Jobs::from([(ID.into(), job)])).unwrap();
    assert!(load(&dir.0, ID, B2).unwrap().attempt.is_none());
}
