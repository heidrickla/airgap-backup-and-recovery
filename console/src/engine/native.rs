//! Backups of connected systems: Linux servers, machines of Proxmox or Docker, exports. The
//! store names such a backup after a digest of the system's identity (`native_point::Lineage`),
//! so the store's listing alone cannot say whose it is. Here each one gets the name a person
//! knows, once, and every page takes it from here. None of them is ever read as a VM.

use super::{RPO_ENGINE, split_snapshot};
use crate::model::{Asset, Inventory};
use crate::native_point::{Lineage, Point};
use crate::timefmt;
use crate::timers::Schedule;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const DAY: i64 = 86_400;
const UNKNOWN: &str = "Connected system";

/// Whether a snapshot's name in the store is one `Lineage::slot` made. The whole shape counts,
/// since a VM may be called `native-something` as well.
pub fn is_slot(slot: &str) -> bool {
    slot.strip_prefix("native-").is_some_and(|digest| {
        digest.len() == 40
            && digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// One backup of a connected system that is in the store.
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct SystemPoint {
    pub snapshot: String,
    pub run: String,
    /// The store's name of the system, the same for all its backups.
    pub slot: String,
    pub name: String,
    /// What it is, in the words the pages use.
    pub kind: &'static str,
    /// What the recovery point count calls it: `computer`, `vm` or `other`.
    pub group: &'static str,
    pub address: Option<String>,
    pub source: String,
    pub object: String,
    /// When the system was read, which is before the backup was filed for an import.
    pub time: Option<i64>,
    pub bytes: Option<u64>,
    /// Its files can be opened one by one.
    pub files: bool,
}

fn kind(platform: &str, object: &str) -> (&'static str, &'static str) {
    match platform {
        "server" => ("Linux server", "computer"),
        "vcenter" | "esxi" | "tenant" => ("VMware VM", "vm"),
        "hyperv" => ("Hyper-V VM", "vm"),
        "proxmox" if object.starts_with("lxc:") => ("Proxmox container", "other"),
        "proxmox" => ("Proxmox VM", "vm"),
        "docker" => ("Docker container", "other"),
        "cloud" => ("Cloud system", "other"),
        "export" => ("Exported data", "other"),
        _ => (UNKNOWN, "other"),
    }
}

/// Every backup of a connected system the store holds, newest first. `indexed` is what the
/// engine wrote about them, and the listing decides what is still there.
pub(super) fn points(indexed: &Value, inv: &Inventory) -> Vec<SystemPoint> {
    let listed: BTreeSet<&str> = inv.engine.snapshots.iter().map(String::as_str).collect();
    let mut found = BTreeMap::new();
    for point in indexed
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(crate::sources::native::decode_point)
    {
        let filed = timefmt::parse_iso(&point.time);
        // A backup newer than the listing is there before the next listing says so.
        let gone = inv.engine.listed
            && !listed.contains(point.snapshot.as_str())
            && filed.is_none_or(|t| t <= inv.generated);
        if !gone && let Some(row) = described(&point, filed) {
            found.insert(row.snapshot.clone(), row);
        }
    }
    // The listing can be ahead of the index. Such a backup exists, and is no VM.
    for snapshot in listed {
        let Some((run, slot)) = split_snapshot(snapshot).filter(|(_, slot)| is_slot(slot)) else {
            continue;
        };
        if found.contains_key(snapshot) {
            continue;
        }
        let row = match found.values().find(|p| p.slot == slot) {
            Some(known) => SystemPoint {
                bytes: None,
                ..known.clone()
            },
            None => SystemPoint {
                name: UNKNOWN.into(),
                kind: UNKNOWN,
                group: "other",
                ..Default::default()
            },
        };
        found.insert(
            snapshot.to_string(),
            SystemPoint {
                snapshot: snapshot.into(),
                run: run.into(),
                slot: slot.into(),
                time: timefmt::parse_stamp(run),
                ..row
            },
        );
    }
    let mut rows: Vec<_> = found.into_values().collect();
    rows.sort_by(|a, b| b.time.cmp(&a.time).then(a.snapshot.cmp(&b.snapshot)));
    rows
}

fn described(point: &Point, filed: Option<i64>) -> Option<SystemPoint> {
    let (run, slot) = split_snapshot(&point.snapshot)?;
    let workload = &point.workload;
    let lineage = &workload.lineage;
    let (kind, group) = kind(&lineage.platform, &lineage.object);
    Some(SystemPoint {
        snapshot: point.snapshot.clone(),
        run: run.into(),
        slot: slot.into(),
        name: if lineage.platform == "server" {
            workload.label.clone()
        } else {
            workload.name.clone()
        },
        kind,
        group,
        address: None,
        source: lineage.source.clone(),
        object: lineage.object.clone(),
        time: workload.origin.as_ref().map(|o| o.captured).or(filed),
        bytes: Some(point.bytes),
        files: workload.server.is_some(),
    })
}

fn list(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
}

/// A system the inventory knows, by the name the store gives its backups.
struct Known {
    source: String,
    object: String,
    name: String,
    address: Option<String>,
    kind: &'static str,
    /// How its job reads it: `native`, `engine`, or nothing while the inventory is not current.
    route: Option<String>,
}

fn known(infra: &Value) -> BTreeMap<String, Known> {
    let mut systems = BTreeMap::new();
    for source in list(&infra["sources"]) {
        for object in list(&source["objects"]) {
            let (Some(platform), Some(from), Some(id)) = (
                text(&source["platform"]),
                text(&source["id"]),
                text(&object["id"]),
            ) else {
                continue;
            };
            let identity = if platform == "docker" {
                Some(id.clone())
            } else {
                text(&object["identity"])
            };
            let lineage = Lineage {
                source: from.clone(),
                instance: text(&source["instance"]),
                object: id.clone(),
                identity: identity.unwrap_or_default(),
                platform,
            };
            let Ok(slot) = lineage.slot() else {
                continue;
            };
            // A connected server is one system, so its own name is the one it was connected by.
            let label = (lineage.platform == "server").then(|| text(&source["label"]));
            systems.insert(
                slot,
                Known {
                    name: label
                        .flatten()
                        .or_else(|| text(&object["name"]))
                        .unwrap_or_else(|| id.clone()),
                    address: text(&object["address"]).or_else(|| {
                        (lineage.platform == "server")
                            .then(|| text(&source["address"]))
                            .flatten()
                    }),
                    kind: kind(&lineage.platform, &id).0,
                    route: text(&object["job_type"]),
                    source: from,
                    object: id,
                },
            );
        }
    }
    systems
}

/// Gives each backup the name its system has now. Two systems of one name carry their address.
pub fn name(points: &mut [SystemPoint], infra: &Value) {
    let systems = known(infra);
    for point in points.iter_mut() {
        if let Some(system) = systems.get(&point.slot) {
            point.name.clone_from(&system.name);
            point.address.clone_from(&system.address);
        }
    }
    let mut called: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for point in points.iter() {
        called
            .entry(point.name.to_lowercase())
            .or_default()
            .insert(point.slot.clone());
    }
    for point in points {
        if called[&point.name.to_lowercase()].len() > 1
            && let Some(address) = &point.address
            && !point.name.contains(address.as_str())
        {
            point.name = format!("{} ({address})", point.name);
        }
    }
}

/// How old the newest backup may get on this schedule: one run may be missed, up to a day late.
/// A nightly backup gets the two days the engine's own nightly run has.
fn target(schedule: &Schedule) -> i64 {
    let mut days = schedule.days.clone();
    days.sort_unstable();
    let gap = if schedule.every_hours > 0 && days.len() == 7 {
        i64::from(schedule.every_hours) * 3600
    } else {
        let next = days.iter().skip(1).copied().chain(
            // Around the weekend to the first day again.
            days.first().map(|first| first + 7),
        );
        days.iter()
            .zip(next)
            .map(|(day, next)| i64::from(next - day) * DAY)
            .max()
            .unwrap_or(7 * DAY)
    };
    gap + gap.min(DAY)
}

struct Plan {
    /// None while no job that has the system runs by itself.
    target: Option<i64>,
    failed: bool,
}

fn plans(jobs: &Value) -> BTreeMap<(String, String), Plan> {
    let mut plans = BTreeMap::new();
    for job in list(&jobs["jobs"]) {
        let timer = &job["timer"];
        let target = (timer["enabled"] == true).then(|| {
            serde_json::from_value::<Schedule>(timer["schedule"].clone())
                .map_or(RPO_ENGINE, |schedule| target(&schedule))
        });
        for member in crate::jobs::workload_members(job).into_iter().flatten() {
            let (Some(source), Some(object)) = (text(&member["source"]), text(&member["object"]))
            else {
                continue;
            };
            let plan = plans.entry((source, object)).or_insert(Plan {
                target: None,
                failed: false,
            });
            plan.target = [plan.target, target].into_iter().flatten().min();
            plan.failed |= job["last"]["ok"] == false;
        }
    }
    plans
}

fn count(n: usize) -> String {
    match n {
        0 => "No backup yet".into(),
        1 => "1 backup".into(),
        n => format!("{n} backups"),
    }
}

/// The text of a request with the system's name in place of the store's name of its backup.
pub fn say(text: &mut String, points: &[SystemPoint]) {
    if let Some(point) = points.iter().find(|p| text.contains(&p.snapshot)) {
        *text = text.replace(&point.snapshot, &point.name);
    }
}

/// One row for each connected system that has a backup or is due one. Without backups of
/// connected systems, and without jobs for them, the list stays as it was.
pub fn merge_assets(
    assets: &mut Vec<Asset>,
    points: &[SystemPoint],
    infra: &Value,
    jobs: &Value,
    t: i64,
) {
    let systems = known(infra);
    let plans = plans(jobs);
    // The engine's own VMs have their rows already, and an old copy of one is not due again.
    let due = |system: &Known| {
        plans
            .get(&(system.source.clone(), system.object.clone()))
            .filter(|plan| plan.target.is_some() && system.route.as_deref() != Some("engine"))
    };
    let mut slots: BTreeSet<&str> = points.iter().map(|p| p.slot.as_str()).collect();
    slots.extend(
        systems
            .iter()
            .filter(|(_, system)| {
                system.route.as_deref() == Some("native") && due(system).is_some()
            })
            .map(|(slot, _)| slot.as_str()),
    );
    let mut rows = vec![];
    for slot in slots {
        let mine: Vec<_> = points.iter().filter(|p| p.slot == slot).collect();
        let newest = mine.first();
        let system = systems.get(slot);
        let plan = system.and_then(due);
        let objective = plan.and_then(|plan| plan.target);
        let last = newest.and_then(|p| p.time);
        let count = count(mine.len());
        let (state, note) = match (objective, last) {
            (Some(limit), Some(last)) if t - last <= limit => ("ok", count),
            (Some(_), None) if plan.is_some_and(|plan| !plan.failed) => {
                ("pending", "Waiting for its first backup".into())
            }
            (Some(_), _) => ("bad", count),
            (None, _) if system.is_none() => ("off", "No longer connected".into()),
            (None, _) => ("off", "Not on a schedule".into()),
        };
        let (Some(name), Some(kind)) = (
            newest
                .map(|p| p.name.clone())
                .or_else(|| system.map(|s| s.name.clone())),
            newest.map(|p| p.kind).or_else(|| system.map(|s| s.kind)),
        ) else {
            continue;
        };
        rows.push(Asset {
            name,
            kind: kind.into(),
            last_good: last,
            points: mine.len(),
            target: STORE.into(),
            objective_s: objective,
            state: state.into(),
            note,
            compression: "n/a".into(),
            compression_note: "n/a: the engine records no compression for these backups".into(),
            address: newest
                .and_then(|p| p.address.clone())
                .or_else(|| system.and_then(|s| s.address.clone())),
        });
    }
    rows.sort_by_cached_key(|a| (a.name.to_lowercase(), a.address.clone()));
    assets.extend(rows);
}

/// Where these backups are. No other row says it so, which also tells them apart.
pub const STORE: &str = "backup store";

#[cfg(test)]
pub(crate) mod tests;
