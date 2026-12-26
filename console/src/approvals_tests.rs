use super::*;

#[test]
fn oci_and_local_vm_deployments_use_the_same_approval_policy() {
    let snapshot = "20261116-005413_Demo".to_string();
    let local = Action::EngineRestore {
        snapshot: snapshot.clone(),
    };
    let cloud = Action::EngineRestoreOci {
        snapshot,
        target: "lab".into(),
        name: "demo-recovery".into(),
        revision: "a".repeat(64),
        confirm: "demo-recovery".into(),
    };
    assert_eq!(category(&cloud), Some(Category::LiveRecovery));
    assert_eq!(category(&cloud), category(&local));
}

#[test]
fn connecting_is_a_repository_change_and_never_waits_for_an_approval() {
    let action: Action =
        serde_json::from_value(serde_json::json!({"kind":"connect","task":{"op":"list-disks"}}))
            .unwrap();
    assert_eq!(category(&action), Some(Category::Repository));
    let mut policy = Policy::default();
    policy.allow_connect(&action).unwrap();
    policy.require = BTreeSet::from([Category::Retention, Category::LiveRecovery]);
    policy.allow_connect(&action).unwrap();
    policy.require.insert(Category::Repository);
    let why = policy.allow_connect(&action).unwrap_err();
    assert!(why.contains("in a terminal on the backup server"), "{why}");
}

#[test]
fn workstation_rollup_uses_retention_approval_and_preserves_existing_categories() {
    use crate::workstation_ops::Task;
    let operation = |task| Action::Workstation {
        source: "synthetic".into(),
        task,
    };
    let after = "20261214-013000-0123abcd";
    assert_eq!(category(&operation(Task::Backup {})), None);
    assert_eq!(
        category(&Action::EngineRollup {
            snapshot: "20261116-005413_Demo".into(),
            days: 30,
            confirm: "20261116-005413_Demo".into()
        }),
        Some(Category::Retention)
    );
    assert_eq!(
        category(&operation(Task::Full {
            after: after.into(),
            confirmation: after.into()
        })),
        None
    );
    assert_eq!(
        category(&operation(Task::Rollup {
            run: after.into(),
            days: 365,
            confirmation: after.into(),
        })),
        Some(Category::Retention)
    );
    assert_eq!(
        category(&operation(Task::Restore {
            run: after.into(),
            paths: vec!["root".into()]
        })),
        Some(Category::LiveRecovery)
    );
}
#[test]
fn deleting_old_backups_uses_retention_approval_and_stopping_it_does_not() {
    use crate::cleanup_plan::Task;
    let of = |task| category(&Action::Cleanup { task });
    let remove = Task::Remove {
        points: vec!["a".repeat(24)],
        digest: "b".repeat(64),
        confirm: "old".into(),
        keep_key: false,
    };
    assert_eq!(of(remove), Some(Category::Retention));
    let scope = String::from("old-points");
    assert_eq!(
        of(Task::Rule {
            scope: scope.clone(),
            days: 30
        }),
        Some(Category::Retention)
    );
    assert_eq!(of(Task::Unrule { scope }), None);
    assert_eq!(of(Task::Cancel { id: "act".into() }), None);
    assert_eq!(of(Task::Due {}), None);
}

use crate::{destinations, maintenance, testdir::TempDir};
use std::{
    os::unix::fs::{PermissionsExt, symlink},
    sync::{Arc, Barrier},
};

const ORIGINAL: &str = "20261214T120100-abcdef";
const SECOND: &str = "20261214T120200-abcdee";
const THIRD: &str = "20261214T120300-abcddd";
const NOW: i64 = 1_800_000;

#[test]
fn native_restore_needs_live_recovery_approval_but_verification_does_not() {
    use crate::sources::native::Task;
    let action = |task| Action::NativeRecovery {
        task,
        confirm: "isolated".into(),
    };
    let snapshot = String::from("native-point");
    assert_eq!(
        category(&action(Task::Verify {
            snapshot: snapshot.clone()
        })),
        None
    );
    assert_eq!(
        category(&action(Task::Restore {
            snapshot,
            destination: "isolated".into(),
            revision: "2".repeat(64),
        })),
        Some(Category::LiveRecovery)
    );
}

#[test]
fn resuming_replication_checks_live_recovery_policy_again() {
    let action = Action::Replica {
        task: crate::sources::replicas::Task::Resume {
            plan: "west".into(),
            revision: "a".repeat(64),
            vmid: None,
        },
        confirm: "RESUME west".into(),
    };
    assert_eq!(category(&action), Some(Category::LiveRecovery));
}

fn policy() -> Policy {
    Policy {
        require: BTreeSet::from([Category::Repository]),
        window_minutes: 30,
    }
}

fn stage() -> Action {
    Action::RepositorySetup {
        target: "local".into(),
        prepare: true,
        review: Some("c".repeat(64)),
    }
}

fn request(id: &str, actor: char, action: Action) -> Request {
    Request {
        id: id.into(),
        requested_by: "Test administrator".into(),
        requested_at: NOW,
        actor: Some(actor.to_string().repeat(64)),
        action,
    }
}

fn ledger(root: &Path) -> Store {
    Store {
        path: root.join("ledger"),
        owner: unsafe { libc::geteuid() },
        group: None,
    }
}

fn review(id: &str, actor: char, digest: &str) -> Request {
    request(
        id,
        actor,
        Action::ApprovalDecision {
            request: ORIGINAL.into(),
            digest: digest.into(),
            decision: Decision::Approve,
        },
    )
}

#[test]
fn cleanroom_requires_a_distinct_approval_even_with_the_default_policy() {
    use crate::cleanroom::Task;
    let temp = TempDir::new("cleanroom-approval");
    let store = ledger(&temp);
    let policy = Policy::default();
    let action = Action::Cleanroom {
        task: Task::Execute {
            plan: ORIGINAL.into(),
            revision: SECOND.into(),
            proof: "b".repeat(64),
        },
        confirm: format!("START {ORIGINAL}"),
    };
    assert_eq!(category(&action), Some(Category::Cleanroom));
    assert!(policy.enforces(Category::Cleanroom));
    assert!(!policy.enforces(Category::LiveRecovery));
    assert!(crate::validate::confirmation_ok(&action));
    let original = request(ORIGINAL, 'a', action);
    let fingerprint = fingerprint(&original).unwrap();
    store.queue(&original, &policy, NOW).unwrap();
    let same = review(SECOND, 'a', &fingerprint);
    assert!(
        store
            .decide(
                &policy,
                &same,
                ORIGINAL,
                &fingerprint,
                Decision::Approve,
                NOW + 1
            )
            .is_err()
    );
    let independent = review(THIRD, 'b', &fingerprint);
    assert!(
        store
            .decide(
                &policy,
                &independent,
                ORIGINAL,
                &fingerprint,
                Decision::Approve,
                NOW + 2
            )
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .decide(
                &policy,
                &independent,
                ORIGINAL,
                &fingerprint,
                Decision::Approve,
                NOW + 3
            )
            .is_err()
    );

    for task in [
        Task::Validate {
            plan: ORIGINAL.into(),
            revision: SECOND.into(),
        },
        Task::DryRun {
            plan: ORIGINAL.into(),
            revision: SECOND.into(),
        },
    ] {
        assert_eq!(
            category(&Action::Cleanroom {
                task,
                confirm: String::new()
            }),
            None
        );
    }
    for task in [
        Task::Resume {
            plan: ORIGINAL.into(),
            revision: SECOND.into(),
            proof: "b".repeat(64),
        },
        Task::Contain {
            plan: ORIGINAL.into(),
            revision: SECOND.into(),
        },
    ] {
        assert_eq!(
            category(&Action::Cleanroom {
                task,
                confirm: String::new()
            }),
            Some(Category::Cleanroom)
        );
    }
}

#[test]
fn review_uses_verified_subject_and_exact_request_and_survives_reopening() {
    let root = TempDir::new("approvals-durable");
    let original = request(ORIGINAL, 'a', stage());
    let expected = fingerprint(&original).unwrap();
    ledger(&root).queue(&original, &policy(), NOW).unwrap();
    let reopened = ledger(&root);
    let mode = |p: &Path| fs::metadata(p).unwrap().mode() & 0o777;
    assert_eq!(mode(&reopened.path), 0o750);
    assert_eq!(mode(&reopened.path.join(format!("{ORIGINAL}.json"))), 0o640);
    assert_eq!(mode(&reopened.path.join(".lock")), 0o600);
    let mut renamed = review(SECOND, 'a', &expected);
    renamed.requested_by = "Renamed test account".into();
    assert!(
        reopened
            .decide(
                &policy(),
                &renamed,
                ORIGINAL,
                &expected,
                Decision::Approve,
                NOW + 1
            )
            .err()
            .unwrap()
            .contains("different administrator")
    );
    let independent = review(SECOND, 'b', &expected);
    assert!(
        reopened
            .decide(
                &policy(),
                &independent,
                ORIGINAL,
                &"e".repeat(64),
                Decision::Approve,
                NOW + 2
            )
            .err()
            .unwrap()
            .contains("request changed")
    );
    let approved = reopened
        .decide(
            &policy(),
            &independent,
            ORIGINAL,
            &expected,
            Decision::Approve,
            NOW + 3,
        )
        .unwrap()
        .unwrap();
    assert_eq!(approved.action, original.action);
    assert_eq!(approved.requested_at, original.requested_at);
    let record = ledger(&root).record(ORIGINAL).unwrap().unwrap();
    assert_eq!(record.status(NOW + 4), Status::Approved);
    assert_eq!(record.decision.unwrap().receipt, SECOND);
    assert!(
        ledger(&root)
            .decide(
                &policy(),
                &independent,
                ORIGINAL,
                &expected,
                Decision::Approve,
                NOW + 5
            )
            .is_err()
    );
    assert!(ledger(&root).queue(&original, &policy(), NOW + 5).is_err());
}

#[test]
fn unavailable_subject_expiry_policy_changes_and_rejection_fail_closed() {
    let root = TempDir::new("approvals-refused");
    let store = ledger(&root);
    let mut original = request(ORIGINAL, 'a', stage());
    original.actor = None;
    assert!(store.queue(&original, &policy(), NOW).is_err());
    original.actor = Some("a".repeat(64));
    let digest = fingerprint(&original).unwrap();
    store.queue(&original, &policy(), NOW).unwrap();
    let independent = review(SECOND, 'b', &digest);
    assert!(
        store
            .decide(
                &policy(),
                &independent,
                ORIGINAL,
                &digest,
                Decision::Approve,
                NOW - 1
            )
            .is_err()
    );
    assert!(
        store
            .decide(
                &policy(),
                &independent,
                ORIGINAL,
                &digest,
                Decision::Approve,
                NOW + 1800
            )
            .is_err()
    );
    let changed_policy = Policy {
        window_minutes: 15,
        ..policy()
    };
    assert!(
        store
            .decide(
                &changed_policy,
                &independent,
                ORIGINAL,
                &digest,
                Decision::Approve,
                NOW + 1
            )
            .err()
            .unwrap()
            .contains("policy changed")
    );
    assert!(
        store
            .decide(
                &changed_policy,
                &independent,
                ORIGINAL,
                &digest,
                Decision::Reject,
                NOW + 2
            )
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .decide(
                &policy(),
                &independent,
                ORIGINAL,
                &digest,
                Decision::Approve,
                NOW + 3
            )
            .is_err()
    );
    assert_eq!(
        store.record(ORIGINAL).unwrap().unwrap().status(NOW + 3),
        Status::Rejected
    );
}

#[test]
fn ledger_refuses_a_link_and_leaves_existing_permissions_alone() {
    let root = TempDir::new("approval-directory");
    let store = ledger(&root);
    let target = root.join("target");
    fs::create_dir(&target).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
    symlink(&target, &store.path).unwrap();
    assert!(store.lock().is_err());
    assert!(!target.join(".lock").exists());
    let direct = Store {
        path: target,
        ..store
    };
    let _guard = direct.lock().unwrap();
    assert_eq!(fs::metadata(direct.path).unwrap().mode() & 0o777, 0o700);
}

#[test]
fn concurrent_approvers_consume_once_and_changed_records_are_refused() {
    let root = TempDir::new("approvals-race");
    let store = ledger(&root);
    let original = request(ORIGINAL, 'a', stage());
    let digest = fingerprint(&original).unwrap();
    store.queue(&original, &policy(), NOW).unwrap();
    let ready = Arc::new(Barrier::new(2));
    let successes = std::thread::scope(|group| {
        let handles: Vec<_> = [(SECOND, 'b'), (THIRD, 'd')]
            .into_iter()
            .map(|(id, actor)| {
                let ready = ready.clone();
                let digest = &digest;
                let store = &store;
                group.spawn(move || {
                    ready.wait();
                    store
                        .decide(
                            &policy(),
                            &review(id, actor, digest),
                            ORIGINAL,
                            digest,
                            Decision::Approve,
                            NOW + 1,
                        )
                        .is_ok_and(|released| released.is_some())
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|released| *released)
            .count()
    });
    assert_eq!(successes, 1);
    let path = store.path.join(format!("{ORIGINAL}.json"));
    let mut changed: Record = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    changed.request.action = Action::Maintenance {
        task: maintenance::Task::StoreInit {},
        confirm: String::new(),
    };
    fs::write(&path, serde_json::to_vec(&changed).unwrap()).unwrap();
    assert!(store.record(ORIGINAL).is_err());
    let policy_path = root.join("policy.json");
    fs::write(&policy_path, "{}").unwrap();
    fs::set_permissions(&policy_path, fs::Permissions::from_mode(0o660)).unwrap();
    assert!(read::<Policy>(&policy_path, store.owner).is_err());
    let alias = root.join("policy-alias.json");
    symlink(&policy_path, &alias).unwrap();
    assert!(read::<Policy>(&alias, store.owner).is_err());
}

#[test]
fn capacity_topology_changes_use_repository_approval_and_fingerprint_the_review() {
    for (op, reserve_gib) in [("add", 15), ("pause", 0), ("resume", 0), ("consolidate", 0)] {
        let id = "a".repeat(64);
        let task = serde_json::json!({
            "op":"capacity","operation":op,"revision":"storage","capacity_revision":"b".repeat(64),
            "id":id,"reserve_gib":reserve_gib,"confirm":id
        });
        let action: Action =
            serde_json::from_value(serde_json::json!({"kind":"destination","task":task})).unwrap();
        assert_eq!(category(&action), Some(Category::Repository));
        let mut changed = serde_json::to_value(&action).unwrap();
        changed["task"]["capacity_revision"] = serde_json::json!("c".repeat(64));
        let changed: Action = serde_json::from_value(changed).unwrap();
        assert_ne!(
            fingerprint(&action).unwrap(),
            fingerprint(&changed).unwrap()
        );
    }
}

#[test]
fn protected_alternatives_share_policy_and_probes_are_read_only() {
    let action: Action = serde_json::from_value(serde_json::json!({
        "kind":"storage-change", "change":{"source":ORIGINAL,"revision":"r","target":"volume2"}
    }))
    .unwrap();
    assert_eq!(category(&action), None);
    let requested_change: Action = serde_json::from_value(serde_json::json!({
        "kind":"storage-change", "change":{"source":ORIGINAL,"revision":"r","target":"volume2","expected":"v","confirm":"Volume"}
    })).unwrap();
    assert_eq!(category(&requested_change), Some(Category::Repository));
    assert_eq!(category(&stage()), Some(Category::Repository));
    assert_eq!(
        category(&Action::Destination {
            task: destinations::Task::Primary {
                revision: "revision".into(),
                id: "local".into(),
                confirm: "Local".into()
            }
        }),
        Some(Category::Repository)
    );
    assert_eq!(
        category(&Action::Maintenance {
            task: maintenance::Task::StoreInit {},
            confirm: String::new()
        }),
        Some(Category::Repository)
    );
    assert_eq!(
        category(&Action::Maintenance {
            task: maintenance::Task::StoreGc {},
            confirm: String::new()
        }),
        Some(Category::Retention)
    );
    assert_eq!(
        category(&Action::Maintenance {
            task: maintenance::Task::StoreVerify {},
            confirm: String::new()
        }),
        None
    );
    assert_eq!(
        category(&Action::RepositorySetup {
            target: "local".into(),
            prepare: false,
            review: None
        }),
        None
    );
}
