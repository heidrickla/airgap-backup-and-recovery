use super::*;
#[test]
fn changed_schedule_or_membership_invalidates_an_open_editor() {
    let mut j = Job {
        name: "Nightly".into(),
        window_minutes: default_window(),
        members: vec![],
        options: Default::default(),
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
    validate_members(&j.members).unwrap();
    j.members.push(j.members[0].clone());
    assert!(validate_members(&j.members).is_err());
    assert!(validate_members(&[]).is_err());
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
    assert!(validate_members(&rows).is_err());
}
fn sample_job() -> Job {
    Job {
        name: "Nightly".into(),
        options: Default::default(),
        window_minutes: 5,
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
fn only_misses_can_retry_and_only_a_completed_backup_clears_a_flag() {
    use batch::{Batch, Receipt, State};
    let j = sample_job();
    let mut b = Batch::start(&j, true, 1000, None);
    assert_eq!(b.eligible(&j, false, 1000), vec![0, 1, 2]);
    b.results[0].complete(Ok("snapshot 1".into()));
    b.results[1].update(State::Missing, "disconnected");
    b.results[2].complete(Ok("snapshot 3".into()));
    let partial = b.document(1020).unwrap();
    assert_eq!(partial["missing"], json!(["guest-1"]));
    assert_eq!(partial["completed"], 2);
    assert_eq!(partial["partial"], true);
    let mut b: Batch = serde_json::from_value(partial).unwrap();
    assert_eq!(b.alerts("job", &j).len(), 1);
    assert!(!b.due(999));
    assert!(b.due(1299));
    assert!(!b.due(1300));
    assert_eq!(b.eligible(&j, true, 1299), vec![1]);
    assert!(b.eligible(&j, true, 1300).is_empty());
    let mut edited = j.clone();
    edited.members[1].selection = "b".repeat(64);
    assert!(b.eligible(&edited, true, 1200).is_empty());
    edited.members.remove(1);
    assert!(b.eligible(&edited, true, 1200).is_empty());
    b.results[1].begin(1290);
    b.results[1].queued(Receipt::Workstation {
        host: "pc".into(),
        previous: vec![],
    });
    assert!(b.due(1301));
    assert!(b.eligible(&j, true, 1299).is_empty());
    assert_eq!(b.alerts("job", &j).len(), 1);
    assert!(!b.ok());
    assert!(Batch::start(&j, true, 2100, Some(&b)).results[1].missed);
    b.results[1].complete(Ok("committed".into()));
    assert!(b.ok());
    assert!(!b.due(1350));
    assert!(b.alerts("job", &j).is_empty());
    assert_eq!(b.document(1350).unwrap()["missing"], json!([]));
}

#[test]
fn failed_retry_keeps_evidence_and_missed_alert() {
    use batch::{Batch, State};
    let j = sample_job();
    let mut b = Batch::start(&j, true, 1000, None);
    b.results[1].update(State::Missing, "offline");
    b.results[1].begin(1010);
    b.results[1].complete(Err("storage failed".into()));
    assert_eq!(b.document(1050).unwrap()["missing"], json!(["guest-1"]));
    assert_eq!(b.alerts("job", &j).len(), 1);
    assert!(!b.ok());
    assert!(b.eligible(&j, true, 1050).is_empty());
}

#[test]
fn window_is_bounded_and_revision_covers_changes() {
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
