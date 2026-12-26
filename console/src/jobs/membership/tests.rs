use super::*;
use crate::jobs::batch::{Batch, Receipt, State};

const PRIMARY: &str = "20261212T192138-ab1234";
const EDGE: &str = "20261212T192139-ab1234";

fn fixture() -> Value {
    let source = |id, connection, address, label, instance| {
        json!({
            "id": id, "connection": connection, "platform": "vcenter", "address": address,
            "label": label, "instance": instance,
            "objects": [
                {"id":"vm-1","kind":"vm","name":"mail","identity":"uuid-1"},
                {"id":"vm-2","kind":"vm","name":"db","identity":"uuid-2","state":"disconnected"},
                {"id":"vm-3","kind":"vm","name":"api","identity":"uuid-3"},
                {"id":"vm-4","kind":"template","name":"base"},
                {"id":"vm-5","kind":"vm","name":"unknown"}
            ],
            "rule_inventory": {
                "clusters": {"group-1":{"label":"Compute","vms":["vm-1","vm-2"]}},
                "folders": {"group-2":{"label":"/Datacenter/vm/Team","vms":["vm-1","vm-3"]},
                            "group-3":{"label":"/Datacenter/vm/Empty","vms":[]}},
                "tags": {"urn:tag-1":{"label":"Backup / Daily","vms":["vm-1","vm-4","vm-5"]}}
            }
        })
    };
    json!({"sources":[source(PRIMARY,"primary","vc.example","Production","vc-1"),
        source(EDGE,"edge","edge.example","Edge","vc-2")]})
}

fn vm(snapshot: &Snapshot, source: &str, id: &str) -> Member {
    snapshot
        .rule_members(source, &BTreeSet::from([id.into()]))
        .unwrap()
        .remove(0)
        .0
}

fn rule(snapshot: &Snapshot, source: &str, kind: Kind, label: &str, exclude: bool) -> Rule {
    let target = snapshot
        .membership_targets(source)
        .into_iter()
        .find(|t| t.kind == kind && t.label == label)
        .unwrap();
    Rule {
        source: source.into(),
        kind,
        id: target.id,
        label: target.label,
        exclude,
    }
}

#[test]
fn reviewed_rules_are_bounded_and_cannot_be_reused_with_other_members() {
    let snapshot = Snapshot::membership_fixture(fixture());
    let base = rule(&snapshot, PRIMARY, Kind::Cluster, "Compute", false);
    let mut rules: Vec<_> = (0..32)
        .map(|n| Rule {
            id: format!("{n:064x}"),
            ..base.clone()
        })
        .collect();
    validate_rules(&[], &rules).unwrap();
    rules.push(base.clone());
    assert!(validate_rules(&[], &rules).is_err());
    for bad in [
        Rule {
            source: "other".into(),
            ..base.clone()
        },
        Rule {
            id: "invalid".into(),
            ..base.clone()
        },
        Rule {
            kind: Kind::Vm,
            ..base.clone()
        },
        base.clone(),
    ] {
        assert!(validate_rules(&[], &[base.clone(), bad]).is_err());
    }
    let mut job = Job {
        name: "Daily".into(),
        window_minutes: 60,
        options: Default::default(),
        coverage: Default::default(),
        destinations: vec![],
        members: vec![],
        rules: vec![base],
    };
    let before = generation(&job);
    job.members.push(vm(&snapshot, PRIMARY, "vm-1"));
    assert_ne!(generation(&job), before);
    job.members.clear();
    assert_eq!(generation(&job), before);
    job.rules[0].source = EDGE.into();
    assert_ne!(generation(&job), before);
}

#[test]
fn preview_unions_nested_groups_and_tags_with_pins_and_exclusion_precedence() {
    let snapshot = Snapshot::membership_fixture(fixture());
    let mail = vm(&snapshot, PRIMARY, "vm-1");
    let api = vm(&snapshot, PRIMARY, "vm-3");
    let draft = PreviewRequest {
        id: String::new(),
        revision: String::new(),
        members: vec![mail.clone()],
        rules: vec![
            rule(&snapshot, PRIMARY, Kind::Cluster, "Compute", false),
            rule(
                &snapshot,
                PRIMARY,
                Kind::Folder,
                "/Datacenter/vm/Team",
                false,
            ),
            rule(&snapshot, PRIMARY, Kind::Tag, "Backup / Daily", false),
            rule(&snapshot, PRIMARY, Kind::Vm, "mail", true),
            rule(&snapshot, EDGE, Kind::Folder, "/Datacenter/vm/Team", false),
        ],
    };
    let prior = vec![mail, api];
    let plan = compare(&snapshot, None, &draft, &prior, "Last run").unwrap();
    assert_eq!(plan["members"].as_array().unwrap().len(), 4);
    assert_eq!(plan["removed"][0]["source"], PRIMARY);
    assert_eq!(plan["removed"][0]["object"], "vm-1");
    assert_eq!(plan["excluded"][0], plan["removed"][0]);
    assert_eq!(plan["added"].as_array().unwrap().len(), 3);
    assert!(
        plan["added"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["source"] == EDGE && m["object"] == "vm-1")
    );
    assert_eq!(plan["unavailable"].as_array().unwrap().len(), 4);
    assert!(
        plan["unavailable"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["reason"] == "VM identity is unavailable")
    );
    assert_eq!(
        compare(&snapshot, None, &draft, &prior, "Last run").unwrap()["token"],
        plan["token"]
    );
}

#[test]
fn live_changes_invalidate_review_but_rename_keeps_provider_identity() {
    let mut doc = fixture();
    let before = Snapshot::membership_fixture(doc.clone());
    let draft = PreviewRequest {
        id: String::new(),
        revision: String::new(),
        members: vec![],
        rules: vec![rule(
            &before,
            PRIMARY,
            Kind::Folder,
            "/Datacenter/vm/Team",
            false,
        )],
    };
    let prior = expand(&before, &[], &draft.rules).unwrap().members;
    let same = compare(&before, None, &draft, &prior, "Last run").unwrap();
    doc["sources"][0]["objects"][0]["name"] = json!("mail-renamed");
    doc["sources"][0]["rule_inventory"]["folders"]["group-2"]["label"] =
        json!("/Datacenter/vm/Team Renamed");
    let renamed = Snapshot::membership_fixture(doc.clone());
    let review = compare(&renamed, None, &draft, &prior, "Last run").unwrap();
    assert_eq!(review["added"], json!([]));
    assert_eq!(review["removed"], json!([]));
    assert_ne!(review["token"], same["token"]);

    doc["sources"][0]["objects"][0]["identity"] = json!("replacement");
    let replaced = Snapshot::membership_fixture(doc.clone());
    let review = compare(&replaced, None, &draft, &prior, "Last run").unwrap();
    assert_eq!(review["added"][0]["name"], "mail-renamed");
    assert_eq!(review["removed"][0]["name"], "mail");
    doc["sources"][0]["rule_inventory"]["folders"]["group-2"]["vms"] = json!(["vm-2"]);
    let moved = Snapshot::membership_fixture(doc);
    let review = compare(&moved, None, &draft, &prior, "Last run").unwrap();
    assert_eq!(review["added"][0]["name"], "db");
    assert_eq!(review["removed"].as_array().unwrap().len(), 2);
}

#[test]
fn stale_empty_and_replaced_sources_cannot_broaden_membership() {
    let mut doc = fixture();
    let original = Snapshot::membership_fixture(doc.clone());
    let pin = vm(&original, PRIMARY, "vm-1");
    let folder = rule(
        &original,
        PRIMARY,
        Kind::Folder,
        "/Datacenter/vm/Empty",
        false,
    );
    let empty = expand(&original, &[], std::slice::from_ref(&folder)).unwrap();
    assert!(empty.members.is_empty());
    assert!(empty.issue().unwrap().contains("zero backup systems"));

    doc["sources"][0]["age_seconds"] = json!(3601);
    let stale = Snapshot::membership_fixture(doc.clone());
    assert!(expand(&stale, &[pin], std::slice::from_ref(&folder)).is_err());
    doc["sources"][0]["age_seconds"] = json!(0);
    doc["sources"][0]["instance"] = json!("different-vcenter");
    let replacement = Snapshot::membership_fixture(doc.clone());
    assert!(expand(&replacement, &[], std::slice::from_ref(&folder)).is_err());
    doc["sources"][0]["rule_inventory"]["tags"] = Value::Null;
    let unavailable = Snapshot::membership_fixture(doc);
    let tag = rule(&original, PRIMARY, Kind::Tag, "Backup / Daily", false);
    assert!(
        expand(&unavailable, &[], &[tag])
            .unwrap_err()
            .contains("tag membership is unavailable")
    );
}

#[test]
fn retries_keep_the_frozen_set_and_hold_unconfirmed_receipts_across_discovery() {
    let snapshot = Snapshot::membership_fixture(fixture());
    let first = vm(&snapshot, PRIMARY, "vm-1");
    let second = vm(&snapshot, PRIMARY, "vm-2");
    let newly_matched = vm(&snapshot, PRIMARY, "vm-3");
    let job = Job {
        name: "Daily".into(),
        window_minutes: 5,
        options: Default::default(),
        coverage: Default::default(),
        destinations: vec![],
        members: vec![],
        rules: vec![rule(&snapshot, PRIMARY, Kind::Cluster, "Compute", false)],
    };
    let mut batch = Batch::with_members(
        &job,
        Scope::exact(&[first.clone(), second.clone()]),
        true,
        false,
        1000,
        None,
    );
    batch.results[0].update(State::Missing, "Offline");
    batch.results[1].queued(Receipt::Workstation {
        host: "test-client".into(),
        previous: vec![],
        request: None,
    });
    assert_eq!(
        batch.eligible(
            Scope::exact(&[first.clone(), newly_matched.clone()]),
            true,
            1010
        ),
        vec![0]
    );
    assert!(
        batch
            .eligible(
                Scope::exact(std::slice::from_ref(&newly_matched)),
                true,
                1010
            )
            .is_empty()
    );
    assert!(
        batch
            .eligible(Scope::exact(std::slice::from_ref(&first)), true, 1300)
            .is_empty()
    );

    let mut pending = Batch::with_members(&job, Scope::exact(&[]), true, false, 1500, Some(&batch));
    pending.pending_membership = Some(generation(&job));
    assert!(pending.due(1501));
    assert!(
        pending
            .retry_members(Scope::exact(&[first, second.clone()]))
            .is_empty()
    );
    assert!(pending.queued());
    assert_eq!(pending.outstanding.len(), 1);
    let resumed = Batch::with_members(
        &job,
        Scope::exact(&[second, newly_matched]),
        true,
        false,
        pending.started,
        Some(&pending),
    );
    assert_eq!(resumed.results[0].state, State::Queued);
    assert!(resumed.outstanding.is_empty());
    assert_eq!(resumed.eligible(Scope::exact(&[]), false, 1501), vec![1]);
}

#[test]
fn a_missing_rule_member_can_retry_after_a_verified_rename() {
    let mut doc = fixture();
    let before = Snapshot::membership_fixture(doc.clone());
    let job = Job {
        name: "Daily".into(),
        window_minutes: 5,
        options: Default::default(),
        coverage: Default::default(),
        destinations: vec![],
        members: vec![],
        rules: vec![rule(&before, PRIMARY, Kind::Cluster, "Compute", false)],
    };
    let prior = expand(&before, &[], &job.rules).unwrap();
    let mut batch =
        Batch::with_members(&job, Scope::exact(&prior.members), true, false, 1000, None);
    batch.results[0].update(State::Done, "Verified");
    batch.results[1].update(State::Missing, "Disconnected");
    assert_eq!(
        batch.eligible(Scope::exact(&prior.members), true, 1001),
        vec![1]
    );

    let mut offline = doc.clone();
    offline["sources"][0]["objects"][1]["identity"] = Value::Null;
    let offline = Snapshot::membership_fixture(offline);
    let offline_plan = expand(&offline, &[], &job.rules).unwrap();
    assert!(offline_plan.members[1].selection.is_empty());
    assert_eq!(
        offline_plan.run_members(Some(&batch))[1],
        batch.results[1].member
    );

    doc["sources"][0]["objects"][1]["state"] = json!("poweredOn");
    doc["sources"][0]["objects"][1]["name"] = json!("db-renamed");
    doc["sources"][0]["rule_inventory"]["clusters"]["group-1"]["vms"] =
        json!(["vm-1", "vm-2", "vm-3"]);
    let renamed = Snapshot::membership_fixture(doc.clone());
    let current = cached(&renamed, &job).unwrap();
    assert!(renamed.same_identity(&batch.results[1].member, &current[1]));
    let scope = Scope {
        members: &current,
        snapshot: Some(&renamed),
    };
    assert_eq!(batch.eligible(scope, true, 1001), vec![1]);
    assert_eq!(batch.retry_members(scope), vec![1]);
    assert_eq!(
        scope.current(&batch.results[1].member).unwrap().name,
        "db-renamed"
    );

    doc["sources"][0]["objects"][1]["identity"] = json!("replacement");
    let replaced = Snapshot::membership_fixture(doc);
    let current = cached(&replaced, &job).unwrap();
    let scope = Scope {
        members: &current,
        snapshot: Some(&replaced),
    };
    assert!(batch.eligible(scope, true, 1001).is_empty());
    assert!(batch.retry_members(scope).is_empty());
}

#[test]
fn a_rule_match_without_an_identity_keeps_its_row_and_does_not_block_other_members() {
    let snapshot = Snapshot::membership_fixture(fixture());
    let job = Job {
        name: "Daily".into(),
        window_minutes: 5,
        options: Default::default(),
        coverage: Default::default(),
        destinations: vec![],
        members: vec![],
        rules: vec![rule(&snapshot, PRIMARY, Kind::Tag, "Backup / Daily", false)],
    };
    let plan = expand(&snapshot, &[], &job.rules).unwrap();
    let members = plan.run_members(None);
    let batch = Batch::with_members(&job, Scope::exact(&members), true, false, 1000, None);
    assert_eq!(
        batch.eligible(Scope::exact(&plan.members), false, 1000),
        vec![0]
    );
    assert_eq!(batch.results.len(), 2);
    assert_eq!(batch.results[1].member.object, "vm-5");
    assert_eq!(batch.results[1].state, State::Missing);
    assert!(!batch.due(1001));

    let mut doc = fixture();
    doc["sources"][0]["objects"][4]["identity"] = json!("previously-unverified");
    let verified = Snapshot::membership_fixture(doc);
    let current = cached(&verified, &job).unwrap();
    let scope = Scope {
        members: &current,
        snapshot: Some(&verified),
    };
    assert!(scope.current(&batch.results[1].member).is_none());
    assert!(batch.retry_members(scope).is_empty());
}
