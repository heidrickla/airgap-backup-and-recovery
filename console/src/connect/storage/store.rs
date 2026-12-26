//! The working store: created on the first disk or share, or beside other data on this server
//! when the only destination is in the cloud.

use super::{Res, host::Host};
use crate::{
    paths::ENGINE_BIN,
    plan::{Local, working_copy},
    repository::{self, Target, capacity},
    staging,
};
use serde::Serialize;
use serde_json::Value;
use std::path::Path;

/// Whether this server already has a working store.
pub(crate) fn exists() -> Res<bool> {
    Ok(repository::selection()?.is_some()
        || !repository::unused_store(Path::new(repository::DEFAULT_ROOT))?)
}

/// Creates the first store on a mounted destination. `needs` is the estimate for one backup.
pub(crate) fn create(host: &dyn Host, path: &str, needs: u64) -> Res<Value> {
    initialize(
        host,
        &repository::find_at(Path::new(path), repository::Purpose::Primary)?,
        needs,
    )
}

/// Where a working copy on this server's own disks would go, for the plan to state.
#[derive(Debug, Serialize)]
pub(crate) struct Working {
    pub path: String,
    pub free: u64,
    /// What always stays free there.
    pub reserve: u64,
}

/// This server's own file systems a working copy could go on, for the plan and the action alike.
pub(crate) fn places() -> Res<Vec<Local>> {
    Ok(shared()?.iter().map(place).collect())
}

/// Without the disks whose folder belongs to a person: backups would work there, and restores
/// would be refused.
fn shared() -> Res<Vec<(Target, u64, u64)>> {
    let mut found = repository::shared_targets()?;
    found.retain(|(target, _, _)| staging::protected_above(&target.base).is_ok());
    Ok(found)
}

fn place((target, free, total): &(Target, u64, u64)) -> Local {
    Local {
        mount: target.mount.display().to_string(),
        system: target.mount == Path::new("/"),
        total: *total,
        free: *free,
    }
}

fn roomiest(needs: u64) -> Res<(Target, Working)> {
    let mut found = shared()?;
    let places: Vec<_> = found.iter().map(place).collect();
    let Some(chosen) = working_copy(&places, Some(needs)) else {
        let usable = places
            .iter()
            .map(|p| p.free.saturating_sub(capacity::shared_reserve(p.total)))
            .max()
            .ok_or("This server has no disk of its own that can hold a working copy. Add a disk or a network share.")?;
        return Err(format!(
            "This server has no room for a working copy: {:.0} GB can be used and the first backup needs about {:.0} GB. Add a disk or a network share.",
            usable as f64 / 1e9,
            needs as f64 / 1e9
        ));
    };
    let at = places.iter().position(|p| p == chosen).unwrap_or(0);
    let (target, free, total) = found.swap_remove(at);
    let path = target.base.display().to_string();
    Ok((
        target,
        Working {
            path,
            free,
            reserve: capacity::shared_reserve(total),
        },
    ))
}

pub(crate) fn working(needs: u64) -> Res<Working> {
    roomiest(needs).map(|(_, working)| working)
}

pub(crate) fn create_working(host: &dyn Host, needs: u64) -> Res<Value> {
    initialize(host, &roomiest(needs)?.0, needs)
}

/// The engine's reason, which it writes after its log.
pub(super) fn reason(output: &super::host::Output) -> String {
    let said = output.stderr.lines().rev().find(|l| !l.trim().is_empty());
    let said = said.unwrap_or("The engine gave no reason. Check Storage.");
    said.strip_prefix("airgap-engine: ")
        .unwrap_or(said)
        .to_string()
}

/// Refuses a disk or share that is another way to storage already in use.
pub(crate) fn check_new(host: &dyn Host, name: &str, path: &str) -> Res<()> {
    let output = host.run(ENGINE_BIN, &["primary", "check-new", name, path], b"", 600)?;
    if output.ok() {
        Ok(())
    } else {
        Err(reason(&output))
    }
}

fn initialize(host: &dyn Host, target: &Target, needs: u64) -> Res<Value> {
    let mount = target
        .pin_mount()?
        .mount_id
        .ok_or("Cannot identify the chosen storage.")?;
    let output = host.run(
        ENGINE_BIN,
        &[
            "init",
            "--target",
            &target.id,
            "--mount-id",
            &mount,
            "--needs",
            &needs.to_string(),
        ],
        b"",
        600,
    )?;
    if !output.ok() {
        let said = output.first_line();
        return Err(said
            .strip_prefix("airgap-engine: ")
            .unwrap_or(&said)
            .to_string());
    }
    // The engine's log lines come first.
    serde_json::from_str(output.stdout.lines().last().unwrap_or_default())
        .map_err(|_| "The engine gave no usable answer about the new store. Check Storage.".into())
}
