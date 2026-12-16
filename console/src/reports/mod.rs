//! Historical reporting from the facts collected by the regular inventory service.
mod schedule;
mod source;
mod store;
#[cfg(test)]
mod tests;
mod view;

use crate::{act::ActResult, serve::api::Gathered};
pub(crate) use schedule::{ScheduleState, ScheduleTask};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
pub(crate) use view::{Filter, Report};

const DAY: i64 = 86_400;
const DAYS: i64 = 180;
const FRESH: i64 = 48 * 3_600;
const MAX_SESSIONS: usize = 12_000;
const MAX_CHANGES: usize = 16_000;
const MAX_SCOPE_ROWS: usize = 8_000;

type Res<T> = Result<T, String>;

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ReportSettings {
    email_notifications: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
struct Observation {
    at: i64,
    inventory_at: Option<i64>,
    workload_evidence: bool,
    job_evidence: bool,
    forest_evidence: bool,
    storage_evidence: bool,
    #[serde(default)]
    incomplete: bool,
    #[serde(default)]
    replica_evidence: bool,
    jobs: Vec<Job>,
    workloads: Vec<Workload>,
    forests: Vec<Forest>,
    repos: Vec<Repository>,
    #[serde(default)]
    replicas: Vec<Replica>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Job {
    id: String,
    name: String,
    kind: String,
    enabled: Option<bool>,
    active: Option<bool>,
    running: Option<bool>,
    next: Option<String>,
    members: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Workload {
    id: String,
    name: String,
    source: String,
    platform: String,
    status: String,
    #[serde(default)]
    configuration_only: bool,
    jobs: Vec<String>,
    #[serde(default)]
    job_ids: Vec<String>,
    automatic: bool,
    max_age_hours: Option<u64>,
    retention_days: Option<u64>,
    retention_met: Option<bool>,
    retained: Option<u64>,
    latest: Option<i64>,
    point: Option<String>,
    boot_check: Option<String>,
    controller: bool,
    #[serde(default)]
    source_valid_until: Option<i64>,
    #[serde(default)]
    provider_checked_at: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Forest {
    id: String,
    name: String,
    status: String,
    seen: Option<i64>,
    complete: bool,
    total: u64,
    mapped: u64,
    compliant: u64,
    job: Option<String>,
    max_age_hours: Option<u64>,
    retention_days: Option<u64>,
    controllers: Vec<Controller>,
    #[serde(default)]
    valid_until: Option<i64>,
    #[serde(default)]
    job_id: Option<String>,
    #[serde(default)]
    recovery: Option<DirectoryReview>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DirectoryReview {
    state: String,
    plan: String,
    domains: Vec<String>,
    checked_at: Option<i64>,
    plan_expires_at: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Controller {
    name: String,
    domain: String,
    status: String,
    latest: Option<i64>,
    mapped: bool,
    read_only: bool,
    retention_met: Option<bool>,
    boot_check: Option<String>,
    #[serde(default)]
    enrollment: Option<String>,
    #[serde(default)]
    source_valid_until: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Replica {
    id: String,
    name: String,
    origin: String,
    recovery: String,
    serving: String,
    source_valid_until: Option<i64>,
    recovery_valid_until: Option<i64>,
    point_at: Option<i64>,
    point: Option<String>,
    prepared_at: Option<i64>,
    max_age_hours: Option<u64>,
    workload: Option<String>,
    operation: Option<String>,
    interrupted: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Repository {
    id: String,
    name: String,
    kind: String,
    role: String,
    quantity: String,
    sample: Option<Capacity>,
    available: Option<bool>,
    last_copy: Option<i64>,
    copy_ok: Option<bool>,
    write_pack: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Capacity {
    at: i64,
    used: u64,
    total: Option<u64>,
    free: Option<u64>,
    reserve: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Succeeded,
    Failed,
    Partial,
    Skipped,
    Unknown,
}

impl Outcome {
    fn name(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Partial => "partial",
            Self::Skipped => "skipped",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Session {
    id: String,
    job_id: String,
    job: String,
    source: String,
    began: i64,
    duration: Option<f64>,
    outcome: Outcome,
    read: Option<u64>,
    stored: Option<u64>,
    scheduled: Option<bool>,
    members: Vec<Member>,
    members_omitted: u64,
    #[serde(default)]
    missed: Option<u64>,
    #[serde(default)]
    unconfirmed: Option<u64>,
    #[serde(default)]
    pending: Option<u64>,
}

impl Session {
    fn reported_outcome(&self) -> Outcome {
        if self.outcome == Outcome::Succeeded {
            if self.source == "engine_offsite" && self.pending != Some(0) {
                return Outcome::Unknown;
            }
            if matches!(self.source.as_str(), "engine" | "protection_job") {
                if self.members.iter().any(|row| row.outcome != "succeeded") {
                    return Outcome::Partial;
                }
                if self.members.is_empty() {
                    return Outcome::Unknown;
                }
            }
        }
        self.outcome
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Member {
    name: String,
    outcome: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Change {
    id: String,
    at: i64,
    subject: String,
    event: String,
    class: String,
    actor: Option<String>,
    outcome: Option<String>,
    subject_key: Option<String>,
    previous: Option<String>,
    current: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Definition {
    label: String,
    fingerprint: String,
    status: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct CoverageCount {
    current: u64,
    overdue: u64,
    missing: u64,
    unknown: u64,
    retention_short: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CoverageSample {
    at: i64,
    evidence: bool,
    count: CoverageCount,
}

#[derive(Serialize, Deserialize)]
struct Ledger {
    version: u32,
    first: i64,
    latest: Observation,
    coverage: BTreeMap<i64, CoverageSample>,
    capacity: BTreeMap<String, BTreeMap<i64, Capacity>>,
    sessions: BTreeMap<String, Session>,
    changes: BTreeMap<String, Change>,
    definitions: BTreeMap<String, BTreeMap<String, Definition>>,
    limits_reached: BTreeSet<String>,
}

impl Default for Ledger {
    fn default() -> Self {
        Self {
            version: 1,
            first: 0,
            latest: Observation::default(),
            coverage: BTreeMap::new(),
            capacity: BTreeMap::new(),
            sessions: BTreeMap::new(),
            changes: BTreeMap::new(),
            definitions: BTreeMap::new(),
            limits_reached: BTreeSet::new(),
        }
    }
}

/// One completed inventory pass. A reader sees either the old or the new generation.
pub(crate) fn console_audit(actions: &[ActResult]) -> Vec<Change> {
    source::console_changes(actions)
}

pub(crate) fn collect(g: &Gathered, actions: Vec<Change>) -> Res<()> {
    let store = store::Store::system();
    let _lock = store.lock()?;
    let mut ledger = store.ledger()?;
    let inputs = source::project(g, actions);
    let mut limits = ledger.limits_reached.clone();
    ledger.record(inputs, &mut limits);
    ledger.limits_reached = limits;
    store.save_ledger(&ledger)
}

pub(crate) fn archive_due(t: i64) -> Res<()> {
    let store = store::Store::system();
    let _lock = store.lock()?;
    schedule::generate(&store, t)
}

pub(crate) fn report(filter: Filter, now: i64) -> Res<Report> {
    filter.validate()?;
    let ledger = store::Store::system().ledger()?;
    Ok(Report::build(&ledger, filter, now))
}

pub(crate) fn archive(id: &str) -> Res<Option<schedule::Archive>> {
    let store = store::Store::system();
    let Some(mut archive) = store.archive(id)? else {
        return Ok(None);
    };
    if let Some(meta) = store.archive_meta(id)? {
        archive.meta = meta;
    }
    Ok(Some(archive))
}

pub(crate) fn schedule_state() -> Res<ScheduleState> {
    schedule::state(&store::Store::system(), crate::timefmt::now())
}

struct Inputs {
    observation: Observation,
    sessions: Vec<Session>,
    actions: Vec<Change>,
    definitions: BTreeMap<String, BTreeMap<String, Definition>>,
}

impl CoverageCount {
    fn observe(rows: &[Workload]) -> Self {
        let mut count = Self::default();
        for row in rows {
            match row.status.as_str() {
                "current" => count.current += 1,
                "overdue" => count.overdue += 1,
                "missing" => count.missing += 1,
                _ => count.unknown += 1,
            }
            if row.retention_met == Some(false) {
                count.retention_short += 1;
            }
        }
        count
    }
}

impl Ledger {
    fn record(&mut self, input: Inputs, limits: &mut BTreeSet<String>) {
        let Inputs {
            observation,
            sessions,
            actions,
            definitions,
        } = input;
        let t = observation.at;
        if t <= 0 || t < self.latest.at {
            return;
        }
        if self.first == 0 {
            self.first = t;
        }
        let oldest = t.div_euclid(DAY) - DAYS + 1;
        self.coverage.retain(|day, _| *day >= oldest);
        self.coverage.insert(
            t.div_euclid(DAY),
            CoverageSample {
                at: t,
                evidence: observation.workload_evidence,
                count: CoverageCount::observe(&observation.workloads),
            },
        );
        for row in &observation.repos {
            if let Some(sample) = &row.sample {
                let day = sample.at.div_euclid(DAY);
                if (oldest..=t.div_euclid(DAY)).contains(&day) {
                    let slot = self
                        .capacity
                        .entry(row.id.clone())
                        .or_default()
                        .entry(day)
                        .or_insert_with(|| sample.clone());
                    if sample.at > slot.at {
                        *slot = sample.clone();
                    }
                }
            }
        }
        self.capacity.retain(|_, series| {
            series.retain(|day, _| *day >= oldest);
            !series.is_empty()
        });
        if self.capacity.len() > 512 {
            let mut series: Vec<_> = self
                .capacity
                .iter()
                .map(|(id, samples)| (samples.last_key_value().map(|(day, _)| *day), id.clone()))
                .collect();
            series.sort_unstable();
            let remove = series.len() - 512;
            for (_, id) in series.into_iter().take(remove) {
                self.capacity.remove(&id);
            }
            limits.insert("Capacity series were capped at 512 repositories.".into());
        }
        for mut row in sessions {
            if (oldest * DAY..=t).contains(&row.began) {
                if let Some(old) = self.sessions.get(&row.id) {
                    if row.outcome == Outcome::Unknown && old.outcome != Outcome::Unknown {
                        row.outcome = old.outcome;
                    }
                    row.duration = row.duration.or(old.duration);
                    row.read = row.read.or(old.read);
                    row.stored = row.stored.or(old.stored);
                    if row.members.is_empty() {
                        row.members.clone_from(&old.members);
                        row.members_omitted = old.members_omitted;
                    }
                }
                self.sessions.insert(row.id.clone(), row);
            }
        }
        for row in actions {
            if (oldest * DAY..=t).contains(&row.at) {
                self.changes.insert(row.id.clone(), row);
            }
        }
        self.changes.retain(|_, row| row.at >= oldest * DAY);
        self.sessions.retain(|_, row| row.began >= oldest * DAY);
        let changed = self.definition_changes(t, definitions);
        self.changes
            .extend(changed.into_iter().map(|row| (row.id.clone(), row)));
        if trim_oldest(&mut self.sessions, MAX_SESSIONS, |row| row.began) {
            limits.insert("Job sessions exceeded the retained row limit.".into());
        }
        if trim_oldest(&mut self.changes, MAX_CHANGES, |row| row.at) {
            limits.insert("Changes exceeded the retained row limit.".into());
        }
        self.latest = observation;
    }

    fn definition_changes(
        &mut self,
        t: i64,
        definitions: BTreeMap<String, BTreeMap<String, Definition>>,
    ) -> Vec<Change> {
        let mut rows = Vec::new();
        for (class, next) in definitions {
            if let Some(previous) = self.definitions.insert(class.clone(), next.clone()) {
                let keys: BTreeSet<_> = previous.keys().chain(next.keys()).collect();
                for key in keys {
                    let (event, subject) = match (previous.get(key), next.get(key)) {
                        (Some(old), None) => ("removed", &old.label),
                        (None, Some(new)) => ("added", &new.label),
                        (Some(old), Some(new)) if old != new => ("changed", &new.label),
                        _ => continue,
                    };
                    rows.push(Change {
                        id: source::key(&["change", &t.to_string(), &class, key, event]),
                        at: t,
                        subject: subject.clone(),
                        event: event.into(),
                        class: class.clone(),
                        actor: None,
                        outcome: None,
                        subject_key: Some(key.clone()),
                        previous: previous.get(key).and_then(|old| old.status.clone()),
                        current: next.get(key).and_then(|new| new.status.clone()),
                    });
                }
            }
        }
        rows
    }
}

fn trim_oldest<T>(
    rows: &mut BTreeMap<String, T>,
    max: usize,
    timestamp: impl Fn(&T) -> i64,
) -> bool {
    if rows.len() <= max {
        return false;
    }
    let mut ordered: Vec<_> = rows
        .iter()
        .map(|(key, row)| (timestamp(row), key.clone()))
        .collect();
    ordered.sort_unstable();
    let count = ordered.len() - max;
    for (_, key) in ordered.into_iter().take(count) {
        rows.remove(&key);
    }
    true
}
