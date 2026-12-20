//! Explicit annotations connect service recovery records to an observed VMware guest.
use super::*;
use crate::{
    model::Inventory,
    serve::api::{INVENTORY_STALE_S, RPO_HA, RPO_VCENTER, UnitInfo},
    vmware_identity::VmwareIdentity,
};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Service {
    Vcenter,
    HomeAssistant,
}

impl Service {
    const ALL: [Self; 2] = [Self::Vcenter, Self::HomeAssistant];

    fn job(self) -> &'static str {
        match self {
            Self::Vcenter => "vcsa-offsite",
            Self::HomeAssistant => "ha-config-sync",
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Vcenter => "vCenter appliance",
            Self::HomeAssistant => "Home Assistant configuration",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    pub source: String,
    pub object: String,
    pub selection: String,
}

pub(crate) fn explicit_target<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Selection>, D::Error> {
    Option::deserialize(deserializer)
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pin {
    source: String,
    vmware: VmwareIdentity,
}

struct Guest<'a> {
    source: &'a str,
    selection: &'a str,
    vmware: VmwareIdentity,
}

fn values(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn guests(infra: &Value) -> impl Iterator<Item = Guest<'_>> {
    values(&infra["sources"])
        .filter(|source| source["platform"] == "vcenter" && source["current"] == true)
        .flat_map(|source| {
            values(&source["objects"])
                .filter(|object| object["kind"] == "vm")
                .filter_map(move |object| {
                    Some(Guest {
                        source: source["id"].as_str().filter(|id| validate::id_ok(id))?,
                        selection: object["selection"].as_str().filter(|id| !id.is_empty())?,
                        vmware: VmwareIdentity::new(
                            source["instance"].as_str()?,
                            object["id"].as_str()?,
                            object["identity"].as_str()?,
                        )?,
                    })
                })
        })
}

fn target(infra: &Value, pin: &Pin) -> Option<Selection> {
    let mut matches = guests(infra).filter(|guest| guest.vmware == pin.vmware);
    let guest = matches.next()?;
    let sources = values(&infra["sources"])
        .filter(|source| source["id"] == pin.source)
        .count();
    let objects = guests(infra)
        .filter(|candidate| {
            candidate.source == pin.source && candidate.vmware.object == pin.vmware.object
        })
        .count();
    (matches.next().is_none() && guest.source == pin.source && sources == 1 && objects == 1).then(
        || Selection {
            source: guest.source.into(),
            object: guest.vmware.object,
            selection: guest.selection.into(),
        },
    )
}

fn pin(infra: &Value, selection: &Selection) -> Res<Pin> {
    let guest = guests(infra)
        .find(|guest| {
            guest.source == selection.source
                && guest.vmware.object == selection.object
                && guest.selection == selection.selection
        })
        .ok_or("Select a current VMware guest with a verified identity.")?;
    let pin = Pin {
        source: guest.source.into(),
        vmware: guest.vmware,
    };
    if target(infra, &pin).as_ref() != Some(selection) {
        return Err(
            "The VMware guest identity is ambiguous. Refresh inventory before linking.".into(),
        );
    }
    Ok(pin)
}

#[derive(Clone, Serialize)]
struct Point<'a> {
    kind: &'static str,
    id: &'a str,
    time: i64,
}

#[derive(Serialize)]
struct Evidence<'a> {
    point: Option<Point<'a>>,
    observed_at: Option<i64>,
    latest_success_at: Option<i64>,
    overdue: Option<bool>,
    evidence_status: &'static str,
}

fn evidence<'a>(
    service: Service,
    inv: Option<&'a Inventory>,
    units: &[UnitInfo],
    t: i64,
) -> Evidence<'a> {
    let valid = |time: i64| (1..=t).contains(&time);
    let (point, observed_at, readable) = match (service, inv) {
        (Service::Vcenter, Some(inv)) => (
            inv.b2
                .vcenter
                .iter()
                .filter(|point| {
                    point.bytes > 0
                        && valid(point.time)
                        && validate::name_ok(&point.name, 80)
                        && crate::parse::vcsa_archive(&point.name).is_some()
                })
                .max_by_key(|point| (point.time, &point.name))
                .map(|point| Point {
                    kind: "vcenter",
                    id: &point.name,
                    time: point.time,
                }),
            inv.b2.listed_at,
            inv.b2.listed && !inv.errors.iter().any(|error| error.starts_with("B2:")),
        ),
        (Service::HomeAssistant, Some(inv)) => (
            inv.ha
                .commits
                .first()
                .filter(|point| validate::rev_ok(&point.rev) && valid(point.time))
                .map(|point| Point {
                    kind: "ha",
                    id: &point.rev,
                    time: point.time,
                }),
            inv.ha.at,
            !inv.errors
                .iter()
                .any(|error| error.starts_with("HA config history:")),
        ),
        (_, None) => (None, None, false),
    };
    let observed_at = observed_at.filter(|time| valid(*time));
    let evidence_status = match observed_at {
        None => "unavailable",
        Some(_) if !readable => "unavailable",
        Some(time) if t - time > INVENTORY_STALE_S => "stale",
        Some(_) if point.is_some() => "current",
        Some(_) => "missing",
    };
    let successful_units = units
        .iter()
        .filter(|unit| unit.job == service.job() && unit.result == "success")
        .filter_map(|unit| unit.exited);
    let successful_runs = inv
        .into_iter()
        .flat_map(|inv| &inv.runs)
        .filter(|job| job.job == service.job())
        .flat_map(|job| &job.runs)
        .filter(|run| run.result == "success" && valid(run.started))
        .filter_map(|run| {
            run.duration_s
                .filter(|duration| *duration >= 0)
                .and_then(|duration| run.started.checked_add(duration))
        });
    let latest_success_at = successful_units
        .chain(successful_runs)
        .filter(|time| valid(*time))
        .max();
    // Listing freshness is independent of the backup objective. A successful
    // configuration sync can legitimately leave the same Git revision in place.
    let overdue = point.as_ref().map(|point| match service {
        Service::Vcenter => t - point.time > RPO_VCENTER,
        Service::HomeAssistant => t - latest_success_at.unwrap_or(point.time) > RPO_HA,
    });
    Evidence {
        point,
        observed_at,
        latest_success_at,
        overdue,
        evidence_status,
    }
}

fn revision(service: Service, current: Option<&Pin>) -> String {
    let value = json!([service, current]).to_string();
    ring::digest::digest(&ring::digest::SHA256, value.as_bytes())
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn change(
    catalog: &Catalog,
    service: Service,
    expected: &str,
    selection: Option<&Selection>,
    infra: &Value,
    inv: Option<&Inventory>,
    t: i64,
) -> Res<Option<Pin>> {
    let current = catalog.service_recovery.get(&service);
    if expected != revision(service, current) {
        return Err("The service recovery link changed. Refresh before editing it.".into());
    }
    selection
        .map(|selection| {
            let evidence = evidence(service, inv, &[], t);
            if evidence.evidence_status != "current" {
                return Err("Refresh the service recovery evidence before linking.".into());
            }
            pin(infra, selection)
        })
        .transpose()
}

pub(crate) fn validate_link(
    service: Service,
    expected: &str,
    selection: Option<&Selection>,
) -> Res<()> {
    edit_link(service, expected, selection, false).map(|_| ())
}

pub(crate) fn set_link(
    service: Service,
    expected: &str,
    selection: Option<&Selection>,
) -> Res<String> {
    edit_link(service, expected, selection, true)
}

fn edit_link(
    service: Service,
    expected: &str,
    selection: Option<&Selection>,
    write: bool,
) -> Res<String> {
    let _guard = write.then(lock).transpose()?;
    let mut catalog = load(Path::new(CATALOG))?;
    let t = now();
    let (infra, inv) = if selection.is_some() {
        (
            document(&catalog, &connections(&catalog)?, t),
            crate::inventory::current(),
        )
    } else {
        (Value::Null, None)
    };
    let pin = change(
        &catalog,
        service,
        expected,
        selection,
        &infra,
        inv.as_ref(),
        t,
    )?;
    if write {
        if let Some(pin) = pin {
            catalog.service_recovery.insert(service, pin);
        } else {
            catalog.service_recovery.remove(&service);
        }
        save(&catalog)?;
    }
    Ok(format!(
        "{} service recovery for {}.",
        if selection.is_some() {
            "Linked"
        } else {
            "Unlinked"
        },
        service.name()
    ))
}

fn project(
    catalog: &Catalog,
    infra: &Value,
    coverage: &mut Value,
    inv: Option<&Inventory>,
    units: &[UnitInfo],
    t: i64,
    admin: bool,
) {
    let entries: Vec<_> = Service::ALL.into_iter().map(|service| {
        let pin = catalog.service_recovery.get(&service);
        let matched = pin.and_then(|pin| target(infra, pin));
        let evidence = evidence(service, inv, units, t);
        let can_link = admin && evidence.evidence_status == "current";
        let unit = units.iter().find(|unit| unit.job == service.job());
        let entry = json!({
            "service":service, "name":service.name(), "job":service.job(),
            "revision":admin.then(|| revision(service, pin)),
            "linked":pin.is_some(), "target":matched, "can_link":can_link,
            "point":evidence.point, "observed_at":evidence.observed_at,
            "evidence_status":evidence.evidence_status, "latest_success_at":evidence.latest_success_at,
            "latest_result":unit.map(|unit| &unit.result), "overdue":evidence.overdue,
        });
        if let Some(target) = matched
            && let Some(row) = coverage["rows"].as_array_mut().into_iter().flatten().find(|row| {
                row["source"] == target.source && row["object"] == target.object
                    && row["selection"] == target.selection
            })
        {
            if !row["service_recovery"].is_array() {
                row["service_recovery"] = json!([]);
            }
            row["service_recovery"].as_array_mut().unwrap().push(entry.clone());
        }
        entry
    }).collect();
    coverage["service_recovery"] = json!({"admin":admin,"entries":entries});
}

pub(crate) fn annotate(
    infra: &Value,
    coverage: &mut Value,
    inv: &Inventory,
    units: &[UnitInfo],
    t: i64,
    admin: bool,
) {
    match load(Path::new(CATALOG)) {
        Ok(catalog) => project(&catalog, infra, coverage, Some(inv), units, t, admin),
        Err(error) => {
            coverage["service_recovery"] = json!({"admin":false,"entries":[],"error":error})
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{HaCommit, VcArchive};

    const SOURCE: &str = "20261215T020000-aaaaaa";
    const ADDITIONAL_SOURCE: &str = "20261215T020001-bbbbbb";
    const INSTANCE: &str = "aaaaaaaa-0000-4000-8000-aaaaaaaaaaaa";
    const VC_BIOS: &str = "bbbbbbbb-0000-4000-8000-bbbbbbbbbbbb";
    const HA_BIOS: &str = "cccccccc-0000-4000-8000-cccccccccccc";
    const CLONE_BIOS: &str = "dddddddd-0000-4000-8000-dddddddddddd";
    const REV: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn time() -> i64 {
        crate::timefmt::parse_stamp("20261215-020000").unwrap()
    }

    fn guests_view() -> Value {
        json!({"sources":[{"id":SOURCE,"platform":"vcenter","instance":INSTANCE,"current":true,
        "objects":[
            {"id":"vm-1","kind":"vm","identity":VC_BIOS,"selection":"vc","name":"Management appliance"},
            {"id":"vm-2","kind":"vm","identity":HA_BIOS,"selection":"ha","name":"HomeAssistant"},
            {"id":"vm-3","kind":"vm","identity":CLONE_BIOS,"selection":"clone","name":"HomeAssistantClone"}
        ]}]})
    }

    fn inventory(t: i64) -> Inventory {
        let mut inv = Inventory::default();
        inv.b2.listed = true;
        inv.b2.listed_at = Some(t - 10);
        inv.b2.vcenter = vec![VcArchive {
            name: "vcsa-8.0.3.00900-20261214-013600.tar.enc".into(),
            time: t - 86_400,
            bytes: 1024,
            ..VcArchive::default()
        }];
        inv.ha.at = Some(t - 8);
        inv.ha.commits = vec![HaCommit {
            rev: REV.into(),
            time: t - 500,
            ..HaCommit::default()
        }];
        inv
    }

    #[test]
    fn service_age_and_listing_freshness_are_independent() {
        let t = time();
        let mut inv = inventory(t);
        inv.b2.vcenter[0].time = t - RPO_VCENTER - 1;
        inv.ha.commits[0].time = t - RPO_HA - 1;
        let vc = evidence(Service::Vcenter, Some(&inv), &[], t);
        assert_eq!(vc.evidence_status, "current");
        assert_eq!(vc.overdue, Some(true));
        assert_eq!(
            evidence(Service::HomeAssistant, Some(&inv), &[], t).overdue,
            Some(true)
        );
        let sync = UnitInfo {
            job: "ha-config-sync".into(),
            result: "success".into(),
            exited: Some(t - 15),
            ..UnitInfo::default()
        };
        let ha = evidence(Service::HomeAssistant, Some(&inv), &[sync], t);
        assert_eq!(ha.overdue, Some(false));
        assert_eq!(ha.point.unwrap().time, t - RPO_HA - 1);
        inv.ha.commits.clear();
        assert_eq!(
            evidence(Service::HomeAssistant, Some(&inv), &[], t).overdue,
            None
        );
    }

    fn selection(object: &str, selection: &str) -> Selection {
        Selection {
            source: SOURCE.into(),
            object: object.into(),
            selection: selection.into(),
        }
    }

    #[test]
    fn service_recovery_keeps_its_point_and_sync_distinct_from_guest_protection() {
        let t = time();
        let inv = inventory(t);
        let infra = guests_view();
        let mut catalog = Catalog::default();
        for (service, selected) in [
            (Service::Vcenter, selection("vm-1", "vc")),
            (Service::HomeAssistant, selection("vm-2", "ha")),
        ] {
            let linked = change(
                &catalog,
                service,
                &revision(service, None),
                Some(&selected),
                &infra,
                Some(&inv),
                t,
            )
            .unwrap()
            .unwrap();
            catalog.service_recovery.insert(service, linked);
        }
        // The existing catalog write and restore formats preserve a pin and its identity.
        let catalog = serde_json::from_str(&serde_json::to_string(&catalog).unwrap()).unwrap();
        let mut coverage = json!({"counts":{"missing":3},"rows":[
            {"source":SOURCE,"object":"vm-1","selection":"vc","status":"missing","latest":null},
            {"source":SOURCE,"object":"vm-2","selection":"ha","status":"missing","latest":null},
            {"source":SOURCE,"object":"vm-3","selection":"clone","status":"missing","latest":null}
        ]});
        let unit = UnitInfo {
            job: "ha-config-sync".into(),
            result: "success".into(),
            exited: Some(t - 15),
            ..UnitInfo::default()
        };
        project(
            &catalog,
            &infra,
            &mut coverage,
            Some(&inv),
            &[unit],
            t,
            true,
        );
        let doc = &coverage["service_recovery"];
        assert_eq!(doc["admin"], true);
        assert_eq!(doc["entries"][0]["point"]["kind"], "vcenter");
        assert_eq!(
            doc["entries"][1]["point"],
            json!({"kind":"ha","id":REV,"time":t-500})
        );
        assert_eq!(doc["entries"][1]["latest_success_at"], t - 15);
        assert_eq!(doc["entries"][1]["evidence_status"], "current");
        assert_eq!(doc["entries"][1]["can_link"], true);
        assert_eq!(
            coverage["rows"][0]["service_recovery"][0]["job"],
            "vcsa-offsite"
        );
        assert_eq!(
            coverage["rows"][1]["service_recovery"][0]["job"],
            "ha-config-sync"
        );
        assert!(coverage["rows"][2]["service_recovery"].is_null());
        assert_eq!(coverage["rows"][1]["status"], "missing");
        assert!(coverage["rows"][1]["latest"].is_null());
        assert_eq!(coverage["counts"]["missing"], 3);

        let mut read_only = json!({});
        project(&catalog, &infra, &mut read_only, Some(&inv), &[], t, false);
        assert_eq!(read_only["service_recovery"]["admin"], false);
        assert!(read_only["service_recovery"]["entries"][1]["revision"].is_null());
        assert_eq!(
            read_only["service_recovery"]["entries"][1]["can_link"],
            false
        );
    }

    #[test]
    fn links_follow_a_rename_but_require_review_after_replacement_and_ambiguity() {
        let t = time();
        let mut inv = inventory(t);
        let service = Service::HomeAssistant;
        let mut infra = guests_view();
        let selected = selection("vm-2", "ha");
        let linked = pin(&infra, &selected).unwrap();
        let mut catalog = Catalog::default();
        catalog.service_recovery.insert(service, linked.clone());
        let rev = revision(service, Some(&linked));
        let guest = &mut infra["sources"][0]["objects"][1];
        guest["name"] = json!("Renamed guest");
        guest["selection"] = json!("renamed");
        assert_eq!(target(&infra, &linked), Some(selection("vm-2", "renamed")));
        assert!(
            change(
                &catalog,
                service,
                &rev,
                Some(&selected),
                &infra,
                Some(&inv),
                t
            )
            .is_err()
        );
        let mut duplicate = infra["sources"][0].clone();
        duplicate["id"] = json!(ADDITIONAL_SOURCE);
        infra["sources"].as_array_mut().unwrap().push(duplicate);
        assert!(target(&infra, &linked).is_none());
        assert!(pin(&infra, &selection("vm-2", "renamed")).is_err());
        infra["sources"].as_array_mut().unwrap().pop();
        let guest = &mut infra["sources"][0]["objects"][1];
        guest["identity"] = json!(CLONE_BIOS);
        guest["selection"] = json!("replacement");
        assert!(target(&infra, &linked).is_none());
        let relink = selection("vm-2", "replacement");
        assert!(
            change(
                &catalog,
                service,
                &revision(service, None),
                Some(&relink),
                &infra,
                Some(&inv),
                t
            )
            .is_err()
        );
        assert_eq!(
            change(&catalog, service, &rev, None, &Value::Null, None, t).unwrap(),
            None
        );
        inv.ha.at = Some(t - INVENTORY_STALE_S - 1);
        assert_eq!(
            evidence(service, Some(&inv), &[], t).evidence_status,
            "stale"
        );
        assert!(
            change(
                &catalog,
                service,
                &rev,
                Some(&relink),
                &infra,
                Some(&inv),
                t
            )
            .is_err()
        );
        inv.ha.at = Some(t);
        inv.errors.push("HA config history: read failed".into());
        assert_eq!(
            evidence(service, Some(&inv), &[], t).evidence_status,
            "unavailable"
        );
        assert!(evidence(service, Some(&inv), &[], t).point.is_some());
        assert!(
            change(
                &catalog,
                service,
                &rev,
                Some(&relink),
                &infra,
                Some(&inv),
                t
            )
            .is_err()
        );
    }

    #[test]
    fn service_recovery_requires_explicit_unlink_in_the_reviewed_action() {
        let mut request =
            json!({"op":"service-recovery","service":"home-assistant","revision":"example"});
        assert!(serde_json::from_value::<crate::jobs::Task>(request.clone()).is_err());
        request["target"] = Value::Null;
        assert!(matches!(
            serde_json::from_value::<crate::jobs::Task>(request).unwrap(),
            crate::jobs::Task::ServiceRecovery { target: None, .. }
        ));
    }
}
