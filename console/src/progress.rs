//! Live backup status. The system manager owns local state; remote reporters send only counters.

use crate::act::ActResult;
use crate::model::{JobRuns, Run};
use crate::serve::api::UnitInfo;
use crate::timefmt::now;
use crate::workstation_progress::{JOURNAL_PREFIX, Phase as WorkPhase, Progress};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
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

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Report {
    observed_at: i64,
    job: Option<Observation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    committed_points: Vec<CommittedPoint>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CommittedPoint {
    run: String,
    time: i64,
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
    if let Some(hosts) = config
        .as_ref()
        .and_then(|c| c["backup_progress_hosts"].as_object())
    {
        for (key, label) in hosts {
            let Some(label) = label.as_str().filter(|label| !label.trim().is_empty()) else {
                continue;
            };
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
                r => view.unavailable.push(Unavailable {
                    host: label.into(),
                    last_seen: r.map(|r| r.observed_at),
                }),
            }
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

pub fn host_status(key: &str, t: i64) -> serde_json::Value {
    let Some(mut r) = report_for(crate::paths::BACKUP_PROGRESS, key) else {
        return serde_json::Value::Null;
    };
    r.committed_points
        .retain(|p| (t.saturating_sub(HISTORY_S)..=t).contains(&p.time));
    r.committed_points
        .sort_unstable_by_key(|p| std::cmp::Reverse(p.time));
    let mut seen = std::collections::HashSet::new();
    r.committed_points.retain(|p| seen.insert(p.run.clone()));
    serde_json::json!({"observed_at":r.observed_at,"fresh":fresh(t,r.observed_at),"busy":r.job.is_some(),"points":r.committed_points})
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
    if let Some(job) = &report.job
        && let Some(work) = &job.work
        && !valid_work(work, job.started, report.observed_at)
    {
        return Err("invalid workstation progress sample".into());
    }
    if report.committed_points.len() > MAX_POINTS
        || report
            .committed_points
            .iter()
            .any(|point| !valid_run(&point.run) || !(1..=report.observed_at).contains(&point.time))
    {
        return Err("invalid workstation recovery point".into());
    }
    Ok(report)
}

fn valid_run(run: &str) -> bool {
    let mut parts = run.split('-');
    let digits = |part: &str, n| part.len() == n && part.bytes().all(|b| b.is_ascii_digit());
    parts.next().is_some_and(|part| digits(part, 8))
        && parts.next().is_some_and(|part| digits(part, 6))
        && parts.next().is_some_and(|part| {
            part.len() == 8
                && part
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
        && parts.next().is_none()
}

fn committed_points(services: &[String]) -> Option<Vec<CommittedPoint>> {
    #[derive(Deserialize)]
    struct CommitLine {
        #[serde(rename = "MESSAGE")]
        message: String,
        #[serde(rename = "__REALTIME_TIMESTAMP")]
        timestamp: String,
    }
    let output = crate::sys::cmd("journalctl")
        .ok()?
        .args([
            "--quiet",
            "--no-pager",
            "--output=json",
            "--output-fields=MESSAGE,__REALTIME_TIMESTAMP",
            "--lines=12",
            "--since=-30days",
            "--grep",
            &format!("^{COMMIT_PREFIX}"),
        ])
        .args(
            services
                .iter()
                .flat_map(|service| ["--unit", service.as_str()]),
        )
        .arg("_UID=0")
        .output()
        .ok()?;
    if !output.status.success() || output.stdout.len() as u64 > MAX_REPORT * MAX_POINTS as u64 {
        return None;
    }
    Some(
        std::str::from_utf8(&output.stdout)
            .ok()?
            .lines()
            .filter_map(|line| {
                let line: CommitLine = serde_json::from_str(line).ok()?;
                let run = line.message.strip_prefix(COMMIT_PREFIX)?.to_string();
                let time = line.timestamp.parse::<i64>().ok()? / 1_000_000;
                (time > 0 && valid_run(&run)).then_some(CommittedPoint { run, time })
            })
            .take(MAX_POINTS)
            .collect(),
    )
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

fn disk_activity(group: &str) -> Option<(u64, u64)> {
    // systemd returns the kernel cgroup for the current invocation.
    let group = group.strip_prefix('/').filter(|group| !group.is_empty())?;
    let path = Path::new("/sys/fs/cgroup").join(group).join("io.stat");
    io_totals(&fs::read_to_string(path).ok()?)
}

fn observe(services: &[String]) -> Result<Report, Box<dyn std::error::Error>> {
    if services.is_empty()
        || services
            .iter()
            .any(|s| !s.ends_with(".service") || s.starts_with('-'))
    {
        return Err("specify one or more system service names".into());
    }
    // systemctl show can exit nonzero for a missing fallback unit while still returning all
    // requested states. Accept only a recognizable state for each named service.
    let out = crate::sys::cmd("systemctl")?
        .args([
            "show",
            "--timestamp=unix",
            "-p",
            "Id,ActiveState,SubState,ExecMainStartTimestamp,ControlGroup,InvocationID",
        ])
        .args(services)
        .output()?;
    let units = crate::parse::systemctl_show(std::str::from_utf8(&out.stdout)?);
    let t = now();
    let mut job = None;
    for service in services {
        let unit = units
            .iter()
            .find(|unit| unit.get("Id") == Some(service))
            .ok_or("could not read backup service state")?;
        let get = |p| unit.get(p).map(String::as_str).unwrap_or_default();
        let active = get("ActiveState");
        if active.is_empty() {
            return Err("could not read backup service state".into());
        }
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
    Ok(Report {
        observed_at: t,
        job,
        committed_points: committed_points(services)
            .unwrap_or_default()
            .into_iter()
            .filter(|point| point.time <= t)
            .collect(),
    })
}

fn receive(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let report = read_report(io::stdin().lock())?;
    if !fresh(now(), report.observed_at) {
        return Err("backup status report is out of date".into());
    }
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o640)
        .open(&temp)?;
    let written = serde_json::to_writer(&mut file, &report)
        .map_err(io::Error::other)
        .and_then(|()| fs::rename(&temp, path));
    if written.is_err() {
        let _ = fs::remove_file(temp);
    }
    Ok(written?)
}

pub fn command(args: &[String]) -> ExitCode {
    let result: Result<(), Box<dyn std::error::Error>> = match args {
        [verb, services @ ..] if verb == "observe" => observe(services).and_then(|report| {
            writeln!(io::stdout().lock(), "{}", serde_json::to_string(&report)?)?;
            Ok(())
        }),
        [verb, path] if verb == "receive" => receive(Path::new(path)),
        _ => Err("usage: airgap-console backup-progress observe UNIT... | receive FILE".into()),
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
