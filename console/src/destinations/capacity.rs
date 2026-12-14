//! Capacity topology changes use the working repository's revision.
use super::{Res, invoke};
use crate::{approvals::digest_ok, repository::LOCAL_ID};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

const GIB: u64 = 1 << 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Operation {
    Add,
    Pause,
    Resume,
    Consolidate,
}

impl Operation {
    fn argument(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Consolidate => "consolidate",
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Add => "add repository capacity",
            Self::Pause => "pause repository capacity",
            Self::Resume => "resume repository capacity",
            Self::Consolidate => "consolidate the working repository",
        }
    }

    fn success(self) -> &'static str {
        match self {
            Self::Add => "Added verified capacity to the working repository.",
            Self::Pause => {
                "Paused new writes to this volume. It remains part of the repository for reads."
            }
            Self::Resume => "Resumed writes to this working repository volume.",
            Self::Consolidate => {
                "Verified a fresh single-volume working repository. The source copies were retained."
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Role {
    Primary,
    Active,
    Paused,
    Candidate,
}

#[derive(Deserialize)]
struct Volume {
    id: String,
    role: Role,
    available: bool,
    free_bytes: Option<u64>,
}

#[derive(Deserialize)]
struct View {
    revision: String,
    volumes: Vec<Volume>,
    pack_bytes: Option<u64>,
    error: Option<String>,
}

impl View {
    fn read(network: &Value) -> Res<Self> {
        serde_json::from_value(network["capacity"].clone())
            .map_err(|_| "Repository capacity is unavailable.".into())
    }

    fn check_pool(&self, network: &Value) -> Res<()> {
        if self.error.is_some() || !digest_ok(&self.revision) {
            return Err("Resolve the repository capacity error before changing the pool.".into());
        }
        let working = network["current"]
            .as_str()
            .filter(|id| target_id(id))
            .ok_or("The working primary volume is unavailable.")?;
        let mut ids = BTreeSet::new();
        let mut primary = None;
        for volume in &self.volumes {
            if !target_id(&volume.id) || !ids.insert(&volume.id) {
                return Err(
                    "The capacity report has an invalid or duplicate volume identity.".into(),
                );
            }
            if !volume.available && !matches!(volume.role, Role::Candidate) {
                return Err(
                    "Bring every working repository volume online before changing the pool.".into(),
                );
            }
            if matches!(volume.role, Role::Primary) && primary.replace(volume.id.as_str()).is_some()
            {
                return Err("The capacity report has more than one working primary.".into());
            }
        }
        if primary != Some(working) {
            return Err("The capacity report does not match the working primary.".into());
        }
        Ok(())
    }
}

pub(super) fn check_working_switch(network: &Value) -> Res<()> {
    if !network["capacity"].is_null() {
        View::read(network)?.check_pool(network)?;
    }
    Ok(())
}

fn target_id(id: &str) -> bool {
    id == LOCAL_ID || digest_ok(id)
}

pub(super) fn revision(network: &Value) -> Option<&str> {
    network["capacity"]["revision"]
        .as_str()
        .filter(|v| digest_ok(v))
}

pub(super) fn check(
    network: &Value,
    operation: Operation,
    id: &str,
    confirmation: &str,
    expected_revision: &str,
    reserve_gib: u32,
) -> Res<()> {
    if !target_id(id) || confirmation != id {
        return Err("Confirm the exact working repository volume.".into());
    }
    let view = View::read(network)?;
    if !digest_ok(expected_revision) || view.revision != expected_revision {
        return Err(
            "Repository capacity changed. Review the current volumes before continuing.".into(),
        );
    }
    view.check_pool(network)?;
    let volume = view
        .volumes
        .iter()
        .find(|v| v.id == id && v.available)
        .ok_or("The selected capacity volume is unavailable.")?;
    if operation == Operation::Add {
        if !matches!(volume.role, Role::Candidate) {
            return Err(
                "Select a mounted candidate that is separate from the current pool.".into(),
            );
        }
        if !(15..=65_536).contains(&reserve_gib) {
            return Err("Reserve an integer from 15 to 65536 GiB.".into());
        }
        let pack = view
            .pack_bytes
            .filter(|&bytes| bytes > 0)
            .ok_or("The configured working repository pack size is unavailable.")?;
        let free = volume
            .free_bytes
            .ok_or("The candidate's free space is unavailable.")?;
        if free.saturating_sub(u64::from(reserve_gib) * GIB) < pack {
            return Err("Leave room for at least one configured pack after the reserve.".into());
        }
        return Ok(());
    }
    if reserve_gib != 0 {
        return Err("Only adding capacity accepts a reserve.".into());
    }
    match (operation, &volume.role) {
        (Operation::Pause, Role::Active) | (Operation::Resume, Role::Paused) => Ok(()),
        (Operation::Consolidate, Role::Primary)
            if view
                .volumes
                .iter()
                .any(|v| matches!(v.role, Role::Active | Role::Paused)) =>
        {
            Ok(())
        }
        _ => Err("The selected volume cannot perform this repository operation.".into()),
    }
}

pub(super) fn execute(
    program: &str,
    operation: Operation,
    id: &str,
    revision: &str,
    reserve_gib: u32,
) -> Res<String> {
    run(operation, id, revision, reserve_gib, |args, label| {
        invoke(program, args, label)
    })
}

fn run(
    operation: Operation,
    id: &str,
    revision: &str,
    reserve_gib: u32,
    call: impl FnOnce(&[&str], &str) -> Res<Value>,
) -> Res<String> {
    let reserve = reserve_gib.to_string();
    let reply = call(
        &["primary", operation.argument(), id, revision, &reserve],
        operation.label(),
    )?;
    if reply["ok"] != true || reply["verified"] != true {
        return Err("The engine did not confirm a verified repository capacity change.".into());
    }
    Ok(operation.success().into())
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn switching_requires_an_unambiguous_healthy_working_pool() {
        let candidate = "a".repeat(64);
        let report = json!({"current": LOCAL_ID, "capacity": {
            "revision":"b".repeat(64),
            "volumes":[
                {"id":LOCAL_ID, "role":"primary", "available":true},
                {"id":candidate, "role":"candidate", "available":false}
            ]
        }});
        assert!(check_working_switch(&report).is_ok());
        for (path, value) in [
            ("/capacity/revision", json!("incomplete")),
            ("/capacity/volumes/1/id", json!(LOCAL_ID)),
            ("/capacity/volumes/1/id", json!("unknown")),
            ("/capacity/volumes/0/available", json!(false)),
            ("/current", json!(candidate)),
        ] {
            let mut changed = report.clone();
            *changed.pointer_mut(path).unwrap() = value;
            assert!(check_working_switch(&changed).is_err(), "{path}");
        }
        let mut changed = report;
        changed["capacity"]["error"] = json!("cannot measure repository");
        assert!(check_working_switch(&changed).is_err());
    }

    #[test]
    fn capacity_commands_address_the_working_engine_with_exact_parameters() {
        let id = "a".repeat(64);
        let revision = "b".repeat(64);
        for (operation, argument, reserve) in [
            (Operation::Add, "add", 32),
            (Operation::Pause, "pause", 0),
            (Operation::Resume, "resume", 0),
            (Operation::Consolidate, "consolidate", 0),
        ] {
            let result = run(operation, &id, &revision, reserve, |args, label| {
                assert_eq!(
                    args,
                    ["primary", argument, &id, &revision, &reserve.to_string()]
                );
                assert!(!label.is_empty());
                Ok(json!({"ok":true,"verified":true}))
            });
            assert!(result.is_ok());
            for reply in [
                json!({}),
                json!({"ok":true}),
                json!({"ok":true,"verified":false}),
            ] {
                assert!(run(operation, &id, &revision, reserve, |_, _| Ok(reply)).is_err());
            }
        }
        assert!(
            run(Operation::Consolidate, LOCAL_ID, &revision, 0, |_, _| Err(
                "engine refused".into()
            ))
            .is_err()
        );
    }
}
