use super::*;
use crate::sources::replicas::cleanroom::{NativePointId, fixture_copy, fixture_pin};
use crate::testdir::TempDir;
use std::collections::BTreeMap;
use std::os::unix::fs::symlink;

const PLAN: &str = "20261215T170000-001abc";
const REVISION: &str = "20261215T170100-001abd";
const SNAPSHOT: &str = "20261215-120003_demo";

fn restore(id: &str, after: &[&str], vmid: &str, boot: bool) -> Step {
    Step::Recover {
        id: id.into(),
        after: after.iter().map(|v| (*v).into()).collect(),
        selection: Selection {
            replica_plan: PLAN.into(),
            snapshot: NativePointId(SNAPSHOT.into()),
            destination: vmid.into(),
        },
        boot,
    }
}

fn gate(after: &[&str]) -> Step {
    Step::DirectoryEvidence {
        id: "directory".into(),
        after: after.iter().map(|v| (*v).into()).collect(),
        directory: DirectoryGate {
            plan: "synthetic-directory".into(),
            sha256: "a".repeat(64),
            domain: "corp.example".into(),
            isolation: "offline".into(),
        },
    }
}

fn draft(steps: Vec<Step>) -> Record {
    let mut record = Record::draft(PLAN);
    record.label = "Fixture recovery".into();
    record.rows = steps.into_iter().map(Row::new).collect();
    record
}

#[derive(Default)]
struct Fixture {
    copies: BTreeMap<String, (String, OwnedCopy, bool)>,
    imported: Vec<String>,
    booted: Vec<String>,
    stopped: Vec<String>,
    reviewed: bool,
    unreadable_point: bool,
    unavailable: bool,
}

impl Backend for Fixture {
    fn pin(&mut self, selection: &Selection) -> Res<Pin> {
        if self.unavailable {
            Err("The provider is unavailable".into())
        } else {
            Ok(fixture_pin(selection))
        }
    }

    fn dry_run(&mut self, pin: &Pin, _: &str) -> Res<()> {
        if self.unreadable_point || self.copies.contains_key(&pin.selection.destination) {
            return Err("Selected point or slot cannot be verified".into());
        }
        Ok(())
    }

    fn materialize(&mut self, pin: &Pin, owner: &str, boot: bool) -> Res<OwnedCopy> {
        if let Some(copy) = self.find_owned(pin, owner, boot)? {
            return Ok(copy);
        }
        let copy = fixture_copy(pin, owner);
        let slot = pin.selection.destination.clone();
        self.imported.push(slot.clone());
        self.copies
            .insert(slot, (owner.into(), copy.clone(), false));
        Ok(copy)
    }

    fn find_owned(&mut self, pin: &Pin, owner: &str, _: bool) -> Res<Option<OwnedCopy>> {
        if self.unavailable {
            return Err("The provider is unavailable".into());
        }
        match self.copies.get(&pin.selection.destination) {
            None => Ok(None),
            Some((actual, copy, _)) if actual == owner => Ok(Some(copy.clone())),
            _ => Err("The destination is occupied by an unverified copy".into()),
        }
    }

    fn observe(&mut self, pin: &Pin, copy: &OwnedCopy, _: bool) -> Res<bool> {
        if self.unavailable {
            return Err("The provider is unavailable".into());
        }
        self.copies
            .get(&pin.selection.destination)
            .filter(|(_, current, _)| current.identity() == copy.identity())
            .map(|(_, _, running)| *running)
            .ok_or_else(|| "The recovery identity changed".into())
    }

    fn boot(&mut self, pin: &Pin, copy: &OwnedCopy) -> Res<()> {
        self.observe(pin, copy, true)?;
        let slot = &pin.selection.destination;
        self.copies.get_mut(slot).unwrap().2 = true;
        self.booted.push(slot.clone());
        Ok(())
    }

    fn stop(&mut self, pin: &Pin, copy: &OwnedCopy) -> Res<()> {
        self.observe(pin, copy, false)?;
        let slot = &pin.selection.destination;
        self.copies.get_mut(slot).unwrap().2 = false;
        self.stopped.push(slot.clone());
        Ok(())
    }

    fn directory(&mut self, _: &DirectoryGate, required: bool) -> Res<Value> {
        if required && !self.reviewed {
            return Err("Signed directory review not verified".into());
        }
        Ok(json!({"replication_reviewed":required}))
    }
}

#[test]
fn cleanroom_refuses_untyped_points_dependency_errors_and_conflicting_slots() {
    let a = restore("seed", &[], "300", true);
    let b = restore("app", &["seed"], "301", true);
    assert!(validate_steps(&[a.clone(), gate(&["seed"]), b.clone()]).is_ok());
    assert!(validate_steps(&[b, a.clone()]).is_err());
    assert!(validate_steps(&[a.clone(), a.clone()]).is_err());
    assert!(validate_steps(&[a.clone(), gate(&[])]).is_err());
    assert!(serde_json::from_value::<Step>(json!({
        "kind":"recover","id":"seed","after":[],"selection":{
            "replica_plan":PLAN,"snapshot":"most-recent","destination":"300","origin":"elsewhere"},"boot":true
    })).is_err());
    let mut untyped = a.clone();
    if let Step::Recover { selection, .. } = &mut untyped {
        selection.snapshot.0 = "latest".into();
    }
    assert!(validate_steps(&[untyped]).is_err());
    assert!(
        validate_record(
            &mut draft(vec![a, restore("app", &[], "300", true)]),
            &mut Fixture::default()
        )
        .is_err()
    );
}

#[test]
fn cleanroom_dry_run_reports_the_exact_pin_without_importing_and_approval_expires() -> Res<()> {
    let mut record = draft(vec![restore("seed", &[], "300", true)]);
    let mut backend = Fixture {
        unreadable_point: true,
        ..Default::default()
    };
    validate_record(&mut record, &mut backend)?;
    assert!(dry_run(&record, &mut backend, REVISION).is_err());
    assert!(backend.copies.is_empty());
    backend.unreadable_point = false;
    let evidence = dry_run(&record, &mut backend, REVISION)?;
    assert_eq!(evidence[0]["selection"]["point"]["snapshot"], SNAPSHOT);
    assert_eq!(evidence[0]["selection"]["recovery"], "synthetic-recovery");
    record.phase = Phase::DryRun;
    let proof = "b".repeat(64);
    record.dry_run = Some(DryRun {
        digest: proof.clone(),
        checked_at: 10_000,
        import_checked: true,
        evidence,
    });
    assert!(authorize_run(&record, &proof, false, 10_001).is_ok());
    assert!(authorize_run(&record, &"c".repeat(64), false, 10_001).is_err());
    assert!(authorize_run(&record, &proof, true, 10_001).is_err());
    assert!(authorize_run(&record, &proof, false, 10_000 + DRY_RUN_SECONDS).is_err());
    assert!(backend.imported.is_empty());
    Ok(())
}

#[test]
fn cleanroom_legacy_proof_requires_new_checks_for_execution_but_can_resume() -> Res<()> {
    let mut record = draft(vec![restore("seed", &[], "300", true)]);
    let proof = "b".repeat(64);
    record.dry_run = Some(
        serde_json::from_value(json!({
            "digest": proof,
            "checked_at": 10_000,
            "evidence": [],
        }))
        .map_err(|error| error.to_string())?,
    );
    record.phase = Phase::DryRun;
    assert!(authorize_run(&record, &proof, false, 10_001).is_err());
    record.phase = Phase::Blocked;
    assert!(authorize_run(&record, &proof, true, 10_001).is_ok());
    Ok(())
}

#[test]
fn cleanroom_failed_rechecks_withdraw_persisted_approval_before_provider_access() -> Res<()> {
    for op in ["validation", "dry run", "provider open"] {
        let temp = TempDir::new("cleanroom-failed-recheck");
        let store = Store::fixture(temp.join("state"));
        let _guard = store.lock()?;
        let mut record = draft(vec![restore("seed", &[], "300", true)]);
        validate_record(&mut record, &mut Fixture::default())?;
        let original = Task::DryRun {
            plan: PLAN.into(),
            revision: PLAN.into(),
        };
        original.execute_checkpoint(
            &mut record,
            REVISION,
            "operator",
            || Ok(Fixture::default()),
            &mut |state| store.write(state),
        )?;
        let old = store.read(PLAN)?.unwrap();
        let proof = old.dry_run.as_ref().unwrap().digest.clone();
        assert!(authorize_run(&old, &proof, false, now()).is_ok());
        let retry = if op == "validation" {
            Task::Validate {
                plan: PLAN.into(),
                revision: REVISION.into(),
            }
        } else {
            Task::DryRun {
                plan: PLAN.into(),
                revision: REVISION.into(),
            }
        };
        let action = "20261215T170200-001abe";
        let result = retry.execute_checkpoint(
            &mut record,
            action,
            "operator",
            || {
                if op == "provider open" {
                    Err("The provider cannot be opened".into())
                } else {
                    Ok(Fixture {
                        unavailable: true,
                        unreadable_point: true,
                        ..Default::default()
                    })
                }
            },
            &mut |state| store.write(state),
        );
        assert!(result.is_err(), "{op}");
        let saved = store.read(PLAN)?.unwrap();
        assert!(authorize_run(&saved, &proof, false, now()).is_err(), "{op}");
        assert!(saved.dry_run.is_none(), "{op}");
        assert_eq!(saved.revision, action, "{op}");
    }
    Ok(())
}

#[test]
fn cleanroom_interruption_resumes_only_the_persisted_owned_copy() -> Res<()> {
    let temp = TempDir::new("cleanroom-interrupt");
    let base = temp.join("state");
    let store = Store::fixture(base.clone());
    let guard = store.lock()?;
    assert!(Store::fixture(base.clone()).lock().is_err());
    let mut record = draft(vec![restore("seed", &[], "300", true)]);
    let mut backend = Fixture::default();
    validate_record(&mut record, &mut backend)?;
    let proof = "c".repeat(64);
    record.dry_run = Some(DryRun {
        digest: proof.clone(),
        checked_at: 10_000,
        import_checked: true,
        evidence: vec![],
    });
    let interrupted = run(&mut record, &mut backend, &mut |state| {
        if state.rows[0].state == StepState::Materialized {
            return Err("Interrupted before fsync".into());
        }
        store.write(state)
    });
    assert_eq!(interrupted.unwrap_err(), "Interrupted before fsync");
    assert_eq!(backend.imported, ["300"]);
    assert!(backend.booted.is_empty());
    // A concurrently spawned helper may still have this file open before exec.
    let inherited = guard.inherited_descriptor();
    drop(guard);
    let reopened = Store::fixture(base);
    let _guard = reopened.lock()?;
    drop(inherited);
    assert!(reopened.lock().is_err());
    let mut checkpoint = reopened.read(PLAN)?.expect("persisted intent");
    assert_eq!(checkpoint.rows[0].state, StepState::Intent);
    assert_eq!(
        checkpoint.rows[0].owner.as_deref(),
        Some(backend.copies["300"].0.as_str())
    );
    assert!(authorize_run(&checkpoint, &proof, true, 20_000).is_ok());
    run(&mut checkpoint, &mut backend, &mut |state| {
        reopened.write(state)
    })?;
    assert_eq!(backend.imported, ["300"]);
    assert_eq!(backend.booted, ["300"]);
    assert_eq!(
        reopened.read(PLAN)?.unwrap().rows[0]
            .evidence
            .as_ref()
            .unwrap()["proof"]["guest_identity"],
        "recovery-300"
    );
    Ok(())
}

#[test]
fn cleanroom_directory_gate_blocks_later_recovery_until_receipts_verify() -> Res<()> {
    let mut record = draft(vec![
        restore("seed", &[], "300", true),
        gate(&["seed"]),
        restore("app", &["directory"], "301", false),
    ]);
    let mut backend = Fixture::default();
    validate_record(&mut record, &mut backend)?;
    assert!(dry_run(&record, &mut backend, REVISION).is_ok());
    assert!(
        run(&mut record, &mut backend, &mut |_| Ok(()))
            .unwrap_err()
            .contains("Signed directory review")
    );
    assert_eq!(record.phase, Phase::Blocked);
    assert_eq!(record.rows[1].state, StepState::Waiting);
    assert!(record.rows[2].owner.is_none());
    assert_eq!(backend.imported, ["300"]);
    backend.reviewed = true;
    let previously_observed = backend.copies.remove("300").unwrap();
    assert!(
        run(&mut record, &mut backend, &mut |_| Ok(()))
            .unwrap_err()
            .contains("identity changed")
    );
    assert!(record.rows[2].owner.is_none());
    assert_eq!(backend.imported, ["300"]);
    backend.copies.insert("300".into(), previously_observed);
    run(&mut record, &mut backend, &mut |_| Ok(()))?;
    assert_eq!(record.phase, Phase::Verified);
    assert_eq!(backend.imported, ["300", "301"]);
    assert_eq!(backend.booted, ["300"]);
    assert_eq!(
        record.rows[1].evidence.as_ref().unwrap()["proof"]["replication_reviewed"],
        true
    );
    containment(&mut record, &mut backend, &mut |_| Ok(()))?;
    assert_eq!(backend.stopped, ["301", "300"]);
    assert_eq!(record.phase, Phase::Contained);
    Ok(())
}

#[test]
fn cleanroom_interrupted_recheck_withdraws_prior_observations_without_restarting_copies() -> Res<()>
{
    let temp = TempDir::new("cleanroom-rechecks");
    let store = Store::fixture(temp.join("state"));
    let _guard = store.lock()?;
    let mut record = draft(vec![
        restore("seed", &[], "300", true),
        restore("app", &["seed"], "301", false),
        gate(&["app"]),
    ]);
    let mut backend = Fixture::default();
    validate_record(&mut record, &mut backend)?;
    let persist = &mut |state: &Record| store.write(state);
    assert!(run(&mut record, &mut backend, persist).is_err());
    assert_eq!(record.rows[1].state, StepState::Verified);
    let identity = record.rows[0].copy.as_ref().unwrap().identity().to_owned();
    backend.copies.get_mut("300").unwrap().2 = false;
    assert!(run(&mut record, &mut backend, persist).is_err());
    let mut saved = store.read(PLAN)?.unwrap();
    for row in &saved.rows[..2] {
        assert_ne!(row.state, StepState::Verified);
        assert!(row.evidence.is_none());
        assert!(row.owner.is_some());
    }
    assert_eq!(saved.rows[0].copy.as_ref().unwrap().identity(), identity);
    assert!(run(&mut saved, &mut backend, persist).is_err());
    assert_eq!(backend.booted, ["300"]);
    backend.copies.get_mut("300").unwrap().2 = true;
    backend.reviewed = true;
    run(&mut saved, &mut backend, persist)?;
    assert_eq!(saved.phase, Phase::Verified);
    assert_eq!(backend.booted, ["300"]);
    assert_eq!(backend.imported, ["300", "301"]);
    assert!(
        saved
            .rows
            .iter()
            .all(|row| row.state == StepState::Verified && row.evidence.is_some())
    );
    Ok(())
}

#[test]
fn cleanroom_saved_copy_is_contained_only_after_definitive_absence_or_confirmed_stop() -> Res<()> {
    let mut record = draft(vec![restore("seed", &[], "300", true)]);
    let mut backend = Fixture::default();
    validate_record(&mut record, &mut backend)?;
    let persist = &mut |_: &Record| Ok(());
    run(&mut record, &mut backend, persist)?;
    let identity = record.rows[0].copy.as_ref().unwrap().identity().to_owned();
    backend.copies.remove("300");
    backend.unavailable = true;
    assert!(containment(&mut record, &mut backend, persist).is_err());
    assert_eq!(record.phase, Phase::ContainmentBlocked);
    backend.unavailable = false;
    let other = restore("foreign", &[], "301", true);
    let Step::Recover { selection, .. } = other else {
        unreachable!()
    };
    let foreign = fixture_copy(&fixture_pin(&selection), REVISION);
    backend
        .copies
        .insert("300".into(), (REVISION.into(), foreign, true));
    assert!(containment(&mut record, &mut backend, persist).is_err());
    assert!(backend.copies["300"].2);
    backend.copies.remove("300");
    containment(&mut record, &mut backend, persist)?;
    assert_eq!(record.phase, Phase::Contained);
    assert_eq!(
        record.rows[0].evidence.as_ref().unwrap()["proof"]["copy_present"],
        false
    );
    assert_eq!(record.rows[0].copy.as_ref().unwrap().identity(), identity);
    assert!(backend.stopped.is_empty());
    Ok(())
}

#[test]
fn cleanroom_containment_cannot_stop_or_repurpose_a_foreign_slot() -> Res<()> {
    let mut record = draft(vec![restore("seed", &[], "300", true)]);
    let mut backend = Fixture::default();
    validate_record(&mut record, &mut backend)?;
    let pin = record.rows[0].pin.as_ref().unwrap();
    backend.copies.insert(
        "300".into(),
        (REVISION.into(), fixture_copy(pin, REVISION), true),
    );
    assert!(run(&mut record, &mut backend, &mut |_| Ok(())).is_err());
    assert!(containment(&mut record, &mut backend, &mut |_| Ok(())).is_err());
    assert_eq!(record.phase, Phase::ContainmentBlocked);
    assert!(backend.copies["300"].2);
    assert!(backend.stopped.is_empty());
    assert!(backend.imported.is_empty());
    backend.copies.remove("300");
    containment(&mut record, &mut backend, &mut |_| Ok(()))?;
    assert_eq!(record.phase, Phase::Contained);
    assert_eq!(
        record.rows[0].evidence.as_ref().unwrap()["proof"]["copy_present"],
        false
    );
    Ok(())
}

#[test]
fn cleanroom_store_does_not_follow_replaced_state_files() -> Res<()> {
    let temp = TempDir::new("cleanroom-store");
    let base = temp.join("state");
    let store = Store::fixture(base.clone());
    let _guard = store.lock()?;
    assert!(store.read("../foreign").is_err());
    assert!(store.read(PLAN)?.is_none());
    assert!(store.list()?.is_empty());
    let foreign = temp.join("outside");
    std::fs::write(&foreign, b"foreign").unwrap();
    symlink(&foreign, base.join(format!("{PLAN}.json"))).unwrap();
    assert!(store.read(PLAN).is_err());
    assert_eq!(std::fs::read(foreign).unwrap(), b"foreign");
    Ok(())
}
