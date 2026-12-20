//! Storage inventory recovery points are separate from workload protection policy.

use crate::{engine::Files, model::Inventory, timefmt};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
pub(super) struct MediaEvidence {
    available: bool,
    latest: BTreeMap<String, MediaPoint>,
}

#[derive(Serialize)]
struct MediaPoint {
    id: String,
    time: i64,
    kind: &'static str,
}

fn rows(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

impl MediaEvidence {
    pub(super) fn from_repository(
        inventory: &Inventory,
        files: &Files,
        checks: &BTreeMap<String, String>,
        available: bool,
        now: i64,
    ) -> Self {
        let doc = files.get("backups.json");
        let (Some(groups), Some(native), Some(damaged), Some(unreadable)) = (
            doc["vms"].as_object(),
            doc["native"].as_array(),
            doc["health"]["damaged_snapshots"].as_array(),
            doc["health"]["unreadable_snapshots"].as_array(),
        ) else {
            return Self::default();
        };
        if !available || groups.values().any(|group| !group.is_array()) {
            return Self::default();
        }
        let health = damaged.iter().chain(unreadable);
        if health.clone().any(|row| row["snapshot"].as_str().is_none()) {
            return Self::default();
        }
        let mut rejected: BTreeSet<_> = health.filter_map(|row| row["snapshot"].as_str()).collect();
        rejected.extend(
            files
                .rows("runs.jsonl")
                .iter()
                .flat_map(|run| rows(&run["vms"]))
                .filter(|row| row["ok"] == false)
                .filter_map(|row| row["snapshot"].as_str()),
        );
        let mut live = BTreeSet::new();
        for id in &inventory.engine.snapshots {
            if !live.insert(id.as_str()) {
                rejected.insert(id);
            }
        }
        let mut indexed = BTreeSet::new();
        for row in groups.values().flat_map(rows).chain(native) {
            if let Some(id) = row["snapshot"].as_str()
                && !indexed.insert(id)
            {
                rejected.insert(id);
            }
        }
        let mut latest = BTreeMap::new();
        for (slot, group) in groups {
            let Some(driver) = storage_driver(slot) else {
                continue;
            };
            if let Some((time, id)) = rows(group)
                .filter_map(|row| {
                    let id = row["snapshot"].as_str()?;
                    if !live.contains(id)
                        || rejected.contains(id)
                        || checks.get(id).is_some_and(|check| check == "fail")
                    {
                        return None;
                    }
                    media_capture(row, id, slot, driver, now)
                })
                .max()
            {
                latest.insert(
                    slot.clone(),
                    MediaPoint {
                        id: id.into(),
                        time,
                        kind: "media",
                    },
                );
            }
        }
        Self { available, latest }
    }
}

fn storage_driver(slot: &str) -> Option<&str> {
    let (driver, name) = slot.split_once('-')?;
    (!name.is_empty() && matches!(driver, "lvm" | "rbd" | "zfs" | "cephfs")).then_some(driver)
}

fn media_capture<'a>(
    row: &Value,
    id: &'a str,
    slot: &str,
    driver: &str,
    now: i64,
) -> Option<(i64, &'a str)> {
    let (run, name) = crate::engine::split_snapshot(id)?;
    let started = timefmt::parse_stamp(run)?;
    let captured = timefmt::parse_iso(row["time"].as_str()?)?;
    (name == slot
        && crate::validate::snapshot_ok(id)
        && row["run"] == run
        && row["transport"] == driver
        && row["vmware_identity"].is_null()
        && row["ok"] != false
        && rows(&row["files"]).next().is_some()
        && (1..=captured).contains(&started)
        && (1..=now).contains(&captured)
        && timefmt::stamp(started) == run)
        .then_some((captured, id))
}

pub(super) fn append(infra: &Value, doc: &mut Value, evidence: &MediaEvidence, now: i64) {
    let mut source_counts = BTreeMap::<&str, usize>::new();
    let mut slot_counts = BTreeMap::<&str, usize>::new();
    let mut prior = BTreeSet::new();
    let mut targets = BTreeMap::new();
    for source in rows(&infra["sources"]) {
        prior.extend(rows(&source["previous_slots"]).filter_map(Value::as_str));
        let source_id = source["id"].as_str().unwrap_or_default();
        *source_counts.entry(source_id).or_default() += 1;
        for object in rows(&source["objects"]) {
            if let Some(slot) = object["storage_slot"].as_str() {
                *slot_counts.entry(slot).or_default() += 1;
            }
            if let Some(id) = object["id"].as_str() {
                targets
                    .entry((source_id, id))
                    .and_modify(|bound| *bound = None)
                    .or_insert(Some((source, object)));
            }
        }
    }
    let Some(coverage_rows) = doc["rows"].as_array_mut() else {
        return;
    };
    for row in coverage_rows
        .iter_mut()
        .filter(|row| row["platform"] == "storage" && row["kind"] == "volume")
    {
        let source_id = row["source"].as_str().unwrap_or_default();
        let object_id = row["object"].as_str().unwrap_or_default();
        let slot = targets
            .get(&(source_id, object_id))
            .and_then(|target| *target)
            .and_then(|(source, object)| current_slot(source, object, now))
            .filter(|slot| {
                !source_id.is_empty()
                    && !object_id.is_empty()
                    && source_counts.get(source_id) == Some(&1)
                    && slot_counts.get(slot) == Some(&1)
                    && !prior.contains(slot)
            });
        let available = evidence.available && infra["error"].is_null() && slot.is_some();
        let latest = slot
            .filter(|_| available)
            .and_then(|slot| evidence.latest.get(slot));
        let status = if latest.is_some() {
            "available"
        } else if available {
            "missing"
        } else {
            "unavailable"
        };
        row["media_recovery"] = json!({"status": status, "latest": latest});
    }
}

fn current_slot<'a>(source: &Value, object: &'a Value, now: i64) -> Option<&'a str> {
    let slot = object["storage_slot"].as_str()?;
    let driver = storage_driver(slot)?;
    let identity = object["identity"].as_str().filter(|id| !id.is_empty())?;
    let (platform, instance) = source["instance"].as_str()?.split_once(':')?;
    (source["platform"] == "storage"
        && source["current"] == true
        && source["error"].is_null()
        && source["valid_until"]
            .as_i64()
            .is_some_and(|until| until >= now)
        && object["kind"] == "volume"
        && object["os"] == driver
        && platform == driver
        && instance == identity)
        .then_some(slot)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_797_767_100;

    fn storage(id: &str, slot: &str) -> Value {
        json!({
            "id": id, "platform": "storage", "instance": "lvm:volume-id",
            "current": true, "valid_until": NOW + 60,
            "objects": [{"id": "volume", "kind": "volume", "os": "lvm",
                "identity": "volume-id", "storage_slot": slot}],
        })
    }

    fn point(slot: &str, captured: i64) -> Value {
        let run = timefmt::stamp(captured);
        json!({
            "snapshot": format!("{run}_{slot}"), "run": run, "time": timefmt::iso(captured),
            "transport": "lvm", "files": [{"name": "disk.raw", "bytes": 4096}],
        })
    }

    fn repository(groups: Value) -> (Inventory, Files) {
        let mut inventory = Inventory::default();
        inventory.engine.snapshots = groups
            .as_object()
            .unwrap()
            .values()
            .flat_map(rows)
            .map(|row| row["snapshot"].as_str().unwrap().into())
            .collect();
        let mut files = Files::default();
        files.json.insert(
            "backups.json".into(),
            json!({"vms": groups, "native": [],
                "health": {"damaged_snapshots": [], "unreadable_snapshots": []}}),
        );
        (inventory, files)
    }

    fn projection(source: Value, evidence: &MediaEvidence) -> Value {
        let mut doc = json!({"rows": [
            {"source": "a", "object": "volume", "platform": "storage", "kind": "volume",
                "status": "unknown", "latest": null, "jobs": []},
            {"source": "vm", "object": "volume", "platform": "vcenter", "kind": "vm",
                "status": "missing", "latest": null, "jobs": []},
        ], "counts": {"unknown": 1, "missing": 1}});
        append(&json!({"sources": source}), &mut doc, evidence, NOW);
        assert_eq!(doc["counts"], json!({"unknown": 1, "missing": 1}));
        assert_eq!(doc["rows"][0]["status"], "unknown");
        assert!(doc["rows"][0]["latest"].is_null());
        assert!(doc["rows"][1].get("media_recovery").is_none());
        doc["rows"][0]["media_recovery"].clone()
    }

    #[test]
    fn credits_newest_qualifying_point_in_the_exact_current_slot() {
        let (inv, files) = repository(json!({
            "lvm-current": [point("lvm-current", NOW - 500), point("lvm-current", NOW - 300)],
            "lvm-prior": [point("lvm-prior", NOW - 20)],
            "lvm-unrelated": [point("lvm-unrelated", NOW - 10)],
        }));
        let evidence = MediaEvidence::from_repository(&inv, &files, &BTreeMap::new(), true, NOW);
        let mut source = storage("a", "lvm-current");
        source["previous_slots"] = json!(["lvm-prior"]);
        let row = projection(json!([source]), &evidence);
        assert_eq!(row["status"], "available");
        assert_eq!(
            row["latest"],
            json!({"id": point("lvm-current", NOW - 300)["snapshot"], "time": NOW - 300, "kind": "media"})
        );
    }

    #[test]
    fn incomplete_repository_and_stale_or_ambiguous_source_are_unavailable() {
        let (inv, files) = repository(json!({"lvm-current": [point("lvm-current", NOW - 300)]}));
        let checks = BTreeMap::new();
        let unavailable = MediaEvidence::from_repository(&inv, &files, &checks, false, NOW);
        let source = storage("a", "lvm-current");
        let unknown = json!({"status": "unavailable", "latest": null});
        assert_eq!(projection(json!([source]), &unavailable), unknown);
        let current = MediaEvidence::from_repository(&inv, &files, &checks, true, NOW);
        let mut stale = source.clone();
        stale["valid_until"] = json!(NOW - 1);
        let mut changed_instance = source.clone();
        changed_instance["instance"] = json!("lvm:replacement");
        let mut prior = storage("b", "lvm-unrelated");
        prior["previous_slots"] = json!(["lvm-current"]);
        for sources in [
            json!([stale]),
            json!([changed_instance]),
            json!([source, source]),
            json!([source, storage("b", "lvm-current")]),
            json!([source, prior]),
        ] {
            assert_eq!(projection(sources, &current), unknown);
        }
    }

    #[test]
    fn ambiguous_snapshot_ids_cannot_outrank_an_unambiguous_older_point() {
        let older = point("lvm-current", NOW - 500);
        let duplicated = point("lvm-current", NOW - 300);
        let overlapping = point("lvm-current", NOW - 200);
        let repeated_live = point("lvm-current", NOW - 100);
        let (mut inv, mut files) = repository(json!({
            "lvm-current": [older, duplicated, duplicated, overlapping, repeated_live],
        }));
        files.json.get_mut("backups.json").unwrap()["native"] =
            json!([{"snapshot": overlapping["snapshot"]}]);
        inv.engine
            .snapshots
            .push(repeated_live["snapshot"].as_str().unwrap().into());
        let evidence = MediaEvidence::from_repository(&inv, &files, &BTreeMap::new(), true, NOW);
        let row = projection(json!([storage("a", "lvm-current")]), &evidence);
        assert_eq!(row["latest"]["id"], older["snapshot"]);
    }

    #[test]
    fn failed_or_foreign_points_do_not_supply_recovery() {
        let damaged = point("lvm-current", NOW - 600);
        let unreadable = point("lvm-current", NOW - 500);
        let failed = point("lvm-current", NOW - 400);
        let unsuccessful_run = point("lvm-current", NOW - 300);
        let mut vm = point("lvm-current", NOW - 200);
        vm["transport"] = json!("clone-download");
        vm["vmware_identity"] = json!({"identity": "some-vm"});
        let future = point("lvm-current", NOW + 1);
        let (inv, mut files) = repository(json!({
            "lvm-current": [damaged, unreadable, failed, unsuccessful_run, vm, future],
            "lvm-prior": [point("lvm-prior", NOW - 50)],
        }));
        files.json.get_mut("backups.json").unwrap()["health"] = json!({
            "damaged_snapshots": [{"snapshot": damaged["snapshot"]}],
            "unreadable_snapshots": [{"snapshot": unreadable["snapshot"]}],
        });
        files.lines.insert(
            "runs.jsonl".into(),
            vec![json!({"vms": [{"snapshot": unsuccessful_run["snapshot"], "ok": false}]})],
        );
        let checks = BTreeMap::from([(failed["snapshot"].as_str().unwrap().into(), "fail".into())]);
        let evidence = MediaEvidence::from_repository(&inv, &files, &checks, true, NOW);
        let row = projection(json!([storage("a", "lvm-current")]), &evidence);
        assert_eq!(row, json!({"status": "missing", "latest": null}));
    }

    #[test]
    fn missing_media_differs_from_incomplete_health_evidence() {
        let (inv, mut files) = repository(json!({"lvm-prior": [point("lvm-prior", NOW - 100)]}));
        let source = json!([storage("a", "lvm-current")]);
        let checks = BTreeMap::new();
        let evidence = MediaEvidence::from_repository(&inv, &files, &checks, true, NOW);
        assert_eq!(
            projection(source.clone(), &evidence),
            json!({"status": "missing", "latest": null})
        );
        files.json.get_mut("backups.json").unwrap()["health"]["unreadable_snapshots"] = json!([{}]);
        let evidence = MediaEvidence::from_repository(&inv, &files, &checks, true, NOW);
        assert_eq!(
            projection(source, &evidence),
            json!({"status": "unavailable", "latest": null})
        );
    }
}
