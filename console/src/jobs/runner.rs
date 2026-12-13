use super::*;
use crate::act::{Log, stream_redacted};
use std::path::PathBuf;

pub(super) fn manager(args: &[&str]) -> Res<String> {
    sys::output(sys::cmd("systemctl")?.args(args))
}
fn outcome(id: &str) -> String {
    format!("{STATE_DIR}/job-{id}.json")
}
pub(super) fn status(id: &str) -> (bool, Value) {
    let shown = manager(&[
        "show",
        "--no-pager",
        "--timestamp=unix",
        "--property=ActiveState,Result,ExecMainExitTimestamp,ExecMainStartTimestamp",
        &format!("{id}.service"),
    ])
    .unwrap_or_default();
    let get = |key: &str| {
        shown
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .unwrap_or_default()
    };
    let running = matches!(
        get("ActiveState="),
        "active" | "activating" | "reloading" | "deactivating"
    );
    let started = crate::parse::systemd_time(get("ExecMainStartTimestamp="));
    let finished = crate::parse::systemd_time(get("ExecMainExitTimestamp="));
    let result = get("Result=");
    let last = fs::read(outcome(id))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    if let Some(last) = last
        && (running
            || started.is_none_or(|t| last["time"].as_i64().is_some_and(|v| v >= t))
                && (last["results"].is_array()
                    || result == "success"
                    || last["ok"] == false
                    || result.is_empty()))
    {
        return (running, last);
    }
    (
        running,
        match finished {
            Some(t) if !running => {
                json!({"time":t,"ok":result=="success","message":format!("Service result: {result}")})
            }
            _ => Value::Null,
        },
    )
}

/// A first edit opts an existing job into the managed launcher. Keep service
/// dependencies, timeout, notifications, user and resource limits intact.
pub(super) fn install(id: &str) -> Res<Option<PathBuf>> {
    if timers::is_job_id(id) {
        if !crate::maintenance::unit_file_exists("airgap-job@") {
            return Err("Install the Airgap job service template on the backup host first".into());
        }
        return Ok(None);
    }
    if !matches!(id, ENGINE | IMAGE) {
        return Ok(None);
    }
    let unit = format!("{id}.service");
    let dir = Path::new("/etc/systemd/system").join(format!("{unit}.d"));
    let path = dir.join("90-airgap-console.conf");
    let body = format!(
        "# Managed by Airgap Console\n[Service]\nExecStart=\nExecStart=/bin/bash -c 'set -ae; . /etc/backups/creds.env; set +a; exec /usr/local/bin/airgap-console run-job \"$$1\"' airgap-job {id}\n"
    );
    let readback = || -> Res<()> {
        let loaded = manager(&["show", "-p", "ExecStart", "--value", &unit])?;
        if loaded.contains("/usr/local/bin/airgap-console run-job ") && loaded.contains(id) {
            Ok(())
        } else {
            Err("The job service has a conflicting launch override".into())
        }
    };
    match fs::read(&path) {
        Ok(bytes) if bytes == body.as_bytes() => {
            readback()?;
            return Ok(None);
        }
        Ok(_) => return Err("The job launcher is managed outside Airgap".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.to_string()),
    }
    let expected = if id == ENGINE {
        "/usr/local/bin/airgap-engine backup"
    } else {
        "/opt/backups/run.sh"
    };
    let original = manager(&["show", "-p", "ExecStart", "--value", &unit])?;
    if !original.contains(&format!("argv[]={expected} ;"))
        || original.matches("argv[]=").count() != 1
    {
        return Err("The installed service uses a customized backup command. Its settings have not been changed.".into());
    }
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    sys::write_atomic(
        path.to_str().ok_or("Invalid service path")?,
        body.as_bytes(),
        0o644,
        None,
    )?;
    if let Err(e) = manager(&["daemon-reload"]).and_then(|_| readback()) {
        uninstall(&path)?;
        return Err(e);
    }
    Ok(Some(path))
}
pub(super) fn uninstall(path: &Path) -> Res<()> {
    fs::remove_file(path).map_err(|e| format!("Restore previous launcher: {e}"))?;
    manager(&["daemon-reload"]).map(|_| ())
}

use super::batch::{Batch, Entry, State};

fn load(id: &str) -> Res<Option<Batch>> {
    match fs::read(outcome(id)) {
        Ok(bytes) => {
            let v: Value = serde_json::from_slice(&bytes).map_err(|_| "Unreadable job result")?;
            if v.get("results").is_none() {
                return Ok(None);
            }
            serde_json::from_value(v)
                .map(Some)
                .map_err(|_| "Invalid job result".into())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}
fn save(id: &str, b: &Batch) -> Res<()> {
    let doc = b.document(now())?;
    sys::write_atomic(
        &outcome(id),
        doc.to_string().as_bytes(),
        0o640,
        sys::gid_of(GROUP),
    )
}

// The initial run can still be copying a different system. Merge only the
// entries this invocation owns so a late completion cannot revive a cleared miss.
fn publish(id: &str, b: &Batch, indices: &[usize]) -> Res<()> {
    let _guard = lock()?;
    let mut latest = load(id)?.ok_or("Job result is no longer available")?;
    if latest.started != b.started || latest.results.len() != b.results.len() {
        return Err("A newer backup started".into());
    }
    for &i in indices {
        latest.results[i] = b.results[i].clone();
    }
    if b.issue.is_some() {
        latest.issue = b.issue.clone()
    }
    save(id, &latest)
}

fn retry_unit(id: &str) -> String {
    format!(
        "airgap-catchup@{}",
        id.strip_prefix("airgap-job@").unwrap_or(id)
    )
}
fn enabled(id: &str) -> bool {
    let timer = timers::view(id);
    timer["enabled"] == true && timer["active"] == true
}
pub(super) fn dispatch() -> Res<()> {
    let mut issues = Vec::new();
    for id in read()?.keys() {
        let check = || -> Res<()> {
            let Some(b) = load(id)? else { return Ok(()) };
            if b.due(now())
                && (b.results.iter().any(|r| r.state == State::Queued)
                    || !b.scheduled
                    || enabled(id))
            {
                crate::maintenance::submit(&retry_unit(id), id)?;
            }
            Ok(())
        };
        if let Err(e) = check() {
            issues.push(format!("{id}: {e}"));
        }
    }
    if issues.is_empty() {
        Ok(())
    } else {
        Err(issues.join(" / "))
    }
}

pub(super) fn alerts() -> Vec<crate::model::Alert> {
    let mut alerts = vec![];
    let problem = |id: &str, message: String| crate::model::Alert {
        level: "bad".into(),
        key: format!("job-state:{id}"),
        title: "Backup status unavailable".into(),
        detail: message,
        time: None,
    };
    let jobs = match read() {
        Ok(j) => j,
        Err(e) => return vec![problem("jobs", e)],
    };
    for (id, j) in jobs {
        match load(&id) {
            Ok(Some(b)) => alerts.extend(b.alerts(&id, &j)),
            Ok(None) => {}
            Err(e) => alerts.push(problem(&id, e)),
        }
    }
    alerts
}

fn perform(row: &mut Entry, route: &Route, job: &Job, log: &mut Log) {
    if let Route::Service(unit) = route {
        return receipts::service(unit, row);
    }
    let receipt = match receipts::before(route, row.attempt) {
        Ok(r) => r,
        Err(e) => return row.update(State::Missing, e),
    };
    let request = crate::serve::api::new_id(now());
    let result = route.start(&request, &row.member.name, &job.options, log);
    match (result, receipt) {
        (Ok(msg), Some(_)) if msg.ends_with(" is already running.") => {
            row.update(State::Missing, "The assigned backup is busy")
        }
        (Ok(_), Some(ack)) => {
            row.queued(ack);
            receipts::reconcile(row, now());
        }
        (Err(msg), Some(ack @ batch::Receipt::Workstation { .. })) if !msg.contains("refused") => {
            // The remote may have accepted a request before the connection dropped.
            row.queued(ack);
            row.message="No acknowledgement. Checking the workstation for a commit before any further action.".into()
        }
        (result, _) => row.complete(result),
    }
}

fn export(name: &str, log: &mut Log) -> Res<String> {
    if !crate::validate::name_ok(name, 64) {
        return Err("Invalid export VM name".into());
    }
    let mut command = sys::cmd("/opt/backups/run.sh")?;
    command.args(["--vms", name]);
    stream_redacted(&mut command, log, &sys::cred_values()?)?;
    Ok("Image export finished".into())
}

fn vm_group(b: &mut Batch, indices: &[usize], job: &Job, log: &mut Log) {
    let names: Vec<String> = indices
        .iter()
        .map(|&i| b.results[i].member.name.clone())
        .collect();
    let names = names.iter().map(String::as_str).collect::<Vec<_>>();
    let request = crate::serve::api::new_id(now());
    let mut matching = None;
    let outcome = (|| {
        let registry = crate::cloud::Registry::load()?;
        let mut command = job.options.command_for(&names)?;
        command.env("AIRGAP_JOB_REQUEST", &request);
        let result = stream_redacted(&mut command, log, &sys::cred_values()?);
        matching = receipts::engine(&request, &names, registry.primary.as_deref());
        result
    })();
    for (&i, name) in indices.iter().zip(names) {
        let row = &mut b.results[i];
        if let Some(run) = matching.as_ref() {
            if let Some(snapshot) = receipts::snapshot(run, name) {
                row.update(State::Done, format!("Committed {snapshot}"));
            } else {
                row.update(
                    State::Failed,
                    "No recovery point was committed. See the engine log.",
                );
            }
        } else {
            row.complete(outcome.clone().map(|()| "VM backup completed".into()));
        }
    }
    if outcome.is_err() && indices.iter().all(|&i| b.results[i].state == State::Done) {
        b.issue =
            Some("The VMs committed but engine maintenance failed. Check the engine log.".into());
    }
}

fn process(id: &str, job: &Job, b: &mut Batch, retry: bool) -> Res<()> {
    let mut log = Log::journal();
    let t = now();
    if retry {
        let mut touched = vec![];
        for (i, row) in b.results.iter_mut().enumerate() {
            if row.state == State::Queued {
                receipts::reconcile(row, t);
                if row.state != State::Queued {
                    touched.push(i);
                }
            }
        }
        if !touched.is_empty() {
            publish(id, b, &touched)?
        }
        if b.scheduled && !enabled(id) {
            return Ok(());
        }
    }
    let selected = b.eligible(job, retry, t);
    if selected.is_empty() {
        return Ok(());
    }
    let rows = selected
        .iter()
        .map(|&i| b.results[i].member.clone())
        .collect::<Vec<_>>();
    let routes = match access::resolve(&rows, access::Resolution::Run) {
        Ok(routes) => routes,
        Err(e) => vec![Err(e); rows.len()],
    };
    let mut services = BTreeSet::new();
    let mut engines = vec![];
    let mut others = vec![];
    let mut misses = vec![];
    for (&i, route) in selected.iter().zip(routes) {
        let reason = match route {
            Err(e) => e,
            Ok(Route::Engine) if id != IMAGE => {
                engines.push(i);
                continue;
            }
            Ok(Route::Service(unit)) if !services.insert(unit.clone()) => {
                "Duplicate service mapping".into()
            }
            Ok(route) if id == IMAGE && !matches!(route, Route::Engine) => {
                "This export requires VMware".into()
            }
            Ok(route) => {
                others.push((i, route));
                continue;
            }
        };
        b.results[i].update(State::Missing, reason);
        misses.push(i);
    }
    if !misses.is_empty() {
        publish(id, b, &misses)?;
    }
    // Queue independent services first, then perform local volume and VM transfers.
    others.sort_by_key(|(_, r)| matches!(r, Route::Engine | Route::Volume(..)));
    for (i, route) in others {
        if retry && !b.in_window(now()) {
            return Ok(());
        }
        b.results[i].begin(now());
        publish(id, b, &[i])?;
        let row = &mut b.results[i];
        if id == IMAGE {
            row.complete(export(&row.member.name, &mut log));
        } else {
            perform(row, &route, job, &mut log);
        }
        println!("{}: {}", row.member.name, row.message);
        publish(id, b, &[i])?;
    }
    if !engines.is_empty() && (!retry || b.in_window(now())) {
        for &i in &engines {
            b.results[i].begin(now());
        }
        publish(id, b, &engines)?;
        vm_group(b, &engines, job, &mut log);
        publish(id, b, &engines)?;
    }
    Ok(())
}

pub(super) fn run(id: &str, retry: bool) -> Res<()> {
    if !timers::is_job_id(id) && !matches!(id, ENGINE | IMAGE) {
        return Err("Unknown job".into());
    }
    // A scheduled run and a catch-up must never dispatch the same miss.
    let serial = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(format!("{STATE_DIR}/retry-{id}.lock"))
        .map_err(|e| e.to_string())?;
    if retry {
        if serial.try_lock().is_err() {
            return Ok(());
        }
    } else {
        serial.lock().map_err(|e| e.to_string())?;
    }
    let (job, mut batch) = {
        let _guard = lock()?;
        let Some(job) = read()?.remove(id) else {
            return if retry {
                Ok(())
            } else {
                Err("No job definition".into())
            };
        };
        validate_members(&job.members)?;
        check_window(job.window_minutes)?;
        let previous = load(id)?;
        let batch = if retry {
            let Some(mut batch) = previous else {
                return Ok(());
            };
            batch.until = batch
                .until
                .min(batch.started + i64::from(job.window_minutes) * 60);
            batch
        } else {
            let batch = Batch::start(&job, enabled(id), now(), previous.as_ref());
            save(id, &batch)?;
            batch
        };
        (job, batch)
    };
    // Let a timer catch up absent members while other backups are still running.
    let _retry_lock = retry.then_some(serial);
    process(id, &job, &mut batch, retry)?;
    let result = load(id)?.ok_or("Missing backup result")?;
    println!("{}", result.document(now())?["message"]);
    if result.issue.is_some() || result.results.iter().any(|e| e.state == State::Failed) {
        return Err("A backup failed. Check the individual systems in Jobs.".into());
    }
    Ok(())
}
