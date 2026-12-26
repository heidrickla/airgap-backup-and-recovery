use super::*;
use crate::act::{Log, stream_redacted};
use crate::operation_lock::OperationLock;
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
    if let Some(mut last) = last
        && (running
            || started.is_none_or(|t| last["time"].as_i64().is_some_and(|v| v >= t))
                && (last["results"].is_array()
                    || result == "success"
                    || last["ok"] == false
                    || result.is_empty()))
    {
        let mut member_running = false;
        if let Some(mut batch) = decode_batch(last.clone()).ok().flatten() {
            if refresh_batch(&mut batch)
                && let Ok(settled) = batch.document(last["time"].as_i64().unwrap_or_else(now))
            {
                last = settled;
            }
            member_running = batch.running();
        }
        return (running || member_running || retry_running(&last), last);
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

/// What the running job has written to disks of this server so far.
pub(super) fn stored(id: &str) -> Option<u64> {
    let group = manager(&[
        "show",
        "-p",
        "ControlGroup",
        "--value",
        &format!("{id}.service"),
    ])
    .ok()?;
    crate::progress::disk_activity(group.trim()).map(|(_, written)| written)
}

fn retry_running(last: &Value) -> bool {
    let Some(id) = last["manual_retry"]
        .as_str()
        .filter(|id| crate::validate::id_ok(id))
    else {
        return false;
    };
    if serde_json::from_value::<Worker>(last["manual_worker"].clone())
        .is_ok_and(|worker| worker.has_stopped())
    {
        return false;
    }
    fs::read(crate::act::result_path(id))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .is_some_and(|action| action["state"] == "running")
}

fn launcher(id: &str) -> String {
    format!(
        "# Managed by Airgap Console\n[Service]\nExecStart=\nExecStart=/bin/bash -c 'set -ae; . /etc/backups/creds.env; set +a; exec {CONSOLE_BIN} run-job \"$$1\"' airgap-job {id}\n"
    )
}

fn stock_command(id: &str, original: &str) -> bool {
    let expected = match id {
        ENGINE => format!("{ENGINE_BIN} backup"),
        IMAGE => "/opt/backups/run.sh".into(),
        _ => return false,
    };
    original.contains(&format!("argv[]={expected} ;")) && original.matches("argv[]=").count() == 1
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
    let body = launcher(id);
    let readback = || -> Res<()> {
        let loaded = manager(&["show", "-p", "ExecStart", "--value", &unit])?;
        if loaded.contains(&format!("{CONSOLE_BIN} run-job ")) && loaded.contains(id) {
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
    let original = manager(&["show", "-p", "ExecStart", "--value", &unit])?;
    if !stock_command(id, &original) {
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

use super::batch::{Batch, Entry, Point, State, Worker};

fn decode_batch(v: Value) -> Res<Option<Batch>> {
    if v.get("results").is_none() {
        return Ok(None);
    }
    serde_json::from_value(v)
        .map(Some)
        .map_err(|_| "Invalid job result".into())
}

fn refresh_batch(batch: &mut Batch) -> bool {
    let mut changed = batch.settle_stopped();
    for row in &mut batch.results {
        changed |= receipts::correct_legacy_observation(row);
    }
    changed
}

pub(super) fn load(id: &str) -> Res<Option<Batch>> {
    match fs::read(outcome(id)) {
        Ok(bytes) => {
            let v: Value = serde_json::from_slice(&bytes).map_err(|_| "Unreadable job result")?;
            let mut batch = decode_batch(v)?;
            if let Some(batch) = &mut batch {
                refresh_batch(batch);
            }
            Ok(batch)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn load_in_window(id: &str, job: &Job) -> Res<Option<Batch>> {
    let mut batch = load(id)?;
    if let Some(batch) = &mut batch {
        batch.until = batch.effective_until(job.window_minutes);
    }
    Ok(batch)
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
    if latest.run_id != b.run_id
        || latest.started != b.started
        || latest.results.len() != b.results.len()
    {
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

fn unit(template: &str, id: &str) -> String {
    format!(
        "{template}@{}",
        id.strip_prefix("airgap-job@").unwrap_or(id)
    )
}
fn retry_unit(id: &str) -> String {
    unit("airgap-catchup", id)
}
fn enabled(id: &str) -> bool {
    let timer = timers::view(id);
    timer["enabled"] == true && timer["active"] == true
}
pub(super) fn dispatch() -> Res<()> {
    dispatch_after(crate::connect::storage::spare::finish, start_due)
}

/// Nothing starts while the jobs may still name storage that is no longer in use: a backup would
/// owe its copies to the wrong place.
fn dispatch_after(follow: impl FnOnce() -> Res<()>, start: impl FnOnce() -> Res<()>) -> Res<()> {
    follow()?;
    start()
}

fn start_due() -> Res<()> {
    let mut issues = Vec::new();
    let jobs = read()?;
    let t = now();
    let mut monitor = None;
    let copy_dir = Path::new(crate::copies::DIR);
    // Servers whose jobs copy nothing have no records and skip this.
    if copy_dir.exists()
        && let Err(e) = lock().and_then(|_guard| copies::release(copy_dir, &read()?))
    {
        issues.push(e);
    }
    for (id, job) in &jobs {
        match copies::due(copy_dir, id, job, t) {
            Ok(false) => {}
            Ok(true) => {
                if let Err(e) = crate::maintenance::submit(&unit("airgap-job-copy", id), id) {
                    issues.push(format!("{id}: {e}"));
                }
            }
            Err(e) => issues.push(format!("{id}: {e}")),
        }
        let mut check = || -> Res<()> {
            let batch = load_in_window(id, job)?;
            if batch
                .as_ref()
                .is_some_and(|b| b.due(t) && (b.queued() || !b.scheduled || enabled(id)))
            {
                crate::maintenance::submit(&retry_unit(id), id)?;
            } else if coverage_due(id, job, batch.as_ref(), t) {
                let inputs = monitor.get_or_insert_with(|| {
                    access::Snapshot::read().and_then(|snapshot| {
                        let input = CoverageContext::read(&snapshot, t)?;
                        Ok((snapshot, input))
                    })
                });
                if let Ok((snapshot, input)) = inputs
                    && !coverage_scope(&jobs, id, snapshot, input, batch.as_ref(), t).is_empty()
                {
                    crate::maintenance::submit(&retry_unit(id), id)?;
                }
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

fn coverage_due(id: &str, job: &Job, previous: Option<&Batch>, t: i64) -> bool {
    job.coverage.validate().is_ok()
        && job.coverage.automatic
        && matches!(kind(id), "managed" | "engine")
        && enabled(id)
        && !status(id).0
        && previous.is_none_or(|batch| {
            !batch.due(t) && !batch.in_window(t) && t.saturating_sub(batch.started) >= 3600
        })
}

struct CoverageContext {
    inventory: Value,
    evidence: coverage::Evidence,
    forests: forest::Scope,
    declared: BTreeSet<(String, String)>,
}

impl CoverageContext {
    fn read(snapshot: &access::Snapshot, t: i64) -> Res<Self> {
        let inventory = snapshot.coverage_inventory();
        let evidence = coverage::Evidence::read(crate::inventory::current().as_ref(), t);
        let forests = forest::Scope::new(forest::read()?, &inventory, t);
        let declared = coverage::declared_controllers(&inventory)?;
        Ok(Self {
            inventory,
            evidence,
            forests,
            declared,
        })
    }
}

fn coverage_scope(
    jobs: &Jobs,
    id: &str,
    snapshot: &access::Snapshot,
    input: &CoverageContext,
    previous: Option<&Batch>,
    t: i64,
) -> Vec<Member> {
    let Some(job) = jobs.get(id) else {
        return Vec::new();
    };
    let Ok(scope) = membership::cached(snapshot, job) else {
        return Vec::new();
    };
    let other_jobs: Vec<_> = jobs
        .iter()
        .filter(|(key, job)| key.as_str() != id && job.coverage.automatic)
        .map(|(key, job)| (key, job, membership::cached(snapshot, job).ok()))
        .collect();
    coverage::auto_members(&input.inventory, &input.evidence, &scope, t, |member| {
        if input
            .declared
            .contains(&(member.source.clone(), member.object.clone()))
            && !input.forests.requires_probe(member)
        {
            return None;
        }
        let mut policy = job.coverage;
        let (hours, created_at) = input
            .forests
            .objectives(member)
            .unwrap_or((policy.max_age_hours, 1));
        policy.max_age_hours = policy.max_age_hours.min(hours);
        input
            .forests
            .permits(member, id, t)
            .then_some((policy, created_at))
    })
    .into_iter()
    .filter(|member| {
        let outstanding = previous.into_iter().flat_map(Batch::entries).any(|row| {
            snapshot.same_identity(&row.member, member)
                && matches!(
                    row.state,
                    State::Unconfirmed | State::Queued | State::Running
                )
        });
        !outstanding
            && !other_jobs.iter().any(|(key, job, scope)| {
                input.forests.permits(member, key, t)
                    && scope.as_ref().map_or_else(
                        || {
                            job.rules.iter().any(|rule| rule.source == member.source)
                                || job.members.contains(member)
                        },
                        |members| members.contains(member),
                    )
            })
    })
    .collect()
}

fn late_takeover(why: String) -> crate::model::Alert {
    crate::model::Alert {
        level: "bad".into(),
        key: "takeover-late".into(),
        title: "The change to the copy is not finished".into(),
        detail: format!("{why} Missed backups and copies start again once it is."),
        time: None,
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
    alerts.extend(crate::connect::storage::spare::late().map(late_takeover));
    let jobs = match read() {
        Ok(j) => j,
        Err(e) => {
            alerts.push(problem("jobs", e));
            return alerts;
        }
    };
    for (id, j) in jobs {
        alerts.extend(copies::alerts(Path::new(crate::copies::DIR), &id, &j));
        match load_in_window(&id, &j) {
            Ok(Some(b)) => {
                alerts.extend(
                    membership::with_cached_scope(&j, |scope| b.alerts(&id, &j, scope))
                        .unwrap_or_else(|_| {
                            let members: Vec<_> = b.entries().map(|r| r.member.clone()).collect();
                            b.alerts(&id, &j, membership::Scope::exact(&members))
                        }),
                );
            }
            Ok(None) => {}
            Err(e) => alerts.push(problem(&id, e)),
        }
    }
    alerts
}

fn perform(
    row: &mut Entry,
    route: &Route,
    log: &mut Log,
    run_id: &str,
    earliest_capture: Option<i64>,
) {
    match route {
        Route::Service(unit) => receipts::service(unit, row),
        Route::Workstation(alias, _) => receipts::dispatch(alias, row),
        Route::Volume(target, identity) => {
            let result = target.capture_point(identity, log).map(|point| {
                row.point = point.map(|id| Point::Media { id });
                format!("Verified storage backup of {}", row.member.name)
            });
            row.complete(result);
        }
        Route::Native(target) => {
            let result = target
                .capture_point(log, run_id, earliest_capture)
                .map(|point| {
                    row.point = Some(Point::Native { id: point.snapshot });
                    format!("Verified native backup of {}", row.member.name)
                });
            row.complete(result);
        }
        Route::Engine => unreachable!("Engine members use the grouped backup"),
    }
}

fn export(name: &str, stamp: &str, log: &mut Log) -> Res<String> {
    if !crate::validate::name_ok(name, 64) {
        return Err("Invalid export VM name".into());
    }
    let mut command = sys::cmd("/opt/backups/run.sh")?;
    command
        .args(["--vms", name])
        .env("AIRGAP_IMAGE_STAMP", stamp);
    stream_redacted(&mut command, log, &sys::cred_values()?)?;
    Ok("Image export finished".into())
}

fn vm_group(
    b: &mut Batch,
    indices: &[usize],
    job: &Job,
    snapshot: Option<&access::Snapshot>,
    log: &mut Log,
) {
    let names: Vec<String> = indices
        .iter()
        .map(|&i| b.results[i].member.name.clone())
        .collect();
    let names = names.iter().map(String::as_str).collect::<Vec<_>>();
    let request = crate::serve::api::new_id(now());
    let outcome = (|| -> Res<_> {
        // Use the same shared lock as the engine so both read the same primary selection.
        let directory = fs::File::open(crate::cloud::DIR).map_err(|e| e.to_string())?;
        let directory = OperationLock::of(directory);
        directory.lock_shared().map_err(|e| e.to_string())?;
        let registry = crate::cloud::Registry::load()?;
        let mut command = job.options.command_for(&names)?;
        command.env("AIRGAP_JOB_REQUEST", &request);
        copies::tell(&mut command)?;
        let cached;
        let snapshot = match snapshot {
            Some(snapshot) => Some(snapshot),
            None => {
                cached = access::Snapshot::read().ok();
                cached.as_ref()
            }
        };
        let identities: BTreeMap<_, _> = indices
            .iter()
            .filter_map(|&i| {
                let member = &b.results[i].member;
                snapshot?
                    .vmware_identity(member)
                    .map(|identity| (member.name.as_str(), identity))
            })
            .collect();
        if b.coverage && identities.len() != names.len() {
            return Err(
                "Automatic protection requires a current identity for each VMware VM.".into(),
            );
        }
        if !identities.is_empty() {
            command.env(
                "AIRGAP_VM_IDENTITIES",
                serde_json::to_string(&identities).map_err(|e| e.to_string())?,
            );
        }
        let result = stream_redacted(&mut command, log, &sys::cred_values()?);
        if let Err(error) = &result {
            log.line(error);
        }
        let receipt = receipts::EngineReceipt::read(&request, &names, registry.primary.as_deref());
        Ok((receipt, result))
    })();
    for &i in indices {
        let row = &mut b.results[i];
        match &outcome {
            Ok((receipt, _)) => receipt.record(row),
            Err(error) => row.update(State::Failed, format!("VM backup was not started. {error}")),
        }
    }
    if matches!(outcome, Ok((_, Err(_))))
        && indices.iter().all(|&i| b.results[i].state == State::Done)
    {
        b.issue =
            Some("The VMs committed but engine maintenance failed. Check the engine log.".into());
    }
}

#[derive(Clone, Copy)]
enum Run<'a> {
    Start,
    Catchup,
    Coverage,
    Manual {
        revision: &'a str,
        run: &'a str,
        members: &'a [usize],
        request: &'a str,
    },
}

struct Dispatch<'a> {
    mode: Run<'a>,
    scope: membership::Scope<'a>,
    initialize: bool,
    forests: Option<&'a forest::Scope>,
}

fn reconcile_outstanding(id: &str, batch: &Batch, t: i64) -> Res<()> {
    if batch.outstanding.is_empty() {
        return Ok(());
    }
    let _guard = lock()?;
    let mut current = load(id)?.ok_or("Job result is no longer available")?;
    if current.run_id != batch.run_id || current.started != batch.started {
        return Err("A newer backup started".into());
    }
    let mut changed = false;
    for row in &mut current.outstanding {
        let prior = (row.state, row.receipt.clone());
        receipts::reconcile(row, t);
        changed |= prior != (row.state, row.receipt.clone());
    }
    if changed {
        current.outstanding.retain(|r| r.state != State::Done);
        save(id, &current)?;
    }
    Ok(())
}

/// Connects the working store once a run, when the first system needs it. A system that keeps its
/// backups elsewhere is not held up by a NAS that is away.
fn store_ready(
    id: &str,
    route: &Route,
    known: &mut Option<Res<()>>,
    connect: impl FnOnce() -> Res<()>,
) -> Res<()> {
    // The image export writes to its own place.
    if id == IMAGE || !route.uses_store() {
        return Ok(());
    }
    known.get_or_insert_with(connect).clone()
}

fn process(
    id: &str,
    job: &Job,
    b: &mut Batch,
    dispatch: Dispatch<'_>,
    worker: &Worker,
    log: &mut Log,
) -> Res<()> {
    let Dispatch {
        mode,
        scope,
        initialize,
        forests,
    } = dispatch;
    let snapshot = scope.snapshot;
    let t = now();
    let retry = matches!(mode, Run::Catchup);
    if retry {
        reconcile_outstanding(id, b, t)?;
    }
    if !matches!(mode, Run::Manual { .. }) {
        let mut touched = vec![];
        for (i, row) in b.results.iter_mut().enumerate() {
            let previous = row.state;
            receipts::reconcile(row, t);
            if row.state != previous {
                touched.push(i);
            }
        }
        if !touched.is_empty() {
            publish(id, b, &touched)?
        }
        if retry && b.scheduled && !enabled(id) {
            return Ok(());
        }
    }
    let retry_members = retry && !initialize;
    let selected = match mode {
        Run::Manual { members, .. } => members.to_vec(),
        _ => b.eligible(scope, retry_members, t),
    };
    if selected.is_empty() {
        return Ok(());
    }
    let rows = selected
        .iter()
        .map(|&i| {
            let frozen = &b.results[i].member;
            let member = if retry_members || matches!(mode, Run::Manual { .. }) {
                scope.current(frozen).ok_or("Backup membership changed")?
            } else {
                frozen
            };
            Ok(member.clone())
        })
        .collect::<Res<Vec<_>>>()?;
    let routes = match snapshot {
        Some(s) => s.routes(&rows, &access::Resolution::Run),
        None => access::resolve(&rows, access::Resolution::Run)
            .unwrap_or_else(|e| vec![Err(e); rows.len()]),
    };
    let mut services = BTreeSet::new();
    let mut engines = vec![];
    let mut others = vec![];
    let mut misses = vec![];
    let mut store = None;
    for ((&i, member), route) in selected.iter().zip(rows).zip(routes) {
        b.results[i].member = member;
        let member = &b.results[i].member;
        let route = route.and_then(|route| {
            store_ready(id, &route, &mut store, crate::reconnect::store)?;
            if forests.is_some_and(|forest| forest.requires_probe(member)) {
                snapshot
                    .ok_or("No current source for the controller")?
                    .test_automatic_controller(member)?;
            }
            Ok(route)
        });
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
        let row = &mut b.results[i];
        let state = if matches!(mode, Run::Manual { .. }) && row.state == State::Failed {
            State::Failed
        } else {
            State::Missing
        };
        row.update(state, reason);
        log.line(&format!("{}: {}", row.member.name, row.message));
        misses.push(i);
    }
    if !misses.is_empty() {
        publish(id, b, &misses)?;
    }
    // Queue independent services first, then perform local volume and VM transfers.
    others.sort_by_key(|(_, r)| matches!(r, Route::Engine | Route::Volume(..) | Route::Native(_)));
    for (i, route) in others {
        if retry && !b.in_window(now()) {
            return Ok(());
        }
        let failed = (b.results[i].state == State::Failed).then_some(b.results[i].missed);
        let prepared = match &route {
            Route::Workstation(alias, host) => receipts::prepare_workstation(alias, host).map(Some),
            _ => Ok(None),
        };
        if retry && !b.in_window(now()) {
            return Ok(());
        }
        let row = &mut b.results[i];
        match prepared {
            Ok(receipt) => {
                row.begin(now(), Some(worker));
                row.receipt = receipt;
                publish(id, b, &[i])?;
                let row = &mut b.results[i];
                if id == IMAGE {
                    let stamp = crate::timefmt::stamp(row.attempt);
                    let result = export(&row.member.name, &stamp, log);
                    if result.is_ok() {
                        row.point = Some(Point::Vm {
                            id: stamp,
                            finished: now(),
                        });
                    }
                    row.complete(result);
                } else {
                    let earliest_capture = (b.coverage && !matches!(mode, Run::Manual { .. }))
                        .then(|| job.coverage.earliest_capture(now()));
                    perform(row, &route, log, &b.run_id, earliest_capture);
                }
            }
            Err(error) => row.update(State::Missing, error),
        }
        let row = &mut b.results[i];
        if matches!(mode, Run::Manual { .. })
            && row.state == State::Missing
            && let Some(missed) = failed
        {
            row.state = State::Failed;
            row.missed = missed;
        }
        log.line(&format!("{}: {}", row.member.name, row.message));
        publish(id, b, &[i])?;
    }
    if !engines.is_empty() && (!retry || b.in_window(now())) {
        for &i in &engines {
            b.results[i].begin(now(), Some(worker));
        }
        publish(id, b, &engines)?;
        vm_group(b, &engines, job, snapshot, log);
        publish(id, b, &engines)?;
    }
    Ok(())
}

pub(super) fn run(id: &str, retry: bool) -> Res<()> {
    run_mode(
        id,
        if retry { Run::Catchup } else { Run::Start },
        &mut Log::journal(),
    )
    .map(|_| ())
}

pub(super) fn manual(
    id: &str,
    revision: &str,
    run: &str,
    members: &[usize],
    request: &str,
    log: &mut Log,
) -> Res<String> {
    run_mode(
        id,
        Run::Manual {
            revision,
            run,
            members,
            request,
        },
        log,
    )
}

fn run_mode(id: &str, mut mode: Run<'_>, log: &mut Log) -> Res<String> {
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
    let serial = OperationLock::of(serial);
    if matches!(mode, Run::Start) {
        serial.lock().map_err(|e| e.to_string())?;
    } else if serial.try_lock().is_err() {
        return if matches!(mode, Run::Catchup) {
            Ok(String::new())
        } else {
            Err("This job already has a retry in progress. Review its latest result.".into())
        };
    }
    let worker = Worker::current()?;
    let Some(job) = read()?.remove(id) else {
        return if matches!(mode, Run::Catchup) {
            Ok(String::new())
        } else {
            Err("No job definition".into())
        };
    };
    validate_members(&job.members, !job.rules.is_empty())?;
    membership::validate_rules(&job.members, &job.rules)?;
    check_window(job.window_minutes)?;
    copies::owe(id, &job);
    let started = now();
    let before = load_in_window(id, &job)?;
    if matches!(mode, Run::Catchup) && before.as_ref().is_none_or(|batch| !batch.due(started)) {
        if !coverage_due(id, &job, before.as_ref(), started) {
            return Ok(String::new());
        }
        mode = Run::Coverage;
    }
    let needs_scan = matches!(mode, Run::Coverage)
        || (!job.rules.is_empty()
            && match mode {
                Run::Catchup => before.as_ref().is_some_and(|b| {
                    b.awaiting_membership(started)
                        && (!b.scheduled || enabled(id))
                        && b.pending_membership
                            .as_ref()
                            .is_none_or(|key| *key == membership::generation(&job))
                }),
                _ => true,
            });
    // Source removal takes the source lock before the job lock. Discovery runs
    // outside the job lock, then the dispatcher checks the saved definition again.
    let snapshot = needs_scan.then(|| membership::refresh(&job));
    let effective = snapshot.as_ref().map(|s| {
        s.as_ref()
            .map_err(Clone::clone)
            .and_then(|s| membership::expand(s, &job.members, &job.rules))
    });
    let mut scope = match &effective {
        Some(Ok(plan)) => plan.members.as_slice(),
        _ if job.rules.is_empty() => job.members.as_slice(),
        _ => &[],
    };
    let coverage_members;
    let mut coverage_context = None;
    if matches!(mode, Run::Coverage) {
        let snapshot = snapshot
            .as_ref()
            .ok_or("No coverage inventory scan")?
            .as_ref()
            .map_err(Clone::clone)?;
        let input = coverage_context.insert(CoverageContext::read(snapshot, now())?);
        coverage_members = coverage_scope(&read()?, id, snapshot, input, before.as_ref(), now());
        if coverage_members.is_empty() {
            return Ok(String::new());
        }
        scope = &coverage_members;
    }
    let scope = membership::Scope {
        members: scope,
        snapshot: snapshot.as_ref().and_then(|s| s.as_ref().ok()),
    };
    let mut initialize = false;
    let mut batch = {
        let _guard = lock()?;
        if read()?.get(id) != Some(&job) {
            return Err("The job changed during membership discovery. Run it again.".into());
        }
        let previous = if matches!(mode, Run::Manual { .. }) {
            load(id)?
        } else {
            load_in_window(id, &job)?
        };
        match mode {
            Run::Catchup => {
                let Some(batch) = previous else {
                    return Ok(String::new());
                };
                if let Some(key) = &batch.pending_membership
                    && *key == membership::generation(&job)
                    && batch.in_window(now())
                    && (!batch.scheduled || enabled(id))
                    && let Some(Ok(plan)) = &effective
                {
                    let members = plan.run_members(Some(&batch));
                    let mut resumed = Batch::with_members(
                        &job,
                        membership::Scope {
                            members: &members,
                            ..scope
                        },
                        batch.scheduled,
                        false,
                        batch.started,
                        Some(&batch),
                    );
                    resumed.run_id = batch.run_id;
                    resumed.until = batch.until;
                    resumed.worker = Some(worker.clone());
                    resumed.issue = plan.issue();
                    save(id, &resumed)?;
                    initialize = true;
                    resumed
                } else {
                    batch
                }
            }
            Run::Start | Run::Coverage => {
                let coverage = matches!(mode, Run::Coverage);
                if coverage && !coverage_due(id, &job, previous.as_ref(), now()) {
                    return Ok(String::new());
                }
                let scheduled = enabled(id);
                let mut batch = match &effective {
                    None => Batch::start(&job, scheduled, started, previous.as_ref()),
                    Some(plan) => {
                        let members = plan
                            .as_ref()
                            .ok()
                            .filter(|_| !coverage)
                            .map(|plan| plan.run_members(previous.as_ref()));
                        let mut batch = Batch::with_members(
                            &job,
                            membership::Scope {
                                members: members.as_deref().unwrap_or(scope.members),
                                ..scope
                            },
                            scheduled,
                            coverage,
                            started,
                            previous.as_ref(),
                        );
                        match plan {
                            Ok(plan) => batch.issue = plan.issue(),
                            Err(e) => {
                                batch.pending_membership = Some(membership::generation(&job));
                                batch.issue =
                                    Some(format!("Membership discovery did not finish. {e}"));
                            }
                        }
                        batch
                    }
                };
                batch.worker = Some(worker.clone());
                use ring::rand::{SecureRandom, SystemRandom};
                let mut random = [0u8; 16];
                SystemRandom::new()
                    .fill(&mut random)
                    .map_err(|_| "Cannot identify this backup run")?;
                batch.run_id = crate::repository::checksum(&random);
                save(id, &batch)?;
                batch
            }
            Run::Manual {
                revision,
                run,
                members,
                request,
            } => {
                let mut batch = previous.ok_or("No recorded run to retry")?;
                if super::revision(id, &job, &timers::view(id)) != revision {
                    return Err("The job changed. Review its latest result.".into());
                }
                if status(id).0 {
                    return Err("This job is already running.".into());
                }
                if let Some(Err(error)) = &effective {
                    return Err(error.clone());
                }
                batch.reviewed(scope, run, members)?;
                batch.manual_retry = Some(request.into());
                batch.manual_worker = Some(worker.clone());
                for i in members {
                    batch.results[*i].retry_action = Some(request.into());
                }
                save(id, &batch)?;
                batch
            }
        }
    };
    // Let a timer catch up absent members while other backups are still running.
    let _retry_lock = (!matches!(mode, Run::Start)).then_some(serial);
    process(
        id,
        &job,
        &mut batch,
        Dispatch {
            mode,
            scope,
            initialize,
            forests: coverage_context.as_ref().map(|input| &input.forests),
        },
        &worker,
        log,
    )?;
    let result = load(id)?.ok_or("Missing backup result")?;
    if let Run::Manual { members, .. } = mode {
        let done = members
            .iter()
            .filter(|i| result.results[**i].state == State::Done)
            .count();
        let pending = members
            .iter()
            .filter(|i| result.results[**i].state == State::Queued)
            .count();
        let mut msg = format!("{done} of {} selected systems backed up.", members.len());
        if pending > 0 {
            msg.push_str(&format!(" {pending} awaiting confirmation."));
        }
        msg.push_str(" See the latest job result for details.");
        return if members.iter().any(|i| {
            matches!(
                result.results[*i].state,
                State::Failed | State::Missing | State::Unconfirmed
            )
        }) {
            Err(msg)
        } else {
            Ok(msg)
        };
    }
    log.line(
        result.document(now())?["message"]
            .as_str()
            .unwrap_or_default(),
    );
    if result.issue.is_some()
        || result
            .results
            .iter()
            .any(|e| matches!(e.state, State::Failed | State::Unconfirmed))
    {
        return Err("A backup failed. Check the individual systems in Jobs.".into());
    }
    Ok(String::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launchers_match_the_packaged_units_and_preserve_custom_jobs() {
        let unit = include_str!("../../../etc/systemd/system/airgap-engine-backup.service");
        let cmd = unit
            .lines()
            .find_map(|s| s.strip_prefix("ExecStart="))
            .unwrap();
        assert_eq!(cmd, "/usr/bin/airgap-engine backup");
        assert!(stock_command(ENGINE, &format!("{{ argv[]={cmd} ; }}")));
        assert!(stock_command(IMAGE, "argv[]=/opt/backups/run.sh ;"));
        assert!(!stock_command(
            ENGINE,
            &format!("argv[]={cmd} --vms custom ;")
        ));
        assert!(!stock_command(
            ENGINE,
            &format!("argv[]={cmd} ; argv[]=extra ;")
        ));
        for id in [ENGINE, IMAGE] {
            let body = launcher(id);
            assert!(body.contains("exec /usr/bin/airgap-console run-job "));
            assert!(body.ends_with(&format!("airgap-job {id}\n")));
        }
    }

    #[test]
    fn a_nas_that_is_away_stops_only_the_systems_whose_backups_go_there() {
        let mut known = None;
        let mut asked = 0;
        let mut ready = |id: &str, route: &Route| {
            store_ready(id, route, &mut known, || {
                asked += 1;
                Err("Office NAS is not connected".into())
            })
        };
        let elsewhere = [
            Route::Service("backup-database".into()),
            Route::Workstation("desk".into(), "desk.example".into()),
        ];
        for route in &elsewhere {
            ready("airgap-job@nightly", route).unwrap();
        }
        ready(IMAGE, &Route::Engine).unwrap();
        for _ in 0..2 {
            let error = ready("airgap-job@nightly", &Route::Engine).unwrap_err();
            assert!(error.contains("not connected"), "{error}");
        }
        assert_eq!(asked, 1);
    }

    #[test]
    fn nothing_starts_while_a_takeover_cannot_be_finished() {
        let started = std::cell::Cell::new(false);
        let start = || {
            started.set(true);
            Ok(())
        };
        let error = dispatch_after(|| Err("disk full".into()), start).unwrap_err();
        assert!(error == "disk full" && !started.get());
        dispatch_after(|| Ok(()), start).unwrap();
        assert!(started.get());
        let alert = late_takeover("disk full".into());
        assert!(alert.level == "bad" && alert.detail.starts_with("disk full"));
    }
}
