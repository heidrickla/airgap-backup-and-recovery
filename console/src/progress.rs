//! Live backup status from the system manager and the restricted remote reporter.

pub(crate) mod inventory;

use crate::act::ActResult;
use crate::model::{JobRuns, Run};
use crate::serve::api::UnitInfo;
use crate::timefmt::now;
use crate::workstation_ops::{self, valid_run};
use crate::workstation_progress::{JOURNAL_PREFIX, Phase as WorkPhase, Progress};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, fchown};
use std::path::Path;
use std::process::ExitCode;

pub const EXTRA_JOBS: &[&str] = &[
    "airgap-engine-tree-backup",
    "gitea-backup",
    "gitea-backup-offsite",
    "openbao-store-backup",
    "ucm-backup-offsite",
];

const JOBS: &[(&str, &str)] = &[
    ("airgap-engine-backup", "VM engine backup"),
    ("airgap-engine-offsite", "Engine offsite copy"),
    ("airgap-engine-tree-backup", "Workstation tree backup"),
    ("git-mirror-backup", "GitHub mirrors"),
    ("vm-image-backup", "VM image export"),
    ("vcsa-offsite", "vCenter offsite backup"),
    ("ucm-backup-pull", "Certificate Manager backup"),
    ("ha-config-sync", "Home Assistant configuration"),
    ("gitea-backup", "Forge backup"),
    ("gitea-backup-offsite", "Forge offsite copy"),
    ("openbao-store-backup", "Vault store backup"),
    ("ucm-backup-offsite", "Certificate Manager offsite copy"),
];

const MAX_REPORT: u64 = 4096;
// Linux O_NOFOLLOW | O_NONBLOCK, so a source cannot redirect or stall the overview.
const REPORT_OPEN_FLAGS: i32 = 0o404000;
const FRESH_S: i64 = 120;
const ETA_FRESH_SECONDS: u64 = 45;
const HISTORY_S: i64 = 30 * 86_400;
const MAX_POINTS: usize = 12;
const COMMIT_PREFIX: &str = "tree backup committed: ";
const REQUEST_RECEIPT_PREFIX: &str = "tree backup receipt: ";
const ROLLUP_PREFIX: &str = "tree rollup verified: ";
const PACK_MARGIN: u64 = 7 * 86_400;
const WORKSTATION_BACKUP_SERVICE: &str = "airgap-engine-tree-backup.service";
const MAX_REQUEST_RECEIPTS: usize = 4;

fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RequestReceipt {
    pub request: String,
    pub invocation: String,
    pub run: String,
    pub sha256: String,
    pub time: i64,
}

fn lowercase_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

impl RequestReceipt {
    fn valid(&self, observed_at: i64) -> bool {
        crate::validate::id_ok(&self.request)
            && lowercase_hex(&self.invocation, 32)
            && self.invocation.bytes().any(|b| b != b'0')
            && valid_run(&self.run)
            && lowercase_hex(&self.sha256, 64)
            && (1..=observed_at).contains(&self.time)
    }
}

pub(crate) fn request_receipt(
    report: &serde_json::Value,
    request: &str,
    attempt: i64,
) -> Option<RequestReceipt> {
    let observed = report["observed_at"].as_i64()?;
    let mut receipts = report["receipts"]
        .as_array()?
        .iter()
        .filter_map(|row| serde_json::from_value::<RequestReceipt>(row.clone()).ok())
        .filter(|row| row.request == request && row.time >= attempt && row.valid(observed));
    let receipt = receipts.next()?;
    receipts.next().is_none().then_some(receipt)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Report {
    observed_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updates: Option<crate::maintenance::updates::Receipt>,
    job: Option<Observation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    committed_points: Vec<CommittedPoint>,
    #[serde(default, skip_serializing_if = "is_false")]
    request_receipts: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    full_requests: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    rollup_requests: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    rollup_busy: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    receipts: Vec<RequestReceipt>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CommittedPoint {
    run: String,
    time: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rollup: Option<Rollup>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Rollup {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run: Option<String>,
    packs: u64,
    bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inherited: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inherited_bytes: Option<u64>,
    until: u64,
    pack_until: u64,
}

impl Rollup {
    fn valid_for(&self, run: &str) -> bool {
        self.run.as_deref().is_none_or(|reported| reported == run)
            && self.until > 0
            && self
                .until
                .checked_add(PACK_MARGIN)
                .is_some_and(|minimum| self.pack_until >= minimum)
            && self.inherited.is_some() == self.inherited_bytes.is_some()
            && self.inherited.is_none_or(|count| count <= self.packs)
            && self.inherited_bytes.is_none_or(|bytes| bytes <= self.bytes)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    phase: Phase,
    started: Option<i64>,
    read_bytes: Option<u64>,
    written_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work: Option<Progress>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Starting,
    Running,
    Finishing,
}

impl Phase {
    fn from_unit(active: &str, sub: &str) -> Option<Self> {
        match (active, sub) {
            ("active", "running") | ("activating", "start") => Some(Self::Running),
            ("activating", "auto-restart" | "auto-restart-queued") => None,
            ("activating", _) => Some(Self::Starting),
            ("deactivating", _) => Some(Self::Finishing),
            _ => None,
        }
    }
}

#[derive(Serialize)]
struct Estimate {
    finish: i64,
    samples: usize,
}

#[derive(Serialize)]
struct Backup {
    name: String,
    host: String,
    #[serde(flatten)]
    observation: Observation,
    observed_at: i64,
    estimate: Option<Estimate>,
}

#[derive(Serialize)]
struct Unavailable {
    host: String,
    last_seen: Option<i64>,
}

#[derive(Default, Serialize)]
pub struct View {
    jobs: Vec<Backup>,
    unavailable: Vec<Unavailable>,
    workstation_points: Vec<WorkstationPoints>,
}

#[derive(Serialize)]
struct WorkstationPoints {
    host: String,
    observed_at: i64,
    points: Vec<CommittedPoint>,
}

// Estimate only from recent, successful executions of the same scheduled unit. If the job
// outlasts the median, the history no longer gives a useful finish time.
fn estimate(runs: &[Run], started: i64, now: i64) -> Option<Estimate> {
    let mut recent: Vec<_> = runs
        .iter()
        .filter(|r| {
            (started.saturating_sub(HISTORY_S)..started).contains(&r.started)
                && r.result == "success"
        })
        .filter_map(|r| Some((r.started, r.duration_s.filter(|&s| s > 0)?)))
        .collect();
    recent.sort_unstable_by_key(|(start, _)| std::cmp::Reverse(*start));
    recent.dedup_by_key(|(start, _)| *start);
    let mut durations: Vec<_> = recent.into_iter().take(5).map(|(_, s)| s).collect();
    if durations.len() < 3 {
        return None;
    }
    durations.sort_unstable();
    let mid = durations.len() / 2;
    let mut median = durations[mid];
    if durations.len().is_multiple_of(2) {
        median -= (median - durations[mid - 1]) / 2;
    }
    let finish = started.checked_add(median)?;
    (finish > now).then_some(Estimate {
        finish,
        samples: durations.len(),
    })
}

pub fn view<'a>(
    t: i64,
    units: impl Iterator<Item = &'a UnitInfo>,
    history: &[JobRuns],
    actions: &[ActResult],
    config: &str,
    state_dir: &str,
) -> View {
    let mut view = View::default();
    let mut local_available = false;
    for unit in units {
        let Some((_, name)) = JOBS.iter().find(|(job, _)| *job == unit.job) else {
            continue;
        };
        local_available |= !unit.active.is_empty();
        let Some(phase) = Phase::from_unit(&unit.active, &unit.sub) else {
            continue;
        };
        let started = unit.started.filter(|&s| s > 0 && s <= t);
        let prior = history.iter().find(|h| h.job == unit.job);
        let prediction = if phase == Phase::Running {
            prior.and_then(|h| estimate(&h.runs, started?, t))
        } else {
            None
        };
        let io = disk_activity(&unit.control_group);
        view.jobs.push(Backup {
            name: (*name).into(),
            host: "Backup server".into(),
            observation: Observation {
                phase,
                started,
                read_bytes: io.map(|(read, _)| read),
                written_bytes: io.map(|(_, write)| write),
                work: None,
            },
            observed_at: t,
            estimate: prediction,
        });
    }
    if !local_available {
        view.unavailable.push(Unavailable {
            host: "Backup server".into(),
            last_seen: None,
        });
    }
    // Run-now requests start their scheduled unit and are already represented above. A manual
    // per-VM engine backup runs independently inside its action unit.
    for action in actions
        .iter()
        .filter(|a| a.kind == "engine-backup" && a.state == "running")
    {
        view.jobs.push(Backup {
            name: action.summary.clone(),
            host: "Backup server".into(),
            observation: Observation {
                phase: Phase::Running,
                started: Some(action.started),
                read_bytes: None,
                written_bytes: None,
                work: None,
            },
            observed_at: t,
            estimate: None,
        });
    }
    let config = fs::read_to_string(config)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
    // The computers in the settings report by themselves. The Console asks the others when they
    // are on, so an old report of theirs is no fault.
    let named = config
        .as_ref()
        .and_then(|c| c["backup_progress_hosts"].as_object())
        .into_iter()
        .flatten()
        .filter_map(|(key, label)| Some((key.clone(), label.as_str()?.to_owned(), true)));
    let connected = crate::connect::program::computers()
        .unwrap_or_default()
        .into_iter()
        .map(|(id, name)| (id, name, false));
    let hosts: Vec<_> = named.chain(connected).collect();
    for (key, label, reports) in &hosts {
        if label.trim().is_empty() {
            continue;
        }
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            continue;
        }
        let mut report = report_for(state_dir, key);
        if let Some(report) = &mut report {
            let mut points = std::mem::take(&mut report.committed_points);
            points.retain(|point| (t.saturating_sub(HISTORY_S)..=t).contains(&point.time));
            points.sort_unstable_by_key(|point| std::cmp::Reverse(point.time));
            let mut seen = std::collections::HashSet::new();
            points.retain(|point| seen.insert(point.run.clone()));
            if !points.is_empty() {
                view.workstation_points.push(WorkstationPoints {
                    host: label.into(),
                    observed_at: report.observed_at,
                    points,
                });
            }
        }
        match report {
            Some(r) if fresh(t, r.observed_at) => {
                if let Some(mut observation) = r.job {
                    if let Some(work) = &mut observation.work
                        && (t as u64).saturating_sub(work.sampled_at) > ETA_FRESH_SECONDS
                    {
                        work.eta_seconds = None;
                        work.completion_eta_seconds = None;
                    }
                    view.jobs.push(Backup {
                        name: label.into(),
                        host: "Remote host".into(),
                        observation,
                        observed_at: r.observed_at,
                        estimate: None,
                    });
                }
            }
            r if *reports => view.unavailable.push(Unavailable {
                host: label.into(),
                last_seen: r.map(|r| r.observed_at),
            }),
            _ => {}
        }
    }
    view.jobs.sort_by_key(|b| b.observation.started);
    view
}

fn report_for(state_dir: &str, key: &str) -> Option<Report> {
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return None;
    }
    let path = Path::new(state_dir).join(key).join("status.json");
    OpenOptions::new()
        .read(true)
        .custom_flags(REPORT_OPEN_FLAGS)
        .open(path)
        .ok()
        .filter(|f| f.metadata().is_ok_and(|m| m.is_file()))
        .and_then(|f| read_report(f).ok())
}

fn reported_points(
    mut points: Vec<CommittedPoint>,
    receipts: &[RequestReceipt],
    t: i64,
) -> Vec<CommittedPoint> {
    let window = t.saturating_sub(HISTORY_S)..=t;
    points.retain(|p| window.contains(&p.time));
    points.sort_unstable_by_key(|p| std::cmp::Reverse(p.time));
    let mut seen = std::collections::HashSet::new();
    points.retain(|p| seen.insert(p.run.clone()));
    for receipt in receipts {
        if window.contains(&receipt.time) && seen.insert(receipt.run.clone()) {
            points.push(CommittedPoint {
                run: receipt.run.clone(),
                time: receipt.time,
                rollup: None,
            });
        }
    }
    points.sort_unstable_by_key(|p| std::cmp::Reverse(p.time));
    points.truncate(MAX_POINTS);
    points
}

fn host_report(r: Report, t: i64) -> serde_json::Value {
    let points = reported_points(r.committed_points, &r.receipts, t);
    let full_after = r.full_requests.then(|| latest_commit(&points)).flatten();
    serde_json::json!({"observed_at":r.observed_at,"fresh":fresh(t,r.observed_at),"busy":r.job.is_some() || r.rollup_busy,
        "updates":r.updates,
        "points":points,"request_receipts":r.request_receipts,"receipts":r.receipts,
        "full_requests":r.full_requests,"full_after":full_after,"rollup_requests":r.rollup_requests})
}

pub fn host_status(key: &str, t: i64) -> serde_json::Value {
    report_for(crate::paths::BACKUP_PROGRESS, key)
        .map_or(serde_json::Value::Null, |r| host_report(r, t))
}

fn latest_commit(points: &[CommittedPoint]) -> Option<&str> {
    points.iter().map(|point| point.run.as_str()).max()
}

pub(crate) fn latest_workstation_commit() -> Option<String> {
    let report = observe(&[WORKSTATION_BACKUP_SERVICE.into()], false).ok()?;
    latest_commit(&report.committed_points).map(str::to_owned)
}

pub(crate) fn workstation_commit_known(run: &str) -> bool {
    observe(&[WORKSTATION_BACKUP_SERVICE.into()], false).is_ok_and(|r| {
        reported_points(r.committed_points, &r.receipts, r.observed_at)
            .iter()
            .any(|point| point.run == run)
    })
}

fn fresh(t: i64, observed_at: i64) -> bool {
    (t.saturating_sub(FRESH_S)..=t.saturating_add(10)).contains(&observed_at)
}

fn read_report(input: impl Read) -> Result<Report, Box<dyn std::error::Error>> {
    let mut bytes = Vec::new();
    input.take(MAX_REPORT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_REPORT {
        return Err("backup status report is too large".into());
    }
    let report: Report = serde_json::from_slice(&bytes)?;
    if report.observed_at <= 0
        || report
            .job
            .as_ref()
            .and_then(|job| job.started)
            .is_some_and(|start| start <= 0 || start > report.observed_at)
    {
        return Err("invalid backup status timestamps".into());
    }
    if let Some(receipt) = &report.updates
        && !receipt.worker(report.observed_at)
    {
        return Err("invalid worker update receipt".into());
    }
    if let Some(job) = &report.job
        && let Some(work) = &job.work
        && !valid_work(work, job.started, report.observed_at)
    {
        return Err("invalid workstation progress sample".into());
    }
    if report.committed_points.len() > MAX_POINTS
        || report.committed_points.iter().any(|point| {
            !valid_run(&point.run)
                || !(1..=report.observed_at).contains(&point.time)
                || point
                    .rollup
                    .as_ref()
                    .is_some_and(|proof| !proof.valid_for(&point.run))
        })
    {
        return Err("invalid workstation recovery point".into());
    }
    let mut requests = std::collections::HashSet::new();
    if report.receipts.len() > MAX_REQUEST_RECEIPTS
        || report
            .receipts
            .iter()
            .any(|receipt| !receipt.valid(report.observed_at) || !requests.insert(&receipt.request))
    {
        return Err("invalid workstation request receipts".into());
    }
    Ok(report)
}

// An indexed slice match also finds request instances after they unload. Expanding
// a unit glob enumerates the entire journal on every workstation heartbeat.
fn commit_matches(services: &[String], request_slices: &[String]) -> Vec<String> {
    let mut filters = vec!["_UID=0".to_string()];
    filters.extend(services.iter().map(|unit| format!("_SYSTEMD_UNIT={unit}")));
    if !request_slices.is_empty() {
        filters.extend(["+".into(), "_UID=0".into()]);
        filters.extend(
            request_slices
                .iter()
                .map(|slice| format!("_SYSTEMD_SLICE={slice}")),
        );
    }
    filters
}

#[derive(Deserialize)]
struct PointLine<'a> {
    #[serde(rename = "_SYSTEMD_UNIT")]
    unit: &'a str,
    #[serde(rename = "_SYSTEMD_SLICE")]
    slice: Option<&'a str>,
    #[serde(rename = "_UID")]
    uid: &'a str,
    #[serde(rename = "MESSAGE")]
    message: String,
    #[serde(rename = "__REALTIME_TIMESTAMP")]
    timestamp: &'a str,
}

impl<'a> PointLine<'a> {
    fn root(line: &'a str) -> Option<Self> {
        if line.len() as u64 > MAX_REPORT {
            return None;
        }
        let line: Self = serde_json::from_str(line).ok()?;
        (line.uid == "0").then_some(line)
    }

    fn audit_source(&self) -> bool {
        self.unit.starts_with(workstation_ops::AUDIT_UNIT_PREFIX)
            || self.slice == Some(workstation_ops::AUDIT_SLICE)
    }

    fn backup_unit(&self, services: &[String], requests: bool) -> bool {
        !self.audit_source()
            && (services.iter().any(|unit| unit == self.unit)
                || requests && workstation_ops::backup_request_id(self.unit).is_some())
    }

    fn run_after_baseline(&self, run: &str) -> bool {
        workstation_ops::full_request_baseline(self.unit).is_none_or(|after| run > after)
    }
}

fn journal_point(line: &str, services: &[String], requests: bool) -> Option<CommittedPoint> {
    let line = PointLine::root(line)?;
    let run = line.message.strip_prefix(COMMIT_PREFIX)?;
    let time = line.timestamp.parse::<i64>().ok()? / 1_000_000;
    (time > 0
        && valid_run(run)
        && workstation_ops::rollup_unit_run(line.unit).is_none()
        && line.backup_unit(services, requests)
        && line.run_after_baseline(run))
    .then(|| CommittedPoint {
        run: run.into(),
        time,
        rollup: None,
    })
}

fn journal_rollup(
    line: &str,
    services: &[String],
    requests: bool,
    t: i64,
) -> Option<(i64, Rollup)> {
    let line = PointLine::root(line)?;
    let timestamp = line.timestamp.parse::<i64>().ok()?;
    let time = timestamp / 1_000_000;
    if !(t.saturating_sub(HISTORY_S).max(1)..=t).contains(&time) {
        return None;
    }
    let proof: Rollup = serde_json::from_str(line.message.strip_prefix(ROLLUP_PREFIX)?).ok()?;
    let run = proof.run.as_deref()?;
    let trusted = if line.audit_source() {
        workstation_ops::audit_unit_run(line.unit) == Some(run)
            && line.slice == Some(workstation_ops::AUDIT_SLICE)
            && proof.inherited.is_none()
            && proof.until > time as u64
    } else if let Some(expected) = workstation_ops::rollup_unit_run(line.unit) {
        run == expected && line.slice == Some(workstation_ops::ROLLUP_SLICE)
    } else {
        line.backup_unit(services, requests) && line.run_after_baseline(run)
    };
    (trusted && valid_run(run) && proof.valid_for(run)).then_some((timestamp, proof))
}

fn attach_rollups(points: &mut [CommittedPoint], latest_first: impl Iterator<Item = Rollup>) {
    for mut proof in latest_first {
        let Some(point) = points
            .iter_mut()
            .find(|point| proof.run.as_deref() == Some(&point.run))
        else {
            continue;
        };
        proof.run = None;
        if let Some(latest) = &mut point.rollup {
            // The retention extension has no source parent. Keep the original
            // inheritance counts only for this exact immutable map.
            if latest.inherited.is_none()
                && latest.packs == proof.packs
                && latest.bytes == proof.bytes
            {
                latest.inherited = proof.inherited;
                latest.inherited_bytes = proof.inherited_bytes;
            }
        } else {
            point.rollup = Some(proof);
        }
    }
}

fn attach_journal_rollups(points: &mut [CommittedPoint], mut proofs: Vec<(i64, Rollup)>) {
    proofs.sort_by_key(|(timestamp, _)| std::cmp::Reverse(*timestamp));
    attach_rollups(points, proofs.into_iter().map(|(_, proof)| proof));
}

fn report_rollups(points: &mut [CommittedPoint], services: &[String], slices: &[String], t: i64) {
    if points.is_empty() {
        return;
    }
    let mut rollup_slices = slices.to_vec();
    rollup_slices.push(workstation_ops::ROLLUP_SLICE.into());
    let from_backup = commit_matches(services, &rollup_slices);
    // Repeated audits have their own history budget so capture statistics stay available.
    let from_audit = vec![
        "_UID=0".into(),
        format!("_SYSTEMD_SLICE={}", workstation_ops::AUDIT_SLICE),
    ];
    let args = [
        "--quiet",
        "--no-pager",
        "--output=json",
        "--output-fields=MESSAGE,_UID,_SYSTEMD_UNIT,_SYSTEMD_SLICE,__REALTIME_TIMESTAMP",
        "--lines=64",
        "--since=-30days",
        "--reverse",
        "--grep",
        "^tree rollup verified: ",
    ];
    let mut proofs = Vec::new();
    for matches in [from_backup, from_audit] {
        if let Some(output) = workstation_ops::journal_output(&args, &matches)
            && let Ok(journal) = std::str::from_utf8(&output)
        {
            proofs.extend(
                journal
                    .lines()
                    .take(64)
                    .filter_map(|line| journal_rollup(line, services, !slices.is_empty(), t)),
            );
        }
    }
    attach_journal_rollups(points, proofs);
}

fn committed_points(services: &[String], request_slices: &[String]) -> Option<Vec<CommittedPoint>> {
    let args = [
        "--quiet",
        "--no-pager",
        "--output=json",
        "--output-fields=MESSAGE,_UID,_SYSTEMD_UNIT,_SYSTEMD_SLICE,__REALTIME_TIMESTAMP",
        "--lines=12",
        "--since=-30days",
        "--grep",
        &format!("^{COMMIT_PREFIX}"),
    ];
    let output = workstation_ops::journal_output(&args, &commit_matches(services, request_slices))?;
    if output.len() as u64 > MAX_REPORT * MAX_POINTS as u64 {
        return None;
    }
    Some(
        std::str::from_utf8(&output)
            .ok()?
            .lines()
            .filter_map(|line| journal_point(line, services, !request_slices.is_empty()))
            .take(MAX_POINTS)
            .collect(),
    )
}

fn journal_receipt(line: &str, observed: i64) -> Option<RequestReceipt> {
    #[derive(Deserialize)]
    struct Line<'a> {
        #[serde(rename = "_SYSTEMD_UNIT")]
        unit: &'a str,
        #[serde(rename = "_SYSTEMD_INVOCATION_ID")]
        invocation: &'a str,
        #[serde(rename = "_UID")]
        uid: &'a str,
        #[serde(rename = "__REALTIME_TIMESTAMP")]
        time: &'a str,
        #[serde(rename = "MESSAGE")]
        message: String,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Proof {
        run: String,
        sha256: String,
    }
    let line = serde_json::from_str::<Line<'_>>(line).ok()?;
    if line.uid != "0" {
        return None;
    }
    let request = crate::workstation_ops::backup_request_id(line.unit)?.to_owned();
    let proof =
        serde_json::from_str::<Proof>(line.message.strip_prefix(REQUEST_RECEIPT_PREFIX)?).ok()?;
    if crate::workstation_ops::full_request_baseline(line.unit)
        .is_some_and(|after| proof.run.as_str() <= after)
    {
        return None;
    }
    let receipt = RequestReceipt {
        request,
        invocation: line.invocation.to_owned(),
        run: proof.run,
        sha256: proof.sha256,
        time: line.time.parse::<i64>().ok()? / 1_000_000,
    };
    receipt.valid(observed).then_some(receipt)
}

fn request_receipts(t: i64, slices: &[String]) -> Vec<RequestReceipt> {
    if slices.is_empty() {
        return Vec::new();
    }
    let args = [
        "--quiet",
        "--no-pager",
        "--output=json",
        "--output-fields=MESSAGE,_UID,_SYSTEMD_UNIT,_SYSTEMD_INVOCATION_ID,__REALTIME_TIMESTAMP",
        "--since=-2days",
        "--lines=12",
        "--reverse",
        "--grep",
        "^tree backup receipt: ",
        "_UID=0",
    ];
    let matches: Vec<_> = slices
        .iter()
        .map(|slice| format!("_SYSTEMD_SLICE={slice}"))
        .collect();
    let Some(output) =
        workstation_ops::journal_output(&args, &matches).filter(|o| o.len() <= 64 * 1024)
    else {
        return Vec::new();
    };
    let mut rows = std::collections::BTreeMap::new();
    for row in String::from_utf8_lossy(&output)
        .lines()
        .filter_map(|line| journal_receipt(line, t))
    {
        use std::collections::btree_map::Entry;
        match rows.entry(row.request.clone()) {
            Entry::Vacant(entry) => {
                entry.insert(Some(row));
            }
            Entry::Occupied(mut entry) => {
                entry.insert(None);
            }
        }
    }
    let mut receipts: Vec<_> = rows.into_values().flatten().collect();
    receipts.sort_unstable_by_key(|r| std::cmp::Reverse(r.time));
    receipts.truncate(MAX_REQUEST_RECEIPTS);
    receipts
}

fn valid_work(work: &Progress, started: Option<i64>, observed_at: i64) -> bool {
    started.is_some_and(|start| {
        work.valid()
            && (start as u64..=observed_at.saturating_add(2) as u64).contains(&work.sampled_at)
    })
}

fn recent_completion_eta(
    current: &Progress,
    reports: impl Iterator<Item = Progress>,
) -> Option<u64> {
    let eta = current.eta_seconds?;
    let (current_size, processing) = match current.phase {
        WorkPhase::Processing => (current.bytes?.total, true),
        WorkPhase::Verifying => (current.packs?.total, false),
        _ => return None,
    };
    let mut tails: Vec<_> = reports
        .filter(|report| report.valid())
        .filter_map(|report| {
            let prior = if processing {
                report.bytes?.total
            } else {
                report.packs?.total
            };
            let timing = report.final_timing?;
            // Compare only similar snapshots or verification sets. The recent rate estimates
            // this run's current phase, while prior completions supply the remaining phases.
            if prior.abs_diff(current_size) > current_size / 2 {
                return None;
            }
            Some(if processing {
                timing.after_processing_seconds
            } else {
                timing.publishing_seconds
            })
        })
        .take(5)
        .collect();
    if tails.len() < 3 {
        return None;
    }
    tails.sort_unstable();
    eta.checked_add(tails[tails.len() / 2])
        .filter(|&s| s <= 30 * 86_400)
}

fn journal_progress(line: &str) -> Option<Progress> {
    let data = line.trim_end().strip_prefix(JOURNAL_PREFIX)?;
    serde_json::from_str(data).ok()
}

fn previous_commits(service: &str) -> Option<String> {
    let out = crate::sys::cmd("journalctl")
        .ok()?
        .args([
            "--quiet",
            "--no-pager",
            "--output=cat",
            "--lines=12",
            "--reverse",
            "--since=-30days",
            "--unit",
            service,
            "--grep",
            &format!(r#"^{JOURNAL_PREFIX}\{{"phase":"committed","#),
        ])
        .arg("_UID=0")
        .output()
        .ok()?;
    if !out.status.success() || out.stdout.len() as u64 > 12 * MAX_REPORT {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

fn journal_work(service: &str, invocation: &str, started: Option<i64>, t: i64) -> Option<Progress> {
    if started.is_none()
        || invocation.len() != 32
        || !invocation.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let out = crate::sys::cmd("journalctl")
        .ok()?
        .args([
            "--quiet",
            "--no-pager",
            "--output=cat",
            "--lines=1",
            "--grep",
            &format!("^{JOURNAL_PREFIX}"),
        ])
        .arg(format!("_SYSTEMD_INVOCATION_ID={invocation}"))
        .arg("_UID=0")
        .output()
        .ok()?;
    if !out.status.success() || out.stdout.len() as u64 > MAX_REPORT {
        return None;
    }
    let mut work = journal_progress(std::str::from_utf8(&out.stdout).ok()?)?;
    if !valid_work(&work, started, t) {
        return None;
    }
    if work.eta_seconds.is_some()
        && (t as u64).saturating_sub(work.sampled_at) <= ETA_FRESH_SECONDS
        && let Some(history) = previous_commits(service)
    {
        work.completion_eta_seconds =
            recent_completion_eta(&work, history.lines().filter_map(journal_progress));
    }
    Some(work)
}

fn io_totals(text: &str) -> Option<(u64, u64)> {
    let mut devices = text.lines().peekable();
    devices.peek()?;
    devices.try_fold((0u64, 0u64), |(read, write), line| {
        let get = |key| {
            line.split_ascii_whitespace().find_map(|field| {
                field
                    .strip_prefix(key)
                    .and_then(|number| number.parse::<u64>().ok())
            })
        };
        Some((
            read.checked_add(get("rbytes=")?)?,
            write.checked_add(get("wbytes=")?)?,
        ))
    })
}

pub(crate) fn disk_activity(group: &str) -> Option<(u64, u64)> {
    // systemd returns the kernel cgroup for the current invocation.
    let group = group.strip_prefix('/').filter(|group| !group.is_empty())?;
    let path = Path::new("/sys/fs/cgroup").join(group).join("io.stat");
    io_totals(&fs::read_to_string(path).ok()?)
}

fn observe(services: &[String], rollup: bool) -> Result<Report, Box<dyn std::error::Error>> {
    if services.is_empty()
        || services
            .iter()
            .any(|s| !s.ends_with(".service") || s.starts_with('-'))
    {
        return Err("specify one or more system service names".into());
    }
    let request_receipts_enabled = crate::workstation_ops::backup_request_template_installed();
    let full_probe = crate::workstation_ops::full_request_template();
    let mut services = services.to_vec();
    if request_receipts_enabled || full_probe.is_some() {
        services.extend(crate::workstation_ops::active_backup_request_units());
    }
    // Inspect the template's configured slice without launching a request.
    let probe = request_receipts_enabled.then(|| {
        format!(
            "{}observer.service",
            crate::workstation_ops::REQUEST_UNIT_PREFIX
        )
    });
    // systemctl show can exit nonzero for a missing fallback unit while still returning all
    // requested states. Accept only a recognizable state for each named service.
    let out = crate::sys::cmd("systemctl")?
        .args([
            "show",
            "--timestamp=unix",
            "-p",
            "Id,LoadState,ActiveState,SubState,ExecMainStartTimestamp,ControlGroup,InvocationID,Slice",
        ])
        .args(&services)
        .args(&probe)
        .args(&full_probe)
        .output()?;
    let units = crate::parse::systemctl_show(std::str::from_utf8(&out.stdout)?);
    let slice = |id: &String| {
        units
            .iter()
            .find(|u| {
                u.get("Id") == Some(id) && u.get("LoadState").is_some_and(|state| state == "loaded")
            })?
            .get("Slice")
            .filter(|name| name.ends_with(".slice"))
            .cloned()
    };
    let full_slice = full_probe.as_ref().and_then(slice);
    let mut request_slices = probe
        .as_ref()
        .and_then(slice)
        .into_iter()
        .chain(full_slice.clone())
        .collect::<Vec<_>>();
    request_slices.sort();
    request_slices.dedup();
    let t = now();
    let mut job = None;
    for service in &services {
        let unit = units
            .iter()
            .find(|unit| unit.get("Id") == Some(service))
            .filter(|unit| {
                unit.get("ActiveState")
                    .is_some_and(|state| !state.is_empty())
            });
        let Some(unit) = unit else {
            // A discovered request can have completed and unloaded before show.
            if crate::workstation_ops::backup_request_id(service).is_some() {
                continue;
            }
            return Err("could not read backup service state".into());
        };
        let get = |p| unit.get(p).map(String::as_str).unwrap_or_default();
        let active = get("ActiveState");
        if let Some(phase) = Phase::from_unit(active, get("SubState")) {
            let io = disk_activity(get("ControlGroup"));
            let started = crate::parse::systemd_time(get("ExecMainStartTimestamp"))
                .filter(|&start| (1..=t).contains(&start));
            job = Some(Observation {
                phase,
                started,
                read_bytes: io.map(|(read, _)| read),
                written_bytes: io.map(|(_, write)| write),
                work: journal_work(service, get("InvocationID"), started, t),
            });
            break;
        }
    }
    let receipts = request_receipts(t, &request_slices);
    let mut committed_points: Vec<_> = committed_points(&services, &request_slices)
        .unwrap_or_default()
        .into_iter()
        .filter(|point| point.time <= t)
        .collect();
    if rollup {
        committed_points = reported_points(committed_points, &receipts, t);
        report_rollups(&mut committed_points, &services, &request_slices, t);
    }
    Ok(Report {
        observed_at: t,
        updates: crate::maintenance::updates::receipt()
            .ok()
            .flatten()
            .filter(|u| u.worker(t)),
        job,
        committed_points,
        request_receipts: request_receipts_enabled,
        full_requests: full_slice.is_some(),
        rollup_requests: rollup && workstation_ops::rollup_supported(),
        rollup_busy: rollup && workstation_ops::rollup_busy(),
        receipts,
    })
}

fn encode_report(mut report: Report) -> Result<String, Box<dyn std::error::Error>> {
    loop {
        let text = serde_json::to_string(&report)?;
        if (text.len() as u64) < MAX_REPORT {
            return Ok(text);
        }
        if let Some(oldest) = report
            .committed_points
            .iter_mut()
            .filter(|point| point.rollup.is_some())
            .min_by_key(|point| point.time)
        {
            oldest.rollup = None;
            continue;
        }
        if report.committed_points.pop().is_none() && report.receipts.pop().is_none() {
            return Err("backup progress exceeds the status report budget".into());
        }
    }
}

/// Saves what a computer with a pushed backup program said over the Console's own access.
pub(crate) fn accept(id: &str, report: &[u8]) -> Result<(), String> {
    if !crate::credentials::id_ok(id) {
        return Err("Invalid system id".into());
    }
    let group = crate::sys::gid_of(crate::paths::GROUP).ok_or("Missing console group.")?;
    accept_in(Path::new(crate::paths::BACKUP_PROGRESS), id, report, group)
}

/// The Console's web process reads the report through `group`.
fn accept_in(all: &Path, id: &str, report: &[u8], group: u32) -> Result<(), String> {
    let folder = all.join(id);
    for path in [all, &folder] {
        prepare_folder(path, group)
            .map_err(|e| format!("Cannot prepare {}: {e}", path.display()))?;
    }
    receive(report, &folder.join("status.json"), Some(group)).map_err(|e| e.to_string())
}

/// Set the group and mode on the same, newly created directory. Refuse a
/// link or file substituted before open, without changing its permissions.
fn share_new_folder(path: &Path, group: u32) -> io::Result<()> {
    let folder = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    fchown(&folder, None, Some(group))?;
    folder.set_permissions(fs::Permissions::from_mode(0o750))
}

/// Leave site-managed folders alone. A new one stays private until the group is set.
fn prepare_folder(path: &Path, group: u32) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => share_new_folder(path, group),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            use std::os::unix::fs::MetadataExt;
            let meta = fs::symlink_metadata(path)?;
            let search = if meta.gid() == group { 0o010 } else { 0o001 };
            if !meta.is_dir() || meta.mode() & (0o022 | search) != search {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Use a directory the console can traverse and only its owner can change",
                ));
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Drops the report of a computer that no longer has the program.
pub(crate) fn forget(id: &str) {
    if crate::credentials::id_ok(id) {
        let folder = Path::new(crate::paths::BACKUP_PROGRESS).join(id);
        let _ = fs::remove_file(folder.join("status.json"));
        let _ = fs::remove_dir(folder);
    }
}

fn receive(
    input: impl Read,
    path: &Path,
    group: Option<u32>,
) -> Result<(), Box<dyn std::error::Error>> {
    let report = read_report(input)?;
    if !fresh(now(), report.observed_at) {
        return Err("backup status report is out of date".into());
    }
    let parent = path.parent().ok_or("Missing report directory")?;
    let mut file = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(if group.is_some() {
            0o600
        } else {
            0o640
        }))
        .tempfile_in(parent)?;
    serde_json::to_writer(&mut file, &report)?;
    // The standalone receiver inherits its site's group and creation mask.
    if let Some(group) = group {
        fchown(file.as_file(), None, Some(group))?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o640))?;
    }
    file.persist(path)?;
    Ok(())
}

pub fn command(args: &[String]) -> ExitCode {
    let result: Result<(), Box<dyn std::error::Error>> = match args {
        [verb, services @ ..] if matches!(verb.as_str(), "observe" | "observe-rollup") => {
            observe(services, verb == "observe-rollup").and_then(|report| {
                writeln!(io::stdout().lock(), "{}", encode_report(report)?)?;
                Ok(())
            })
        }
        [verb, path] if verb == "receive" => receive(io::stdin().lock(), Path::new(path), None),
        _ => Err(
            "usage: airgap-console backup-progress observe|observe-rollup UNIT... | receive FILE"
                .into(),
        ),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_matches_are_indexed_and_require_root_in_both_branches() {
        let units = ["tree.service".into(), "resume.service".into()];
        assert_eq!(
            commit_matches(&units, &[]),
            [
                "_UID=0",
                "_SYSTEMD_UNIT=tree.service",
                "_SYSTEMD_UNIT=resume.service"
            ]
        );
        assert_eq!(
            commit_matches(&units, &["backup.slice".into()]),
            [
                "_UID=0",
                "_SYSTEMD_UNIT=tree.service",
                "_SYSTEMD_UNIT=resume.service",
                "+",
                "_UID=0",
                "_SYSTEMD_SLICE=backup.slice"
            ]
        );
    }

    #[test]
    fn shared_slice_only_contributes_commits_from_valid_request_instances() {
        let units = ["tree.service".into()];
        let request = "airgap-workstation-request@20261213T010203-abcdef.service";
        let entry = |unit: &str, uid: &str| {
            serde_json::json!({
                "_SYSTEMD_UNIT":unit, "_UID":uid, "__REALTIME_TIMESTAMP":"1200000000",
                "MESSAGE":"tree backup committed: 20261213-010203-abcdef12",
            })
            .to_string()
        };
        assert_eq!(
            journal_point(&entry("tree.service", "0"), &units, false)
                .unwrap()
                .time,
            1200
        );
        assert!(journal_point(&entry(request, "0"), &units, true).is_some());
        assert!(journal_point(&entry(request, "0"), &units, false).is_none());
        for name in [request, "tree.service"] {
            assert!(journal_point(&entry(name, "1000"), &units, true).is_none());
        }
        for name in [
            "other.service",
            "airgap-workstation-request@observer.service",
        ] {
            assert!(journal_point(&entry(name, "0"), &units, true).is_none());
        }
    }

    #[test]
    fn rollup_evidence_requires_root_a_matching_unit_and_a_bounded_proof() {
        let run = "20261214-025518-feedab12";
        let answer = serde_json::json!({
            "run":run, "packs":143, "bytes":111111, "inherited":57,
            "inherited_bytes":8888, "until":1798880103u64, "pack_until":1799484903u64,
        });
        let backup = [WORKSTATION_BACKUP_SERVICE.into()];
        let scheduled = |unit: &str, uid: &str, slice: &str, proof: &serde_json::Value| {
            serde_json::json!({
                "_SYSTEMD_UNIT":unit, "_UID":uid, "_SYSTEMD_SLICE":slice,
                "__REALTIME_TIMESTAMP":"1797280001000000", "MESSAGE":format!("{ROLLUP_PREFIX}{proof}"),
            }).to_string()
        };
        let read =
            |line: &str| journal_rollup(line, &backup, true, 1797280001).map(|(_, proof)| proof);
        let normal = scheduled(WORKSTATION_BACKUP_SERVICE, "0", "system.slice", &answer);
        assert_eq!(read(&normal).unwrap().inherited, Some(57));
        let request = "airgap-workstation-request@20261214T025000-abcdef.service";
        let independent =
            "airgap-workstation-full@20261214T025000-abcdef.20261213-010203-abcdef12.service";
        for unit in [request, independent] {
            assert!(read(&scheduled(unit, "0", "workstation.slice", &answer)).is_some());
        }
        let manual = format!("airgap-workstation-rollup-20261214T025000-abcdef.{run}.service");
        let mut recheck = answer.clone();
        recheck.as_object_mut().unwrap().remove("inherited");
        recheck.as_object_mut().unwrap().remove("inherited_bytes");
        assert_eq!(
            read(&scheduled(
                &manual,
                "0",
                workstation_ops::ROLLUP_SLICE,
                &recheck
            ))
            .unwrap()
            .inherited,
            None
        );
        assert!(journal_point(&normal, &backup, true).is_none());
        for (unit, uid, slice) in [
            (WORKSTATION_BACKUP_SERVICE, "1000", "system.slice"),
            ("other.service", "0", workstation_ops::ROLLUP_SLICE),
            (&manual, "0", "other.slice"),
            (
                "airgap-workstation-rollup-20261214T025000-abcdef.20261213-010203-abcdef12.service",
                "0",
                workstation_ops::ROLLUP_SLICE,
            ),
            (
                "airgap-workstation-full@20261214T025000-abcdef.20261214-025518-feedab12.service",
                "0",
                "workstation.slice",
            ),
        ] {
            assert!(
                read(&scheduled(unit, uid, slice, &answer)).is_none(),
                "{unit}"
            );
        }
        for (field, value) in [
            ("run", serde_json::json!("../point")),
            ("run", serde_json::Value::Null),
            ("packs", serde_json::json!(-1)),
            ("inherited", serde_json::json!(144)),
            ("inherited_bytes", serde_json::json!(111112)),
            ("pack_until", serde_json::json!(0)),
            ("pack_until", serde_json::json!(1799484902u64)),
            ("until", serde_json::json!(0)),
            ("inherited_bytes", serde_json::Value::Null),
            ("unexpected", serde_json::json!(true)),
        ] {
            let mut invalid = answer.clone();
            invalid[field] = value;
            assert!(
                read(&scheduled(
                    WORKSTATION_BACKUP_SERVICE,
                    "0",
                    "system.slice",
                    &invalid
                ))
                .is_none(),
                "{field}"
            );
        }
        let exact = normal.clone() + &" ".repeat(MAX_REPORT as usize - normal.len());
        assert!(read(&exact).is_some());
        assert!(read(&(exact + " ")).is_none());
        assert!(journal_rollup(&normal, &backup, true, 1797280000).is_none());
    }

    #[test]
    fn audit_rollup_requires_exact_root_unit_slice_and_verified_lock_margin() {
        let run = "20261214-025518-feedab12";
        let observed = 1_797_280_001;
        let audit = format!("airgap-workstation-audit-{run}.service");
        let backup = [WORKSTATION_BACKUP_SERVICE.into(), audit.clone()];
        let slice = workstation_ops::AUDIT_SLICE;
        let until = observed as u64 + 86_400;
        let proof = serde_json::json!({
            "run":run, "packs":143, "bytes":111111,
            "until":until, "pack_until":until + PACK_MARGIN
        });
        let journal = |unit: &str, uid: &str, slice: &str, message: &str| {
            serde_json::json!({
                "_SYSTEMD_UNIT":unit, "_UID":uid, "_SYSTEMD_SLICE":slice,
                "__REALTIME_TIMESTAMP":format!("{observed}000000"), "MESSAGE":message
            })
            .to_string()
        };
        let read = |unit, uid, unit_slice, proof: &serde_json::Value| {
            let line = journal(unit, uid, unit_slice, &format!("{ROLLUP_PREFIX}{proof}"));
            journal_rollup(&line, &backup, true, observed)
        };
        let audited = read(&audit, "0", slice, &proof).unwrap();
        assert_eq!(audited.1.until, until);
        assert!(audited.1.inherited.is_none());

        for (unit, uid, unit_slice) in [
            (&audit[..], "1000", slice),
            (&audit[..], "0", "other.slice"),
            (
                "airgap-workstation-audit-20261214-025519-feedab12.service",
                "0",
                slice,
            ),
            (WORKSTATION_BACKUP_SERVICE, "0", slice),
            ("airgap-workstation-audit-invalid.service", "0", slice),
        ] {
            assert!(read(unit, uid, unit_slice, &proof).is_none(), "{unit}");
        }
        for (field, value) in [
            ("run", serde_json::json!("20261214-025519-feedab12")),
            ("until", serde_json::json!(observed)),
            ("until", serde_json::json!(u64::MAX)),
            ("pack_until", serde_json::json!(until + PACK_MARGIN - 1)),
            ("extra", serde_json::json!("injected")),
        ] {
            let mut changed = proof.clone();
            changed[field] = value;
            assert!(read(&audit, "0", slice, &changed).is_none(), "{field}");
        }
        let mut inherited = proof;
        inherited["inherited"] = 23.into();
        inherited["inherited_bytes"] = 456.into();
        assert!(read(&audit, "0", slice, &inherited).is_none());
        let injected_commit = format!("{COMMIT_PREFIX}{run}");
        for unit in [&audit[..], WORKSTATION_BACKUP_SERVICE] {
            assert!(
                journal_point(&journal(unit, "0", slice, &injected_commit), &backup, true)
                    .is_none()
            );
        }
        assert!(
            journal_point(
                &journal(&audit, "0", "other.slice", &injected_commit),
                &backup,
                true
            )
            .is_none()
        );

        inherited["until"] = (until - 100).into();
        inherited["pack_until"] = (until + PACK_MARGIN - 100).into();
        let mut older_auto =
            read(WORKSTATION_BACKUP_SERVICE, "0", "system.slice", &inherited).unwrap();
        older_auto.0 -= 1;
        let mut points = vec![CommittedPoint {
            run: run.into(),
            time: observed - 300,
            rollup: None,
        }];
        attach_journal_rollups(&mut points, vec![older_auto, audited]);
        assert_eq!(points[0].time, observed - 300);
        let saved = points[0].rollup.as_ref().unwrap();
        assert_eq!(saved.until, until);
        assert_eq!(saved.inherited, Some(23));
        assert_eq!(saved.inherited_bytes, Some(456));
    }

    #[test]
    fn workstation_points_include_the_source_report_observation_time() {
        let state = crate::testdir::TempDir::new("workstation-points");
        let config = state.join("config.json");
        fs::write(
            &config,
            r#"{"backup_progress_hosts":{"example":"Workstation"}}"#,
        )
        .unwrap();
        fs::create_dir(state.join("example")).unwrap();
        fs::write(
            state.join("example/status.json"),
            r#"{
            "observed_at":1185, "job":null,
            "committed_points":[{"run":"20261214-025518-feedab12","time":1000}]
        }"#,
        )
        .unwrap();
        let result = view(
            1200,
            std::iter::empty(),
            &[],
            &[],
            config.to_str().unwrap(),
            state.to_str().unwrap(),
        );
        let result = serde_json::to_value(result).unwrap();
        assert_eq!(result["workstation_points"][0]["observed_at"], 1185);
        assert_eq!(result["workstation_points"][0]["points"][0]["time"], 1000);
    }

    #[test]
    fn rollup_updates_only_its_committed_point_and_preserves_capture_time() {
        let run = "20261214-025518-feedab12";
        let newer = "20261214-025618-feedab13";
        let show = 1797280001;
        let capture = show - 200;
        let report = serde_json::json!({
            "observed_at":show, "job":null, "rollup_requests":true, "rollup_busy":true, "full_requests":true,
            "committed_points":[{"run":run,"time":capture},{"run":newer,"time":capture+100}],
        });
        let mut report = read_report(report.to_string().as_bytes()).unwrap();
        let proof = |run: &str, until| Rollup {
            run: Some(run.into()),
            packs: 10,
            bytes: 100,
            inherited: None,
            inherited_bytes: None,
            until,
            pack_until: until + PACK_MARGIN,
        };
        attach_rollups(
            &mut report.committed_points,
            [
                proof("20261214-025718-feedab14", 1799290000),
                proof(run, 1799290000),
                Rollup {
                    packs: 9,
                    inherited: Some(8),
                    inherited_bytes: Some(89),
                    ..proof(run, 1798990000)
                },
                Rollup {
                    bytes: 99,
                    inherited: Some(7),
                    inherited_bytes: Some(80),
                    ..proof(run, 1798980000)
                },
                Rollup {
                    inherited: Some(3),
                    inherited_bytes: Some(41),
                    ..proof(run, 1798890000)
                },
                Rollup {
                    inherited: Some(2),
                    inherited_bytes: Some(24),
                    ..proof(run, 1798790000)
                },
            ]
            .into_iter(),
        );
        let encoded = encode_report(report).unwrap();
        let status = host_report(read_report(encoded.as_bytes()).unwrap(), show);
        assert_eq!(status["rollup_requests"], true);
        assert_eq!(status["busy"], true);
        assert_eq!(status["full_after"], newer);
        assert_eq!(status["points"].as_array().unwrap().len(), 2);
        assert_eq!(status["points"][0]["run"], newer);
        assert!(status["points"][0].get("rollup").is_none());
        assert_eq!(status["points"][1]["run"], run);
        assert_eq!(status["points"][1]["time"], capture);
        assert_eq!(status["points"][1]["rollup"]["until"], 1799290000u64);
        assert!(status["points"][1]["rollup"].get("run").is_none());
        assert_eq!(status["points"][1]["rollup"]["inherited"], 3);
        assert_eq!(status["points"][1]["rollup"]["inherited_bytes"], 41);

        let expired = host_report(
            read_report(encoded.as_bytes()).unwrap(),
            capture + HISTORY_S + 1,
        );
        assert_eq!(expired["points"].as_array().unwrap().len(), 1);
        assert_eq!(expired["points"][0]["run"], newer);
        let mismatched = encoded.replace(
            r#""rollup":{"packs""#,
            &format!(r#""rollup":{{"run":"{newer}","packs""#),
        );
        assert!(read_report(mismatched.as_bytes()).is_err());
    }

    #[test]
    fn journal_proof_requires_the_exact_request_unit_and_trusted_invocation() {
        let request = "20261213T010203-abcdef";
        let mut line = serde_json::json!({
            "_SYSTEMD_UNIT": format!("airgap-workstation-request@{request}.service"),
            "_SYSTEMD_INVOCATION_ID": "a".repeat(32), "_UID":"0", "__REALTIME_TIMESTAMP":"1200000000",
            "MESSAGE":format!("tree backup receipt: {}",serde_json::json!({
                "run":"20261213-010203-abcdef12","sha256":"1".repeat(64)
            })),
        });
        let receipt = journal_receipt(&line.to_string(), 1300).unwrap();
        assert_eq!(receipt.request, request);
        let normal = line["_SYSTEMD_UNIT"].clone();
        line["_SYSTEMD_UNIT"] = serde_json::json!(format!(
            "airgap-workstation-full@{request}.20261213-000000-abcdffff.service"
        ));
        assert_eq!(
            journal_receipt(&line.to_string(), 1300).unwrap().request,
            request
        );
        line["_SYSTEMD_UNIT"] = serde_json::json!(format!(
            "airgap-workstation-full@{request}.20261213-010203-abcdef12.service"
        ));
        assert!(journal_receipt(&line.to_string(), 1300).is_none());
        line["_SYSTEMD_UNIT"] = normal;
        let saved = serde_json::json!({"receipts":[receipt.clone()],"observed_at":1300});
        assert!(request_receipt(&saved, request, 1200).is_some());
        assert!(request_receipt(&saved, "20261213T010203-ffffff", 1199).is_none());
        assert!(request_receipt(&saved, request, 1201).is_none());
        let ambiguous =
            serde_json::json!({"receipts":[receipt.clone(),receipt],"observed_at":1300});
        assert!(request_receipt(&ambiguous, request, 1199).is_none());
        for (field, value) in [
            ("_SYSTEMD_UNIT", "airgap-engine-tree-backup.service"),
            ("_UID", "1000"),
            ("_SYSTEMD_INVOCATION_ID", ""),
            ("MESSAGE", "tree backup committed: 20261213-010203-abcdef12"),
        ] {
            let original = line[field].clone();
            line[field] = value.into();
            assert!(
                journal_receipt(&line.to_string(), 1300).is_none(),
                "{field}"
            );
            line[field] = original;
        }
    }

    #[test]
    fn bounded_rollup_reports_keep_legacy_fields_optional_and_preserve_receipts() {
        let legacy = r#"{"observed_at":12,"job":null}"#;
        let decoded = read_report(legacy.as_bytes()).unwrap();
        assert_eq!(encode_report(decoded).unwrap(), legacy);
        let receipts = (0..MAX_REQUEST_RECEIPTS)
            .map(|n| RequestReceipt {
                request: format!("20261213T010203-{n:06x}"),
                invocation: "a".repeat(32),
                run: format!("20261213-010203-{n:08x}"),
                sha256: "b".repeat(64),
                time: i64::MAX,
            })
            .collect::<Vec<_>>();
        let counts = Some(crate::workstation_progress::Count {
            done: u64::MAX,
            total: u64::MAX,
        });
        let work = Progress {
            phase: WorkPhase::Verifying,
            sampled_at: i64::MAX as u64,
            bytes: counts,
            entries: counts,
            packs: counts,
            eta_seconds: Some(30 * 86_400),
            completion_eta_seconds: Some(30 * 86_400),
            final_timing: None,
        };
        let report = Report {
            observed_at: i64::MAX,
            updates: None,
            request_receipts: true,
            full_requests: true,
            rollup_requests: false,
            rollup_busy: false,
            receipts: receipts.clone(),
            committed_points: (0..MAX_POINTS)
                .map(|n| CommittedPoint {
                    run: format!("20261213-010203-{n:08x}"),
                    time: i64::MAX,
                    rollup: None,
                })
                .collect(),
            job: Some(Observation {
                phase: Phase::Finishing,
                started: Some(1),
                read_bytes: Some(u64::MAX),
                written_bytes: Some(u64::MAX),
                work: Some(work),
            }),
        };
        let mut full_report = report.clone();
        full_report.rollup_requests = true;
        full_report.rollup_busy = true;
        for (index, point) in full_report.committed_points.iter_mut().enumerate() {
            point.time -= index as i64;
            point.rollup = Some(Rollup {
                run: Some(point.run.clone()),
                packs: u64::MAX,
                bytes: u64::MAX,
                inherited: Some(u64::MAX),
                inherited_bytes: Some(u64::MAX),
                until: u64::MAX - PACK_MARGIN,
                pack_until: u64::MAX,
            });
        }
        let mut legacy_progress = report.clone();
        legacy_progress.request_receipts = false;
        legacy_progress.full_requests = false;
        legacy_progress.receipts.clear();
        let legacy_work = legacy_progress.job.as_mut().unwrap().work.as_mut().unwrap();
        legacy_work.phase = WorkPhase::Committed;
        legacy_work.eta_seconds = None;
        legacy_work.completion_eta_seconds = None;
        legacy_work.final_timing = Some(crate::workstation_progress::FinalTiming {
            after_processing_seconds: 30 * 86_400,
            publishing_seconds: 30 * 86_400,
        });
        for report in [legacy_progress, report, full_report] {
            let expected_receipts = report.receipts.len();
            let encoded = encode_report(report).unwrap();
            assert!((encoded.len() as u64) < MAX_REPORT);
            let validated = read_report(encoded.as_bytes()).unwrap();
            assert_eq!(validated.receipts.len(), expected_receipts);
            assert_eq!(validated.committed_points.len(), MAX_POINTS);
            if validated.rollup_requests {
                assert!(validated.committed_points.first().unwrap().rollup.is_some());
                assert!(validated.committed_points.last().unwrap().rollup.is_none());
            } else {
                assert!(!encoded.contains("rollup"));
            }
            assert!(validated.job.unwrap().work.unwrap().valid());
        }
        let overflow = serde_json::json!({"observed_at":i64::MAX,"job":null,"receipts":[
            receipts[0],receipts[1],receipts[2],receipts[3],receipts[0],
        ]});
        assert!(read_report(overflow.to_string().as_bytes()).is_err());
    }

    // Run in a child because the creation mask belongs to the whole process.
    #[test]
    fn a_private_mask_still_lets_the_console_read_a_computers_report() {
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.args([
            "--exact",
            "progress::tests::the_first_report_of_a_computer_makes_its_own_folder",
            "--test-threads=1",
        ]);
        // SAFETY: umask is async-signal-safe and changes only this child.
        unsafe {
            child.pre_exec(|| {
                libc::umask(0o077);
                Ok(())
            });
        }
        let result = child.output().unwrap();
        let output = String::from_utf8_lossy(&result.stdout);
        assert!(
            result.status.success() && output.contains("1 passed"),
            "{output}"
        );
    }

    #[test]
    fn the_first_report_of_a_computer_makes_its_own_folder() {
        use std::os::unix::fs::{MetadataExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let group = fs::metadata(dir.path()).unwrap().gid();
        let all = dir.path().join("progress");
        let report = serde_json::json!({"observed_at": now(), "job": null}).to_string();
        let save = |data: &[u8]| accept_in(&all, "sys-0000000a", data, group);
        save(report.as_bytes()).unwrap();
        let folder = all.join("sys-0000000a");
        let file = folder.join("status.json");
        for (path, mode) in [(&all, 0o750), (&folder, 0o750), (&file, 0o640)] {
            let meta = fs::metadata(path).unwrap();
            assert_eq!(meta.gid(), group);
            assert_eq!(meta.mode() & 0o777, mode, "{}", path.display());
        }
        assert!(report_for(all.to_str().unwrap(), "sys-0000000a").is_some());
        // A site may own the parent and allow traversal only.
        fs::set_permissions(&all, fs::Permissions::from_mode(0o711)).unwrap();
        let old = fs::File::open(&file).unwrap();
        save(report.as_bytes()).unwrap();
        let next = fs::metadata(&file).unwrap();
        assert_ne!(old.metadata().unwrap().ino(), next.ino());
        assert_eq!(next.gid(), group);
        assert_eq!(next.mode() & 0o777, 0o640);
        assert_eq!(fs::metadata(&all).unwrap().mode() & 0o777, 0o711);
        save(b"{").unwrap_err();
        assert_eq!(fs::metadata(&file).unwrap().ino(), next.ino());
        assert!(report_for(all.to_str().unwrap(), "sys-0000000a").is_some());

        let elsewhere = dir.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        symlink(&elsewhere, all.join("sys-0000000b")).unwrap();
        assert!(accept_in(&all, "sys-0000000b", report.as_bytes(), group).is_err());
        assert_eq!(fs::read_dir(elsewhere).unwrap().count(), 0);

        fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
        let err = save(report.as_bytes()).unwrap_err();
        assert!(err.contains(&*folder.to_string_lossy()), "{err}");
        assert_eq!(fs::metadata(&folder).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&file).unwrap().ino(), next.ino());
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o770)).unwrap();
        save(report.as_bytes()).unwrap_err();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o750)).unwrap();
        save(report.as_bytes()).unwrap();
    }

    #[test]
    fn a_folder_replaced_before_open_is_not_shared() {
        use std::os::unix::fs::{MetadataExt, symlink};
        let site = tempfile::tempdir().unwrap();
        let path = site.path().join("new");
        let target = site.path().join("private");
        fs::create_dir(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
        let group = fs::metadata(&target).unwrap().gid();
        symlink(&target, &path).unwrap();
        assert!(share_new_folder(&path, group).is_err());
        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o700);
        let file = site.path().join("regular");
        fs::write(&file, b"").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(share_new_folder(&file, group).is_err());
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
    }

    #[test]
    fn managed_folder_reports_the_creation_error() {
        // Root may create directories despite the missing write bit.
        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::MetadataExt;
            let site = tempfile::tempdir().unwrap();
            let group = fs::metadata(site.path()).unwrap().gid();
            fs::set_permissions(site.path(), fs::Permissions::from_mode(0o550)).unwrap();
            let error = prepare_folder(&site.path().join("new"), group).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        }
    }

    #[test]
    fn managed_reports_require_a_system_id_and_group_access() {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(accept("bad-id", b"{}").unwrap_err(), "Invalid system id");
        let site = tempfile::tempdir().unwrap();
        let dir = site.path();
        let other_group = fs::metadata(dir).unwrap().gid() ^ 1;
        for (mode, allowed) in [
            (0o711, true),
            (0o750, false),
            (0o771, false),
            (0o713, false),
        ] {
            fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(
                prepare_folder(dir, other_group).is_ok(),
                allowed,
                "{mode:o}"
            );
            assert_eq!(fs::metadata(dir).unwrap().mode() & 0o777, mode);
        }
    }

    #[test]
    fn accepts_idle_report_with_commits_and_rejects_invalid_run_ids() {
        let current = r#"{"observed_at":100,"job":null,"committed_points":[{"run":"20261210-013008-ffe84279","time":90}]}"#;
        let report = read_report(current.as_bytes()).unwrap();
        assert!(report.job.is_none());
        assert_eq!(report.committed_points[0].run, "20261210-013008-ffe84279");
        assert!(read_report(current.replace("ffe84279", "../paths").as_bytes()).is_err());
        assert!(read_report(current.replace(":90", ":101").as_bytes()).is_err());
        let old = read_report(br#"{"observed_at":100,"job":null}"#.as_slice()).unwrap();
        assert!(old.committed_points.is_empty());
    }

    #[test]
    fn estimates_ignore_failed_and_current_runs_and_expire_at_the_median() {
        let runs: Vec<_> = [
            (10, "success", 30),
            (20, "success", 40),
            (30, "success", 50),
            (40, "failed", 300),
            (50, "success", 5000),
        ]
        .into_iter()
        .map(|(started, result, duration)| Run {
            started,
            result: result.into(),
            duration_s: Some(duration),
            ..Run::default()
        })
        .collect();
        let eta = estimate(&runs, 50, 60).unwrap();
        assert_eq!((eta.finish, eta.samples), (90, 3));
        assert!(estimate(&runs, 50, 90).is_none());
        assert!(estimate(&runs[..2], 50, 60).is_none());
    }

    #[test]
    fn recognizes_running_oneshots_without_counting_exited_or_retrying_units() {
        assert_eq!(
            Phase::from_unit("activating", "start"),
            Some(Phase::Running)
        );
        assert_eq!(Phase::from_unit("active", "exited"), None);
        assert_eq!(Phase::from_unit("activating", "auto-restart"), None);
        assert_eq!(Phase::from_unit("failed", "failed"), None);
        assert_eq!(
            io_totals("1:0 rbytes=12 wbytes=42 rios=3\n1:1 rbytes=4 wbytes=5\n"),
            Some((16, 47))
        );
        assert_eq!(io_totals(""), None);
    }

    #[test]
    fn full_eta_combines_current_rate_with_comparable_successful_tails() {
        let start = r#"{"phase":"processing","sampled_at":125,"bytes":{"done":50,"total":100},"entries":{"done":8,"total":10},"packs":null,"eta_seconds":60}"#;
        let current = serde_json::from_str::<Progress>(start).unwrap();
        let prior = |bytes, elapsed| {
            serde_json::from_value::<Progress>(serde_json::json!({
            "phase": "committed", "sampled_at": 100,
            "bytes": {"done": bytes, "total": bytes}, "entries": {"done":10,"total":10}, "packs": {"done":5,"total":5},
            "eta_seconds": null, "final_timing": {"after_processing_seconds": elapsed, "publishing_seconds": 4},
        })).unwrap()
        };
        assert_eq!(
            recent_completion_eta(
                &current,
                [
                    prior(100, 10),
                    prior(90, 30),
                    prior(110, 20),
                    prior(1000, 500)
                ]
                .into_iter()
            ),
            Some(80)
        );
        assert_eq!(
            recent_completion_eta(&current, [prior(100, 10), prior(1000, 30)].into_iter()),
            None
        );
    }

    #[test]
    fn workstation_progress_rejects_other_invocations_and_impossible_counts() {
        let base = r#"{"observed_at":200,"job":{"phase":"running","started":100,"work":{"phase":"processing","sampled_at":195,"bytes":{"done":10,"total":20},"entries":{"done":1,"total":2},"packs":null,"eta_seconds":30}}}"#;
        assert!(read_report(base.as_bytes()).is_ok());
        assert!(read_report(base.replace("195", "95").as_bytes()).is_err());
        assert!(read_report(base.replace("195", "208").as_bytes()).is_err());
        assert!(read_report(base.replace("20}", "8}").as_bytes()).is_err());
    }

    #[test]
    fn worker_update_rejections_do_not_blame_the_backup_clock() {
        let mut report = serde_json::json!({
            "observed_at": 200, "job": null,
            "updates": {
                "schema": 1, "role": "worker", "state": "updated", "message": "Done",
                "started_at": 100, "updated_at": 195, "release_sequence": 1, "os_applied": false
            }
        });
        let read = |v: &serde_json::Value| read_report(v.to_string().as_bytes());
        assert!(read(&report).unwrap().updates.is_some());
        for (field, value) in [
            ("os_applied", serde_json::json!(true)),
            ("role", serde_json::json!("server")),
            ("reboot_required", serde_json::json!(false)),
        ] {
            let mut invalid = report.clone();
            invalid["updates"][field] = value;
            assert_eq!(
                read(&invalid).unwrap_err().to_string(),
                "invalid worker update receipt"
            );
        }
        report["observed_at"] = serde_json::json!(0);
        assert_eq!(
            read(&report).unwrap_err().to_string(),
            "invalid backup status timestamps"
        );
    }

    #[test]
    fn remote_status_distinguishes_idle_from_stale_and_rejects_excess_data() {
        let dir = crate::testdir::TempDir::new("backup-progress");
        let cfg = dir.join("config.json");
        let host = dir.join("desktop");
        fs::create_dir(&host).unwrap();
        fs::write(
            &cfg,
            r#"{"backup_progress_hosts":{"desktop":"Workstation"}}"#,
        )
        .unwrap();
        let make_view = |t| {
            view(
                t,
                std::iter::empty(),
                &[],
                &[],
                cfg.to_str().unwrap(),
                dir.0.to_str().unwrap(),
            )
        };
        let path = host.join("status.json");
        fs::write(&path, r#"{"observed_at":200,"job":null}"#).unwrap();
        assert!(make_view(200).jobs.is_empty());
        assert_eq!(make_view(200).unavailable.len(), 1); // local systemctl only
        fs::write(&path, r#"{"observed_at":200,"job":{"phase":"running","started":100,"read_bytes":1000,"written_bytes":2000}}"#).unwrap();
        assert_eq!(make_view(201).jobs[0].observation.written_bytes, Some(2000));
        assert!(make_view(321).jobs.is_empty());
        assert_eq!(make_view(321).unavailable[1].last_seen, Some(200));
        assert!(read_report(&vec![b' '; MAX_REPORT as usize + 1][..]).is_err());
        assert!(
            read_report(br#"{"observed_at":200,"job":null,"private":"unexpected"}"#.as_slice())
                .is_err()
        );
    }
}
