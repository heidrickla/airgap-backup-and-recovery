use super::*;
use membership::Scope;

#[test]
fn weekly_progress_requires_fresh_matching_worker_or_unlisted_publication() {
    use crate::model::{B2, ExportStatus, VmAsset, VmPoint};
    use batch::{Batch, Point, State, Worker};
    let stamp = crate::timefmt::stamp(1800000000);
    let mut b = Batch::start(&sample_job(), true, 1800000000, None);
    let worker = Worker::current().unwrap();
    b.results[0].begin(1800000000, Some(&worker));
    let base = B2 {
        listed: true,
        listed_at: Some(1800000700),
        vms: vec![VmAsset {
            name: "guest-0".into(),
            points: vec![VmPoint {
                time: 1800000000,
                stamp: stamp.clone(),
                complete: Some(false),
                ..Default::default()
            }],
        }],
        ..Default::default()
    };
    let status = |b: &Batch, data: &B2, t| {
        let mut v = data.clone();
        mark_exports(&mut v, b, t);
        let p = &v.vms[0].points[0];
        assert_eq!(p.complete, data.vms[0].points[0].complete);
        let saved = serde_json::to_value(p).unwrap();
        assert!(
            serde_json::from_value::<VmPoint>(saved)
                .unwrap()
                .export_status
                .is_none()
        );
        p.export_status
    };
    let t = 1800000800;
    assert_eq!(status(&b, &base, t), Some(ExportStatus::Uploading));
    assert_eq!(status(&b, &base, t + 3600), None);
    assert_eq!(status(&b, &base, t - 200), None);
    for change in 0..8 {
        let mut data = base.clone();
        match change {
            0 => data.listed = false,
            1 => data.listed_at = None,
            2 => data.listed_at = Some(1799999999),
            3 => data.vms[0].name = "other".into(),
            4 => data.vms[0].points[0].stamp = crate::timefmt::stamp(1800000001),
            5 => data.vms[0].points[0].complete = Some(true),
            6 => data.vms[0].points[0].complete = None,
            _ => data.vms[0].points.push(VmPoint {
                time: t,
                ..Default::default()
            }),
        }
        assert_eq!(status(&b, &data, t), None, "case {change}");
    }
    let mut stopped = b.clone();
    stopped.settle_workers(|_| true);
    assert_eq!(status(&stopped, &base, t), None);
    b.results[0].update(State::Failed, "Transfer failed");
    assert_eq!(status(&b, &base, t), None);
    b.results[0].complete(Ok("Done".into()));
    assert_eq!(status(&b, &base, t), None);
    for (id, finished) in [
        (stamp.clone(), t + 1),
        ("other".into(), t),
        (stamp.clone(), t - 101),
    ] {
        b.results[0].point = Some(Point::Vm { id, finished });
        assert_eq!(status(&b, &base, t), None);
    }
    b.results[0].point = Some(Point::Vm {
        id: stamp.clone(),
        finished: t,
    });
    let saved = b.document(t).unwrap();
    assert_eq!(saved["results"][0]["point"]["id"], stamp);
    let mut restored: Batch = serde_json::from_value(saved).unwrap();
    assert_eq!(
        status(&restored, &base, t),
        Some(ExportStatus::AwaitingListing)
    );
    let mut after = base.clone();
    after.listed_at = Some(t + 1);
    assert_eq!(status(&restored, &after, t + 2), None);
    restored.results[0].begin(t + 3, Some(&worker));
    assert!(restored.results[0].point.is_none());
    assert_eq!(status(&restored, &base, t + 4), None);
}

#[test]
fn changed_schedule_or_membership_invalidates_an_open_editor() {
    let mut j = Job {
        name: "Nightly".into(),
        window_minutes: default_window(),
        members: vec![],
        rules: vec![],
        options: Default::default(),
        coverage: Default::default(),
        destinations: vec![],
    };
    let t = json!({"calendar":["*-*-* 02:00:00 UTC"],"next":"tomorrow","enabled":true});
    let rev = revision(ENGINE, &j, &t);
    let mut changed = t.clone();
    changed["next"] = json!("Wednesday");
    assert_eq!(rev, revision(ENGINE, &j, &changed));
    changed["enabled"] = json!(false);
    assert_ne!(rev, revision(ENGINE, &j, &changed));
    j.members.push(Member {
        source: "20261213T051500-123abc".into(),
        object: "vm-9".into(),
        selection: "e".repeat(64),
        name: "test".into(),
    });
    assert_ne!(rev, revision(ENGINE, &j, &t));
    validate_members(&j.members, false).unwrap();
    j.members.push(j.members[0].clone());
    assert!(validate_members(&j.members, false).is_err());
    assert!(validate_members(&[], false).is_err());
}
#[test]
fn a_job_without_destinations_is_saved_and_revised_as_before() {
    let text = json!({"name":"Nightly","window_minutes":5,"members":[],
        "options":BackupOptions::default(),"coverage":coverage::Policy::default()});
    let mut job: Job = serde_json::from_value(text.clone()).unwrap();
    assert!(job.destinations.is_empty());
    assert_eq!(serde_json::to_value(&job).unwrap(), text);
    let before = revision(ENGINE, &job, &json!({}));
    job.destinations = vec!["dst-00000001".into()];
    assert_ne!(before, revision(ENGINE, &job, &json!({})));
    let saved = serde_json::to_value(&job).unwrap();
    assert_eq!(saved["destinations"], json!(["dst-00000001"]));
    assert_eq!(serde_json::from_value::<Job>(saved).unwrap(), job);
}

#[test]
fn jobs_follow_when_a_copy_replaces_a_lost_place() {
    let named = |ids: &[&str]| Job {
        destinations: ids.iter().map(|s| s.to_string()).collect(),
        ..sample_job()
    };
    let mut jobs = Jobs::from([
        ("a".into(), named(&["lost"])),
        ("b".into(), named(&["lost", "cloud", "copy"])),
        ("c".into(), named(&["cloud"])),
        ("d".into(), named(&[])),
    ]);
    assert!(renamed(&mut jobs, "lost", "copy"));
    let now: Vec<_> = jobs.values().map(|j| j.destinations.join(" ")).collect();
    assert_eq!(now, ["copy", "cloud copy", "cloud", ""]);
    assert!(!renamed(&mut jobs, "lost", "copy"));
}

#[test]
fn a_job_names_only_known_and_distinct_destinations() {
    let ids = |ids: &[&str]| ids.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let known: BTreeSet<_> = ids(&["local", "dst-00000001"]).into_iter().collect();
    let check = |chosen: &[&str]| check_destinations(&ids(chosen), Some(&known));
    check(&[]).unwrap();
    check(&["dst-00000001", "local"]).unwrap();
    assert!(
        check(&["dst-00000002"])
            .unwrap_err()
            .contains("no longer available")
    );
    assert!(check(&["local", "local"]).is_err());
    let many: Vec<_> = (0..9).map(|i| format!("dst-0000000{i}")).collect();
    assert!(check_destinations(&many, None).is_err());
    check_destinations(&many[..8], None).unwrap();
    assert!(check_destinations(&ids(&["../x"]), None).is_err());
}

#[test]
fn a_destination_in_use_names_its_job() {
    let mut job = sample_job();
    job.destinations = vec!["dst-00000001".into()];
    let jobs = Jobs::from([("airgap-job@1".to_string(), job)]);
    unused_destination(&jobs, "dst-00000002").unwrap();
    let e = unused_destination(&jobs, "dst-00000001").unwrap_err();
    assert!(e.starts_with("Nightly sends"), "{e}");
}

#[test]
fn unresolved_systems_do_not_silently_disappear() {
    let names = vec!["a".into(), "b".into()];
    let rows = defaults(
        &json!({"sources":[{"primary":true,"id":"vc","objects":[{"id":"vm-1","engine_vm":"b","selection":"sel"}]}]}),
        &names,
    );
    assert_eq!(rows[0].source, "unresolved");
    assert_eq!(rows[1].object, "vm-1");
    assert!(validate_members(&rows, false).is_err());
}
pub(super) fn sample_job() -> Job {
    Job {
        name: "Nightly".into(),
        options: Default::default(),
        coverage: Default::default(),
        destinations: vec![],
        window_minutes: 5,
        rules: vec![],
        members: (0..3)
            .map(|i| Member {
                name: format!("guest-{i}"),
                source: "20261213T051500-123abc".into(),
                object: format!("vm-{i}"),
                selection: "a".repeat(64),
            })
            .collect(),
    }
}

#[test]
fn a_coverage_batch_for_another_member_preserves_unknown_outcomes() {
    use batch::{Batch, State};
    let job = sample_job();
    let mut prior = Batch::start(&job, true, 1000, None);
    prior.results[0].update(State::Unconfirmed, "Outcome unknown");
    prior.results[1].update(State::Done, "Verified");
    prior.results[2].update(State::Done, "Verified");

    let coverage = Batch::with_members(
        &job,
        Scope::exact(&job.members[1..2]),
        true,
        true,
        5000,
        Some(&prior),
    );
    assert_eq!(coverage.results[0].member, job.members[1]);
    assert_eq!(coverage.outstanding.len(), 1);
    assert_eq!(coverage.outstanding[0].member, job.members[0]);
    assert_eq!(coverage.outstanding[0].state, State::Unconfirmed);
    assert_eq!(
        Batch::start(&job, true, 6000, Some(&coverage)).results[0].state,
        State::Waiting
    );
}

#[test]
fn only_misses_can_retry_and_only_a_completed_backup_clears_a_flag() {
    use batch::{Batch, Receipt, State};
    let j = sample_job();
    let mut b = Batch::start(&j, true, 1000, None);
    assert_eq!(
        b.eligible(Scope::exact(&j.members), false, 1000),
        vec![0, 1, 2]
    );
    b.results[0].complete(Ok("snapshot 1".into()));
    b.results[1].update(State::Missing, "disconnected");
    b.results[2].complete(Ok("snapshot 3".into()));
    let partial = b.document(1020).unwrap();
    assert_eq!(partial["missing"], json!(["guest-1"]));
    assert_eq!(partial["completed"], 2);
    assert_eq!(partial["partial"], true);
    let mut b: Batch = serde_json::from_value(partial).unwrap();
    assert_eq!(b.alerts("job", &j, Scope::exact(&j.members)).len(), 1);
    assert!(!b.due(999));
    assert!(b.due(1299));
    assert!(!b.due(1300));
    assert_eq!(b.eligible(Scope::exact(&j.members), true, 1299), vec![1]);
    assert!(b.eligible(Scope::exact(&j.members), true, 1300).is_empty());
    let mut edited = j.clone();
    edited.members[1].selection = "b".repeat(64);
    assert!(
        b.eligible(Scope::exact(&edited.members), true, 1200)
            .is_empty()
    );
    edited.members.remove(1);
    assert!(
        b.eligible(Scope::exact(&edited.members), true, 1200)
            .is_empty()
    );
    b.results[1].begin(1290, None);
    b.results[1].queued(Receipt::Workstation {
        host: "pc".into(),
        previous: vec![],
        request: None,
    });
    assert!(b.due(1301));
    assert!(b.eligible(Scope::exact(&j.members), true, 1299).is_empty());
    assert_eq!(b.alerts("job", &j, Scope::exact(&j.members)).len(), 1);
    assert!(!b.ok());
    assert!(Batch::start(&j, true, 2100, Some(&b)).results[1].missed);
    b.results[1].complete(Ok("committed".into()));
    assert!(b.ok());
    assert!(!b.due(1350));
    assert!(b.alerts("job", &j, Scope::exact(&j.members)).is_empty());
    assert_eq!(b.document(1350).unwrap()["missing"], json!([]));
}

#[test]
fn failed_retry_keeps_evidence_and_missed_alert() {
    use batch::{Batch, State};
    let j = sample_job();
    let mut b = Batch::start(&j, true, 1000, None);
    b.results[1].update(State::Missing, "offline");
    b.results[1].begin(1010, None);
    b.results[1].complete(Err("storage failed".into()));
    assert_eq!(b.document(1050).unwrap()["missing"], json!(["guest-1"]));
    assert_eq!(b.alerts("job", &j, Scope::exact(&j.members)).len(), 1);
    assert!(!b.ok());
    assert!(b.eligible(Scope::exact(&j.members), true, 1050).is_empty());
}

#[test]
fn manual_retry_requires_the_reviewed_generation_and_exact_eligible_members() {
    use batch::{Batch, Receipt, State};
    let j = sample_job();
    let mut b = Batch::start(&j, true, 1000, None);
    b.run_id = "generation-a".into();
    b.results[0].update(State::Failed, "Backup failed");
    b.results[1].update(State::Missing, "Disconnected");
    b.results[2].begin(1030, None);
    let run = b.retry_token();
    assert_eq!(b.retry_members(Scope::exact(&j.members)), vec![0, 1]);
    assert!(b.reviewed(Scope::exact(&j.members), &run, &[0, 1]).is_ok());
    assert!(b.eligible(Scope::exact(&j.members), true, 1300).is_empty());
    for selection in [&[][..], &[0, 0], &[0, 2], &[3], &[usize::MAX]] {
        assert!(
            b.reviewed(Scope::exact(&j.members), &run, selection)
                .is_err()
        );
    }

    b.results[0].retry_action = Some("20261213T051500-123abc".into());
    assert!(b.reviewed(Scope::exact(&j.members), &run, &[0]).is_err());
    assert!(
        b.reviewed(Scope::exact(&j.members), &b.retry_token(), &[0])
            .is_ok()
    );
    assert_eq!(b.eligible(Scope::exact(&j.members), true, 1299), vec![1]);
    let mut same_second = b.clone();
    same_second.run_id = "generation-b".into();
    assert!(
        same_second
            .reviewed(Scope::exact(&j.members), &b.retry_token(), &[0])
            .is_err()
    );

    b.results[1].queued(Receipt::Workstation {
        host: "pc".into(),
        previous: vec![],
        request: None,
    });
    assert!(
        b.reviewed(Scope::exact(&j.members), &b.retry_token(), &[1])
            .is_err()
    );
    b.results[1].update(State::Failed, "Awaiting evidence");
    assert!(b.results[1].receipt.is_some());
    assert!(
        b.reviewed(Scope::exact(&j.members), &b.retry_token(), &[1])
            .is_err()
    );
    assert_eq!(
        Batch::start(&j, true, 2200, Some(&b)).results[1].receipt,
        b.results[1].receipt
    );
    b.results[0].complete(Ok("Verified".into()));
    assert!(b.retry_members(Scope::exact(&j.members)).is_empty());

    let mut modified = j.clone();
    modified.members[0].selection = "b".repeat(64);
    b.results[0].update(State::Failed, "Backup failed");
    assert!(
        b.reviewed(Scope::exact(&modified.members), &b.retry_token(), &[0])
            .is_err()
    );
}

#[test]
fn legacy_batch_can_be_reviewed_and_retains_unselected_rows() {
    use batch::{Batch, Point, State};
    let j = sample_job();
    let mut b = Batch::start(&j, false, 1000, None);
    b.results[0].update(State::Missing, "Unavailable");
    b.results[1].complete(Ok("Verified".into()));
    b.results[1].point = Some(Point::Media {
        id: "point-1".into(),
    });
    let mut legacy = b.document(1800).unwrap();
    legacy["results"][1]
        .as_object_mut()
        .unwrap()
        .remove("point");
    let legacy: Batch = serde_json::from_value(legacy).unwrap();
    assert!(legacy.run_id.is_empty());
    assert!(
        legacy
            .reviewed(Scope::exact(&j.members), &legacy.retry_token(), &[0])
            .is_ok()
    );
    assert!(
        legacy
            .reviewed(Scope::exact(&j.members), &legacy.retry_token(), &[1])
            .is_err()
    );
    assert_eq!(
        b.document(1800).unwrap()["results"][1]["point"]["id"],
        "point-1"
    );
}

#[test]
fn interrupted_schedule_offers_only_members_it_never_started() {
    use batch::{Batch, Point, State, Worker};
    let job = sample_job();
    let worker = Worker::current().unwrap();
    let mut b = Batch::start(&job, true, 1000, None);
    b.worker = Some(worker.clone());
    b.results[0].complete(Ok("Verified".into()));
    b.results[0].point = Some(Point::Engine {
        id: "point-a".into(),
    });
    b.results[1].begin(1010, Some(&worker));
    let unchanged = b.retry_token();
    assert!(!b.settle_workers(|_| false));
    assert_eq!(b.retry_token(), unchanged);

    assert!(b.settle_workers(|owner| owner == &worker));
    assert_eq!(
        b.results[0].point,
        Some(Point::Engine {
            id: "point-a".into()
        })
    );
    assert_eq!(b.results[0].state, State::Done);
    assert_eq!(b.results[1].state, State::Unconfirmed);
    assert_eq!(b.results[2].state, State::Failed);
    assert!(
        b.reviewed(Scope::exact(&job.members), &b.retry_token(), &[2])
            .is_ok()
    );
    assert!(
        b.reviewed(Scope::exact(&job.members), &b.retry_token(), &[1])
            .is_err()
    );
    assert!(
        b.eligible(Scope::exact(&job.members), true, 1100)
            .is_empty()
    );
    assert_eq!(b.document(1100).unwrap()["unconfirmed"], 1);
    assert_eq!(b.alerts("job", &job, Scope::exact(&job.members)).len(), 2);
    assert!(!b.settle_workers(|_| true));

    let overlapping = Batch::start(&job, true, 1200, Some(&b));
    assert_eq!(overlapping.results[1].state, State::Unconfirmed);
    assert_eq!(
        overlapping.eligible(Scope::exact(&job.members), false, 1200),
        vec![0, 2]
    );
    let new = Batch::start(&job, true, b.until + 1, Some(&b));
    assert_eq!(
        new.eligible(Scope::exact(&job.members), false, new.started),
        vec![0, 1, 2]
    );
}

#[test]
fn interrupted_manual_retry_preserves_other_receipts_and_unknown_members() {
    use batch::{Batch, Receipt, State, Worker};
    let job = sample_job();
    let worker = Worker::current().unwrap();
    let mut b = Batch::start(&job, true, 1000, None);
    let request = "20261213T051500-123abc";
    b.manual_retry = Some(request.into());
    b.results[0].retry_action = Some(request.into());
    b.results[0].begin(1100, Some(&worker));
    b.results[1].queued(Receipt::Workstation {
        host: "pc".into(),
        previous: vec!["prior".into()],
        request: None,
    });
    b.results[2].update(State::Missing, "Offline");
    let queued = b.results[1].receipt.clone();
    assert!(!b.settle_stopped());
    assert!(b.settle_workers(|owner| owner == &worker));
    assert_eq!(b.results[0].state, State::Unconfirmed);
    assert_eq!(b.results[0].retry_action.as_deref(), Some(request));
    assert_eq!(b.results[1].state, State::Queued);
    assert_eq!(b.results[1].receipt, queued);
    assert_eq!(b.retry_members(Scope::exact(&job.members)), vec![2]);
    assert_eq!(b.eligible(Scope::exact(&job.members), true, 1200), vec![2]);
    assert_eq!(b.started, 1000);
    assert_eq!(b.until, 1300);
}

#[test]
fn window_is_bounded_and_revision_covers_changes() {
    use batch::{Batch, Receipt, State};
    assert!(check_window(0).is_err());
    assert!(check_window(1441).is_err());
    assert!(check_window(1).is_ok());
    assert!(check_window(1440).is_ok());
    let mut j = sample_job();
    let rev = revision("id", &j, &Value::Null);
    j.window_minutes += 1;
    assert_ne!(rev, revision("id", &j, &Value::Null));
    let mut doc = serde_json::to_value(&j).unwrap();
    doc.as_object_mut().unwrap().remove("window_minutes");
    assert_eq!(
        serde_json::from_value::<Job>(doc).unwrap().window_minutes,
        240
    );

    let mut batch = Batch::start(&j, true, 1000, None);
    batch.results[0].update(State::Missing, "Offline");
    assert!(batch.due(1060));
    assert_eq!(batch.effective_until(10), 1360);
    batch.until = batch.effective_until(1);
    assert!(batch.due(1059));
    assert!(!batch.due(1060));
    batch.results[1].queued(Receipt::Workstation {
        host: "pc".into(),
        previous: vec![],
        request: None,
    });
    assert!(batch.due(1060));
}

#[test]
fn an_active_catchup_worker_keeps_a_job_running_until_its_result() {
    use batch::{Batch, State, Worker};
    let job = sample_job();
    let mut batch = Batch::start(&job, true, 1000, None);
    batch.results[0].update(State::Missing, "Offline");
    assert!(!batch.running());
    let catchup_worker = Worker::current().unwrap();
    batch.results[0].begin(1060, Some(&catchup_worker));
    assert!(batch.running());
    batch.results[0].complete(Ok("Verified".into()));
    assert!(!batch.running());
}

#[test]
fn engine_member_arguments_are_one_closed_list() {
    let o = BackupOptions::default();
    assert!(o.command_for(&[]).is_err());
    for bad in ["--read", "a,b", "/", "a b"] {
        assert!(o.command_for(&["ok", bad]).is_err());
    }
    let args = o.command_for(&["first", "second"]).unwrap();
    assert_eq!(
        args.get_args().collect::<Vec<_>>(),
        ["backup", "--vms", "first,second"]
    );
}

#[test]
fn the_check_that_saving_a_job_turns_on_is_the_packaged_one() {
    let timer = include_str!("../../../etc/systemd/system/airgap-job-retry.timer");
    let service = include_str!("../../../etc/systemd/system/airgap-job-retry.service");
    assert_eq!(super::FOLLOW, "airgap-job-retry.timer");
    assert!(timer.contains("OnUnitActiveSec=1min") && timer.contains("WantedBy=timers.target"));
    assert!(service.contains("airgap-console retry-jobs"));
}

#[test]
fn a_system_that_cannot_leave_the_list_keeps_its_job() {
    let steps = std::cell::RefCell::new(vec![]);
    let step = |name: &'static str, ok: bool| {
        let steps = &steps;
        move || {
            steps.borrow_mut().push(name);
            ok.then_some(()).ok_or(format!("{name} failed."))
        }
    };
    let went = |off, job, back| {
        let drop_job = step("job", job);
        let out = list_first(
            step("off", off),
            || drop_job().map(|()| " Gone.".into()),
            step("back", back),
        );
        (steps.take(), out)
    };
    assert_eq!(
        went(true, true, true),
        (vec!["off", "job"], Ok(" Gone.".into()))
    );
    assert_eq!(
        went(false, true, true),
        (vec!["off"], Err("off failed.".into()))
    );
    let (order, out) = went(true, false, true);
    assert_eq!(
        (order, out),
        (vec!["off", "job", "back"], Err("job failed.".into()))
    );
    let why = went(true, false, false).1.unwrap_err();
    assert!(
        why.contains("job failed.") && why.contains("Show removed systems"),
        "{why}"
    );
}
