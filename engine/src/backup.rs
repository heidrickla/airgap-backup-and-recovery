//! The daily job: each VM is cloned powered off, each of the clone's flat disks streams from the
//! datastore straight into the store (nothing lands on the local disk), the hardware manifest
//! and the clone's .vmx and .nvram join the same snapshot, and the clone is destroyed. Then GFS
//! retention and garbage collection.

use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};

use crate::exec::{self, LOCAL, Spec};
use crate::govc::{BackupSource, ClonedVm, Govc, Hardware};
use crate::hash::HashBackend;
use crate::hashsel::{self, Plan};
use crate::journal::{self, Journal, Resource};
use crate::operation_lock::OperationLock;
use crate::paths::{CLONE_PREFIX, STATE_DIR, valid_vm_name};
use crate::store::crypto::to_hex;
use crate::store::retention::POLICY;
use crate::store::retention_guard::{Pins, Points};
use crate::store::snapshot::{FileEntry, Snapshot, split_name};
use crate::store::{IngestStats, Repo};
use crate::util::{Res, gb, log, rfc3339, stamp, unix_now};
use crate::vmware_identity::VmwareIdentity;

#[derive(Debug, Clone, Serialize)]
pub struct VmResult {
    pub vm: String,
    pub ok: bool,
    pub error: Option<String>,
    /// The step the VM's backup was in when it failed (`step`); none when it succeeded.
    pub step: Option<String>,
    pub snapshot: Option<String>,
    /// Bytes read from the datastore (the disks' full capacity, zeros included).
    pub logical_bytes: u64,
    /// Bytes of new, unique plaintext chunks.
    pub new_bytes: u64,
    /// Bytes the new chunks take sealed in packs.
    pub stored_bytes: u64,
    pub chunks: u64,
    pub new_chunks: u64,
    pub seconds: u64,
    /// Bytes per second the disk download delivered.
    pub ingest_bytes_per_s: f64,
    pub hash_backend: String,
    /// Source consistency at capture. None when the run failed.
    pub consistency: Option<String>,
    /// How the disks were read: `hotadd`, `nbdssl`, `http-range` or `clone-download`.
    pub transport: Option<String>,
    /// Removals that failed for this VM (a snapshot left on it, a clone not destroyed); each
    /// stays in the journal until reconcile removes it.
    pub cleanup_errors: Vec<String>,
}

/// The step the current VM's backup is in, so a failure names where it failed.
static STEP: std::sync::Mutex<&'static str> = std::sync::Mutex::new("");

/// Marks the step the current VM's backup has reached.
pub fn step(s: &'static str) {
    *STEP.lock().unwrap_or_else(|e| e.into_inner()) = s;
}

fn current_step() -> String {
    STEP.lock().unwrap_or_else(|e| e.into_inner()).to_string()
}

/// A snapshot's consistency and read transport in the dashboard's words.
pub fn labels(meta: &Value) -> (String, String) {
    let consistency = match meta["consistency"].as_str() {
        Some(
            value @ ("powered-off" | "suspended" | "quiesced" | "running-no-tools"
            | "tools-stopped" | "quiesce-failed" | "running-unquiesced" | "not-quiesced"),
        ) => value,
        Some("crash" | "crash-consistent") => "crash",
        _ => "not-quiesced",
    };
    let transport = meta["read_via"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| match meta["transport"].as_str() {
            // Snapshots from before read_via was recorded.
            Some(t) if t.contains("http range") => "http-range".into(),
            _ => "clone-download".into(),
        });
    (consistency.to_string(), transport)
}

/// logical / stored, two places; `None` when nothing was stored.
pub fn ratio(logical: u64, stored: u64) -> Option<f64> {
    (stored > 0).then(|| (logical as f64 / stored as f64 * 100.0).round() / 100.0)
}

/// Counts bytes and hashes the whole stream as it passes, so a restore can be proved
/// byte-identical to what was read.
struct Tee<R> {
    inner: R,
    n: u64,
    h: blake3::Hasher,
}

impl<R: Read> Read for Tee<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let k = self.inner.read(buf)?;
        self.n += k as u64;
        self.h.update(&buf[..k]);
        Ok(k)
    }
}

pub fn run(vms: &[String], opts: &Options) -> Res<bool> {
    for v in vms {
        if !valid_vm_name(v) {
            return Err(format!("bad VM name {v:?}"));
        }
    }
    let job = journal::job("backup", None)?;
    let started = job.started;
    let run = stamp(started);
    // A killed batch still belongs to its originating console request.
    journal::note(json!({"requested": vms, "job_request": crate::destinations::job_request()}));
    let history = Path::new(STATE_DIR).join("runs.jsonl");
    match run_locked(&job, vms, opts, &run, started) {
        Ok((repo, summary, ok)) => {
            let result = publish_run(&history, summary, |row| write_state(&repo, Some(row)));
            job.end(
                ok && result.is_ok(),
                result.as_ref().err().map(String::as_str),
            );
            result.map(|()| ok)
        }
        Err(e) => {
            // An early error still leaves a record and nothing of ours behind.
            log(&format!("run {run}: FAILED: {e}"));
            let vms_asked = vms;
            job.sweep();
            let finished = unix_now();
            let vms: Vec<Value> = match Journal::default_path().state() {
                Ok(st) => st
                    .get(&job.id)
                    .map(|s| {
                        s.notes
                            .iter()
                            .filter_map(|n| n.get("vm_result").cloned())
                            .collect()
                    })
                    .unwrap_or_default(),
                // `requested` still names every VM, so the console's alert stands.
                Err(x) => {
                    log(&format!("run {run}: {x}"));
                    Vec::new()
                }
            };
            let row = json!({
                "run": run, "started": rfc3339(started), "finished": rfc3339(finished),
                "seconds": finished.saturating_sub(started), "ok": false, "error": e, "requested": vms_asked, "vms": vms, "job_request":crate::destinations::job_request(),
                "cleanup": {"errors": journal::take_cleanup_errors(),
                            "leftovers": journal::leftovers_json(&Journal::default_path())},
            });
            if let Err(x) = append_run(&history, &row) {
                log(&format!("runs.jsonl: {x}"));
            }
            update_backups_json(|v| v["last_run"] = row.clone());
            job.end(false, Some(&e));
            Err(e)
        }
    }
}

fn append_run(history: &Path, row: &Value) -> Res<()> {
    let bytes = serde_json::to_vec(row).map_err(|e| e.to_string())?;
    crate::util::append_line(history, &bytes, true)
}

// A failed dashboard refresh cannot replace the durable per-VM outcomes with
// an early-failure row. The job still reports that publication failed.
fn publish_run(history: &Path, row: Value, refresh: impl FnOnce(Value) -> Res<()>) -> Res<()> {
    append_run(history, &row)?;
    refresh(row)
}

fn run_locked(
    job: &journal::JobGuard,
    vms: &[String],
    opts: &Options,
    run: &str,
    started: u64,
) -> Res<(Repo, Value, bool)> {
    // Packs being written live in the store's tmp/ until they are renamed into place.
    let mut repo = crate::store::open_default()?;
    let temporary: Vec<_> = repo
        .temporary_directories()
        .map(|dir| Resource::StoreTmp {
            dir: dir.display().to_string(),
            since: started,
        })
        .collect();
    for resource in &temporary {
        journal::acquire(resource.clone())?;
    }
    let g = Govc::from_creds()?;
    let expected = match std::env::var("AIRGAP_VM_IDENTITIES") {
        Ok(value) => {
            serde_json::from_str::<std::collections::BTreeMap<String, VmwareIdentity>>(&value)
                .map_err(|_| "Invalid selected VM identities")?
        }
        Err(std::env::VarError::NotPresent) => Default::default(),
        Err(_) => return Err("Invalid selected VM identities".into()),
    };
    let instance = match g.vcenter_instance() {
        Ok(instance) => instance,
        Err(e) => {
            log(&format!("Cannot establish vCenter identity: {e}"));
            None
        }
    };
    // The inventory always covers the default list, so a run of a few VMs keeps the others' rows.
    let mut listed = crate::paths::default_vms()?;
    listed.extend(
        vms.iter()
            .filter(|v| !listed.contains(v))
            .cloned()
            .collect::<Vec<_>>(),
    );
    let inv = match crate::inventory::refresh(&g, &listed) {
        Ok(v) => v,
        Err(e) => {
            log(&format!("vCenter inventory not read: {e}"));
            Value::Null
        }
    };
    let use_proxies = !inv.is_null()
        && opts.transport != Transport::Clone
        && matches!(
            opts.via,
            crate::vadp::ReadVia::Auto | crate::vadp::ReadVia::HotAdd
        );
    let mut proxies = crate::proxy::Session::start(&g, inv, use_proxies);
    log(&format!("run {run}: {}", vms.join(", ")));
    let repo_start = repo.bytes();
    let mut results = Vec::new();
    let mut workers = hashsel::Session::start(run);
    for vm in vms {
        let t0 = Instant::now();
        let plan = workers.plan_for(vm);
        log(&format!("{vm}: hashing on {} ({})", plan.name(), plan.why));
        step("preflight");
        let r = g
            .backup_source(vm, instance.as_deref(), expected.get(vm))
            .and_then(|source| backup_vm(&g, &mut repo, &source, run, &plan, opts, &mut proxies));
        workers.absorb(&plan);
        let secs = t0.elapsed().as_secs();
        let res = match r {
            Ok((snap, st, rate)) => {
                let (consistency, transport) = repo
                    .load_snapshot(&snap)
                    .map(|x| labels(&x.meta))
                    .map(|(c, t)| (Some(c), Some(t)))
                    .unwrap_or((None, None));
                log(&format!(
                    "{vm}: done in {secs} s: {} GB logical, read at {:.0} MB/s, {} GB new, {} GB stored, {} chunks ({} new), hashed on {}",
                    gb(st.bytes),
                    rate / 1e6,
                    gb(st.new_bytes),
                    gb(st.stored_bytes),
                    st.chunks,
                    st.new_chunks,
                    plan.name()
                ));
                VmResult {
                    vm: vm.clone(),
                    ok: true,
                    error: None,
                    step: None,
                    snapshot: Some(snap),
                    logical_bytes: st.bytes,
                    new_bytes: st.new_bytes,
                    stored_bytes: st.stored_bytes,
                    chunks: st.chunks,
                    new_chunks: st.new_chunks,
                    seconds: secs,
                    ingest_bytes_per_s: rate,
                    hash_backend: plan.name(),
                    consistency,
                    transport,
                    cleanup_errors: Vec::new(),
                }
            }
            Err(e) => {
                let at = current_step();
                log(&format!("{vm}: FAILED at {at}: {e}"));
                VmResult {
                    vm: vm.clone(),
                    ok: false,
                    error: Some(e),
                    step: Some(at),
                    snapshot: None,
                    logical_bytes: 0,
                    new_bytes: 0,
                    stored_bytes: 0,
                    chunks: 0,
                    new_chunks: 0,
                    seconds: secs,
                    ingest_bytes_per_s: 0.0,
                    hash_backend: plan.name(),
                    consistency: None,
                    transport: None,
                    cleanup_errors: Vec::new(),
                }
            }
        };
        let mut res = res;
        res.cleanup_errors = journal::take_cleanup_errors();
        // Progress reconcile can report if the run dies before its end.
        journal::note(json!({"vm_result": res}));
        results.push(res);
    }
    let rates: Vec<f64> = results
        .iter()
        .filter(|r| r.ok && r.ingest_bytes_per_s > 0.0)
        .map(|r| r.ingest_bytes_per_s)
        .collect();
    let ingest = (!rates.is_empty()).then(|| rates.iter().sum::<f64>() / rates.len() as f64);
    workers.finish(ingest);
    proxies.finish(&g);
    // Read vCenter again, so the dashboard shows what the run changed (CBT turned on, above all).
    if let Err(e) = crate::inventory::refresh(&g, &listed) {
        log(&format!("vCenter inventory not re-read after the run: {e}"));
    }
    let pruned = apply_retention(&mut repo);
    for resource in &temporary {
        journal::release(resource, "every writer finished");
    }
    // Anything this run still holds (a removal that failed earlier) gets one more try.
    job.sweep();
    let mut cleanup_errors: Vec<String> = results
        .iter()
        .flat_map(|r| r.cleanup_errors.iter().map(|e| format!("{}: {e}", r.vm)))
        .collect();
    cleanup_errors.extend(journal::take_cleanup_errors());
    let finished = unix_now();
    let logical: u64 = results.iter().map(|r| r.logical_bytes).sum();
    let stored: u64 = results.iter().map(|r| r.stored_bytes).sum();
    let ok = results.iter().all(|r| r.ok) && pruned.is_ok();
    let summary = json!({
        "run": run,
        "started": rfc3339(started),
        "finished": rfc3339(finished),
        "seconds": finished.saturating_sub(started),
        "ok": ok,
        "requested": vms,
        "job_request":crate::destinations::job_request(),
        "logical_bytes": logical,
        "stored_bytes": stored,
        "dedup_ratio": ratio(logical, stored),
        "repo_bytes_before": repo_start,
        "repo_bytes": repo.bytes(),
        "retention": match &pruned { Ok(v) => v.clone(), Err(e) => json!({"error": e}) },
        "vms": results,
        "cleanup": {"errors": cleanup_errors, "leftovers": journal::leftovers_json(&Journal::default_path())},
    });
    log(&format!(
        "run {run}: {} of {} VMs ok, {} GB read, {} GB stored, repository {} GB",
        results.iter().filter(|r| r.ok).count(),
        results.len(),
        gb(logical),
        gb(stored),
        gb(repo.bytes())
    ));
    Ok((repo, summary, ok))
}

/// Deletes the snapshots GFS retention no longer keeps, per VM, then collects garbage. A mounted
/// snapshot is held (not deleted) and pins its packs for the GC; nothing else waits on mounts.
/// The outcome goes to `gc.json`, which `backups.json` reports, so a GC that stopped or was
/// deferred for days shows on the console.
///
/// A copy to a second place can read the store for an hour, so a finished backup does not wait for
/// it: this cleanup is put off, and the next run does it. A server whose jobs copy nothing waits
/// for its readers as it always did.
pub fn apply_retention(repo: &mut Repo) -> Res<Value> {
    let copies = Path::new(crate::copies::DIR).exists();
    let lock = scheduled_lock(Path::new(crate::util::GC_LOCK), copies);
    delete_points(repo, Points::Scheduled(Some(POLICY)), lock)
}

/// The same cleanup when a person asked for it. It waits until nobody reads the store.
pub fn retention_now(repo: &mut Repo) -> Res<Value> {
    let lock = crate::util::gc_lock(false).map(Some);
    delete_points(repo, Points::Scheduled(Some(POLICY)), lock)
}

fn scheduled_lock(path: &Path, copies: bool) -> Res<Option<OperationLock>> {
    if copies {
        crate::util::try_lock_at(path)
    } else {
        crate::util::lock_at(path, false, "the GC lock").map(Some)
    }
}

/// Deletes exactly these snapshots, with every check scheduled retention makes: what stays must
/// read, the offsite copy must be current, and a mounted or held one is left.
pub fn delete_chosen(repo: &mut Repo, names: &[String]) -> Res<Value> {
    let lock = crate::util::gc_lock(false).map(Some);
    delete_points(repo, Points::Named(names), lock)
}

/// `lock` is the GC lock, or None while a reader has it.
fn delete_points(
    repo: &mut Repo,
    points: Points<'_>,
    lock: Res<Option<OperationLock>>,
) -> Res<Value> {
    let mut mounted = Vec::new();
    let r = match lock {
        Ok(None) => Ok(retention_deferred(
            "a copy or another task is reading the backups. The next run cleans up".into(),
        )),
        Ok(Some(_gc)) => match crate::mount::active() {
            Ok(active) => {
                // The exclusive lock prevents a mount from loading an index during cleanup.
                mounted = active.into_iter().map(|(name, _)| name).collect();
                let pending = journal::pending_store_deletions()
                    .map_err(|e| format!("read pending deletions: {e}"));
                let uncopied = crate::destinations::awaiting_copy()
                    .map_err(|e| format!("read the copies still to make: {e}"));
                match pending.and_then(|pending| Ok((pending, uncopied?))) {
                    Ok((pending, uncopied)) => collect_after(
                        repo,
                        Pins {
                            mounted: &mounted,
                            pending: &pending,
                            uncopied: &uncopied,
                        },
                        points,
                        crate::offsite::cleanup::before_cleanup,
                    ),
                    Err(e) => Ok(retention_deferred(e)),
                }
            }
            Err(e) => Ok(retention_deferred(format!("read active mounts: {e}"))),
        },
        Err(e) => Ok(retention_deferred(format!("acquire GC lock: {e}"))),
    };
    let now = unix_now();
    let path = Path::new(STATE_DIR).join("gc.json");
    let recorded = crate::util::update_json_with(&path, |cur| {
        Ok(gc_record(cur.ok().flatten(), &r, &mounted, now))
    });
    if let Err(e) = recorded {
        log(&format!("gc.json not written: {e}"));
    }
    r
}

fn retention_deferred(reason: String) -> Value {
    log(&format!("retention and GC deferred: {reason}"));
    json!(crate::store::retention_guard::RetentionReport::deferred(
        reason
    ))
}

#[cfg(test)]
fn retain_and_collect(repo: &mut Repo, mounted: &[String], pending: &[String]) -> Res<Value> {
    let pins = Pins {
        mounted,
        pending,
        uncopied: &[],
    };
    collect_after(repo, pins, Points::Scheduled(Some(POLICY)), |_| Ok(()))
}

fn collect_after(
    repo: &mut Repo,
    pins: Pins<'_>,
    points: Points<'_>,
    confirm: impl FnOnce(&Repo) -> Res<()>,
) -> Res<Value> {
    let retention = repo.collect_after(pins, points, confirm)?;
    let gc = &retention.gc;
    match (&gc.deferred, &gc.blocked) {
        (Some(why), _) => log(&format!("gc deferred: {why}")),
        (_, Some(b)) => log(&format!("gc blocked by {}: {}", b.snapshot, b.error)),
        (None, None) => log(&format!(
            "gc: {} live chunks, {} dead and {} compacted packs deleted, {} written, {} GB freed, {} packs pinned by {} mount(s)",
            gc.live_chunks,
            gc.dead_packs_deleted,
            gc.compacted_packs,
            gc.packs_written,
            gb(gc.bytes_freed),
            gc.pinned_packs,
            gc.pinned_snapshots.len()
        )),
    }
    if let Some(why) = &gc.compaction_skipped {
        log(&format!("gc: compaction stopped: {why}"));
    }
    for e in &gc.errors {
        log(&format!("gc: {e}"));
    }
    serde_json::to_value(retention).map_err(|e| e.to_string())
}

/// gc.json after one GC: the last finished one, when deferral or failure began (kept across
/// runs until a GC finishes), and the last report or error.
pub fn gc_record(prev: Option<Value>, r: &Res<Value>, mounted: &[String], now: u64) -> Value {
    let prev = prev.unwrap_or(Value::Null);
    let since = |key: &str| {
        prev[key]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| rfc3339(now))
    };
    let mut v = json!({"schema": 1, "updated": rfc3339(now), "mounted": mounted,
                       "last_finished": prev["last_finished"], "deferred_since": null,
                       "deferred_reason": null, "failing_since": null, "last_error": null,
                       "blocked": null, "blocked_since": null, "last": prev["last"]});
    match r {
        Ok(x) if x["gc"]["blocked"].is_object() => {
            v["blocked_since"] = json!(since("blocked_since"));
            v["blocked"] = x["gc"]["blocked"].clone();
            v["last"] = x.clone();
        }
        Ok(x) if x["gc"]["deferred"].is_string() => {
            v["deferred_since"] = json!(since("deferred_since"));
            v["deferred_reason"] = x["gc"]["deferred"].clone();
            v["last"] = x.clone();
        }
        Ok(x) => {
            v["last_finished"] = json!(rfc3339(now));
            v["last"] = x.clone();
        }
        Err(e) => {
            v["failing_since"] = json!(since("failing_since"));
            v["last_error"] = json!(e);
            v["deferred_since"] = prev["deferred_since"].clone();
            v["deferred_reason"] = prev["deferred_reason"].clone();
            v["blocked_since"] = prev["blocked_since"].clone();
            v["blocked"] = prev["blocked"].clone();
        }
    }
    v
}

/// Rewrites `backups.json`: the last run (kept from the previous file when `last` is None) and
/// every snapshot in the store, grouped by VM, newest first.
pub fn write_state(repo: &Repo, last: Option<Value>) -> Res<()> {
    let path = Path::new(STATE_DIR).join("backups.json");
    let mut vms: serde_json::Map<String, Value> = Default::default();
    let mut native = Vec::new();
    let mut names = repo.list_snapshots()?;
    names.reverse();
    let now = unix_now();
    for n in names {
        let Some((run, vm)) = split_name(&n) else {
            continue;
        };
        // An unreadable manifest is left out here and reported in `health.unreadable_snapshots`.
        let (s, hold, fingerprint) = match repo.load_snapshot_and_hold(&n) {
            Ok(snapshot) => snapshot,
            Err(e) => {
                log(&format!("backups.json: {e}"));
                continue;
            }
        };
        if s.meta["source_kind"] == "native" {
            if let Some(point) = crate::native::point(&s) {
                native.push(point);
            }
            continue;
        }
        let (consistency, transport) = labels(&s.meta);
        let row = json!({
            "consistency": consistency,
            "transport": transport,
            "snapshot": n,
            "run": run,
            "time": s.time,
            "logical_bytes": s.logical_bytes(),
            "files": s.files.iter().map(|f| json!({"name": f.name, "bytes": f.size, "chunks": f.chunks.len()})).collect::<Vec<_>>(),
            "stats": s.meta["stats"],
            "ingest_bytes_per_s": s.meta["ingest_bytes_per_s"],
            "hash_backend": s.meta["hash_backend"],
            "vmware_identity": s.meta["vmware_identity"],
            "captured_at": s.meta["captured_at"],
            "map_fingerprint": fingerprint,
            "rollup": crate::store::rollup::status(&s, hold, now),
        });
        vms.entry(vm.to_string())
            .or_insert_with(|| Value::Array(vec![]))
            .as_array_mut()
            .expect("array")
            .push(row);
    }
    let health = crate::health::report(repo);
    // Under the file's lock, so `list` and a run's own write cannot lose each other's last run.
    crate::util::update_json_with(&path, |old| {
        let old = old.ok().flatten().unwrap_or(Value::Null);
        let last = last.unwrap_or_else(|| old["last_run"].clone());
        // An unreadable journal keeps the leftovers last written: an empty list would clear
        // their alert while they stand.
        // An unreadable site file keeps the list last written, for the same reason.
        let configured = match crate::paths::default_vms() {
            Ok(v) => json!(v),
            Err(e) => {
                log(&format!("backups.json configured_vms kept: {e}"));
                old["configured_vms"].clone()
            }
        };
        let leftovers = match journal::leftovers(&Journal::default_path()) {
            Ok(l) => json!(l),
            Err(e) => {
                log(&format!("backups.json leftovers kept: {e}"));
                old["leftovers"].clone()
            }
        };
        Ok(json!({
            "schema": 1,
            "vmware_identity_version": 1,
            "updated": rfc3339(unix_now()),
            "store": store_state(repo, unix_now()),
            "last_run": last,
            "vms": vms,
            "native": native,
            "health": health,
            "leftovers": leftovers,
            // A VM a failed run left owed stops being owed once it is not configured.
            "configured_vms": configured,
        }))
    })
    .map(|_| ())
}

pub(crate) fn promote_rollup(name: &str, days: &str) -> Res<Value> {
    let duration = crate::store::rollup::request(name, days)?;
    let _job = lock_rollup(crate::util::engine_lock, &Journal::default_path())?;
    let _gc = crate::util::gc_lock(false)?;
    let repo = crate::store::open_default()?;
    let report = repo.promote_rollup(name, duration, unix_now())?;
    if repo.rollup_until(name)? != report["requested_until"].as_u64() {
        return Err("rollup hold could not be confirmed after publication".into());
    }
    write_state(&repo, None)
        .map_err(|e| format!("rollup hold is saved. Cannot refresh backups.json: {e}"))?;
    Ok(report)
}

fn lock_rollup(
    lock: impl FnOnce() -> Res<crate::operation_lock::OperationLock>,
    journal: &Journal,
) -> Res<crate::operation_lock::OperationLock> {
    let engine = lock()?;
    require_clear_rollup_journal(journal)?;
    Ok(engine)
}

fn require_clear_rollup_journal(journal: &Journal) -> Res<()> {
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(&journal.path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("cannot read engine journal for rollup: {e}")),
    };
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("rollup requires a regular engine journal".into());
    }
    let mut rows = Vec::new();
    for (index, line) in BufReader::new(file).split(b'\n').enumerate() {
        let line = line.map_err(|e| format!("cannot read engine journal for rollup: {e}"))?;
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let row: journal::Row = serde_json::from_slice(&line).map_err(|_| {
            format!(
                "rollup requires a readable engine journal. Invalid row {}.",
                index + 1
            )
        })?;
        rows.push(row);
    }
    let state = journal::fold(&rows);
    let plan = journal::plan(&state, &journal::alive);
    if !plan.remove.is_empty() || !plan.end.is_empty() || !plan.running.is_empty() {
        return Err(
            "rollup requires a clear engine journal. Resolve pending reconciliation first.".into(),
        );
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn rollup_preflight_refuses_pending_or_unreadable_journal() {
    let temp = crate::testdir::TempDir::new("vm-rollup-journal");
    let journal = Journal::at(&temp.0);
    assert!(require_clear_rollup_journal(&journal).is_ok());
    let target = temp.0.join("journal-empty");
    std::fs::write(&target, b"").unwrap();
    std::os::unix::fs::symlink(&target, &journal.path).unwrap();
    assert!(
        require_clear_rollup_journal(&journal)
            .unwrap_err()
            .contains("cannot read engine journal")
    );
    std::fs::remove_file(&journal.path).unwrap();
    for live in [false, true] {
        let mut started = journal::Row::new("started", "incomplete");
        if live {
            let pid = std::process::id();
            started.pid = Some(pid);
            started.pid_start = journal::pid_start(pid);
            started.boot = Some(journal::boot_id());
            assert!(journal::alive(&started));
        }
        journal.append(&started).unwrap();
        assert!(
            require_clear_rollup_journal(&journal)
                .unwrap_err()
                .contains("pending reconciliation")
        );
        std::fs::remove_file(&journal.path).unwrap();
    }
    let mut row = journal::Row::new("acquired", "sample");
    row.id = Some(1);
    row.res = Some(Resource::StoreSnapshot {
        name: "20261214-000000_vm".into(),
    });
    journal.append(&row).unwrap();
    assert!(
        require_clear_rollup_journal(&journal)
            .unwrap_err()
            .contains("pending reconciliation")
    );
    row.row = "released".into();
    journal.append(&row).unwrap();
    assert!(require_clear_rollup_journal(&journal).is_ok());
    std::fs::write(&journal.path, b"{\"row\":").unwrap();
    assert!(
        require_clear_rollup_journal(&journal)
            .unwrap_err()
            .contains("Invalid row 1")
    );

    let bad_lock = || crate::util::lock_at(&temp.0, false, "test rollup lock");
    assert!(
        lock_rollup(bad_lock, &journal)
            .unwrap_err()
            .contains("lock file")
    );
}

/// backups.json's `store`: the store's size with `bytes_at`, the moment it was read, as one
/// observation, whatever wrote the file (a backup run, GC or a listing).
fn store_state(repo: &Repo, now: u64) -> Value {
    json!({
        "path": repo.logical_root(),
        "bytes": repo.bytes(),
        "bytes_at": rfc3339(now),
        "packs": repo.packs.len(),
        "chunks": repo.index.len(),
        "format": format!("{} v{}", repo.cfg.format, repo.cfg.version),
        "chunker": {"min": repo.cfg.chunk_min, "avg": repo.cfg.chunk_avg, "max": repo.cfg.chunk_max},
        "compression": repo.cfg.compression,
        "cipher": repo.cfg.cipher,
        "policy": {"daily": POLICY.daily, "weekly": POLICY.weekly, "monthly": POLICY.monthly, "annual": POLICY.annual},
    })
}

/// Rewrites fields of `backups.json` in place under its lock (no store needed); nothing when it
/// does not exist, and an unreadable one is left for the next `write_state` to rebuild.
pub fn update_backups_json(f: impl FnOnce(&mut Value)) {
    const ABSENT: &str = "backups.json does not exist yet";
    let path = Path::new(STATE_DIR).join("backups.json");
    let r = crate::util::update_json(&path, |cur| {
        let mut v = cur.ok_or(ABSENT)?;
        f(&mut v);
        v["updated"] = json!(rfc3339(unix_now()));
        Ok(v)
    });
    match r {
        Err(e) if e != ABSENT => log(&format!("backups.json: {e}")),
        _ => {}
    }
}

/// After a reconcile: `leftovers` in backups.json from the journal as it now stands.
pub fn refresh_leftovers() {
    match journal::leftovers(&Journal::default_path()) {
        Ok(l) => update_backups_json(|v| v["leftovers"] = json!(l)),
        // Left as written: an empty list would clear the leftovers' alert while they stand.
        Err(e) => log(&format!("backups.json leftovers kept: {e}")),
    }
}

/// A backup run that died (killed at its time limit, crashed, the VM restarted): reconcile
/// writes its `runs.jsonl` line, with the VMs it finished and what was cleaned up after it, and
/// makes it `last_run` in backups.json.
pub fn record_dead_run(s: &journal::JobState, rep: &journal::Report) {
    let leftovers = journal::leftovers_json(&Journal::default_path());
    let Some(row) = dead_run_row(s, rep, unix_now(), leftovers) else {
        return;
    };
    if let Err(e) = append_run(&Path::new(STATE_DIR).join("runs.jsonl"), &row) {
        log(&format!("runs.jsonl: {e}"));
    }
    update_backups_json(|v| v["last_run"] = row);
}

/// The `runs.jsonl` line of a backup run that died.
fn dead_run_row(
    s: &journal::JobState,
    rep: &journal::Report,
    now: u64,
    leftovers: Value,
) -> Option<Value> {
    let st = s.started.as_ref()?;
    let vms: Vec<Value> = s
        .notes
        .iter()
        .filter_map(|n| n.get("vm_result").cloned())
        .collect();
    let sum = |k: &str| vms.iter().map(|v| v[k].as_u64().unwrap_or(0)).sum::<u64>();
    let (logical, stored) = (sum("logical_bytes"), sum("stored_bytes"));
    let mine = |v: &Vec<Value>| -> Vec<Value> {
        v.iter()
            .filter(|x| x["job"].as_str() == Some(st.job.as_str()))
            .cloned()
            .collect()
    };
    let failed = mine(&rep.failed);
    let row = json!({
        "run": st.run, "started": rfc3339(st.ts), "finished": rfc3339(now),
        "seconds": now.saturating_sub(st.ts), "ok": false, "ended": "killed",
        "error": "the run died before it finished (killed at its time limit, crashed, or the VM restarted); reconcile recorded it",
        "logical_bytes": logical, "stored_bytes": stored, "dedup_ratio": ratio(logical, stored),
        "requested": s.notes.iter().find_map(|n| n.get("requested").cloned()),
        "job_request": s.notes.iter().find_map(|n| n.get("job_request").cloned()),
        "vms": vms,
        "cleanup": {
            "removed": mine(&rep.removed),
            "errors": failed.iter().map(|f| format!("{}: {}", f["what"].as_str().unwrap_or(""), f["error"].as_str().unwrap_or(""))).collect::<Vec<_>>(),
            "leftovers": leftovers,
        },
    });
    Some(row)
}

/// Whether a snapshot can be used as a CBT base.
enum Standing {
    Sound(Box<Snapshot>),
    /// A failed snapshot a job still has to delete (journaled `store-snapshot`).
    Pending,
    Unreadable(String),
    /// Chunks it names that the store has lost (`health.damaged_snapshots`).
    Damaged(usize),
}

impl Standing {
    fn why(&self) -> String {
        match self {
            Standing::Sound(_) => "sound".into(),
            Standing::Pending => "awaiting deletion".into(),
            Standing::Unreadable(e) => e.clone(),
            Standing::Damaged(n) => format!("{n} chunk(s) missing from the store"),
        }
    }
}

fn standing(repo: &Repo, n: &str, pending: &[String]) -> Standing {
    if pending.iter().any(|p| p == n) {
        return Standing::Pending;
    }
    let s = match repo.load_snapshot(n) {
        Ok(s) => s,
        Err(e) => return Standing::Unreadable(e),
    };
    let missing = s
        .files
        .iter()
        .flat_map(|f| &f.chunks)
        .filter(|(id, _)| !repo.index.contains_key(id))
        .count();
    if missing > 0 {
        Standing::Damaged(missing)
    } else {
        Standing::Sound(Box::new(s))
    }
}

/// The newest sound snapshot of `vm` (see `standing`), the base the new image is built on with
/// the changed blocks; with none, the read is a full one.
fn cbt_base(repo: &Repo, vm: &str, pending: &[String]) -> Res<Option<Snapshot>> {
    let mut names: Vec<String> = repo
        .list_snapshots()?
        .into_iter()
        .filter(|n| split_name(n).is_some_and(|(_, v)| v == vm))
        .collect();
    names.sort();
    for n in names.into_iter().rev() {
        match standing(repo, &n, pending) {
            Standing::Sound(s) => return Ok(Some(*s)),
            other => log(&format!("{vm}: {n} is not a CBT base: {}", other.why())),
        }
    }
    Ok(None)
}

/// The CBT base, unless it is older than `floor`, the last revert of the VM to a fix snapshot: a
/// revert discards changes CBT may have counted, so the first image after it is read whole.
fn base_after_revert(vm: &str, prev: Option<Snapshot>, floor: Option<&str>) -> Option<Snapshot> {
    match (prev, floor) {
        (Some(p), Some(f)) if p.run.as_str() < f => {
            log(&format!(
                "{vm}: {} is from before the revert at {f}; reading the whole disk",
                p.run
            ));
            None
        }
        (p, _) => p,
    }
}

/// Whether a failed VADP read is retried as a full clone download: only under `auto`, only for an
/// untagged failure of the read itself, and never for a full disk, which the clone would hit too.
fn may_clone_after(t: Transport, e: &str) -> bool {
    t == Transport::Auto && exec::may_fall_back(e) && !crate::space::is_space_error(e)
}

/// How a VM is read: VADP (CBT blocks of a snapshot) with the full-clone download as the
/// fallback, or one of them only.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Transport {
    Auto,
    Vadp,
    Clone,
}

pub struct Options {
    pub transport: Transport,
    pub verify_full: bool,
    pub via: crate::vadp::ReadVia,
}

fn backup_vm(
    g: &Govc,
    repo: &mut Repo,
    source: &BackupSource<'_>,
    run: &str,
    plan: &Plan,
    o: &Options,
    proxies: &mut crate::proxy::Session,
) -> Res<(String, IngestStats, f64)> {
    let vm = source.name;
    // A full store disk fails every transport the same way: refused here, and never retried
    // through the full-clone fallback.
    repo.preflight_pack().map_err(|e| exec::tag(LOCAL, e))?;
    if o.transport != Transport::Clone {
        match backup_vadp(g, repo, source, run, plan, o, proxies) {
            Ok(r) => return Ok(r),
            // Only a failure of the VADP read itself falls back: not the store or a worker on
            // this VM, not a full disk, not vCenter still down after retries, not a change of
            // unknown effect.
            Err(e) if may_clone_after(o.transport, &e) => log(&format!(
                "{vm}: VADP read failed ({e}); falling back to a full clone download"
            )),
            Err(e) => return Err(e),
        }
    }
    let clone = format!("{CLONE_PREFIX}{vm}");
    log(&format!(
        "{vm}: cloning to {clone} with clone power-on disabled"
    ));
    let clone_res = Resource::Vm {
        name: clone.clone(),
    };
    journal::acquire(clone_res.clone())?;
    step("full clone download");
    let result = g.clone_off(&source.selector, &clone).and_then(|cloned| {
        source.info(g)?;
        snapshot_clone(g, repo, source, &clone, &cloned, run, plan)
    });
    log(&format!("{vm}: destroying {clone}"));
    match g.destroy_if_present(&clone) {
        Ok(_) => journal::release(&clone_res, "destroyed"),
        Err(e) => journal::failed(&clone_res, &e),
    }
    result
}

fn backup_vadp(
    g: &Govc,
    repo: &mut Repo,
    source: &BackupSource<'_>,
    run: &str,
    plan: &Plan,
    o: &Options,
    proxies: &mut crate::proxy::Session,
) -> Res<(String, IngestStats, f64)> {
    let vm = source.name;
    // A snapshot awaiting deletion (it failed its restore check) is never the base.
    step("CBT base");
    let prev = journal::pending_store_deletions()
        .and_then(|pending| cbt_base(repo, vm, &pending))
        .map_err(|e| exec::tag(LOCAL, e))?;
    let prev = base_after_revert(vm, prev, crate::readyfix::cbt_floor(vm).as_deref())
        .filter(|base| matches_source(base, source.identity.as_ref()));
    let mut st = IngestStats::default();
    let mut w = repo.writer();
    let mut cx = crate::vadp::Ctx {
        hasher: plan,
        st: &mut st,
        verify_full: o.verify_full,
        via: o.via,
        proxies,
    };
    let out = match crate::vadp::backup_vm(g, &mut w, source, run, prev.as_ref(), &mut cx) {
        Ok(o) => o,
        Err(e) => {
            w.abandon();
            return Err(e);
        }
    };
    let logical: u64 = out.hw.disks.iter().map(|d| d.capacity).sum();
    let rate = if out.seconds > 0.0 {
        out.read_bytes as f64 / out.seconds
    } else {
        0.0
    };
    let mut meta = out.meta;
    meta["vmware_identity"] = json!(source.identity);
    meta["hardware"] = json!(out.hw);
    meta["source_host"] = json!(out.place.host_path);
    meta["source_datastore"] = json!(out.place.datastore);
    meta["hash_backend"] = json!(plan.name());
    meta["read_bytes_per_s"] = json!(rate);
    meta["logical_bytes"] = json!(logical);
    meta["stats"] = json!(st);
    let snap = Snapshot {
        vm: vm.to_string(),
        run: run.to_string(),
        time: rfc3339(unix_now()),
        meta,
        files: out.files,
    };
    let name = snap.name();
    step("commit to the store");
    commit_vm(w, &snap, plan.remote_chunks() > 0)?;
    // The logical size is the disks' capacity; `bytes` counted only the blocks handled.
    st.bytes = logical;
    Ok((name, st, rate))
}

fn matches_source(snapshot: &Snapshot, identity: Option<&VmwareIdentity>) -> bool {
    match serde_json::from_value::<VmwareIdentity>(snapshot.meta["vmware_identity"].clone()) {
        Ok(previous) => identity == Some(&previous),
        Err(_) => identity.is_none() && snapshot.meta["vmware_identity"].is_null(),
    }
}

fn snapshot_clone(
    g: &Govc,
    repo: &mut Repo,
    source: &BackupSource<'_>,
    clone: &str,
    cloned: &ClonedVm,
    run: &str,
    plan: &Plan,
) -> Res<(String, IngestStats, f64)> {
    let vm = source.name;
    let place = &cloned.place;
    let info = g
        .vm_info(clone)?
        .ok_or_else(|| format!("clone {clone} vanished"))?;
    let devls = g.run(&["device.ls", "-vm", clone], "device.ls")?;
    let hw = Hardware::of(&info, &devls);
    if hw.disks.is_empty() {
        return Err("the clone has no disks".into());
    }
    let mut st = IngestStats::default();
    let mut w = repo.writer();
    // Every error inside abandons the open pack; the stream is killed before anyone waits on it.
    let body = (|| -> Res<(Snapshot, f64)> {
        let mut files = Vec::new();
        let mut whole = serde_json::Map::new();
        let mut dl_secs = 0f64;
        let mut dl_bytes = 0u64;
        for d in &hw.disks {
            let flat = d.flat_path();
            let name = format!("{}.raw", d.part);
            log(&format!(
                "{vm}: {} ({} GB) streaming [{}] {flat} into the store",
                d.part,
                gb(d.capacity),
                place.datastore
            ));
            let mut spec = Spec::read(
                &format!("download of [{}] {flat}", place.datastore),
                Duration::from_secs(8 * 3600),
            );
            spec.stall = Some(Duration::from_secs(600));
            let t = Instant::now();
            // -host fetches a service ticket and reads from the ESXi host directly.
            let (f, n, h) = exec::stream(
                g.cmd().args([
                    "datastore.download",
                    "-ds",
                    &place.datastore,
                    "-host",
                    &place.host_path,
                    &flat,
                    "-",
                ]),
                &spec,
                |out| {
                    let mut tee = Tee {
                        inner: std::io::BufReader::with_capacity(8 << 20, out),
                        n: 0,
                        h: blake3::Hasher::new(),
                    };
                    let f = w
                        .ingest(&name, &mut tee, plan, &mut st)
                        .map_err(|e| exec::tag(LOCAL, e))?;
                    Ok((f, tee.n, tee.h))
                },
            )?;
            dl_secs += t.elapsed().as_secs_f64();
            if f.size != d.capacity || n != d.capacity {
                return Err(format!(
                    "{}: read {n} bytes, the disk is {} bytes",
                    d.part, d.capacity
                ));
            }
            dl_bytes += n;
            whole.insert(name.clone(), json!(to_hex(h.finalize().as_bytes())));
            files.push(f);
        }
        // The hardware manifest, .vmx and .nvram: small, read whole, hashed on the CPU.
        let manifest = serde_json::to_vec_pretty(&json!({
            "schema": 1, "vm": vm, "run": run, "taken": rfc3339(cloned.captured_at),
            "source_datastore": place.datastore, "source_host": place.host_path, "hardware": hw,
            "vmware_identity": source.identity,
        }))
        .map_err(|e| e.to_string())?;
        let mut small: Vec<(String, Vec<u8>)> = vec![("manifest.json".into(), manifest)];
        for (ext, b) in crate::vadp::vm_files(g, vm, &place.datastore, clone, clone, &hw.firmware)?
        {
            small.push((format!("{vm}.{ext}"), b));
        }
        for (name, data) in &small {
            whole.insert(name.clone(), json!(to_hex(blake3::hash(data).as_bytes())));
            let f: FileEntry = w
                .ingest(name, &data[..], &crate::hash::Cpu, &mut st)
                .map_err(|e| exec::tag(LOCAL, e))?;
            files.push(f);
        }
        let rate = if dl_secs > 0.0 {
            dl_bytes as f64 / dl_secs
        } else {
            0.0
        };
        let mut meta = json!({
            "hardware": hw,
            "source_host": place.host_path,
            "source_datastore": place.datastore,
            "blake3": whole,
            "stats": st,
            "ingest_bytes_per_s": rate,
            "hash_backend": plan.name(),
            "read_via": "clone-download",
            "vmware_identity": source.identity,
            "captured_at": cloned.captured_at,
        });
        cloned.capture.write_meta(&mut meta);
        let snap = Snapshot {
            vm: vm.to_string(),
            run: run.to_string(),
            time: rfc3339(unix_now()),
            meta,
            files,
        };
        Ok((snap, rate))
    })();
    let (snap, rate) = match body {
        Ok(x) => x,
        Err(e) => {
            w.abandon();
            return Err(e);
        }
    };
    let name = snap.name();
    commit_vm(w, &snap, plan.remote_chunks() > 0)?;
    Ok((name, st, rate))
}

/// An interrupted or failed worker verification must never publish a CBT base.
fn commit_vm(writer: crate::store::Writer<'_>, snapshot: &Snapshot, remote: bool) -> Res<()> {
    let result = if remote {
        step("restore check of remote hashes");
        writer.commit_checked(snapshot, |repo, point| {
            for file in &point.files {
                restore_checked(repo, point, file, &mut std::io::sink())?;
            }
            Ok(())
        })
    } else {
        writer.commit(snapshot)
    };
    result.map_err(|e| exec::tag(LOCAL, e))
}

/// One file of a `check-restore`.
#[derive(Debug, Clone, PartialEq)]
pub struct Checked {
    pub file: String,
    pub bytes: u64,
    pub seconds: f64,
    /// A whole-file BLAKE3 was recorded when the source was read and the restore equals it.
    /// False when none was recorded: every chunk was still re-hashed against its id, but the
    /// file as a whole could not be compared.
    pub compared: bool,
}

/// Restores every file of a snapshot to a hashing sink and compares each whole-file BLAKE3 with
/// the one taken while the source was read: byte-identical, not comparable, or an error.
pub fn check_restore(repo: &Repo, name: &str) -> Res<Vec<Checked>> {
    let snapshot = repo.load_snapshot(name)?;
    snapshot
        .files
        .iter()
        .map(|file| restore_checked(repo, &snapshot, file, &mut std::io::sink()))
        .collect()
}

/// Restores one member after checking every chunk and any recorded whole-file hash.
pub(crate) fn restore_checked(
    repo: &Repo,
    snapshot: &crate::store::snapshot::Snapshot,
    file: &crate::store::snapshot::FileEntry,
    output: &mut dyn std::io::Write,
) -> Res<Checked> {
    // CBT and native image points may record only the per-chunk hashes.
    let want = snapshot.meta["blake3"][&file.name].as_str();
    let mut writer = HashWriter {
        hash: blake3::Hasher::new(),
        output,
    };
    let started = Instant::now();
    let bytes = repo.restore_file(file, &mut writer)?;
    let actual = to_hex(writer.hash.finalize().as_bytes());
    if let Some(want) = want
        && actual != want
    {
        return Err(format!(
            "{}: {} restored with BLAKE3 {actual}, read as {want}",
            snapshot.name(),
            file.name
        ));
    }
    Ok(Checked {
        file: file.name.clone(),
        bytes,
        seconds: started.elapsed().as_secs_f64(),
        compared: want.is_some(),
    })
}

struct HashWriter<'a> {
    hash: blake3::Hasher,
    output: &'a mut dyn std::io::Write,
}

impl std::io::Write for HashWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let n = self.output.write(bytes)?;
        self.hash.update(&bytes[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.output.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file with no recorded whole-file hash is reported as not compared, never as identical.
    /// gc.json keeps when deferral or failure began across runs, and clears it once a GC finishes.
    #[test]
    fn gc_record_carries_the_start_of_a_deferral_or_failure() {
        let t0 = 1_800_000_000;
        let deferred = Ok(json!({"gc": {"deferred": "x is mounted but its manifest is gone"}}));
        let a = gc_record(None, &deferred, &["x".into()], t0);
        assert_eq!(a["deferred_since"], rfc3339(t0));
        let b = gc_record(Some(a), &deferred, &["x".into()], t0 + 86_400);
        assert_eq!(b["deferred_since"], rfc3339(t0));
        let c = gc_record(
            Some(b),
            &Err("gc stopped: snapshot y".into()),
            &[],
            t0 + 2 * 86_400,
        );
        assert_eq!(c["failing_since"], rfc3339(t0 + 2 * 86_400));
        assert_eq!(c["deferred_since"], rfc3339(t0));
        let d = gc_record(
            Some(c),
            &Ok(json!({"gc": {"deferred": null}})),
            &[],
            t0 + 3 * 86_400,
        );
        assert_eq!(d["last_finished"], rfc3339(t0 + 3 * 86_400));
        assert!(d["deferred_since"].is_null() && d["failing_since"].is_null());
    }

    /// Only the wait for a reader is what differs. The cleanup that follows is the usual one.
    #[test]
    fn a_finished_backup_does_not_wait_for_a_copy_and_the_next_run_cleans_up() {
        let dir = crate::testdir::TempDir::new("retention-later");
        let path = dir.join("gc.lock");
        let reader = crate::util::lock_at(&path, true, "test").unwrap();
        let (sent, got) = std::sync::mpsc::channel();
        let at = path.clone();
        std::thread::spawn(move || sent.send(scheduled_lock(&at, true).map(|l| l.is_some())));
        let taken = got.recv_timeout(Duration::from_secs(20));
        assert_eq!(taken.expect("it waited for the copy"), Ok(false));

        // The backup is reported as good, and why nothing was cleaned up is on record.
        let mut repo = crate::store::tests::small_repo(&dir);
        let put_off = delete_points(&mut repo, Points::Scheduled(Some(POLICY)), Ok(None)).unwrap();
        let why = put_off["gc"]["deferred"].as_str().unwrap();
        assert!(why.contains("next run"), "{why}");

        // Without copies a run waits for its readers as before.
        let (sent, got) = std::sync::mpsc::channel();
        let at = path.clone();
        std::thread::spawn(move || sent.send(scheduled_lock(&at, false).map(|l| l.is_some())));
        assert!(got.recv_timeout(Duration::from_millis(300)).is_err());
        drop(reader);
        assert_eq!(got.recv_timeout(Duration::from_secs(20)).unwrap(), Ok(true));
        assert!(scheduled_lock(&path, true).unwrap().is_some());
    }

    /// A full disk is never retried as a clone download, tagged or not: the clone would fill the
    /// same disk. An untagged read failure still falls back under `auto`, and only there.
    #[test]
    fn a_full_disk_never_falls_back_to_a_clone() {
        let refusal = crate::space::require("store disk", 1, 10, 5).unwrap_err();
        assert!(!may_clone_after(Transport::Auto, &refusal), "{refusal}");
        assert!(!may_clone_after(
            Transport::Auto,
            "write packs/ab/x.tmp: No space left on device (os error 28)"
        ));
        assert!(!may_clone_after(
            Transport::Auto,
            &exec::tag(LOCAL, refusal.clone())
        ));
        assert!(may_clone_after(
            Transport::Auto,
            "NFC: the host closed the connection"
        ));
        assert!(!may_clone_after(
            Transport::Vadp,
            "NFC: the host closed the connection"
        ));
    }

    /// The store's size is written with the time it was read.
    #[test]
    fn the_store_size_carries_its_read_time() {
        let t = crate::testdir::TempDir::new("store-state");
        let repo = crate::store::tests::small_repo(&t);
        let s = store_state(&repo, 1_795_600_000);
        assert_eq!(s["bytes"], repo.bytes());
        assert_eq!(s["bytes_at"], rfc3339(1_795_600_000));
    }

    /// The CBT base is the newest sound snapshot: one with a chunk the store lost, one whose
    /// manifest cannot be read and one awaiting deletion are passed over for an older one.
    #[test]
    fn a_damaged_snapshot_is_never_the_cbt_base() {
        let t = crate::testdir::TempDir::new("cbt-base");
        let mut repo = crate::store::tests::small_repo(&t);
        let mut runs = Vec::new();
        for (i, run) in [
            "20261113-070000",
            "20261114-070000",
            "20261115-070000",
            "20261116-070000",
        ]
        .iter()
        .enumerate()
        {
            let data = crate::hash::pseudo_random(10 + i as u64, 50_000);
            runs.push(crate::store::tests::backup(
                &mut repo,
                "vm",
                run,
                &[("disk0.raw", &data)],
            ));
        }
        crate::store::tests::backup(
            &mut repo,
            "other",
            "20261117-070000",
            &[("disk0.raw", b"x")],
        );
        let base =
            |repo: &Repo, skip: &[String]| cbt_base(repo, "vm", skip).unwrap().map(|s| s.run);
        assert_eq!(base(&repo, &[]).as_deref(), Some("20261116-070000"));
        // The newest loses a chunk: damaged, passed over.
        let (lost, _) = runs[3].files[0].chunks[0];
        repo.index.remove(&lost);
        assert_eq!(base(&repo, &[]).as_deref(), Some("20261115-070000"));
        // The next one's manifest is unreadable.
        std::fs::write(
            repo.root
                .join("snapshots")
                .join(format!("{}.snap", runs[2].name())),
            b"not a manifest",
        )
        .unwrap();
        assert_eq!(base(&repo, &[]).as_deref(), Some("20261114-070000"));
        // The next one awaits deletion.
        assert_eq!(
            base(&repo, &[runs[1].name()]).as_deref(),
            Some("20261113-070000")
        );
        // A revert to a fix snapshot after the base's run: the next image is read whole.
        let b = || cbt_base(&repo, "vm", &[]).unwrap();
        assert!(base_after_revert("vm", b(), Some("20261114-080000")).is_none());
        assert_eq!(
            base_after_revert("vm", b(), Some("20261114-070000")).map(|s| s.run),
            Some("20261114-070000".into())
        );
        assert!(base_after_revert("vm", b(), None).is_some());
    }

    /// A manifest that cannot be read blocks GC (its chunks cannot be told from garbage), but the
    /// backup that just ran is good: retention returns a result naming the blocked manifest, and
    /// gc.json carries it, with when it began, until a GC runs unblocked.
    #[test]
    fn an_unreadable_manifest_blocks_gc_without_failing_the_backup() {
        let t = crate::testdir::TempDir::new("gc-blocked");
        let mut repo = crate::store::tests::small_repo(&t);
        let bad = crate::store::tests::backup(
            &mut repo,
            "vm",
            "20261115-070000",
            &[("disk0.raw", &crate::hash::pseudo_random(1, 50_000))],
        );
        crate::store::tests::backup(
            &mut repo,
            "vm",
            "20261116-070000",
            &[("disk0.raw", &crate::hash::pseudo_random(2, 50_000))],
        );
        std::fs::write(
            repo.root
                .join("snapshots")
                .join(format!("{}.snap", bad.name())),
            b"not a manifest",
        )
        .unwrap();
        let packs = repo.packs.len();
        let r = retain_and_collect(&mut repo, &[], &[]);
        let v = r.as_ref().expect("the backup's retention step succeeds");
        assert_eq!(v["gc"]["blocked"]["snapshot"], bad.name(), "{v}");
        assert_eq!(crate::store::tests::reopen(&t).packs.len(), packs);
        let t0 = 1_800_000_000;
        let a = gc_record(None, &r, &[], t0);
        let b = gc_record(Some(a), &r, &[], t0 + 86_400);
        assert_eq!(b["blocked"]["snapshot"], bad.name());
        assert_eq!(b["blocked_since"], rfc3339(t0));
        assert!(
            b["failing_since"].is_null() && b["last_finished"].is_null(),
            "{b}"
        );
        // A GC that runs unblocked clears it.
        let c = gc_record(Some(b), &Ok(json!({"gc": {}})), &[], t0 + 2 * 86_400);
        assert!(
            c["blocked"].is_null() && c["blocked_since"].is_null(),
            "{c}"
        );
    }

    /// Retention never deletes a sound snapshot because an unsound one (unreadable, damaged or
    /// awaiting deletion) stands newer in its day: the sound one may be the VM's last good copy.
    #[test]
    fn retention_never_trades_a_sound_copy_for_an_unsound_one() {
        for case in ["unreadable", "damaged", "pending"] {
            let t = crate::testdir::TempDir::new(&format!("retention-{case}"));
            let mut repo = crate::store::tests::small_repo(&t);
            let sound = crate::store::tests::backup(
                &mut repo,
                "vm",
                "20261116-010000",
                &[("disk0.raw", &crate::hash::pseudo_random(1, 50_000))],
            );
            let later = crate::store::tests::backup(
                &mut repo,
                "vm",
                "20261116-130000",
                &[("disk0.raw", &crate::hash::pseudo_random(2, 50_000))],
            );
            let mut pending = Vec::new();
            match case {
                "unreadable" => std::fs::write(
                    repo.root
                        .join("snapshots")
                        .join(format!("{}.snap", later.name())),
                    b"not a manifest",
                )
                .unwrap(),
                "damaged" => {
                    let (lost, _) = later.files[0].chunks[0];
                    repo.index.remove(&lost);
                }
                _ => pending.push(later.name()),
            }
            let result = retain_and_collect(&mut repo, &[], &pending).unwrap();
            assert_eq!(result["gc"]["blocked"]["snapshot"], later.name(), "{case}");
            assert_eq!(repo.list_snapshots().unwrap(), [sound.name(), later.name()]);
        }
    }

    const SHARED_DISK: &[u8] = b"unchanged disk blocks";

    fn retention_fixture(repo: &mut Repo) -> (Snapshot, Snapshot, Snapshot) {
        use crate::{hash::pseudo_random, store::tests::backup};

        let old = backup(
            repo,
            "alpha",
            "20261116-010000",
            &[
                ("disk0.raw", SHARED_DISK),
                ("obsolete.raw", &pseudo_random(19, 700_000)),
            ],
        );
        let newer = backup(
            repo,
            "alpha",
            "20261116-020000",
            &[("disk0.raw", SHARED_DISK), ("disk1.raw", b"alpha change")],
        );
        let other_vm = backup(
            repo,
            "zulu",
            "20261116-030000",
            &[("disk0.raw", SHARED_DISK), ("disk1.raw", b"zulu change")],
        );
        (old, newer, other_vm)
    }

    fn restored(repo: &Repo, name: &str, file: &str) -> Vec<u8> {
        let snapshot = repo.load_snapshot(name).unwrap();
        let mut out = Vec::new();
        repo.restore_file(snapshot.file(file).unwrap(), &mut out)
            .unwrap();
        out
    }

    #[test]
    fn retention_waits_for_an_offsite_copy_and_retries_without_a_new_capture() {
        use crate::store::tests::{reopen, small_repo};
        let t = crate::testdir::TempDir::new("retention-pending-offsite");
        let mut repo = small_repo(&t);
        let (old, newer, other) = retention_fixture(&mut repo);
        let before = repo.list_snapshots().unwrap();
        let schedule = Points::Scheduled(Some(POLICY));
        let held = collect_after(&mut repo, Pins::default(), schedule, |_| {
            Err("waiting on packs".into())
        })
        .unwrap();
        assert_eq!(
            held["gc"]["deferred"],
            "Waiting for verified offsite retention. waiting on packs"
        );
        let mut repo = reopen(&t);
        assert_eq!(repo.list_snapshots().unwrap(), before);
        assert_eq!(restored(&repo, &old.name(), "disk0.raw"), SHARED_DISK);
        let finished = collect_after(&mut repo, Pins::default(), schedule, |_| Ok(())).unwrap();
        assert_eq!(finished["deleted"], json!([old.name()]));
        let repo = reopen(&t);
        for name in [newer.name(), other.name()] {
            assert_eq!(restored(&repo, &name, "disk0.raw"), SHARED_DISK);
        }
    }

    #[test]
    fn retention_rolls_shared_dependencies_forward_across_generations_and_vms() {
        use crate::store::tests::{backup, reopen, small_repo};

        let t = crate::testdir::TempDir::new("retention-generations");
        let mut repo = small_repo(&t);
        let (old, newer, other_vm) = retention_fixture(&mut repo);
        let monthly = backup(
            &mut repo,
            "alpha",
            "20261031-070000",
            &[("disk0.raw", b"monthly copy")],
        );
        let shared = old.files[0].chunks[0].0;
        let old_pack = repo.packs[repo.index[&shared].pack].path.clone();
        let mount_view = reopen(&t);
        let gc = retain_and_collect(&mut repo, &[old.name()], &[]).unwrap();
        assert_eq!(gc["held"], json!([old.name()]), "{gc}");
        assert_eq!(gc["gc"]["pinned_snapshots"], json!([old.name()]), "{gc}");
        assert_eq!(restored(&mount_view, &old.name(), "disk0.raw"), SHARED_DISK);
        assert!(old_pack.is_file());

        let gc = retain_and_collect(&mut repo, &[], &[]).unwrap();
        assert_eq!(gc["deleted"], json!([old.name()]), "{gc}");
        assert_eq!(gc["rollup"]["obsolete_points"], 1, "{gc}");
        assert_eq!(gc["rollup"]["shared_chunks_kept"], 1, "{gc}");
        assert!(gc["gc"]["compacted_packs"].as_u64().unwrap() > 0, "{gc}");
        assert!(gc["gc"]["dead_packs_deleted"].as_u64().unwrap() > 0, "{gc}");
        assert!(!old_pack.exists());
        let mut repo = reopen(&t);
        assert_eq!(restored(&repo, &newer.name(), "disk0.raw"), SHARED_DISK);
        assert_eq!(restored(&repo, &newer.name(), "disk1.raw"), b"alpha change");

        let latest = backup(
            &mut repo,
            "alpha",
            "20261116-040000",
            &[
                ("disk0.raw", SHARED_DISK),
                ("disk1.raw", b"alpha second change"),
            ],
        );
        let gc = retain_and_collect(&mut repo, &[], &[]).unwrap();
        assert_eq!(gc["deleted"], json!([newer.name()]), "{gc}");
        assert_eq!(gc["rollup"]["shared_chunks_kept"], 1, "{gc}");
        let repo = reopen(&t);
        assert_eq!(
            repo.list_snapshots().unwrap(),
            [monthly.name(), other_vm.name(), latest.name()]
        );
        assert_eq!(
            restored(&repo, &monthly.name(), "disk0.raw"),
            b"monthly copy"
        );
        assert_eq!(restored(&repo, &latest.name(), "disk0.raw"), SHARED_DISK);
        assert_eq!(
            restored(&repo, &latest.name(), "disk1.raw"),
            b"alpha second change"
        );
        assert_eq!(restored(&repo, &other_vm.name(), "disk0.raw"), SHARED_DISK);
        assert_eq!(
            restored(&repo, &other_vm.name(), "disk1.raw"),
            b"zulu change"
        );
    }

    #[test]
    fn retention_holds_global_cleanup_on_an_unproven_recovery_point() {
        use crate::store::tests::{reopen, small_repo};
        use std::{fs, os::unix::fs::FileExt};

        for fault in [
            "missing pack",
            "truncated pack",
            "manifest",
            "length",
            "payload",
            "mount",
        ] {
            let t = crate::testdir::TempDir::new("retention-refuses");
            let mut repo = small_repo(&t);
            let (old, _, mut other_vm) = retention_fixture(&mut repo);
            let mut mounted = vec![other_vm.name()];
            let (id, _) = other_vm.files[1].chunks[0];
            let last_pack = repo.packs[repo.index[&id].pack].path.clone();
            match fault {
                "missing pack" => {
                    fs::remove_file(&last_pack).unwrap();
                    repo = reopen(&t);
                }
                "truncated pack" => {
                    fs::OpenOptions::new()
                        .write(true)
                        .open(&last_pack)
                        .unwrap()
                        .set_len(12)
                        .unwrap();
                }
                "manifest" => fs::write(
                    t.join("snapshots")
                        .join(format!("{}.snap", other_vm.name())),
                    b"not an authenticated manifest",
                )
                .unwrap(),
                "length" => {
                    other_vm.files[1].size += 1;
                    other_vm.files[1].chunks[0].1 += 1;
                    repo.replace_fixture_snapshot(&other_vm).unwrap();
                }
                "payload" => {
                    let loc = repo.index[&other_vm.files[0].chunks[0].0];
                    let pack = fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(&repo.packs[loc.pack].path)
                        .unwrap();
                    let mut byte = [0];
                    pack.read_exact_at(&mut byte, loc.offset).unwrap();
                    byte[0] ^= 1;
                    pack.write_all_at(&byte, loc.offset).unwrap();
                    // Leave the shared pack eligible for compaction.
                    mounted.clear();
                }
                "mount" => mounted.push("20260101-000000_absent".into()),
                _ => unreachable!(),
            }
            let names = repo.list_snapshots().unwrap();
            let packs: Vec<_> = repo
                .packs
                .iter()
                .filter_map(|p| fs::read(&p.path).ok().map(|data| (p.path.clone(), data)))
                .collect();

            let gc = retain_and_collect(&mut repo, &mounted, &[]).unwrap();
            assert_eq!(gc["deleted"], json!([]), "{fault}: {gc}");
            assert_eq!(gc["gc"]["packs_deleted"], 0, "{fault}: {gc}");
            assert_eq!(gc["gc"]["packs_written"], 0, "{fault}: {gc}");
            if fault == "mount" {
                assert!(
                    gc["gc"]["deferred"]
                        .as_str()
                        .unwrap()
                        .contains("cannot be pinned")
                );
            } else {
                assert!(gc["gc"]["blocked"]["snapshot"].is_string(), "{fault}: {gc}");
                let expected = match fault {
                    "missing pack" => "missing from authenticated",
                    "truncated pack" => "truncated",
                    "manifest" => "read snapshot manifest",
                    "length" => "length differs",
                    "payload" => "cannot be preserved",
                    _ => unreachable!(),
                };
                assert!(
                    gc["gc"]["blocked"]["error"]
                        .as_str()
                        .unwrap()
                        .contains(expected),
                    "{fault}: {gc}"
                );
            }
            assert_eq!(repo.list_snapshots().unwrap(), names, "{fault}");
            assert!(names.contains(&old.name()));
            for (path, data) in packs {
                assert_eq!(fs::read(path).unwrap(), data, "{fault}");
            }
        }
    }

    /// A killed run's line names every VM it was asked for, so the console keeps its alert until
    /// a later success covers them all, not only the VMs it finished.
    #[test]
    fn a_killed_run_names_the_vms_it_was_asked_for() {
        let mut started = journal::Row::new("started", "backup-20261116-070000-42");
        started.cmd = Some("backup".into());
        started.run = Some("20261116-070000".into());
        let s = journal::JobState {
            started: Some(started),
            notes: vec![
                json!({"requested": ["CertStore", "Wiki", "monitor"],"job_request":"20261217-032521-123456"}),
                json!({"vm_result": {"vm": "Wiki", "ok": true, "logical_bytes": 5, "stored_bytes": 1}}),
            ],
            ..Default::default()
        };
        let row = dead_run_row(&s, &journal::Report::default(), 1_794_830_400, json!([])).unwrap();
        assert_eq!(row["ended"], "killed");
        assert_eq!(row["job_request"], "20261217-032521-123456");
        assert_eq!(row["vms"][0]["vm"], "Wiki");
        assert_eq!(row["requested"], json!(["CertStore", "Wiki", "monitor"]));
    }

    #[test]
    fn a_failed_refresh_keeps_one_complete_backup_receipt() {
        let dir = crate::testdir::TempDir::new("publish-run");
        let path = dir.join("runs.jsonl");
        let row = json!({"run":"20261217-032521","job_request":"20261217-032521-123456",
            "requested":["A","B"], "ok":false, "vms":[
                {"vm":"A","ok":true,"snapshot":"20261217-032521_A"},
                {"vm":"B","ok":false,"error":"unavailable"}]});
        let result = publish_run(&path, row.clone(), |_| Err("state write failed".into()));
        assert_eq!(result.unwrap_err(), "state write failed");
        assert_eq!(crate::util::read_lines::<Value>(&path).unwrap(), vec![row]);
    }

    #[test]
    fn worker_verification_fails_before_the_map_is_visible() {
        let t = crate::testdir::TempDir::new("commit-worker");
        let mut repo = crate::store::tests::small_repo(&t);
        let original = crate::store::tests::backup(
            &mut repo,
            "vm",
            "20261116-070000",
            &[("disk", b"known bytes")],
        );
        let mut point = original.clone();
        point.run = "20261116-080000".into();
        point.meta["blake3"] = json!({"disk":"mismatch"});
        assert!(commit_vm(repo.writer(), &point, true).is_err());
        assert_eq!(
            crate::store::tests::reopen(&t).list_snapshots().unwrap(),
            [original.name()]
        );
        point.meta["blake3"]["disk"] = json!(blake3::hash(b"known bytes").to_hex().as_str());
        commit_vm(repo.writer(), &point, true).unwrap();
        assert!(check_restore(&repo, &point.name()).unwrap()[0].compared);
    }

    #[test]
    fn check_restore_says_when_it_could_not_compare() {
        let t = crate::testdir::TempDir::new("check-restore");
        let mut repo = crate::store::tests::small_repo(&t);
        let data = crate::hash::pseudo_random(3, 100_000);
        let s = crate::store::tests::backup(
            &mut repo,
            "vm",
            "20261116-070000",
            &[("disk0.raw", &data)],
        );
        let r = check_restore(&repo, &s.name()).unwrap();
        assert!(!r[0].compared);
        let mut s2 = s.clone();
        s2.run = "20261116-080000".into();
        s2.meta = json!({"blake3": {"disk0.raw": to_hex(blake3::hash(&data).as_bytes())}});
        repo.save_snapshot(&s2).unwrap();
        assert!(check_restore(&repo, &s2.name()).unwrap()[0].compared);
        let mut s3 = s.clone();
        s3.run = "20261116-090000".into();
        s3.meta = json!({"blake3": {"disk0.raw": to_hex(&[0u8; 32])}});
        repo.save_snapshot(&s3).unwrap();
        assert!(check_restore(&repo, &s3.name()).is_err());
    }

    #[test]
    fn labels_for_the_dashboard() {
        assert_eq!(
            labels(&json!({"consistency": "quiesced", "read_via": "hotadd"})),
            ("quiesced".to_string(), "hotadd".to_string())
        );
        assert_eq!(
            labels(
                &json!({"consistency": "crash-consistent", "transport": "vadp: cbt + snapshot clone + http range"})
            ),
            ("crash".to_string(), "http-range".to_string())
        );
        for current in [
            "powered-off",
            "suspended",
            "quiesced",
            "running-no-tools",
            "tools-stopped",
            "quiesce-failed",
            "running-unquiesced",
            "not-quiesced",
        ] {
            assert_eq!(
                labels(&json!({"consistency": current, "read_via": "nbdssl"})),
                (current.to_string(), "nbdssl".to_string())
            );
        }
        assert_eq!(
            labels(&json!({"consistency": "crash"})),
            ("crash".to_string(), "clone-download".to_string())
        );
        for unknown in [json!({}), json!({"consistency": "unrecognized"})] {
            assert_eq!(
                labels(&unknown),
                ("not-quiesced".to_string(), "clone-download".to_string())
            );
        }
    }

    #[test]
    fn ratios() {
        assert_eq!(ratio(100, 0), None);
        assert_eq!(ratio(300, 100), Some(3.0));
        assert_eq!(ratio(1000, 3), Some(333.33));
    }
}
