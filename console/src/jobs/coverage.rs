use super::*;
use crate::{model::Inventory, native_point, vmware_identity::VmwareIdentity};
use std::cmp::Reverse;

const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;
const DEFAULT_AGE: u16 = 24;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Policy {
    pub max_age_hours: u16,
    pub retention_days: u16,
    pub automatic: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            max_age_hours: DEFAULT_AGE,
            retention_days: 0,
            automatic: false,
        }
    }
}

impl Policy {
    pub fn validate(self) -> Res<()> {
        if !(1..=8760).contains(&self.max_age_hours) || self.retention_days > 3650 {
            return Err(
                "Choose a recovery point age of 1–8,760 hours and history of 0–3,650 days.".into(),
            );
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Identity {
    VMware(VmwareIdentity),
    Native {
        platform: String,
        source: String,
        instance: String,
        object: String,
        identity: String,
    },
}

impl Identity {
    fn from_lineage(lineage: &native_point::Lineage) -> Option<Self> {
        Self::native(
            &lineage.platform,
            &lineage.source,
            lineage.instance.as_deref()?,
            &lineage.object,
            &lineage.identity,
        )
    }

    fn native(
        platform: &str,
        source: &str,
        instance: &str,
        object: &str,
        identity: &str,
    ) -> Option<Self> {
        let lineage = native_point::Lineage {
            platform: platform.into(),
            source: source.into(),
            instance: Some(instance.into()),
            object: object.into(),
            identity: identity.into(),
        };
        lineage.slot().ok()?;
        if instance.trim().is_empty() {
            return None;
        }
        Some(Self::Native {
            platform: lineage.platform,
            source: lineage.source,
            instance: instance.into(),
            object: lineage.object,
            identity: lineage.identity,
        })
    }
}

#[derive(Clone, Debug, Serialize, PartialEq)]
struct Point {
    id: String,
    kind: &'static str,
    time: i64,
    boot_check: Option<String>,
}

#[derive(Default)]
pub(super) struct Evidence {
    available: bool,
    vmware_dispatch: bool,
    points: BTreeMap<Identity, Vec<Point>>,
}

fn values(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.trim().is_empty())
}

fn vmware(source: &Value, object: &Value) -> Option<VmwareIdentity> {
    VmwareIdentity::new(
        nonempty(&source["instance"])?,
        nonempty(&object["id"])?,
        nonempty(&object["identity"])?,
    )
}

fn canonical_vmware(raw: &Value) -> Option<VmwareIdentity> {
    VmwareIdentity::new(
        nonempty(&raw["instance"])?,
        nonempty(&raw["object"])?,
        nonempty(&raw["identity"])?,
    )
}

impl Evidence {
    pub(super) fn read(inv: Option<&Inventory>, t: i64) -> Self {
        let Some(inv) = inv else {
            return Self::default();
        };
        let files = crate::engine::load(Path::new(ENGINE_STATE));
        let doc = files.get("backups.json");
        let boot = crate::engine::coverage_checks(&files);
        let path = crate::repository::root().ok();
        let same_repository = path
            .as_deref()
            .and_then(Path::to_str)
            .is_some_and(|path| doc["store"]["path"] == path);
        Self::from_index(inv, doc, &boot, same_repository, t)
    }

    fn from_index(
        inv: &Inventory,
        doc: &Value,
        checks: &BTreeMap<String, String>,
        same_repository: bool,
        t: i64,
    ) -> Self {
        let mut evidence = Self::default();
        if !same_repository
            || !inv.engine.listed
            || inv.generated <= 0
            || !(0..=crate::serve::api::INVENTORY_STALE_S)
                .contains(&t.saturating_sub(inv.generated))
            || inv
                .errors
                .iter()
                .any(|e| e.starts_with("engine repository"))
        {
            return evidence;
        }

        let (Some(vms), Some(native), Some(damaged), Some(unreadable)) = (
            doc["vms"].as_object(),
            doc["native"].as_array(),
            doc["health"]["damaged_snapshots"].as_array(),
            doc["health"]["unreadable_snapshots"].as_array(),
        ) else {
            return evidence;
        };
        let rejected: BTreeSet<_> = damaged
            .iter()
            .chain(unreadable)
            .filter_map(|row| row["snapshot"].as_str())
            .collect();
        let live: BTreeSet<_> = inv.engine.snapshots.iter().map(String::as_str).collect();
        let mut indexed = rejected.clone();
        let mut candidates = BTreeMap::<String, Option<(Identity, Point)>>::new();
        let mut append = |key, id: &str, kind, time: i64| {
            let Some((stamp, _)) = crate::engine::split_snapshot(id) else {
                return;
            };
            let Some(run_start) = crate::timefmt::parse_stamp(stamp) else {
                return;
            };
            if crate::timefmt::stamp(run_start) != stamp
                || run_start <= 0
                || !(run_start..=t).contains(&time)
                || !live.contains(id)
                || rejected.contains(id)
            {
                return;
            }
            let boot_check = checks.get(id).cloned();
            if boot_check.as_deref() == Some("fail") {
                return;
            }
            let point = Point {
                id: id.into(),
                kind,
                time,
                boot_check,
            };
            candidates
                .entry(id.into())
                .and_modify(|prior| {
                    if prior
                        .as_ref()
                        .is_some_and(|(previous, capture)| previous != &key || capture != &point)
                    {
                        *prior = None;
                    }
                })
                .or_insert(Some((key, point)));
        };
        for record in vms.values().flat_map(values) {
            let Some(id) = record["snapshot"].as_str() else {
                continue;
            };
            indexed.insert(id);
            if record["logical_bytes"]
                .as_u64()
                .is_some_and(|bytes| bytes > 0)
                && let Some(identity) = canonical_vmware(&record["vmware_identity"])
                && let Some(time) = record["captured_at"].as_i64()
            {
                append(Identity::VMware(identity), id, "engine", time);
            }
        }
        for record in native {
            if let Some(id) = record["snapshot"].as_str() {
                indexed.insert(id);
            }
            if let Some(point) = crate::sources::native::decode_point(record)
                && let Some(identity) = Identity::from_lineage(&point.workload.lineage)
                && let Some(time) = crate::timefmt::parse_iso(&point.time)
            {
                append(identity, &point.snapshot, "native", time);
            }
        }
        for (key, point) in candidates.into_values().flatten() {
            evidence.points.entry(key).or_default().push(point);
        }
        for points in evidence.points.values_mut() {
            points.sort_by_key(|point| (Reverse(point.time), point.id.clone()));
        }
        evidence.available = live.is_subset(&indexed);
        evidence.vmware_dispatch = doc["vmware_identity_version"] == 1;
        evidence
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Current,
    Overdue,
    Missing,
    Unknown,
    NotObserved,
}

#[derive(Serialize)]
struct Assessment<'a> {
    status: Status,
    reason: &'static str,
    latest: Option<&'a Point>,
    oldest: Option<i64>,
    retained_points: usize,
    retention_met: Option<bool>,
}

struct Target<'a> {
    source: &'a Value,
    object: &'a Value,
}

impl Target<'_> {
    fn identity(&self) -> Option<Identity> {
        let source = self.source;
        let object = self.object;
        if source["platform"] == "vcenter" && source["primary"] == true {
            return vmware(source, object).map(Identity::VMware);
        }
        let platform = nonempty(&source["platform"])?;
        let id = nonempty(&object["id"])?;
        let identity = if platform == "docker" {
            id
        } else {
            nonempty(&object["identity"])?
        };
        Identity::native(
            platform,
            nonempty(&source["id"])?,
            nonempty(&source["instance"])?,
            id,
            identity,
        )
    }

    fn matches(&self, member: &Member) -> bool {
        self.source["id"] == member.source
            && self.object["id"] == member.object
            && self.object["selection"] == member.selection
            && self.object["name"] == member.name
            && !member.selection.is_empty()
    }

    fn assessment<'a>(&self, evidence: &'a Evidence, policy: Policy, t: i64) -> Assessment<'a> {
        let identity = self.identity();
        let points = identity
            .as_ref()
            .and_then(|identity| evidence.points.get(identity))
            .map_or(&[][..], Vec::as_slice);
        let latest = points.first();
        let oldest = points.last().map(|point| point.time);
        let (status, reason) = if self.source["current"] != true {
            (
                Status::Unknown,
                "Refresh this source to check the workload identity.",
            )
        } else if identity.is_none()
            || !matches!(self.object["kind"].as_str(), Some("vm" | "container"))
        {
            (
                Status::Unknown,
                "This workload needs a recovery source that can identify its points.",
            )
        } else if let Some(point) = latest
            && t - point.time <= i64::from(policy.max_age_hours) * HOUR
        {
            (
                Status::Current,
                "A committed point meets the recovery age objective.",
            )
        } else if !evidence.available {
            (
                Status::Unknown,
                "The working repository and recovery index need a fresh, complete read.",
            )
        } else if latest.is_some() {
            (
                Status::Overdue,
                "The latest qualifying point exceeds the recovery age objective.",
            )
        } else {
            (
                Status::Missing,
                "No qualifying point matches this workload identity.",
            )
        };
        let retention_met = if policy.retention_days == 0 || status == Status::Unknown {
            None
        } else if oldest.is_some_and(|time| t - time >= i64::from(policy.retention_days) * DAY) {
            Some(true)
        } else {
            evidence.available.then_some(false)
        };
        Assessment {
            status,
            reason,
            latest,
            oldest,
            retained_points: points.len(),
            retention_met,
        }
    }
}

fn targets(infra: &Value) -> impl Iterator<Item = Target<'_>> {
    values(&infra["sources"]).flat_map(|source| {
        values(&source["objects"])
            .filter(|object| {
                matches!(
                    object["kind"].as_str(),
                    Some("vm" | "container" | "server" | "volume")
                )
            })
            .map(move |object| Target { source, object })
    })
}

pub(super) fn auto_members(
    infra: &Value,
    evidence: &Evidence,
    job: &Job,
    members: &[Member],
    t: i64,
) -> Vec<Member> {
    if !job.coverage.automatic || !evidence.available {
        return Vec::new();
    }
    targets(infra)
        .filter(|target| {
            target.object["job_available"] == true
                && match target.object["job_type"].as_str() {
                    Some("native") => true,
                    Some("engine") => evidence.vmware_dispatch,
                    _ => false,
                }
                && matches!(
                    target.assessment(evidence, job.coverage, t).status,
                    Status::Missing | Status::Overdue
                )
        })
        .filter_map(|target| {
            members
                .iter()
                .find(|member| target.matches(member))
                .cloned()
        })
        .collect()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DomainController {
    name: String,
    lineage: native_point::Lineage,
}

fn role_settings() -> Res<Vec<DomainController>> {
    let path = crate::site::path();
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err("Cannot read workload role settings.".into()),
    };
    let doc: Value =
        serde_json::from_slice(&data).map_err(|_| "Cannot read workload role settings.")?;
    let Some(config) = doc.pointer("/console/workload_protection/domain_controllers") else {
        return Ok(Vec::new());
    };
    let roles: Vec<DomainController> = serde_json::from_value(config.clone())
        .map_err(|_| "Invalid domain controller workload mappings.")?;
    let mut identities = BTreeSet::new();
    if roles.len() > 256
        || roles.iter().any(|role| {
            role.name.trim().is_empty()
                || role.name.len() > 255
                || role.lineage.slot().is_err()
                || role.lineage.instance.as_deref().is_none_or(str::is_empty)
                || !identities.insert((
                    &role.lineage.source,
                    &role.lineage.object,
                    &role.lineage.identity,
                    &role.lineage.instance,
                ))
        })
    {
        return Err("Invalid domain controller workload mappings.".into());
    }
    Ok(roles)
}

impl DomainController {
    fn matches(&self, target: &Target<'_>) -> bool {
        let key = &self.lineage;
        target.source["id"] == key.source
            && target.source["platform"] == key.platform
            && target.source["instance"].as_str() == key.instance.as_deref()
            && target.object["id"] == key.object
            && target.object["identity"] == key.identity
    }
}

pub(crate) fn view(infra: &Value, jobs: &Value, inv: Option<&Inventory>, t: i64) -> Value {
    let evidence = Evidence::read(inv, t);
    document(infra, jobs, &evidence, role_settings(), t)
}

fn document(
    infra: &Value,
    jobs: &Value,
    evidence: &Evidence,
    roles: Res<Vec<DomainController>>,
    t: i64,
) -> Value {
    let all_roles = roles.as_deref().unwrap_or(&[]);
    let mut seen_roles = BTreeSet::new();
    let mut counts = BTreeMap::<String, usize>::new();
    let mut assignments = BTreeMap::<(&str, &str, &str), Vec<(&Value, Policy)>>::new();
    for job in values(&jobs["jobs"]) {
        let policy = serde_json::from_value(job["coverage"].clone()).unwrap_or_default();
        if job["membership_error"].is_string() {
            continue;
        }
        let scope = job["effective_members"]
            .as_array()
            .or_else(|| job["members"].as_array());
        for member in scope.into_iter().flatten() {
            if let (Some(source), Some(object), Some(selection)) = (
                nonempty(&member["source"]),
                nonempty(&member["object"]),
                nonempty(&member["selection"]),
            ) {
                assignments
                    .entry((source, object, selection))
                    .or_default()
                    .push((job, policy));
            }
        }
    }
    let mut rows: Vec<_> = targets(infra).map(|target| {
        let source = target.source;
        let object = target.object;
        let role = all_roles.iter().enumerate().find(|(_, role)| role.matches(&target));
        if let Some((index, _)) = role {
            seen_roles.insert(index);
        }
        let assigned = assignments.get(&(
            source["id"].as_str().unwrap_or_default(), object["id"].as_str().unwrap_or_default(),
            object["selection"].as_str().unwrap_or_default(),
        )).map_or(&[][..], Vec::as_slice);
        let applicable = || assigned.iter().filter(|(job, _)| {
            matches!(job["kind"].as_str(), Some("engine" | "managed"))
        });
        let policy = Policy {
            max_age_hours: applicable().map(|(_, policy)| policy.max_age_hours).min().unwrap_or(DEFAULT_AGE),
            retention_days: applicable().map(|(_, policy)| policy.retention_days).max().unwrap_or_default(),
            automatic: applicable().any(|(_, policy)| policy.automatic),
        };
        let assessed = target.assessment(evidence, policy, t);
        let row_jobs: Vec<_> = assigned.iter().map(|(job, policy)| json!({
            "id":job["id"],"name":job["name"],"policy":policy,
            "automatic_active":policy.automatic && job["timer"]["enabled"]==true && job["timer"]["active"]==true,
        })).collect();
        let mut row = json!(assessed);
        row["source"] = source["id"].clone();
        row["source_label"] = source["label"].clone();
        row["platform"] = source["platform"].clone();
        row["object"] = object["id"].clone();
        row["name"] = object["name"].clone();
        row["domain_controller"] = json!(role.is_some());
        row["policy"] = json!(policy);
        row["jobs"] = json!(row_jobs);
        row
    }).collect();
    rows.extend(all_roles.iter().enumerate().filter(|(i, _)| !seen_roles.contains(i)).map(|(_, role)| json!({
        "source":role.lineage.source, "source_label":role.lineage.source,
        "object":role.lineage.object, "name":role.name, "platform":role.lineage.platform,
        "domain_controller":true, "status":Status::NotObserved, "jobs":[],
        "reason":"The configured domain controller identity is absent from the inventory.",
        "policy":Policy::default(),
    })));
    for row in &rows {
        *counts
            .entry(row["status"].as_str().unwrap_or_default().into())
            .or_default() += 1;
    }
    json!({"rows":rows,"counts":counts,"repository_available":evidence.available,
        "source_error":infra["error"],"jobs_error":jobs["error"],"roles_error":roles.err()})
}

#[cfg(test)]
mod tests {
    use super::*;

    const INSTANCE: &str = "aaaaaaaa-0000-4000-8000-aaaaaaaaaaaa";
    const BIOS: &str = "bbbbbbbb-0000-4000-8000-bbbbbbbbbbbb";
    const REUSED: &str = "cccccccc-0000-4000-8000-cccccccccccc";
    const SOURCE: &str = "20261215T020000-aaaaaa";

    fn clock() -> i64 {
        crate::timefmt::parse_stamp("20261215-020000").unwrap()
    }

    fn vm(id: &str, identity: &str, selection: &str, name: &str) -> Value {
        json!({"id":id,"name":name,"identity":identity,"selection":selection,
            "kind":"vm","job_type":"engine","job_available":true})
    }

    fn inventory(objects: Vec<Value>) -> Value {
        json!({"sources":[{"id":SOURCE,"instance":INSTANCE,"platform":"vcenter",
            "primary":true,"current":true,"label":"Example","objects":objects}]})
    }

    fn point(t: i64, name: &str, identity: Option<VmwareIdentity>) -> Value {
        json!({"snapshot":format!("{}_{name}", crate::timefmt::stamp(t)), "logical_bytes":4096,
            "vmware_identity":identity,"captured_at":t})
    }

    fn evidence(rows: &[Value], checks: BTreeMap<String, String>) -> Evidence {
        let mut inv = Inventory {
            generated: clock() - 20,
            ..Inventory::default()
        };
        inv.engine.listed = true;
        inv.engine.snapshots = rows
            .iter()
            .map(|row| row["snapshot"].as_str().unwrap().to_owned())
            .collect();
        let doc = json!({"vmware_identity_version":1,"vms":{"old name":rows},
            "native":[], "health":{"damaged_snapshots":[],"unreadable_snapshots":[]}});
        Evidence::from_index(&inv, &doc, &checks, true, clock())
    }

    fn member(id: &str, selection: &str, name: &str) -> Member {
        Member {
            source: SOURCE.into(),
            object: id.into(),
            selection: selection.into(),
            name: name.into(),
        }
    }

    #[test]
    fn identity_capture_age_and_retention_survive_rename_but_not_name_reuse() {
        let t = clock();
        let lineage = VmwareIdentity::new(INSTANCE, "vm-2", BIOS).unwrap();
        let matching = point(t - HOUR, "before-rename", Some(lineage.clone()));
        let old = point(t - 20 * DAY, "before-rename", Some(lineage));
        let same_name = point(t - 5, "Reused-name", None);
        let evidence = evidence(&[matching, old, same_name], BTreeMap::new());
        let infra = inventory(vec![
            vm("vm-2", BIOS, "renamed", "Renamed"),
            vm("vm-8", REUSED, "reused", "Reused-name"),
        ]);
        let jobs = json!({"jobs":[{"id":"nightly","kind":"managed","name":"Nightly",
            "members":[member("vm-8","reused","Reused-name")],
            "effective_members":[member("vm-2","renamed","Renamed")],
            "coverage":{"max_age_hours":1,"retention_days":21,"automatic":false}}]});
        let role = DomainController {
            name: "Renamed".into(),
            lineage: native_point::Lineage {
                source: SOURCE.into(),
                platform: "vcenter".into(),
                object: "vm-2".into(),
                instance: Some(INSTANCE.into()),
                identity: BIOS.into(),
            },
        };
        let doc = document(&infra, &jobs, &evidence, Ok(vec![role]), t);
        assert_eq!(doc["rows"][0]["status"], "current");
        assert_eq!(doc["rows"][0]["latest"]["time"], t - HOUR);
        assert_eq!(doc["rows"][0]["oldest"], t - 20 * DAY);
        assert_eq!(doc["rows"][0]["retained_points"], 2);
        assert_eq!(doc["rows"][0]["retention_met"], false);
        assert_eq!(doc["rows"][0]["domain_controller"], true);
        assert_eq!(doc["rows"][0]["jobs"][0]["id"], "nightly");
        assert_eq!(doc["rows"][1]["status"], "missing");
        assert_eq!(doc["rows"][1]["jobs"], json!([]));
        assert_eq!(
            document(&infra, &jobs, &evidence, Ok(vec![]), t + 1)["rows"][0]["status"],
            "overdue"
        );
    }

    #[test]
    fn no_automatic_dispatch_for_audit_stale_repositories_members_or_current_points() {
        let t = clock();
        let lineage = VmwareIdentity::new(INSTANCE, "vm-4", BIOS).unwrap();
        let committed = point(t - 1, "Present", Some(lineage));
        let failed = point(t - 2, "Failed", VmwareIdentity::new(INSTANCE, "vm-7", BIOS));
        let checks = BTreeMap::from([(
            failed["snapshot"].as_str().unwrap().to_string(),
            "fail".into(),
        )]);
        let evidence = evidence(&[committed, failed], checks);
        let mut infra = inventory(vec![
            vm("vm-4", BIOS, "good", "Present"),
            vm("vm-7", BIOS, "failed", "Failed"),
            vm("vm-9", REUSED, "new", "Replacement"),
        ]);
        let selected = vec![
            member("vm-4", "good", "Present"),
            member("vm-7", "failed", "Failed"),
            member("vm-9", "old", "Replacement"),
        ];
        let mut job = Job {
            name: "Example".into(),
            members: selected.clone(),
            rules: vec![],
            options: Default::default(),
            window_minutes: 60,
            coverage: Policy::default(),
        };
        assert!(auto_members(&infra, &evidence, &job, &selected, t).is_empty());
        job.coverage.automatic = true;
        assert_eq!(
            auto_members(&infra, &evidence, &job, &selected, t),
            vec![selected[1].clone()]
        );
        assert!(auto_members(&infra, &Evidence::default(), &job, &selected, t).is_empty());
        infra["sources"][0]["current"] = json!(false);
        assert!(auto_members(&infra, &evidence, &job, &selected, t).is_empty());
    }

    #[test]
    fn missing_configured_controller_and_absent_repository_are_visible() {
        let role = DomainController {
            name: "Expected DC".into(),
            lineage: native_point::Lineage {
                source: SOURCE.into(),
                platform: "vcenter".into(),
                object: "vm-2".into(),
                instance: Some(INSTANCE.into()),
                identity: BIOS.into(),
            },
        };
        let infra = inventory(vec![vm("vm-2", REUSED, "replacement", "Expected DC")]);
        let doc = document(
            &infra,
            &Value::Null,
            &Evidence::default(),
            Ok(vec![role]),
            clock(),
        );
        assert_eq!(doc["counts"], json!({"not_observed":1,"unknown":1}));
        assert_eq!(doc["rows"][0]["domain_controller"], false);
        assert_eq!(doc["rows"][1]["domain_controller"], true);
    }
}
