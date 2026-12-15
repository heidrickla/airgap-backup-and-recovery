//! A forest report is imported by the backup server administrator. The collector
//! identifies AD computer objects independently of their VMware associations.
use super::*;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

mod recovery;
pub(super) use recovery::evidence as recovery_evidence;

const MAX_REPORT: u64 = 2 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Policy {
    pub id: String,
    pub dns_name: String,
    pub directory_guid: String,
    pub sources: Vec<String>,
    pub max_age_hours: u16,
    pub retention_days: u16,
    pub discovery_age_minutes: u16,
    #[serde(default)]
    pub automatic: bool,
    pub job: Option<String>,
    pub recovery_plan: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Report {
    pub schema: u32,
    pub dns_name: String,
    pub directory_guid: String,
    pub observed_at: i64,
    pub complete: bool,
    pub domains: Vec<Domain>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Domain {
    pub dns_name: String,
    pub directory_guid: Option<String>,
    pub parent_dns_name: Option<String>,
    pub complete: bool,
    pub controllers: Vec<Controller>,
    #[serde(default)]
    pub unresolved: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Controller {
    pub guid: String,
    pub dns_name: String,
    pub read_only: bool,
    pub created_at: i64,
    pub vmware_bios_uuid: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pin {
    pub source: String,
    pub vmware: crate::vmware_identity::VmwareIdentity,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Cache {
    report: Report,
    pins: BTreeMap<String, Pin>,
}

#[cfg_attr(test, derive(Clone))]
pub(crate) struct Forest {
    pub policy: Policy,
    pub report: Option<Report>,
    pub pins: BTreeMap<String, Pin>,
    pub error: Option<String>,
}

impl Forest {
    pub fn fresh(&self, t: i64) -> bool {
        self.report.as_ref().is_some_and(|report| {
            (0..=i64::from(self.policy.discovery_age_minutes) * 60)
                .contains(&t.saturating_sub(report.observed_at))
        })
    }

    pub fn complete(&self, t: i64) -> bool {
        self.fresh(t)
            && self.report.as_ref().is_some_and(|report| {
                report.complete
                    && report
                        .domains
                        .iter()
                        .all(|domain| domain.directory_guid.is_some())
            })
    }

    pub fn discovery_valid_until(&self) -> Option<i64> {
        self.report.as_ref().map(|report| {
            report
                .observed_at
                .saturating_add(i64::from(self.policy.discovery_age_minutes) * 60)
        })
    }
}

fn guid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()
            }
        })
        && !value.bytes().all(|byte| matches!(byte, b'0' | b'-'))
        && !value.bytes().all(|byte| matches!(byte, b'f' | b'-'))
}

fn dns(value: &str) -> bool {
    value.len() <= 253
        && value.contains('.')
        && value.split('.').all(|part| {
            !part.is_empty()
                && part.len() <= 63
                && !part.starts_with('-')
                && !part.ends_with('-')
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        })
}

fn settings() -> Res<Vec<Policy>> {
    let data = match fs::read(crate::site::path()) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err("Cannot read forest settings.".into()),
    };
    let document: Value = serde_json::from_slice(&data).map_err(|_| "Invalid forest settings.")?;
    let Some(raw) = document.pointer("/console/ad_forests") else {
        return Ok(Vec::new());
    };
    let policies: Vec<Policy> =
        serde_json::from_value(raw.clone()).map_err(|_| "Invalid forest settings.")?;
    let mut ids = BTreeSet::new();
    let mut guids = BTreeSet::new();
    let mut names = BTreeSet::new();
    if policies.len() > 64
        || policies.iter().any(|policy| {
            !crate::validate::name_ok(&policy.id, 48)
                || !ids.insert(&policy.id)
                || !guids.insert(&policy.directory_guid)
                || !names.insert(&policy.dns_name)
                || !dns(&policy.dns_name)
                || !guid(&policy.directory_guid)
                || policy.sources.len() > 32
                || policy.sources.iter().any(|id| !crate::validate::id_ok(id))
                || !(1..=8760).contains(&policy.max_age_hours)
                || !(1..=3650).contains(&policy.retention_days)
                || !(5..=2880).contains(&policy.discovery_age_minutes)
                || (policy.automatic && (policy.job.is_none() || policy.sources.is_empty()))
                || policy
                    .recovery_plan
                    .as_ref()
                    .is_some_and(|id| !crate::validate::name_ok(id, 64))
                || policy
                    .job
                    .as_ref()
                    .is_some_and(|job| job != ENGINE && !timers::is_job_id(job))
        })
    {
        return Err("Invalid or duplicate forest policy.".into());
    }
    Ok(policies)
}

fn path(policy: &Policy) -> String {
    format!("{STATE_DIR}/forest-{}.json", policy.id)
}

fn parse_report(read: impl Read, policy: &Policy, t: i64) -> Res<Report> {
    let mut contents = Vec::new();
    read.take(MAX_REPORT + 1)
        .read_to_end(&mut contents)
        .map_err(|_| "Cannot read discovery report.")?;
    if contents.len() as u64 > MAX_REPORT {
        return Err("The discovery report exceeds 2 MiB.".into());
    }
    let contents = contents
        .strip_prefix(&[0xef, 0xbb, 0xbf])
        .unwrap_or(&contents);
    let report: Report =
        serde_json::from_slice(contents).map_err(|_| "Invalid forest discovery report.")?;
    validate_report(&report, policy, t)?;
    Ok(report)
}

fn validate_report(report: &Report, policy: &Policy, t: i64) -> Res<()> {
    let mut names = BTreeSet::new();
    let mut controllers = BTreeSet::new();
    let mut hosts = BTreeSet::new();
    let mut domain_guids = BTreeSet::new();
    if report.schema != 1
        || report.dns_name != policy.dns_name
        || report.directory_guid != policy.directory_guid
        || !(1..=t).contains(&report.observed_at)
        || report.domains.len() > 128
        || !report
            .domains
            .iter()
            .any(|domain| domain.dns_name == report.dns_name)
        || report.domains.iter().any(|domain| {
            !dns(&domain.dns_name)
                || !names.insert(domain.dns_name.as_str())
                || domain.directory_guid.as_deref().is_some_and(|guid_value| {
                    !guid(guid_value)
                        || !domain_guids.insert(guid_value)
                        || (domain.dns_name == report.dns_name
                            && guid_value != report.directory_guid)
                })
                || domain.parent_dns_name.as_deref().is_some_and(|parent| {
                    !dns(parent) || parent == domain.dns_name || domain.dns_name == report.dns_name
                })
                || (report.complete && !domain.complete)
                || (domain.complete
                    && (domain.controllers.is_empty() || !domain.unresolved.is_empty()))
                || domain.unresolved.len() > 2048
                || domain.unresolved.iter().any(|hostname| !dns(hostname))
                || domain.controllers.iter().any(|dc| {
                    !guid(&dc.guid)
                        || !controllers.insert(&dc.guid)
                        || !hosts.insert(&dc.dns_name)
                        || !dc
                            .dns_name
                            .strip_suffix(&domain.dns_name)
                            .is_some_and(|prefix| prefix.ends_with('.'))
                        || !dns(&dc.dns_name)
                        || !(1..=report.observed_at).contains(&dc.created_at)
                        || dc
                            .vmware_bios_uuid
                            .as_deref()
                            .is_some_and(|uuid| !guid(uuid))
                })
        })
        || controllers.len() > 2048
        || report.domains.iter().any(|domain| {
            domain
                .parent_dns_name
                .as_deref()
                .is_some_and(|parent| !names.contains(parent))
        })
        || !acyclic(&report.domains)
    {
        return Err(
            "The discovery report has inconsistent forest, domain or controller identities.".into(),
        );
    }
    Ok(())
}

fn acyclic(domains: &[Domain]) -> bool {
    let parents: BTreeMap<_, _> = domains
        .iter()
        .map(|domain| (domain.dns_name.as_str(), domain.parent_dns_name.as_deref()))
        .collect();
    parents.keys().all(|&name| {
        let mut current = Some(name);
        for _ in 0..parents.len() {
            current = current.and_then(|name| parents.get(name).copied().flatten());
        }
        current.is_none()
    })
}

fn cached(policy: &Policy, t: i64) -> Res<Option<Cache>> {
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path(policy))
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("The forest report could not be opened.".into()),
    };
    let meta = file
        .metadata()
        .map_err(|_| "The forest report could not be checked.")?;
    if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
        return Err("The forest report must be an administrator-owned file.".into());
    }
    if meta.len() > 2 * MAX_REPORT {
        return Err("The installed forest report exceeds its size limit.".into());
    }
    let cache: Cache = serde_json::from_reader(file.take(2 * MAX_REPORT + 1))
        .map_err(|_| "Invalid installed forest report.")?;
    validate_report(&cache.report, policy, t)?;
    Ok(Some(cache))
}

pub(crate) fn read() -> Res<Vec<Forest>> {
    let t = now();
    settings().map(|policies| {
        policies
            .into_iter()
            .map(|policy| match cached(&policy, t) {
                Ok(Some(cache)) => Forest {
                    policy,
                    report: Some(cache.report),
                    pins: cache.pins,
                    error: None,
                },
                Ok(None) => Forest {
                    policy,
                    report: None,
                    pins: BTreeMap::new(),
                    error: None,
                },
                Err(error) => Forest {
                    policy,
                    report: None,
                    pins: BTreeMap::new(),
                    error: Some(error),
                },
            })
            .collect()
    })
}

pub(crate) fn import(id: &str) -> ExitCode {
    exit((|| {
        if unsafe { libc::geteuid() } != 0 {
            return Err("Forest import requires the backup server administrator.".into());
        }
        let policy = settings()?
            .into_iter()
            .find(|policy| policy.id == id)
            .ok_or("Unknown forest policy.")?;
        let t = now();
        let report = parse_report(std::io::stdin().lock(), &policy, t)?;
        let _guard = lock()?;
        let mut pins = if let Some(previous) = cached(&policy, t)? {
            if previous.report != report && report.observed_at <= previous.report.observed_at {
                return Err("A newer forest discovery report is already installed.".into());
            }
            previous.pins
        } else {
            BTreeMap::new()
        };
        let inventory = access::Snapshot::read()
            .map(|snapshot| snapshot.coverage_inventory())
            .unwrap_or_default();
        for dc in report.domains.iter().flat_map(|domain| &domain.controllers) {
            if let Some(mapped) = observed_mapping(&inventory, &policy, dc) {
                pins.entry(dc.guid.clone()).or_insert(mapped.pin);
            }
        }
        let data = serde_json::to_vec(&Cache { report, pins }).map_err(|e| e.to_string())?;
        if data.len() as u64 > 2 * MAX_REPORT {
            return Err("The installed forest report exceeds its size limit.".into());
        }
        sys::write_atomic(&path(&policy), &data, 0o640, sys::gid_of(GROUP))
    })())
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Mapping {
    pub member: Member,
    pub powered_on: bool,
    pub pin: Pin,
}

pub(crate) fn mapping(infra: &Value, forest: &Forest, dc: &Controller) -> Option<Mapping> {
    let observed = observed_mapping(infra, &forest.policy, dc)?;
    (forest.pins.get(&dc.guid) == Some(&observed.pin)).then_some(observed)
}

fn observed_mapping(infra: &Value, policy: &Policy, dc: &Controller) -> Option<Mapping> {
    let uuid = dc.vmware_bios_uuid.as_deref()?;
    let mut found = infra["sources"]
        .as_array()?
        .iter()
        .filter(|source| {
            source["platform"] == "vcenter"
                && source["current"] == true
                && policy.sources.iter().any(|id| source["id"] == *id)
        })
        .flat_map(|source| {
            source["objects"]
                .as_array()
                .into_iter()
                .flatten()
                .map(move |object| (source, object))
        })
        .filter_map(|(source, object)| {
            if object["kind"] != "vm" || object["identity"].as_str()?.to_ascii_lowercase() != uuid {
                return None;
            }
            let id = object["id"].as_str()?;
            let vmware = crate::vmware_identity::VmwareIdentity::new(
                source["instance"].as_str()?,
                id,
                uuid,
            )?;
            let source_id = source["id"].as_str()?;
            Some(Mapping {
                member: Member {
                    source: source_id.into(),
                    object: id.into(),
                    selection: object["selection"].as_str().unwrap_or_default().into(),
                    name: object["name"].as_str()?.into(),
                },
                powered_on: object["state"] == "poweredOn",
                pin: Pin {
                    source: source_id.into(),
                    vmware,
                },
            })
        });
    let resolved = found.next()?;
    found.next().is_none().then_some(resolved)
}

pub(super) struct Scope {
    forests: Vec<Forest>,
    controllers: BTreeMap<(String, String), Vec<(String, Mapping)>>,
    unresolved_sources: BTreeSet<String>,
}

#[cfg(test)]
mod tests;

impl Scope {
    pub(super) fn new(forests: Vec<Forest>, infra: &Value, t: i64) -> Self {
        let mut scope = Self {
            forests,
            controllers: BTreeMap::new(),
            unresolved_sources: BTreeSet::new(),
        };
        for forest in &scope.forests {
            if !forest.complete(t) {
                scope
                    .unresolved_sources
                    .extend(forest.policy.sources.iter().cloned());
            }
            if let Some(report) = &forest.report {
                for dc in report.domains.iter().flat_map(|domain| &domain.controllers) {
                    if let Some(mapped) = mapping(infra, forest, dc) {
                        scope
                            .controllers
                            .entry((mapped.member.source.clone(), mapped.member.object.clone()))
                            .or_default()
                            .push((dc.guid.clone(), mapped));
                    } else {
                        scope
                            .unresolved_sources
                            .extend(forest.policy.sources.iter().cloned());
                    }
                }
            }
        }
        scope
    }

    pub(super) fn forests(&self) -> &[Forest] {
        &self.forests
    }

    pub(super) fn unique(&self, mapped: &Mapping, guid: &str) -> bool {
        self.controllers
            .get(&(mapped.member.source.clone(), mapped.member.object.clone()))
            .is_some_and(|owners| owners.len() == 1 && owners[0].0 == guid)
    }

    pub(super) fn requires_probe(&self, member: &Member) -> bool {
        self.is_controller(&member.source, &member.object)
    }

    pub(super) fn is_controller(&self, source: &str, object: &str) -> bool {
        self.controllers
            .contains_key(&(source.into(), object.into()))
    }

    pub(super) fn permits(&self, member: &Member, job: &str, t: i64) -> bool {
        let Some(owners) = self
            .controllers
            .get(&(member.source.clone(), member.object.clone()))
        else {
            return !self.unresolved_sources.contains(&member.source);
        };
        let [(guid, mapped)] = owners.as_slice() else {
            return false;
        };
        mapped.powered_on
            && mapped.member == *member
            && self.forests.iter().any(|forest| {
                forest.complete(t)
                    && forest.policy.automatic
                    && forest.policy.job.as_deref() == Some(job)
                    && forest.report.as_ref().is_some_and(|report| {
                        report
                            .domains
                            .iter()
                            .flat_map(|domain| &domain.controllers)
                            .any(|dc| dc.guid == *guid)
                    })
            })
    }

    pub(super) fn objectives(&self, member: &Member) -> Option<(u16, i64)> {
        let owners = self
            .controllers
            .get(&(member.source.clone(), member.object.clone()))?;
        let [(guid, _)] = owners.as_slice() else {
            return None;
        };
        self.forests.iter().find_map(|forest| {
            let report = forest.report.as_ref()?;
            let dc = report
                .domains
                .iter()
                .flat_map(|domain| &domain.controllers)
                .find(|dc| dc.guid == *guid)?;
            Some((forest.policy.max_age_hours, dc.created_at))
        })
    }
}
