use super::*;
use crate::{
    model::Inventory, native_point, sources::KUBERNETES_POINT_FORMAT,
    vmware_identity::VmwareIdentity,
};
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
    pub(super) fn earliest_capture(self, t: i64) -> i64 {
        t.saturating_sub(i64::from(self.max_age_hours) * HOUR)
    }

    pub fn validate(self) -> Res<()> {
        if !(1..=8760).contains(&self.max_age_hours) || self.retention_days > 3650 {
            return Err(
                "Choose a recovery point age of 1–8,760 hours and history of 0–3,650 days.".into(),
            );
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum RecoveryScope {
    Workload,
    KubernetesProjection,
}

impl RecoveryScope {
    fn from_format(platform: &str, format: Option<&str>) -> Self {
        if platform == "export" && format == Some(KUBERNETES_POINT_FORMAT) {
            Self::KubernetesProjection
        } else {
            Self::Workload
        }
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
    #[serde(skip_serializing_if = "Option::is_none")]
    provider_check: Option<crate::sources::native::ProviderCheck>,
}

#[derive(Default)]
pub(super) struct Evidence {
    available: bool,
    vmware_dispatch: bool,
    media: media_evidence::MediaEvidence,
    points: BTreeMap<EvidenceKey, Vec<Point>>,
}

type EvidenceKey = (Identity, RecoveryScope);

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
        Self::read_with_media(inv, t, false)
    }

    fn read_with_media(inv: Option<&Inventory>, t: i64, include_media: bool) -> Self {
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
        let mut evidence = Self::from_index(inv, doc, &boot, same_repository, t);
        if include_media && evidence.available {
            evidence.media =
                media_evidence::MediaEvidence::from_repository(inv, &files, &boot, true, t);
        }
        evidence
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
        let mut candidates = BTreeMap::<String, Option<(EvidenceKey, Point)>>::new();
        let mut append = |key, id: &str, kind, time: i64, provider_check| {
            let Some((stamp, _)) = crate::engine::split_snapshot(id) else {
                return;
            };
            let Some(run_start) = crate::timefmt::parse_stamp(stamp) else {
                return;
            };
            if crate::timefmt::stamp(run_start) != stamp
                || run_start <= 0
                || run_start > t
                || !(1..=t).contains(&time)
                || (kind == "engine" && time < run_start)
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
                provider_check,
            };
            candidates
                .entry(id.to_owned())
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
                append(
                    (Identity::VMware(identity), RecoveryScope::Workload),
                    id,
                    "engine",
                    time,
                    None,
                );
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
                // A new import is not a new capture. Never reset the recovery age
                // of an old provider snapshot or export by sealing it again.
                let origin = point.workload.origin.as_ref();
                let captured = origin.map_or(time, |o| o.captured);
                let scope = RecoveryScope::from_format(
                    &point.workload.lineage.platform,
                    origin.map(|o| o.format.as_str()),
                );
                append(
                    (identity, scope),
                    &point.snapshot,
                    "native",
                    captured,
                    crate::sources::native::provider_check(&point),
                );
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
    configuration_only: bool,
    configuration_recorded: bool,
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
    fn recovery_scope(&self) -> RecoveryScope {
        RecoveryScope::from_format(
            self.source["platform"].as_str().unwrap_or_default(),
            self.object["os"].as_str(),
        )
    }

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
        self.assess_after(evidence, policy, t, 1)
    }

    fn assess_after<'a>(
        &self,
        evidence: &'a Evidence,
        policy: Policy,
        t: i64,
        from: i64,
    ) -> Assessment<'a> {
        let scope = self.recovery_scope();
        let configuration_only = scope == RecoveryScope::KubernetesProjection;
        let key = self.identity().map(|identity| (identity, scope));
        let points = key
            .as_ref()
            .and_then(|key| evidence.points.get(key))
            .map_or(&[][..], Vec::as_slice);
        let points = &points[..points.partition_point(|point| point.time >= from)];
        let latest = points.first();
        let oldest = points.last().map(|point| point.time);
        let recent = latest.is_some_and(|point| point.time >= policy.earliest_capture(t));
        let (status, reason) = if self.source["current"] != true {
            (
                Status::Unknown,
                "Refresh this source to check the workload identity.",
            )
        } else if key.is_none()
            || !(matches!(self.object["kind"].as_str(), Some("vm" | "container"))
                || matches!(self.source["platform"].as_str(), Some("export" | "cloud"))
                // A server Airgap signs in to. One that only reports has no points here.
                || (self.source["platform"] == "server" && self.object["job_type"] == "native"))
        {
            (
                Status::Unknown,
                "This workload needs a recovery source that can identify its points.",
            )
        } else if self.source["platform"] == "cloud"
            && latest.is_some_and(|p| !p.provider_current(t))
        {
            (
                Status::Unknown,
                "The provider snapshot needs a fresh check. Verify the point in Recovery.",
            )
        } else if recent {
            if configuration_only {
                (
                    Status::Unknown,
                    "A current configuration bundle is stored. Verify volume availability with the CSI provider.",
                )
            } else {
                (
                    Status::Current,
                    "A committed point meets the recovery age objective.",
                )
            }
        } else if !evidence.available {
            (
                Status::Unknown,
                "The working repository and recovery index need a fresh, complete read.",
            )
        } else if latest.is_some() {
            (
                Status::Overdue,
                if configuration_only {
                    "The latest configuration bundle exceeds the age objective."
                } else {
                    "The latest qualifying point exceeds the recovery age objective."
                },
            )
        } else {
            (
                Status::Missing,
                if configuration_only {
                    "No configuration bundle matches this workload identity."
                } else {
                    "No qualifying point matches this workload identity."
                },
            )
        };
        let retention_met = if policy.retention_days == 0
            || configuration_only
            || status == Status::Unknown
            || (self.source["platform"] == "cloud" && points.iter().any(|p| !p.provider_current(t)))
        {
            None
        } else if oldest.is_some_and(|time| t - time >= i64::from(policy.retention_days) * DAY) {
            Some(true)
        } else {
            evidence.available.then_some(false)
        };
        Assessment {
            status,
            reason,
            configuration_only,
            configuration_recorded: configuration_only
                && self.source["current"] == true
                && (recent || status == Status::Overdue),
            latest,
            oldest,
            retained_points: points.len(),
            retention_met,
        }
    }
}

impl Point {
    fn provider_current(&self, t: i64) -> bool {
        self.provider_check.is_some_and(|check| {
            check.passed && check.at >= self.time && (0..=DAY).contains(&t.saturating_sub(check.at))
        })
    }
}

fn targets(infra: &Value) -> impl Iterator<Item = Target<'_>> {
    values(&infra["sources"]).flat_map(|source| {
        values(&source["objects"])
            .filter(|object| {
                matches!(
                    object["kind"].as_str(),
                    Some(
                        "vm" | "container"
                            | "server"
                            | "volume"
                            | "database"
                            | "application"
                            | "share"
                    )
                )
            })
            .map(move |object| Target { source, object })
    })
}

pub(super) fn auto_members(
    infra: &Value,
    evidence: &Evidence,
    members: &[Member],
    t: i64,
    policy: impl Fn(&Member) -> Option<(Policy, i64)>,
) -> Vec<Member> {
    if !evidence.available {
        return Vec::new();
    }
    targets(infra)
        .filter_map(|target| {
            let member = members.iter().find(|member| target.matches(member))?;
            let (policy, created_at) = policy(member).filter(|(policy, _)| policy.automatic)?;
            let assessment = target.assess_after(evidence, policy, t, created_at);
            let registered = target.object["registered_export_captured_at"].as_i64();
            let useful_capture = registered.map_or(!assessment.configuration_only, |captured| {
                (policy.earliest_capture(t).max(created_at)..=t).contains(&captured)
            });
            (target.object["job_available"] == true
                && match target.object["job_type"].as_str() {
                    Some("native") => true,
                    Some("engine") => evidence.vmware_dispatch,
                    _ => false,
                }
                && matches!(assessment.status, Status::Missing | Status::Overdue)
                && useful_capture)
                .then(|| member.clone())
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

pub(super) fn declared_controllers(infra: &Value) -> Res<BTreeSet<(String, String)>> {
    let roles = role_settings()?;
    Ok(targets(infra)
        .filter_map(|target| {
            roles.iter().any(|role| role.matches(&target)).then_some((
                target.source["id"].as_str()?.into(),
                target.object["id"].as_str()?.into(),
            ))
        })
        .collect())
}

pub(crate) fn view(infra: &Value, jobs: &Value, inv: Option<&Inventory>, t: i64) -> Value {
    let include_media = values(&infra["sources"]).any(|s| s["platform"] == "storage");
    let evidence = Evidence::read_with_media(inv, t, include_media);
    let roles = role_settings();
    let roles_known = roles.is_ok();
    let mut doc = document(infra, jobs, &evidence, roles, t);
    let scope = match forest::read() {
        Ok(forests) => {
            let scope = forest::Scope::new(forests, infra, t);
            doc["forests"] = json!(forest_coverage(
                &scope,
                infra,
                jobs,
                &evidence,
                roles_known,
                t
            ));
            Some(scope)
        }
        Err(e) => {
            doc["forest_error"] = json!(e);
            None
        }
    };
    if let Some(rows) = doc["rows"].as_array_mut() {
        if let Some(inv) = inv.filter(|inv| !inv.b2.vms.is_empty()) {
            let batch = runner::load(IMAGE).ok().flatten();
            super::image_evidence::annotate(infra, rows, inv, batch.as_ref(), t);
        }
        for row in rows {
            let member = Member {
                source: row["source"].as_str().unwrap_or_default().into(),
                object: row["object"].as_str().unwrap_or_default().into(),
                name: row["name"].as_str().unwrap_or_default().into(),
                selection: row["selection"].as_str().unwrap_or_default().into(),
            };
            row["domain_controller"] = json!(
                row["domain_controller"] == true
                    || scope
                        .as_ref()
                        .is_some_and(|scope| scope.is_controller(&member.source, &member.object))
            );
            if let Some(assigned) = row["jobs"].as_array_mut() {
                for job in assigned {
                    if job["automatic_active"] == true
                        && (!roles_known
                            || scope.as_ref().is_none_or(|scope| {
                                !scope.permits(&member, job["id"].as_str().unwrap_or_default(), t)
                            }))
                    {
                        job["automatic_active"] = json!(false);
                    }
                }
            }
        }
    }
    if include_media {
        media_evidence::append(infra, &mut doc, &evidence.media, t);
    }
    crate::progress::inventory::append(infra, &mut doc, t);
    doc
}

fn forest_coverage(
    scope: &forest::Scope,
    infra: &Value,
    jobs: &Value,
    evidence: &Evidence,
    roles_known: bool,
    t: i64,
) -> Vec<Value> {
    let review_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let objects: BTreeMap<_, _> = targets(infra)
        .filter_map(|target| {
            Some((
                (target.source["id"].as_str()?, target.object["id"].as_str()?),
                target,
            ))
        })
        .collect();
    scope.forests().iter().map(|forest| {
        let policy = Policy {
            max_age_hours: forest.policy.max_age_hours,
            retention_days: forest.policy.retention_days,
            automatic: forest.policy.automatic,
        };
        let fresh = forest.fresh(t);
        let complete = forest.complete(t);
        let domains: Vec<_> = forest.report.iter().flat_map(|report| &report.domains).map(|domain| {
            let controllers: Vec<_> = domain.controllers.iter().map(|dc| {
                let mapped = forest::mapping(infra, forest, dc)
                    .filter(|mapping| scope.unique(mapping, &dc.guid));
                let object = mapped.as_ref().and_then(|mapping| {
                    objects.get(&(mapping.member.source.as_str(), mapping.member.object.as_str()))
                });
                let assessed = object.filter(|_| fresh)
                    .map(|object| object.assess_after(evidence, policy, t, dc.created_at));
                let mut row = assessed.as_ref().map_or_else(|| json!({
                    "status":Status::Unknown,
                    "reason": if fresh { "A unique, authorized VMware identity is unavailable." }
                        else { "Refresh Active Directory discovery." },
                }), |assessment| json!(assessment));
                row["guid"] = json!(dc.guid);
                row["name"] = json!(dc.dns_name);
                row["read_only"] = json!(dc.read_only);
                row["mapped"] = json!(mapped.is_some());
                row["powered_on"] = json!(mapped.as_ref().map(|mapping| mapping.powered_on));
                row["source_valid_until"] = object.map_or(Value::Null, |target| target.source["valid_until"].clone());
                let enrollment = forest_enrollment(
                    forest, scope, jobs, mapped.as_ref(), object, evidence, t,
                );
                row["automatic_enrollment"] = json!(if !roles_known && enrollment == "enrolled" {
                    "evidence_unknown"
                } else {
                    enrollment
                });
                row
            }).collect();
            let writable = controllers.iter().filter(|dc| dc["read_only"] == false).count();
            json!({"dns_name":domain.dns_name,"complete":domain.complete,
                "unresolved":domain.unresolved,"controllers":controllers,"writable":writable})
        }).collect();
        let controllers: Vec<_> = domains.iter().flat_map(|domain| values(&domain["controllers"])).collect();
        let compliant = controllers.iter().filter(|dc| dc["status"] == "current" && dc["retention_met"] == true).count();
        let mapped = controllers.iter().filter(|dc| dc["mapped"] == true).count();
        let gap = controllers.iter().any(|dc| matches!(dc["status"].as_str(), Some("missing" | "overdue"))
            || dc["retention_met"] == false) || domains.iter().any(|domain| domain["writable"] == 0);
        let state = if !complete || controllers.is_empty() {
            "inventory_unknown"
        } else if gap {
            "backup_gap"
        } else if evidence.available && compliant == controllers.len() {
            "compliant"
        } else {
            "evidence_unknown"
        };
        let recovery = forest::recovery_evidence(forest, t, review_deadline);
        let recovered = recovery.as_ref()
            .filter(|proof| proof["state"] == "forest_reviewed").map(|_| true);
        json!({"id":forest.policy.id,"dns_name":forest.policy.dns_name,"policy":policy,
            "job":forest.policy.job,"observed_at":forest.report.as_ref().map(|report| report.observed_at),
            "discovery_valid_until":forest.discovery_valid_until(),
            "inventory_complete":complete,"backup_compliance":state,"ad_recovery_verified":recovered,
            "ad_recovery":recovery,
            "total":controllers.len(),"mapped":mapped,"compliant":compliant,"domains":domains,
            "error":forest.error})
    }).collect()
}

fn forest_enrollment(
    forest: &forest::Forest,
    scope: &forest::Scope,
    jobs: &Value,
    mapping: Option<&forest::Mapping>,
    target: Option<&Target<'_>>,
    evidence: &Evidence,
    t: i64,
) -> &'static str {
    if !forest.policy.automatic {
        return "audit";
    }
    if !forest.complete(t) {
        return "discovery_required";
    }
    let Some((mapping, target)) = mapping.zip(target) else {
        return "mapping_required";
    };
    let Some(job_id) = forest.policy.job.as_deref() else {
        return "job_unavailable";
    };
    let mut matches = values(&jobs["jobs"]).filter(|job| job["id"] == job_id);
    let Some(job) = matches.next().filter(|job| {
        matches.next().is_none() && matches!(job["kind"].as_str(), Some("engine" | "managed"))
    }) else {
        return "job_unavailable";
    };
    if job["timer"]["enabled"] != true
        || job["timer"]["active"] != true
        || job["coverage"]["automatic"] != true
    {
        return "job_inactive";
    }
    let Some(members) = workload_members(job) else {
        return "membership_unknown";
    };
    if !members.iter().any(|row| {
        serde_json::from_value::<Member>(row.clone()).is_ok_and(|member| target.matches(&member))
    }) {
        return "outside_job";
    }
    if !scope.permits(&mapping.member, job_id, t)
        || target.object["job_available"] != true
        || !matches!(
            target.object["job_type"].as_str(),
            Some("engine" | "native")
        )
    {
        return "workload_unavailable";
    }
    if !evidence.available || (target.object["job_type"] == "engine" && !evidence.vmware_dispatch) {
        return "evidence_unknown";
    }
    "enrolled"
}

pub(crate) fn forest_alerts(workloads: &Value) -> Vec<crate::model::Alert> {
    let problem = |key, title, detail, time, level: &str| crate::model::Alert {
        key,
        title,
        detail,
        time,
        level: level.into(),
    };
    let mut alerts = Vec::new();
    if let Some(error) = workloads["forest_error"].as_str() {
        alerts.push(problem(
            "forest:settings".into(),
            "Active Directory forest settings unavailable".into(),
            error.into(),
            None,
            "warn",
        ));
    }
    for forest in values(&workloads["forests"]) {
        let Some(id) = forest["id"].as_str() else {
            continue;
        };
        let key = crate::repository::checksum(id.as_bytes());
        let name = forest["dns_name"].as_str().unwrap_or(id);
        let observed_at = forest["observed_at"].as_i64();
        if forest["inventory_complete"] != true {
            alerts.push(problem(
                format!("forest:{key}:inventory"),
                format!("{name} directory inventory incomplete"),
                "Import a current report listing domain controllers in every domain.".into(),
                observed_at,
                "warn",
            ));
        }
        if forest["backup_compliance"] == "evidence_unknown" {
            alerts.push(problem(
                format!("forest:{key}:backup-evidence"),
                format!("{name} backup compliance is unverified"),
                "Refresh the working repository index and confirm the mapped controller history."
                    .into(),
                observed_at,
                "warn",
            ));
        }
        if forest["policy"]["automatic"] == true {
            let unenrolled = values(&forest["domains"])
                .flat_map(|domain| values(&domain["controllers"]))
                .filter(|controller| controller["automatic_enrollment"] != "enrolled")
                .count();
            if unenrolled > 0 {
                alerts.push(problem(
                    format!("forest:{key}:enrollment"),
                    format!("{name} automatic enrollment needs review"),
                    format!("{unenrolled} discovered controllers are outside the current automatic job scope or have unavailable evidence."),
                    observed_at, "warn",
                ));
            }
        }
        for domain in values(&forest["domains"])
            .filter(|d| forest["inventory_complete"] == true && d["writable"] == 0)
        {
            let domain_name = domain["dns_name"].as_str().unwrap_or(name);
            let domain_key = crate::repository::checksum(domain_name.as_bytes());
            alerts.push(problem(
                format!("forest:{key}:{domain_key}:writable"),
                format!("{domain_name} has no writable controller in the recovery inventory"),
                "Verify the authoritative directory topology and the controller backup scope."
                    .into(),
                observed_at,
                "bad",
            ));
        }
        for controller in
            values(&forest["domains"]).flat_map(|domain| values(&domain["controllers"]))
        {
            let Some(guid) = controller["guid"].as_str() else {
                continue;
            };
            let Some(dns_name) = controller["name"].as_str() else {
                continue;
            };
            let status = controller["status"].as_str().unwrap_or_default();
            let history_gap = controller["retention_met"] == false;
            if status != "current" || history_gap {
                let detail = if status == "current" && history_gap {
                    "Retained recovery history does not meet the forest policy."
                } else {
                    controller["reason"]
                        .as_str()
                        .unwrap_or("Verify the controller's recovery point evidence.")
                };
                let identity = crate::repository::checksum(guid.as_bytes());
                alerts.push(problem(
                    format!("forest:{key}:{identity}"),
                    format!("{dns_name} backup coverage"),
                    detail.into(),
                    controller["latest"]["time"].as_i64().or(observed_at),
                    if matches!(status, "missing" | "overdue") || history_gap {
                        "bad"
                    } else {
                        "warn"
                    },
                ));
            }
        }
    }
    alerts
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
    let mut assignments = BTreeMap::<(&str, &str, &str, &str), Vec<(&Value, Policy)>>::new();
    for job in values(&jobs["jobs"]) {
        let policy = serde_json::from_value(job["coverage"].clone()).unwrap_or_default();
        let scope = workload_members(job);
        for member in scope.into_iter().flatten() {
            if let (Some(source), Some(object), Some(selection), Some(name)) = (
                nonempty(&member["source"]),
                nonempty(&member["object"]),
                nonempty(&member["selection"]),
                nonempty(&member["name"]),
            ) {
                assignments
                    .entry((source, object, selection, name))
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
            object["selection"].as_str().unwrap_or_default(), object["name"].as_str().unwrap_or_default(),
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
            "automatic_active":policy.automatic && job["timer"]["enabled"]==true && job["timer"]["active"]==true
                && evidence.available && source["current"] == true && object["job_available"] == true
                && match object["job_type"].as_str() { Some("native") => true, Some("engine") => evidence.vmware_dispatch, _ => false },
        })).collect();
        let mut row = json!(assessed);
        row["source"] = source["id"].clone();
        row["source_label"] = source["label"].clone();
        row["source_valid_until"] = source["valid_until"].clone();
        row["platform"] = source["platform"].clone();
        row["object"] = object["id"].clone();
        row["selection"] = object["selection"].clone();
        row["scope"] = source["instance"].clone();
        row["identity"] = object["identity"].clone();
        row["kind"] = object["kind"].clone();
        row["name"] = object["name"].clone();
        row["domain_controller"] = json!(role.is_some());
        row["policy"] = json!(policy);
        row["jobs"] = json!(row_jobs);
        row
    }).collect();
    rows.extend(all_roles.iter().enumerate().filter(|(i, _)| !seen_roles.contains(i)).map(|(_, role)| json!({
        "source":role.lineage.source, "source_label":role.lineage.source,
        "object":role.lineage.object, "name":role.name, "platform":role.lineage.platform,
        "scope":role.lineage.instance, "identity":role.lineage.identity,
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

    #[test]
    fn aging_an_export_uses_its_source_time_and_receipts_need_recent_provider_proof() {
        for platform in ["export", "cloud"] {
            let lineage = native_point::Lineage {
                source: SOURCE.into(),
                object: "app-a".into(),
                platform: platform.into(),
                instance: Some("tenant/site".into()),
                identity: "stable-app".into(),
            };
            let object = json!({"id":"app-a","identity":"stable-app","kind":"database"});
            let source =
                json!({"id":SOURCE,"current":true,"platform":platform,"instance":"tenant/site"});
            let target = Target {
                source: &source,
                object: &object,
            };
            let committed = clock() - 100;
            let sid = format!(
                "{}_{}",
                crate::timefmt::stamp(committed),
                lineage.slot().unwrap()
            );
            let mut inv = Inventory {
                generated: clock() - 1,
                ..Default::default()
            };
            inv.engine.listed = true;
            inv.engine.snapshots = vec![sid.clone()];
            let captured = committed - 2 * DAY;
            let doc = json!({"vms":{},"native":[{"snapshot":sid,"time":crate::timefmt::iso(committed),"bytes":100,
                "workload":{"name":"A","label":"production","lineage":lineage,"origin":{"captured":captured,"format":"export","kind":"database"}}}],
                "health":{"damaged_snapshots":[],"unreadable_snapshots":[]}});
            let mut index = Evidence::from_index(&inv, &doc, &BTreeMap::new(), true, clock());
            let policy = Policy {
                retention_days: 2,
                ..Policy::default()
            };
            let assessment = target.assessment(&index, policy, clock());
            assert_eq!(assessment.latest.unwrap().time, captured);
            assert!(!assessment.configuration_only);
            if platform == "export" {
                assert_eq!(assessment.status, Status::Overdue);
                assert_eq!(assessment.retention_met, Some(true));
            } else {
                assert_eq!(assessment.status, Status::Unknown);
                assert_eq!(assessment.retention_met, None);
                for (passed, at, expected) in [
                    (true, clock(), Status::Overdue),
                    (false, clock(), Status::Unknown),
                    (true, clock() - DAY - 1, Status::Unknown),
                ] {
                    index.points.values_mut().next().unwrap()[0].provider_check =
                        Some(crate::sources::native::ProviderCheck { passed, at });
                    assert_eq!(
                        target.assessment(&index, Policy::default(), clock()).status,
                        expected
                    );
                }
            }
        }
    }

    #[test]
    fn a_server_airgap_signs_in_to_is_judged_and_one_that_reports_is_not() {
        let lineage = native_point::Lineage {
            source: SOURCE.into(),
            object: "server".into(),
            platform: "server".into(),
            instance: Some("machine-1".into()),
            identity: "machine-1".into(),
        };
        let t = clock() - 100;
        let sid = format!("{}_{}", crate::timefmt::stamp(t), lineage.slot().unwrap());
        let mut inv = Inventory {
            generated: clock() - 1,
            ..Default::default()
        };
        inv.engine.listed = true;
        inv.engine.snapshots = vec![sid.clone()];
        let doc = json!({"vms":{},"native":[{"snapshot":sid,"time":crate::timefmt::iso(t),"bytes":100,
            "workload":{"name":"web01","label":"web01","lineage":lineage,"consistency":"read-while-running",
                "server":{"filesystems":[{"mount":"/","kind":"ext4","read":"live","changed":1,"vanished":0}],"changed":1,"vanished":0}}}],
            "health":{"damaged_snapshots":[],"unreadable_snapshots":[]}});
        let index = Evidence::from_index(&inv, &doc, &BTreeMap::new(), true, clock());
        let source = json!({"id":SOURCE,"current":true,"platform":"server","instance":"machine-1"});
        let judged = |object: Value| {
            let target = Target {
                source: &source,
                object: &object,
            };
            let row = target.assessment(&index, Policy::default(), clock());
            (row.status, row.retained_points)
        };
        let object = json!({"id":"server","identity":"machine-1","kind":"server"});
        assert_eq!(judged(object.clone()).0, Status::Unknown);
        let mut connected = object;
        connected["job_type"] = json!("native");
        assert_eq!(judged(connected.clone()), (Status::Current, 1));
        connected["identity"] = json!("machine-2");
        assert_eq!(judged(connected), (Status::Missing, 0));
    }

    #[test]
    fn kubernetes_projection_tracks_bundle_age_without_claiming_volume_recovery() {
        let t = clock();
        let format = "Kubernetes configuration and CSI snapshot references";
        let scope = "kubernetes/west/finance/ledger/payments";
        let identity = format!("{INSTANCE}/{BIOS}/{REUSED}");
        let selected = member("ledger", "ledger-selection", "Ledger");
        let mut infra = json!({"sources":[{"id":SOURCE,"instance":scope,"platform":"export",
            "current":true,"objects":[{"id":selected.object,"identity":identity,
                "selection":selected.selection,"name":selected.name,
                "kind":"application","os":format,"job_type":"native","job_available":true}]}]});
        let policy = Policy {
            max_age_hours: 24,
            retention_days: 7,
            automatic: true,
        };
        let jobs = json!({"jobs":[{"id":"nightly","kind":"managed","members":[selected],
            "coverage":policy}]});
        let record = |format: &str, identity: &str, captured, sealed| {
            let lineage = native_point::Lineage {
                source: SOURCE.into(),
                object: selected.object.clone(),
                platform: "export".into(),
                instance: Some(scope.into()),
                identity: identity.into(),
            };
            let id = format!(
                "{}_{}",
                crate::timefmt::stamp(sealed),
                lineage.slot().unwrap()
            );
            json!({"snapshot":id,"time":crate::timefmt::iso(sealed),"bytes":100,
                "workload":{"name":selected.name,"label":"Test","lineage":lineage,
                    "origin":{"captured":captured,"format":format,"kind":"application"}}})
        };
        let fresh = record(format, &identity, t - HOUR, t - 10);
        let stale = record(format, &identity, t - 8 * DAY, t - 20);
        let legacy = record("opaque-archive", &identity, t - 1, t - 1);
        let other = record(
            format,
            &format!("{INSTANCE}/{BIOS}/dddddddd-0000-4000-8000-dddddddddddd"),
            t - 2,
            t - 2,
        );
        for (rows, status, age, oldest, count, registered, catch_up) in [
            (
                vec![&fresh, &stale, &legacy],
                "unknown",
                Some(HOUR),
                Some(8 * DAY),
                2,
                Some(t - 5),
                false,
            ),
            (
                vec![&stale, &legacy],
                "overdue",
                Some(8 * DAY),
                Some(8 * DAY),
                1,
                Some(t - 2 * DAY),
                false,
            ),
            (
                vec![&stale, &legacy],
                "overdue",
                Some(8 * DAY),
                Some(8 * DAY),
                1,
                Some(t - HOUR),
                true,
            ),
            (vec![&other, &legacy], "missing", None, None, 0, None, false),
            (
                vec![&other, &legacy],
                "missing",
                None,
                None,
                0,
                Some(t - DAY),
                true,
            ),
        ] {
            infra["sources"][0]["objects"][0]["registered_export_captured_at"] = json!(registered);
            let mut inv = Inventory {
                generated: t - 1,
                ..Inventory::default()
            };
            inv.engine.listed = true;
            inv.engine.snapshots = rows
                .iter()
                .map(|row| row["snapshot"].as_str().unwrap().into())
                .collect();
            let index = json!({"vms":{},"native":rows,
                "health":{"damaged_snapshots":[],"unreadable_snapshots":[]}});
            let evidence = Evidence::from_index(&inv, &index, &BTreeMap::new(), true, t);
            let assessment = document(&infra, &jobs, &evidence, Ok(vec![]), t);
            let row = &assessment["rows"][0];
            assert_eq!(row["status"], status);
            assert_eq!(row["configuration_only"], true);
            assert_eq!(row["configuration_recorded"], age.is_some());
            assert_eq!(assessment["counts"][status], 1);
            assert!(row["retention_met"].is_null());
            assert_eq!(row["latest"]["time"], json!(age.map(|age| t - age)));
            assert_eq!(row["oldest"], json!(oldest.map(|age| t - age)));
            assert_eq!(row["retained_points"], count);
            assert_eq!(
                auto_members(
                    &infra,
                    &evidence,
                    std::slice::from_ref(&selected),
                    t,
                    |_| Some((policy, 1))
                ),
                if catch_up {
                    vec![selected.clone()]
                } else {
                    vec![]
                }
            );
        }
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
    fn service_jobs_do_not_assign_workload_protection_or_change_vm_points() {
        let t = clock();
        let guest = member("vm-2", "current-selection", "Guest");
        let missing = member("vm-3", "missing-selection", "Unprotected guest");
        let infra = inventory(vec![
            vm(&guest.object, BIOS, &guest.selection, &guest.name),
            vm(&missing.object, REUSED, &missing.selection, &missing.name),
        ]);
        let capture = point(
            t - HOUR,
            &guest.name,
            VmwareIdentity::new(INSTANCE, &guest.object, BIOS),
        );
        let evidence = evidence(std::slice::from_ref(&capture), BTreeMap::new());
        let jobs = json!({"jobs":[
            {"id":"vcsa-offsite","kind":"service","name":"Offsite vCenter backup","members":[guest]},
            {"id":"ha-config-sync","kind":"service","name":"Home Assistant configuration",
             "effective_members":[missing],"coverage":{"automatic":true}},
            {"id":"airgap-engine-backup","kind":"engine","members":[guest]},
            {"id":"vm-image-backup","kind":"image","members":[guest]},
            {"id":"managed","kind":"managed","members":[guest]},
            {"id":"stale","kind":"managed","members":[member("vm-2","old-selection","Guest")]}
        ]});

        let doc = document(&infra, &jobs, &evidence, Ok(vec![]), t);
        let protected = &doc["rows"][0];
        let unprotected = &doc["rows"][1];
        assert_eq!(
            protected["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|job| job["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["airgap-engine-backup", "vm-image-backup", "managed"]
        );
        assert_eq!(protected["latest"]["id"], capture["snapshot"]);
        assert_eq!(protected["status"], "current");
        assert_eq!(unprotected["jobs"], json!([]));
        assert!(unprotected["latest"].is_null());
        assert_eq!(unprotected["status"], "missing");
        assert_eq!(doc["counts"], json!({"current":1,"missing":1}));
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
            destinations: vec![],
        };
        assert!(
            auto_members(&infra, &evidence, &selected, t, |_| Some((job.coverage, 1))).is_empty()
        );
        job.coverage.automatic = true;
        assert_eq!(
            auto_members(&infra, &evidence, &selected, t, |_| Some((job.coverage, 1))),
            vec![selected[1].clone()]
        );
        assert!(
            auto_members(&infra, &Evidence::default(), &selected, t, |_| Some((
                job.coverage,
                1
            )))
            .is_empty()
        );
        infra["sources"][0]["current"] = json!(false);
        assert!(
            auto_members(&infra, &evidence, &selected, t, |_| Some((job.coverage, 1))).is_empty()
        );
    }

    #[test]
    fn missing_configured_controller_and_absent_repository_are_visible() {
        let role = || DomainController {
            name: "Expected DC".into(),
            lineage: native_point::Lineage {
                source: SOURCE.into(),
                platform: "vcenter".into(),
                object: "vm-2".into(),
                instance: Some(INSTANCE.into()),
                identity: BIOS.into(),
            },
        };
        let observed = document(
            &inventory(vec![vm("vm-2", BIOS, "original", "Expected DC")]),
            &Value::Null,
            &Evidence::default(),
            Ok(vec![role()]),
            clock(),
        );
        assert_eq!(observed["rows"].as_array().unwrap().len(), 1);
        assert_eq!(observed["rows"][0]["domain_controller"], true);
        let infra = inventory(vec![vm("vm-2", REUSED, "replacement", "Expected DC")]);
        let doc = document(
            &infra,
            &Value::Null,
            &Evidence::default(),
            Ok(vec![role()]),
            clock(),
        );
        assert_eq!(doc["counts"], json!({"not_observed":1,"unknown":1}));
        assert_eq!(doc["rows"][0]["domain_controller"], false);
        assert_eq!(doc["rows"][1]["domain_controller"], true);
        assert_eq!(doc["rows"][0]["identity"], REUSED);
        assert_eq!(doc["rows"][1]["identity"], BIOS);
        assert_eq!(doc["rows"][1]["scope"], INSTANCE);
        assert_eq!(doc["rows"][1]["identity"], observed["rows"][0]["identity"]);
    }

    #[test]
    fn forest_requires_points_after_controller_promotion_and_all_controllers() {
        let t = clock();
        let identities = [("vm-2", BIOS), ("vm-3", REUSED)];
        let infra = inventory(
            identities
                .iter()
                .enumerate()
                .map(|(index, (object, id))| {
                    let mut vm = vm(object, id, "selected", &format!("DC {index}"));
                    vm["state"] = json!("poweredOn");
                    vm
                })
                .collect(),
        );
        let windows = [
            point(
                t - 2 * DAY,
                "dc1",
                VmwareIdentity::new(INSTANCE, "vm-2", BIOS),
            ),
            point(t - HOUR, "dc1", VmwareIdentity::new(INSTANCE, "vm-2", BIOS)),
            point(
                t - HOUR,
                "dc2",
                VmwareIdentity::new(INSTANCE, "vm-3", REUSED),
            ),
        ];
        let evidence = evidence(&windows, BTreeMap::new());
        let ad_ids = [
            "00000000-0000-4000-8000-000000000001",
            "00000000-0000-4000-8000-000000000002",
        ];
        let forest = forest::Forest {
            policy: forest::Policy {
                id: "example".into(),
                dns_name: "ad.example.test".into(),
                directory_guid: INSTANCE.into(),
                sources: vec![SOURCE.into()],
                max_age_hours: 24,
                retention_days: 1,
                discovery_age_minutes: 90,
                automatic: false,
                job: None,
                recovery_plan: None,
            },
            report: Some(forest::Report {
                schema: 1,
                dns_name: "ad.example.test".into(),
                directory_guid: INSTANCE.into(),
                observed_at: t - 8,
                complete: true,
                domains: vec![forest::Domain {
                    dns_name: "ad.example.test".into(),
                    directory_guid: Some(INSTANCE.into()),
                    parent_dns_name: None,
                    complete: true,
                    unresolved: Vec::new(),
                    controllers: vec![
                        forest::Controller {
                            guid: ad_ids[0].into(),
                            dns_name: "dc1.ad.example.test".into(),
                            read_only: false,
                            created_at: t - 5 * DAY,
                            vmware_bios_uuid: Some(BIOS.into()),
                        },
                        forest::Controller {
                            guid: ad_ids[1].into(),
                            dns_name: "rodc2.ad.example.test".into(),
                            read_only: true,
                            created_at: t - 30,
                            vmware_bios_uuid: Some(REUSED.into()),
                        },
                    ],
                }],
            }),
            pins: ad_ids
                .into_iter()
                .zip(identities)
                .map(|(guid, (object, id))| {
                    (
                        guid.into(),
                        forest::Pin {
                            source: SOURCE.into(),
                            vmware: VmwareIdentity::new(INSTANCE, object, id).unwrap(),
                        },
                    )
                })
                .collect(),
            error: None,
        };
        let scope = forest::Scope::new(vec![forest], &infra, t);
        let report = forest_coverage(&scope, &infra, &Value::Null, &evidence, true, t);
        assert_eq!(report[0]["backup_compliance"], "backup_gap");
        assert_eq!(report[0]["total"], 2);
        assert_eq!(report[0]["compliant"], 1);
        assert_eq!(
            report[0]["domains"][0]["controllers"][1]["status"],
            "missing"
        );
        assert_eq!(report[0]["domains"][0]["controllers"][1]["read_only"], true);
        assert!(report[0]["ad_recovery_verified"].is_null());
        let alerts = forest_alerts(&json!({"forests":report}));
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].title, "rodc2.ad.example.test backup coverage");

        let mut automatic = scope.forests()[0].clone();
        automatic.policy.automatic = true;
        automatic.policy.job = Some("assigned-job".into());
        let scope = forest::Scope::new(vec![automatic.clone()], &infra, t);
        let mut jobs = json!({"jobs":[{
            "id":"assigned-job","kind":"engine","timer":{"enabled":true,"active":true},
            "coverage":{"automatic":true},
            "rules":[{"type":"provider"}],
            "effective_members":[{"source":SOURCE,"object":"vm-2","name":"DC 0","selection":"selected"}]
        }]});
        let check = |jobs: &Value| forest_coverage(&scope, &infra, jobs, &evidence, true, t);
        let enrolled = check(&jobs);
        let controllers = &enrolled[0]["domains"][0]["controllers"];
        assert_eq!(controllers[0]["automatic_enrollment"], "enrolled");
        assert_eq!(controllers[1]["automatic_enrollment"], "outside_job");
        let unavailable = forest_coverage(&scope, &infra, &jobs, &evidence, false, t);
        assert_eq!(
            unavailable[0]["domains"][0]["controllers"][0]["automatic_enrollment"],
            "evidence_unknown"
        );
        jobs["jobs"][0]["effective_members"] = Value::Null;
        assert_eq!(
            check(&jobs)[0]["domains"][0]["controllers"][0]["automatic_enrollment"],
            "membership_unknown"
        );
        jobs["jobs"][0]["timer"]["active"] = json!(false);
        assert_eq!(
            check(&jobs)[0]["domains"][0]["controllers"][0]["automatic_enrollment"],
            "job_inactive"
        );

        let domain = &mut automatic.report.as_mut().unwrap().domains[0];
        domain.controllers.truncate(1);
        domain.controllers[0].read_only = true;
        let scope = forest::Scope::new(vec![automatic], &infra, t);
        let report = forest_coverage(&scope, &infra, &jobs, &evidence, true, t);
        assert_eq!(report[0]["compliant"], 1);
        assert_eq!(report[0]["domains"][0]["writable"], 0);
        assert_eq!(report[0]["backup_compliance"], "backup_gap");
    }
}
