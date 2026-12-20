//! Read-only evidence for the weekly VMware image exports.
use super::{
    BTreeMap, Value,
    batch::{Batch, Point, State},
    json,
};
use crate::{
    model::{Inventory, VmAsset, VmPoint},
    serve::api::{INVENTORY_STALE_S, RPO_VM},
    timefmt,
    vmware_identity::VmwareIdentity,
};

pub(super) fn annotate(
    infra: &Value,
    rows: &mut [Value],
    inv: &Inventory,
    batch: Option<&Batch>,
    t: i64,
) {
    let mut archives = BTreeMap::<&str, Vec<&VmAsset>>::new();
    for archive in &inv.b2.vms {
        archives.entry(&archive.name).or_default().push(archive);
    }
    let observed = inv.b2.listed_at.filter(|at| (1..=t).contains(at));
    let fresh = observed.filter(|at| {
        t - at <= INVENTORY_STALE_S
            && inv.b2.listed
            && !inv.errors.iter().any(|error| error.starts_with("B2:"))
    });
    let sources: Vec<_> = values(&infra["sources"])
        .filter(|source| source["platform"] == "vcenter")
        .collect();
    for row in rows {
        if row["platform"] != "vcenter" || row["kind"] != "vm" {
            continue;
        }
        let Some(name) = row["name"]
            .as_str()
            .filter(|name| crate::validate::name_ok(name, 64))
        else {
            continue;
        };
        let Some(archives) = archives.get(name) else {
            continue;
        };
        let (reason, latest) = assessment(&sources, row, archives, batch, fresh, t);
        let mut image = json!({
            "status": if reason == "receipt_match" { "confirmed" } else { "unconfirmed" },
            "reason": reason,
            "observed_at": observed,
        });
        if let Some(point) = latest {
            image["latest"] = json!({
                "kind": "vm",
                "id": format!("{name}|{}", point.stamp),
                "time": point.time,
            });
        }
        row["image_recovery"] = image;
    }
}

fn values(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn assessment<'a>(
    sources: &[&Value],
    row: &Value,
    archives: &[&'a VmAsset],
    batch: Option<&Batch>,
    fresh: Option<i64>,
    t: i64,
) -> (&'static str, Option<&'a VmPoint>) {
    let [archive] = archives else {
        return ("ambiguous_archive", None);
    };
    let mut stamped = BTreeMap::new();
    for point in &archive.points {
        if (1..=t).contains(&point.time) && timefmt::stamp(point.time) == point.stamp {
            stamped
                .entry(point.stamp.as_str())
                .and_modify(|previous| *previous = None)
                .or_insert(Some(point));
        }
    }
    let complete = || {
        stamped.values().copied().flatten().filter(|point| {
            point.complete == Some(true)
                && point.export_status.is_none()
                && point.files > 0
                && point.bytes > 0
        })
    };
    let latest = complete().max_by_key(|point| point.time);
    let Some(listed) = fresh else {
        return ("stale_listing", latest);
    };
    if latest.is_none() {
        return if stamped.values().any(Option::is_none) {
            ("ambiguous_archive", None)
        } else {
            ("incomplete_archive", None)
        };
    }
    if let Err(reason) = current_guest(sources, row, t) {
        return (reason, latest);
    }
    let verified = batch.and_then(|batch| {
        complete()
            .filter(|point| matches_receipt(batch, row, point, listed))
            .max_by_key(|point| point.time)
    });
    match verified {
        Some(point) if t - point.time > RPO_VM => ("stale_point", Some(point)),
        Some(point) => ("receipt_match", Some(point)),
        None => ("name_only", latest),
    }
}

fn current_guest(sources: &[&Value], row: &Value, t: i64) -> Result<(), &'static str> {
    let mut matches = sources
        .iter()
        .filter(|source| source["id"] == row["source"]);
    let source = matches.next().ok_or("ambiguous_identity")?;
    if matches.next().is_some() {
        return Err("ambiguous_identity");
    }
    if source["current"] != true || source["valid_until"].as_i64().is_none_or(|at| at < t) {
        return Err("stale_source");
    }
    let mut objects = values(&source["objects"]).filter(|object| object["id"] == row["object"]);
    let object = objects.next().ok_or("ambiguous_identity")?;
    if objects.next().is_some()
        || source["primary"] != true
        || !source["membership"].is_null()
        || object["kind"] != "vm"
        || object["engine_vm"] != row["name"]
        || object["name"] != row["name"]
        || object["selection"] != row["selection"]
        || source["instance"] != row["scope"]
        || object["identity"] != row["identity"]
    {
        return Err("ambiguous_identity");
    }
    let instance = source["instance"].as_str().ok_or("ambiguous_identity")?;
    let reference = object["id"].as_str().ok_or("ambiguous_identity")?;
    let identity = object["identity"].as_str().ok_or("ambiguous_identity")?;
    if VmwareIdentity::new(instance, reference, identity).is_none()
        || object["selection"].as_str().is_none_or(|selection| {
            selection.len() != 64
                || !selection
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
    {
        return Err("ambiguous_identity");
    }
    // Another current catalog entry for this vCenter/MoRef leaves the guest ambiguous.
    let mut same_reference = sources
        .iter()
        .filter(|s| {
            s["current"] == true
                && s["instance"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case(instance))
        })
        .flat_map(|s| values(&s["objects"]))
        .filter(|o| o["id"] == reference);
    if same_reference.nth(1).is_some() {
        return Err("ambiguous_identity");
    }
    Ok(())
}

fn matches_receipt(batch: &Batch, row: &Value, point: &VmPoint, listed: i64) -> bool {
    // The runner passes the per-member attempt stamp to the exporter. Requiring
    // both the stamp and matching current selection binds this retained folder
    // without treating the folder name or the job's overall success as proof.
    let mut entries = batch.entries().filter(|entry| {
        row["name"] == entry.member.name
            && (entry.attempt == point.time
                || matches!(&entry.point, Some(Point::Vm { id, .. }) if *id == point.stamp))
    });
    let Some(entry) = entries.next() else {
        return false;
    };
    entries.next().is_none()
        && entry.state == State::Done
        && (1..=entry.attempt).contains(&batch.started)
        && entry.attempt == point.time
        && row["source"] == entry.member.source
        && row["object"] == entry.member.object
        && row["selection"] == entry.member.selection
        && matches!(&entry.point, Some(Point::Vm { id, finished })
            if *id == point.stamp && (entry.attempt..=listed).contains(finished))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{B2, ExportStatus},
        timefmt::stamp,
    };
    use serde_json::json;

    const NOW: i64 = 1_798_000_000;
    const INSTANCE: &str = "1aa00000-0000-0000-0000-000000000001";
    const GUEST: &str = "1ab00000-0000-0000-0000-000000000001";
    const SELECTION: &str = "123456789abcdef0000000000000000000000000000000000000000000000000";
    const NAME: &str = "ExampleVM";
    const CAPTURE: i64 = NOW - 120;

    fn infrastructure() -> Value {
        json!({"sources":[{"id":"primary", "platform":"vcenter", "current":true, "primary":true,
            "valid_until":NOW + 100,
            "instance":INSTANCE, "objects":[{"id":"vm-12", "kind":"vm", "name":NAME,
                "identity":GUEST, "selection":SELECTION, "engine_vm":NAME}]}]})
    }

    fn row() -> Value {
        json!({"source":"primary", "platform":"vcenter", "kind":"vm", "scope":INSTANCE,
            "object":"vm-12", "identity":GUEST, "name":NAME, "selection":SELECTION,
            "status":"missing", "latest":null, "jobs":[]})
    }

    fn point(time: i64, complete: bool) -> VmPoint {
        VmPoint {
            stamp: stamp(time),
            time,
            files: 2,
            bytes: 1000,
            complete: Some(complete),
            ..Default::default()
        }
    }

    fn inventory(points: Vec<VmPoint>) -> Inventory {
        Inventory {
            b2: B2 {
                listed: true,
                listed_at: Some(NOW - 20),
                vms: vec![VmAsset {
                    name: NAME.into(),
                    points,
                }],
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn batch(time: i64) -> Value {
        json!({"started":time - 1, "until":time + 240, "scheduled":true, "results":[{
            "member":{"source":"primary", "object":"vm-12", "name":NAME, "selection":SELECTION},
            "attempt":time, "state":"done", "missed":false, "message":"Image export finished",
            "point":{"kind":"vm", "id":stamp(time), "finished":time + 5}
        }]})
    }

    fn evidence(infra: &Value, inv: &Inventory, raw_batch: Option<Value>) -> Value {
        let batch: Option<Batch> = raw_batch.map(|v| serde_json::from_value(v).unwrap());
        let original = row();
        let mut rows = [original.clone()];
        annotate(infra, &mut rows, inv, batch.as_ref(), NOW);
        let observation = rows[0]
            .as_object_mut()
            .unwrap()
            .remove("image_recovery")
            .unwrap_or(Value::Null);
        assert_eq!(rows[0], original);
        observation
    }

    #[test]
    fn retained_receipt_wins_over_newer_name_only_or_partial_archive() {
        let inv = inventory(vec![
            point(CAPTURE + 30, true),
            point(CAPTURE + 60, false),
            point(CAPTURE, true),
        ]);
        let result = evidence(&infrastructure(), &inv, Some(batch(CAPTURE)));
        assert_eq!(result["status"], "confirmed");
        assert_eq!(result["reason"], "receipt_match");
        assert_eq!(result["observed_at"], NOW - 20);
        assert_eq!(
            result["latest"],
            json!({
                "kind":"vm", "id":format!("{NAME}|{}", stamp(CAPTURE)), "time":CAPTURE
            })
        );
    }

    #[test]
    fn name_only_and_job_success_are_unconfirmed() {
        let inv = inventory(vec![point(CAPTURE, true)]);
        let mut success = batch(CAPTURE);
        success["ok"] = json!(true);
        success["results"][0]["point"] = Value::Null;
        for receipt in [None, Some(success), Some(batch(CAPTURE + 30))] {
            let result = evidence(&infrastructure(), &inv, receipt);
            assert_eq!(result["status"], "unconfirmed");
            assert_eq!(result["reason"], "name_only");
            assert_eq!(result["latest"]["time"], CAPTURE);
        }
        let mut inv = inv;
        inv.b2.vms[0].name = format!("{NAME}Clone");
        assert!(evidence(&infrastructure(), &inv, Some(batch(CAPTURE))).is_null());
    }

    #[test]
    fn receipt_requires_exact_current_member_and_completion_stamp() {
        let inv = inventory(vec![point(CAPTURE, true)]);
        for (field, value) in [
            ("source", json!("another-source")),
            ("object", json!("vm-13")),
            ("selection", json!("e".repeat(64))),
            ("name", json!("ExampleVMClone")),
        ] {
            let mut receipt = batch(CAPTURE);
            receipt["results"][0]["member"][field] = value;
            let result = evidence(&infrastructure(), &inv, Some(receipt));
            assert_eq!(result["reason"], "name_only");
        }
        for (field, value) in [
            ("id", json!(stamp(CAPTURE - 1))),
            ("finished", json!(NOW - 1)),
            ("finished", json!(CAPTURE - 1)),
        ] {
            let mut receipt = batch(CAPTURE);
            receipt["results"][0]["point"][field] = value;
            assert_eq!(
                evidence(&infrastructure(), &inv, Some(receipt))["reason"],
                "name_only"
            );
        }
        let mut receipt = batch(CAPTURE);
        receipt["results"][0]["state"] = json!("running");
        assert_eq!(
            evidence(&infrastructure(), &inv, Some(receipt))["reason"],
            "name_only"
        );
        let mut receipt = batch(CAPTURE);
        receipt["results"][0]["point"] = json!({"kind":"engine", "id":stamp(CAPTURE)});
        assert_eq!(
            evidence(&infrastructure(), &inv, Some(receipt))["reason"],
            "name_only"
        );
        let mut receipt = batch(CAPTURE);
        let duplicate = receipt["results"][0].clone();
        receipt["results"].as_array_mut().unwrap().push(duplicate);
        assert_eq!(
            evidence(&infrastructure(), &inv, Some(receipt))["reason"],
            "name_only"
        );
    }

    #[test]
    fn stale_archive_or_listing_and_pending_transfers_are_unconfirmed() {
        let stale = NOW - RPO_VM - 1;
        let inv = inventory(vec![point(stale, true)]);
        let result = evidence(&infrastructure(), &inv, Some(batch(stale)));
        assert_eq!(result["reason"], "stale_point");
        assert_eq!(result["status"], "unconfirmed");
        assert_eq!(result["latest"]["time"], stale);

        let mut inv = inventory(vec![point(CAPTURE, true)]);
        inv.errors.push("B2: local fixture read failed".into());
        assert_eq!(
            evidence(&infrastructure(), &inv, Some(batch(CAPTURE)))["reason"],
            "stale_listing"
        );
        inv.errors.clear();
        inv.b2.listed_at = Some(NOW - INVENTORY_STALE_S - 1);
        assert_eq!(
            evidence(&infrastructure(), &inv, Some(batch(CAPTURE)))["reason"],
            "stale_listing"
        );

        let mut pending = point(CAPTURE, true);
        pending.export_status = Some(ExportStatus::Uploading);
        for observed in [point(CAPTURE, false), pending] {
            let inv = inventory(vec![observed]);
            let result = evidence(&infrastructure(), &inv, Some(batch(CAPTURE)));
            assert_eq!(result["reason"], "incomplete_archive");
            assert!(result["latest"].is_null());
        }
    }

    #[test]
    fn ambiguous_guest_and_duplicate_archive_do_not_confirm() {
        let mut infra = infrastructure();
        let mut duplicate = infra["sources"][0]["objects"][0].clone();
        duplicate["name"] = json!("OtherName");
        infra["sources"][0]["objects"]
            .as_array_mut()
            .unwrap()
            .push(duplicate);
        let inv = inventory(vec![point(CAPTURE, true)]);
        let result = evidence(&infra, &inv, Some(batch(CAPTURE)));
        assert_eq!(result["reason"], "ambiguous_identity");

        let inv = inventory(vec![point(CAPTURE, true), point(CAPTURE, true)]);
        let result = evidence(&infrastructure(), &inv, Some(batch(CAPTURE)));
        assert_eq!(result["reason"], "ambiguous_archive");
        assert!(result["latest"].is_null());
    }

    #[test]
    fn a_reused_identity_or_expired_source_cannot_receive_old_proof() {
        let inv = inventory(vec![point(CAPTURE, true)]);
        let mut expired = infrastructure();
        expired["sources"][0]["valid_until"] = json!(NOW - 1);
        assert_eq!(
            evidence(&expired, &inv, Some(batch(CAPTURE)))["reason"],
            "stale_source"
        );
        let mut alias = infrastructure();
        let mut duplicate = alias["sources"][0].clone();
        duplicate["id"] = json!("other-source");
        duplicate["primary"] = json!(false);
        alias["sources"].as_array_mut().unwrap().push(duplicate);
        assert_eq!(
            evidence(&alias, &inv, Some(batch(CAPTURE)))["reason"],
            "ambiguous_identity"
        );
        // A VM recreated under the same name and MoRef has a new selection.
        let mut infra = infrastructure();
        let instance = &mut infra["sources"][0]["objects"][0];
        let replacement = "1ab00000-0000-0000-0000-000000000002";
        let current_selection = "e".repeat(64);
        instance["identity"] = json!(replacement);
        instance["selection"] = json!(current_selection);
        let mut current = row();
        current["identity"] = json!(replacement);
        current["selection"] = json!(current_selection);
        let mut rows = [current];
        let batch = serde_json::from_value(batch(CAPTURE)).unwrap();
        annotate(&infra, &mut rows, &inv, Some(&batch), NOW);
        assert_eq!(rows[0]["image_recovery"]["reason"], "name_only");
    }
}
