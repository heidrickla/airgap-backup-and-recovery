//! The job journal, `/var/lib/airgap-engine/journal.jsonl`: every external thing a job makes is
//! written down (and synced) before it is made, and marked released once it is gone. A job writes
//! `started` when it begins and `ended` when it ends. `reconcile`, holding the engine lock,
//! removes whatever a job that is no longer running left unreleased, and ends a job that died.
//!
//! A row is one JSON object: `{time, ts, row, job, ...}` with `row` one of `started` {cmd, run,
//! pid, pid_start, boot}, `acquired` {id, res, undo}, `released` {id, how, by},
//! `cleanup-failed` {id, error, by}, `note` {note} and `ended` {result ok|failed|killed, error,
//! by}. `res` carries what removal needs, by kind; reconcile never runs a stored command.
//!
//! Every removal re-applies the engine's own rules first: only `zz-` VMs, only `airgap-engine-*`
//! snapshots, only role-marked proxies (whose foreign disks are detached with their files kept),
//! only proxy seeds and the store's `tmp/`. A row naming anything else is refused.

use crate::operation_lock::OperationLock;
use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::govc::Govc;
use crate::util::{Res, log, rfc3339, unix_now};

pub const FILE: &str = "journal.jsonl";
/// Jobs that ended with nothing left are dropped from the journal after this many days.
const KEEP_DAYS: u64 = 30;
const SEED_DIR_PREFIX: &str = "/run/airgap-engine/seed-";

/// Something a job made outside its own process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Resource {
    /// An `airgap-engine-*` snapshot on a source VM, by its exact name.
    Snapshot { vm: String, name: String },
    /// A `zz-` VM: a snapshot clone, a restore's new VM.
    Vm { name: String },
    /// A disk hot-added to a proxy: `link` a read-only child delta of `file`, else `file` itself.
    ProxyDisk {
        proxy: String,
        file: String,
        link: bool,
    },
    /// A proxy powered on for this job.
    ProxyOn { proxy: String },
    /// Packs and manifests being written in the store's `tmp/` since `since` (unix seconds).
    StoreTmp { dir: String, since: u64 },
    /// A local directory or file: a proxy's seed, which carries its ssh host key.
    LocalPath { path: String },
    /// A datastore file: a proxy's `seed.iso`, which carries its ssh host key.
    DatastoreFile { ds: String, path: String },
    /// A store snapshot that must be deleted (a remote-hashed one that failed its restore check).
    StoreSnapshot { name: String },
    /// An `airgap-readyfix-*` snapshot (with memory) a live readiness fix took on a source VM at
    /// `since`. A fix keeps one row open at a time, so the open row says where it stopped. With
    /// `revert`, a step had started and not finished: undoing reverts the VM to the snapshot first,
    /// within `readyfix::REVERT_BOUND` of `since`. Without, `steps_done` of `steps` had passed and
    /// the snapshot is only removed (kept while the guest does not answer after a step ran).
    FixSnapshot {
        vm: String,
        name: String,
        since: u64,
        revert: bool,
        #[serde(default)]
        steps_done: u32,
        #[serde(default)]
        steps: u32,
    },
    /// A `restore-kvm` work directory, `<dest>/<vm>-kvm-<stamp>.work`: images being written or
    /// converted, never imported until renamed.
    KvmWork { dir: String },
}

impl Resource {
    pub fn kind(&self) -> &'static str {
        match self {
            Resource::Snapshot { .. } => "snapshot",
            Resource::Vm { .. } => "vm",
            Resource::ProxyDisk { .. } => "proxy-disk",
            Resource::ProxyOn { .. } => "proxy-on",
            Resource::StoreTmp { .. } => "store-tmp",
            Resource::LocalPath { .. } => "local-path",
            Resource::DatastoreFile { .. } => "datastore-file",
            Resource::StoreSnapshot { .. } => "store-snapshot",
            Resource::FixSnapshot { .. } => "fix-snapshot",
            Resource::KvmWork { .. } => "kvm-work",
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Resource::Snapshot { vm, name } => format!("snapshot {name} on {vm}"),
            Resource::Vm { name } => format!("VM {name}"),
            Resource::ProxyDisk {
                proxy,
                file,
                link: true,
            } => format!("a delta of {file} on {proxy}"),
            Resource::ProxyDisk { proxy, file, .. } => format!("{file} attached to {proxy}"),
            Resource::ProxyOn { proxy } => format!("{proxy} powered on"),
            Resource::StoreTmp { dir, since } => {
                format!("files in {dir} since {}", rfc3339(*since))
            }
            Resource::LocalPath { path } => path.clone(),
            Resource::DatastoreFile { ds, path } => format!("[{ds}] {path}"),
            Resource::StoreSnapshot { name } => format!("store snapshot {name}, to be deleted"),
            Resource::FixSnapshot {
                vm,
                name,
                revert: true,
                ..
            } => format!("fix snapshot {name} on {vm}, to revert to"),
            Resource::FixSnapshot { vm, name, .. } => format!("fix snapshot {name} on {vm}"),
            Resource::KvmWork { dir } => format!("KVM restore work directory {dir}"),
        }
    }

    /// How it is removed, for a person reading the journal.
    pub fn undo(&self) -> &'static str {
        match self {
            Resource::Snapshot { .. } => {
                "snapshot.remove of each snapshot of that name on the VM; gone when none is left"
            }
            Resource::Vm { .. } => {
                "power off and destroy the zz- VM; a verified restore listed in restores.json is kept for cleanup to rename"
            }
            Resource::ProxyDisk { .. } => {
                "detach from the proxy keeping the files; delete the proxy's own child delta"
            }
            Resource::ProxyOn { .. } => {
                "proxy cleanup: every disk but its own detached (files kept), then power off"
            }
            Resource::StoreTmp { .. } => "delete the files in tmp/ modified since `since`",
            Resource::LocalPath { .. } => "delete it",
            Resource::DatastoreFile { .. } => "datastore.rm -f",
            Resource::StoreSnapshot { .. } => "delete the manifest from the store",
            Resource::FixSnapshot { revert: true, .. } => {
                "revert the VM to the snapshot (only within an hour of it), then snapshot.remove"
            }
            Resource::FixSnapshot { .. } => "snapshot.remove",
            Resource::KvmWork { .. } => {
                "delete the directory: a half-written or half-converted image never keeps a name an import takes"
            }
        }
    }

    fn on_proxy(&self, p: &str) -> bool {
        matches!(self, Resource::ProxyOn { proxy } | Resource::ProxyDisk { proxy, .. } if proxy == p)
    }
}

/// The engine's rules, applied to every resource before it is journaled and before it is removed.
pub fn allowed(r: &Resource) -> Res<()> {
    let ok = match r {
        Resource::Snapshot { vm, name } => {
            let target = crate::paths::valid_vm_name(vm)
                || vm
                    .strip_prefix("VirtualMachine:")
                    .is_some_and(crate::vmware_identity::vmware_object);
            target && name.starts_with(crate::vadp::SNAP_PREFIX)
        }
        Resource::Vm { name } => crate::govc::require_own(name).is_ok(),
        Resource::ProxyDisk { proxy, .. } | Resource::ProxyOn { proxy } => {
            crate::proxy::is_proxy_name(proxy)
        }
        Resource::StoreTmp { dir, .. } => {
            Path::new(dir) == crate::repository::configured_path()?.join("tmp")
                || crate::repository::pin_all()?
                    .iter()
                    .any(|volume| store_tmp_matches(&volume.path, dir))
        }
        Resource::LocalPath { path } => path
            .strip_prefix(SEED_DIR_PREFIX)
            .is_some_and(crate::proxy::is_proxy_name),
        Resource::DatastoreFile { path, .. } => path
            .strip_suffix("/seed.iso")
            .is_some_and(crate::proxy::is_proxy_name),
        Resource::StoreSnapshot { name } => crate::store::snapshot::split_name(name).is_some(),
        Resource::FixSnapshot { vm, name, .. } => {
            crate::paths::valid_vm_name(vm) && crate::readyfix::valid_fix_name(name)
        }
        Resource::KvmWork { dir } => crate::kvm::is_work_dir(dir),
    };
    if ok {
        Ok(())
    } else {
        Err(format!(
            "refused: {} is not something the engine makes",
            r.describe()
        ))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Row {
    #[serde(default)]
    pub time: String,
    #[serde(default)]
    pub ts: u64,
    pub row: String,
    pub job: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub res: Option<Resource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cmd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_start: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub how: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<Value>,
}

impl Row {
    pub fn new(row: &str, job: &str) -> Row {
        let ts = unix_now();
        Row {
            time: rfc3339(ts),
            ts,
            row: row.into(),
            job: job.into(),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone)]
pub struct Held {
    pub res: Resource,
    pub since: u64,
    pub released: Option<String>,
    pub failures: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct JobState {
    pub started: Option<Row>,
    pub ended: Option<Row>,
    pub res: BTreeMap<u64, Held>,
    pub notes: Vec<Value>,
}

impl JobState {
    pub fn unreleased(&self) -> impl Iterator<Item = (&u64, &Held)> {
        self.res.iter().filter(|(_, h)| h.released.is_none())
    }
    pub fn cmd(&self) -> &str {
        self.started
            .as_ref()
            .and_then(|r| r.cmd.as_deref())
            .unwrap_or("")
    }
}

pub struct Journal {
    pub path: PathBuf,
}

impl Journal {
    pub fn at(dir: &Path) -> Journal {
        Journal {
            path: dir.join(FILE),
        }
    }

    pub fn default_path() -> Journal {
        Journal::at(Path::new(crate::paths::STATE_DIR))
    }

    /// Appends one row and syncs it; a torn last line is ended first (`util::append_line`).
    pub fn append(&self, r: &Row) -> Res<()> {
        #[cfg(test)]
        crate::readyfix::fault_tick();
        let line = serde_json::to_vec(r).map_err(|e| e.to_string())?;
        let out = crate::util::append_line(&self.path, &line, true)
            .map_err(|e| format!("journal {}: {e}", self.path.display()));
        #[cfg(test)]
        crate::readyfix::fault_tick();
        out
    }

    /// Every row that parses; a torn or foreign line is skipped (`util::read_lines`). A journal
    /// that cannot be read is an error: taken for empty, reconcile would see nothing held.
    pub fn rows(&self) -> Res<Vec<Row>> {
        crate::util::read_lines(&self.path).map_err(|e| {
            format!(
                "journal {} is unreadable ({e}); reconcile and every job stop, removing and ending nothing, until it is repaired or moved aside",
                self.path.display()
            )
        })
    }

    pub fn state(&self) -> Res<BTreeMap<String, JobState>> {
        Ok(fold(&self.rows()?))
    }

    /// Drops jobs that ended more than `KEEP_DAYS` ago with nothing left; rewritten atomically.
    /// Call only under the engine lock.
    pub fn compact(&self, now: u64) -> Res<usize> {
        let rows = self.rows()?;
        let st = fold(&rows);
        let drop: Vec<&String> = st
            .iter()
            .filter(|(_, s)| {
                s.unreleased().next().is_none()
                    && s.ended
                        .as_ref()
                        .is_some_and(|e| e.ts + KEEP_DAYS * 86_400 < now)
            })
            .map(|(k, _)| k)
            .collect();
        if drop.is_empty() {
            return Ok(0);
        }
        let mut body = Vec::new();
        for r in rows.iter().filter(|r| !drop.contains(&&r.job)) {
            body.extend(serde_json::to_vec(r).map_err(|e| e.to_string())?);
            body.push(b'\n');
        }
        let tmp = self.path.with_extension("jsonl.tmp");
        let mut f = fs::File::create(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
        f.write_all(&body)
            .and_then(|_| f.sync_all())
            .map_err(|e| format!("{}: {e}", tmp.display()))?;
        fs::rename(&tmp, &self.path).map_err(|e| format!("{}: {e}", self.path.display()))?;
        if let Some(d) = self.path.parent()
            && let Ok(d) = fs::File::open(d)
        {
            let _ = d.sync_all();
        }
        Ok(drop.len())
    }
}

pub fn fold(rows: &[Row]) -> BTreeMap<String, JobState> {
    let mut st: BTreeMap<String, JobState> = BTreeMap::new();
    for r in rows {
        let j = st.entry(r.job.clone()).or_default();
        match r.row.as_str() {
            "started" => j.started = Some(r.clone()),
            "ended" => {
                if j.ended.is_none() {
                    j.ended = Some(r.clone());
                }
            }
            "acquired" => {
                if let (Some(id), Some(res)) = (r.id, &r.res) {
                    j.res.insert(
                        id,
                        Held {
                            res: res.clone(),
                            since: r.ts,
                            released: None,
                            failures: Vec::new(),
                        },
                    );
                }
            }
            "released" => {
                if let Some(h) = r.id.and_then(|id| j.res.get_mut(&id)) {
                    h.released = Some(r.how.clone().unwrap_or_default());
                }
            }
            "cleanup-failed" => {
                if let Some(h) = r.id.and_then(|id| j.res.get_mut(&id)) {
                    h.failures.push(r.error.clone().unwrap_or_default());
                }
            }
            "note" => {
                if let Some(n) = &r.note {
                    j.notes.push(n.clone());
                }
            }
            _ => {}
        }
    }
    st
}

// ---------------------------------------------------------------- process identity

pub fn boot_id() -> String {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// A process's start time in clock ticks since boot (field 22 of /proc/<pid>/stat), which tells
/// a reused pid from the original.
pub fn pid_start(pid: u32) -> Option<u64> {
    let s = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = &s[s.rfind(')')? + 1..];
    after.split_whitespace().nth(19)?.parse().ok()
}

/// Whether the job that wrote `started` is still running: same boot, same pid, same start time.
pub fn alive(started: &Row) -> bool {
    let (Some(pid), Some(t), Some(b)) = (started.pid, started.pid_start, &started.boot) else {
        return false;
    };
    *b == boot_id() && pid_start(pid) == Some(t)
}

// ---------------------------------------------------------------- the current job

struct Current {
    journal: Journal,
    job: String,
    next: u64,
    held: BTreeMap<u64, Resource>,
}

static CURRENT: Mutex<Option<Current>> = Mutex::new(None);
/// Cleanup failures of this process, drained per VM into its result.
static CLEANUP_ERRORS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn with_current<T>(f: impl FnOnce(&mut Current) -> T) -> Option<T> {
    let mut g = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
    g.as_mut().map(f)
}

/// Writes the intent to make `r` before it is made. Without a current job (a command that does
/// not journal) it does nothing. A journal that cannot be written stops the step: nothing is made
/// that the journal does not know.
pub fn acquire(r: Resource) -> Res<()> {
    allowed(&r)?;
    with_current(|c| {
        c.next += 1;
        let mut row = Row::new("acquired", &c.job);
        row.id = Some(c.next);
        row.undo = Some(r.undo().to_string());
        row.res = Some(r.clone());
        c.journal
            .append(&row)
            .map_err(|e| crate::exec::tag(crate::exec::LOCAL, e))?;
        c.held.insert(c.next, r);
        Ok(())
    })
    .unwrap_or(Ok(()))
}

fn release_ids(how: &str, pick: impl Fn(&Resource) -> bool) {
    with_current(|c| {
        let ids: Vec<u64> = c
            .held
            .iter()
            .filter(|(_, r)| pick(r))
            .map(|(i, _)| *i)
            .collect();
        for id in ids {
            let mut row = Row::new("released", &c.job);
            row.id = Some(id);
            row.how = Some(how.to_string());
            row.by = Some("self".into());
            if let Err(e) = c.journal.append(&row) {
                log(&format!("journal: {e}"));
            }
            c.held.remove(&id);
        }
    });
}

/// Marks every held resource equal to `r` released.
pub fn release(r: &Resource, how: &str) {
    release_ids(how, |x| x == r);
}

/// Marks every held resource on proxy `p` released (the proxy was cleaned up and powered off).
pub fn release_proxy(p: &str, how: &str) {
    release_ids(how, |x| x.on_proxy(p));
}

pub fn is_held(r: &Resource) -> bool {
    with_current(|c| c.held.values().any(|x| x == r)).unwrap_or(false)
}

/// A removal that failed: the resource stays held for reconcile, and the failure goes to the
/// run's cleanup errors.
pub fn failed(r: &Resource, error: &str) {
    with_current(|c| {
        for (id, _) in c.held.iter().filter(|(_, x)| *x == r) {
            let mut row = Row::new("cleanup-failed", &c.job);
            row.id = Some(*id);
            row.error = Some(error.to_string());
            row.by = Some("self".into());
            if let Err(e) = c.journal.append(&row) {
                log(&format!("journal: {e}"));
            }
        }
    });
    cleanup_error(&format!("{}: {error}", r.describe()));
}

/// A cleanup failure not tied to one resource.
pub fn cleanup_error(text: &str) {
    log(&format!("cleanup FAILED: {text}"));
    CLEANUP_ERRORS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(text.to_string());
}

pub fn take_cleanup_errors() -> Vec<String> {
    std::mem::take(&mut *CLEANUP_ERRORS.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Progress for reconcile to report if the job dies (a backup's finished VMs).
pub fn note(v: Value) {
    with_current(|c| {
        let mut row = Row::new("note", &c.job);
        row.note = Some(v);
        if let Err(e) = c.journal.append(&row) {
            log(&format!("journal: {e}"));
        }
    });
}

pub fn current_job() -> Option<String> {
    with_current(|c| c.job.clone())
}

/// Store snapshots a job failed to delete, which must not serve as a CBT base or a sound copy.
pub fn pending_store_deletions() -> Res<Vec<String>> {
    pending_in(&Journal::default_path())
}

fn pending_in(j: &Journal) -> Res<Vec<String>> {
    Ok(j.state()?
        .values()
        .flat_map(|s| {
            s.unreleased()
                .map(|(_, h)| h.res.clone())
                .collect::<Vec<_>>()
        })
        .filter_map(|r| match r {
            Resource::StoreSnapshot { name } => Some(name),
            _ => None,
        })
        .collect())
}

/// What jobs that are no longer running left behind, plus what the current job still holds:
/// `[{job, cmd, kind, what, since, attempts, last_error}]` for backups.json and runs.jsonl.
pub fn leftovers(j: &Journal) -> Res<Vec<Value>> {
    let me = current_job();
    let mut out = Vec::new();
    for (job, s) in j.state()? {
        let running = s.ended.is_none() && s.started.as_ref().is_some_and(alive);
        if running && me.as_deref() != Some(job.as_str()) {
            continue;
        }
        for (_, h) in s.unreleased() {
            out.push(json!({
                "job": job, "cmd": s.cmd(), "kind": h.res.kind(), "what": h.res.describe(),
                "since": rfc3339(h.since), "attempts": h.failures.len(),
                "last_error": h.failures.last(),
            }));
        }
    }
    Ok(out)
}

/// `leftovers` for a history line: the list, or {error} when the journal cannot be read.
pub fn leftovers_json(j: &Journal) -> Value {
    match leftovers(j) {
        Ok(l) => json!(l),
        Err(e) => json!({"error": e}),
    }
}

/// The engine lock held by one job: reconcile first, then `started`. Dropping it without `end`
/// writes `ended` as failed.
pub struct JobGuard {
    _lock: OperationLock,
    pub id: String,
    pub started: u64,
    ended: bool,
}

/// Takes the engine lock (waiting), reconciles what dead jobs left, and starts a job.
pub fn job(cmd: &str, run: Option<&str>) -> Res<JobGuard> {
    let lock = crate::util::engine_lock()?;
    let j = Journal::default_path();
    let rep = reconcile_locked(&j, &format!("start of {cmd}"))
        .map_err(|e| crate::exec::tag(crate::exec::LOCAL, e))?;
    if !rep.is_empty() {
        log(&format!(
            "reconcile at the start of {cmd}: {}",
            rep.summary()
        ));
    }
    let pid = std::process::id();
    // A queued backup starts when it owns the engine. Use that same instant for
    // its journal, snapshot names and retention clock.
    let mut row = Row::new("started", "");
    let stamp = crate::util::stamp(row.ts);
    let id = format!("{cmd}-{stamp}-{pid}");
    row.job = id.clone();
    row.cmd = Some(cmd.into());
    row.run = run
        .map(str::to_string)
        .or_else(|| (cmd == "backup").then_some(stamp));
    row.pid = Some(pid);
    row.pid_start = pid_start(pid);
    row.boot = Some(boot_id());
    j.append(&row)
        .map_err(|e| crate::exec::tag(crate::exec::LOCAL, e))?;
    *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Current {
        journal: j,
        job: id.clone(),
        next: 0,
        held: BTreeMap::new(),
    });
    Ok(JobGuard {
        _lock: lock,
        id,
        started: row.ts,
        ended: false,
    })
}

impl JobGuard {
    /// Removes what this job still holds (a release a step missed, a removal that failed
    /// earlier). Failures are cleanup errors and stay for reconcile.
    pub fn sweep(&self) {
        let held: Vec<(u64, Resource)> =
            with_current(|c| c.held.iter().rev().map(|(i, r)| (*i, r.clone())).collect())
                .unwrap_or_default();
        if held.is_empty() {
            return;
        }
        let rm = GovcRemover::new();
        for (id, r) in held {
            if !with_current(|c| c.held.contains_key(&id)).unwrap_or(false) {
                continue;
            }
            match rm.remove(&r) {
                Removal::Failed(e) => failed(&r, &e),
                ok => {
                    log(&format!("end of job: {}: {}", r.describe(), ok.how()));
                    release_ids(&ok.how(), |x| *x == r);
                }
            }
        }
    }

    pub fn end(mut self, ok: bool, error: Option<&str>) {
        self.write_end(if ok { "ok" } else { "failed" }, error);
    }

    fn write_end(&mut self, result: &str, error: Option<&str>) {
        if self.ended {
            return;
        }
        self.ended = true;
        let mut row = Row::new("ended", &self.id);
        row.result = Some(result.into());
        row.error = error.map(str::to_string);
        row.by = Some("self".into());
        if let Err(e) = Journal::default_path().append(&row) {
            log(&format!("journal: {e}"));
        }
        *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = None;
        // What this job could not remove is a leftover from now on: on the console at once,
        // not only after the next reconcile.
        crate::backup::refresh_leftovers();
    }
}

/// A job whose caller does not call `end` (a boot check, a restore) ends when the guard drops:
/// what it still holds is swept, then `done` (its outcome is in its own state file). A panic
/// writes `failed` and leaves the sweep to reconcile, which runs once the process is gone.
impl Drop for JobGuard {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        if std::thread::panicking() {
            self.write_end("failed", Some("the job panicked"));
        } else {
            self.sweep();
            self.write_end("done", None);
        }
    }
}

// ---------------------------------------------------------------- reconcile

#[derive(Debug, Clone, PartialEq)]
pub enum Removal {
    Removed(String),
    Gone,
    Kept(String),
    Failed(String),
}

impl Removal {
    pub fn how(&self) -> String {
        match self {
            Removal::Removed(s) if s.is_empty() => "removed".into(),
            Removal::Removed(s) => format!("removed: {s}"),
            Removal::Gone => "already gone".into(),
            Removal::Kept(s) => format!("kept: {s}"),
            Removal::Failed(s) => format!("failed: {s}"),
        }
    }
}

pub trait Remover {
    fn remove(&self, r: &Resource) -> Removal;
}

#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    /// (job, id, resource), newest first within a job.
    pub remove: Vec<(String, u64, Resource)>,
    /// Jobs not running that never wrote `ended`.
    pub end: Vec<String>,
    pub running: Vec<String>,
}

/// What reconcile would do: every unreleased resource of a job that is not running, and an end
/// for each such job that has none.
pub fn plan(st: &BTreeMap<String, JobState>, alive: &dyn Fn(&Row) -> bool) -> Plan {
    let mut p = Plan::default();
    for (job, s) in st {
        let running = s.ended.is_none() && s.started.as_ref().is_some_and(alive);
        if running {
            p.running.push(job.clone());
            continue;
        }
        for (id, h) in s.unreleased().collect::<Vec<_>>().into_iter().rev() {
            p.remove.push((job.clone(), *id, h.res.clone()));
        }
        if s.ended.is_none() && s.started.is_some() {
            p.end.push(job.clone());
        }
    }
    p
}

#[derive(Debug, Default)]
pub struct Report {
    pub removed: Vec<Value>,
    pub failed: Vec<Value>,
    pub ended: Vec<String>,
    pub running: Vec<String>,
}

impl Report {
    pub fn is_empty(&self) -> bool {
        self.removed.is_empty() && self.failed.is_empty() && self.ended.is_empty()
    }
    pub fn summary(&self) -> String {
        format!(
            "{} removed, {} failed, {} dead job(s) ended",
            self.removed.len(),
            self.failed.len(),
            self.ended.len()
        )
    }
}

/// Carries out a plan: each removal checked against the engine's rules, then done, then written
/// down (released, or cleanup-failed and left for the next reconcile); each dead job ended.
pub fn execute(j: &Journal, p: &Plan, rm: &dyn Remover, by: &str) -> Report {
    let mut rep = Report {
        running: p.running.clone(),
        ..Default::default()
    };
    for (job, id, res) in &p.remove {
        let outcome = match allowed(res) {
            Err(e) => Err(e),
            Ok(()) => match rm.remove(res) {
                Removal::Failed(e) => Err(e),
                ok => Ok(ok),
            },
        };
        let mut row;
        match outcome {
            Ok(ok) => {
                row = Row::new("released", job);
                row.how = Some(ok.how());
                rep.removed.push(json!({"job": job, "kind": res.kind(), "what": res.describe(), "how": ok.how()}));
            }
            Err(e) if e.starts_with("refused") => {
                // Never acted on; released so it does not alert forever, and reported here.
                row = Row::new("released", job);
                row.how = Some(e.clone());
                rep.failed.push(
                    json!({"job": job, "kind": res.kind(), "what": res.describe(), "error": e}),
                );
            }
            Err(e) => {
                row = Row::new("cleanup-failed", job);
                row.error = Some(e.clone());
                rep.failed.push(
                    json!({"job": job, "kind": res.kind(), "what": res.describe(), "error": e}),
                );
            }
        }
        row.id = Some(*id);
        row.by = Some(by.to_string());
        if let Err(e) = j.append(&row) {
            log(&format!("journal: {e}"));
        }
    }
    for job in &p.end {
        let mut row = Row::new("ended", job);
        row.result = Some("killed".into());
        row.error = Some(
            "the job died before it finished (killed, timed out, crashed or the VM restarted)"
                .into(),
        );
        row.by = Some(by.to_string());
        if let Err(e) = j.append(&row) {
            log(&format!("journal: {e}"));
        }
        rep.ended.push(job.clone());
    }
    rep
}

/// Reconcile with the engine lock already held by the caller. Touches neither the credentials
/// nor vCenter when nothing is left. An unreadable journal is an error: nothing is removed or
/// ended, and no job starts on top of it.
pub fn reconcile_locked(j: &Journal, by: &str) -> Res<Report> {
    let st = j.state()?;
    let p = plan(&st, &alive);
    if p.remove.is_empty() && p.end.is_empty() {
        return Ok(Report {
            running: p.running,
            ..Default::default()
        });
    }
    let rm = GovcRemover::new();
    let rep = execute(j, &p, &rm, by);
    for line in rep.removed.iter().chain(&rep.failed) {
        log(&format!("reconcile: {line}"));
    }
    for job in &rep.ended {
        if let Some(s) = st.get(job)
            && s.cmd() == "backup"
        {
            crate::backup::record_dead_run(s, &rep);
        }
    }
    let now = unix_now();
    let _ = crate::util::append_jsonl(
        &Path::new(crate::paths::STATE_DIR).join("runs.jsonl"),
        &json!({
            "kind": "reconcile", "time": rfc3339(now), "by": by, "ok": rep.failed.is_empty(),
            "removed": rep.removed, "failed": rep.failed, "ended": rep.ended,
            "cleanup": {"errors": rep.failed.iter().map(|f| format!("{}: {}", f["what"].as_str().unwrap_or(""), f["error"].as_str().unwrap_or(""))).collect::<Vec<_>>(),
                        "leftovers": leftovers_json(j)},
        }),
    );
    crate::backup::refresh_leftovers();
    if let Err(e) = j.compact(now) {
        log(&format!("journal compaction: {e}"));
    }
    Ok(rep)
}

/// The engine lock without waiting: None when a job holds it.
pub(crate) fn try_engine_lock() -> Res<Option<OperationLock>> {
    let dir = Path::new("/run/airgap-engine");
    fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("engine.lock"))
        .map_err(|e| format!("lock file: {e}"))?;
    let f = OperationLock::of(f);
    Ok(f.try_lock().is_ok().then_some(f))
}

/// `airgap-engine reconcile [--dry-run] [--no-wait] [--sweep]`.
///
/// `--no-wait` (the units' ExecStopPost): when a job holds the lock, its own start-of-job
/// reconcile already covers whatever died before it, so this exits at once. `--sweep` also
/// removes what no journal knows (from before the journal, or a run of an older binary): every
/// proxy cleaned up, `airgap-engine-*` snapshots on the default VMs, `zz-airgap-<vm>` clones.
/// `--dry-run` takes no lock, removes nothing, and only reads vCenter.
pub fn command(dry: bool, no_wait: bool, sweep: bool) -> Res<bool> {
    let j = Journal::default_path();
    if dry {
        return dry_run(&j, sweep);
    }
    let _lock = if no_wait {
        match try_engine_lock()? {
            Some(l) => l,
            None => {
                println!("a job holds the engine lock; its own start-of-job reconcile covers this");
                return Ok(true);
            }
        }
    } else {
        crate::util::engine_lock()?
    };
    let rep = reconcile_locked(&j, "reconcile")?;
    for job in &rep.running {
        println!("running, left alone: {job}");
    }
    println!("journal: {}", rep.summary());
    let mut ok = rep.failed.is_empty();
    if sweep {
        let g = Govc::from_creds()?;
        for line in legacy_sweep(&g, false) {
            println!("{line}");
            ok &= !line.contains("FAILED");
        }
        let _ = crate::proxy::refresh_state(&g);
    }
    Ok(ok)
}

fn dry_run(j: &Journal, sweep: bool) -> Res<bool> {
    let st = j.state()?;
    let p = plan(&st, &alive);
    println!(
        "journal {}: {} job(s), {} running",
        j.path.display(),
        st.len(),
        p.running.len()
    );
    if !j.path.exists() {
        println!("no journal yet: nothing journaled to remove");
    }
    for job in &p.running {
        println!("running, left alone: {job}");
    }
    for (job, id, r) in &p.remove {
        let verdict = match allowed(r) {
            Ok(()) => format!("would remove ({})", r.undo()),
            Err(e) => e,
        };
        println!("{job} #{id}: {}: {verdict}", r.describe());
    }
    for job in &p.end {
        println!("{job}: would be ended as killed");
    }
    if p.remove.is_empty() && p.end.is_empty() {
        println!("nothing journaled to remove");
    }
    if sweep {
        let g = Govc::from_creds()?;
        for line in legacy_sweep(&g, true) {
            println!("{line}");
        }
    }
    Ok(true)
}

/// Removes, or with `dry` only lists, what the engine may have left without a journal.
fn legacy_sweep(g: &Govc, dry: bool) -> Vec<String> {
    let mut out = Vec::new();
    let ops = crate::proxy::GovcOps(g);
    match crate::proxy::list(g) {
        Ok(ps) => {
            for p in ps {
                let disks = crate::proxy::Ops::disks(&ops, &p);
                let on = crate::proxy::Ops::powered_on(&ops, &p);
                match (disks, on) {
                    (Ok(d), Ok(on)) => {
                        let foreign: Vec<String> = d
                            .iter()
                            .filter(|x| !crate::proxy::is_own_disk(&p, x))
                            .map(|x| x.file.clone())
                            .collect();
                        if foreign.is_empty() && !on {
                            out.push(format!("sweep: {p}: off, no foreign disk"));
                        } else if dry {
                            out.push(format!(
                                "sweep: {p}: would detach {} foreign disk(s) [{}] and power off (on: {on})",
                                foreign.len(),
                                foreign.join(", ")
                            ));
                        } else {
                            match crate::proxy::cleanup(&ops, &p) {
                                Ok(n) => out
                                    .push(format!("sweep: {p}: {n} disk(s) detached, powered off")),
                                Err(e) => out.push(format!("sweep: {p}: FAILED: {e}")),
                            }
                        }
                    }
                    (Err(e), _) | (_, Err(e)) => {
                        out.push(format!("sweep: {p}: FAILED to read: {e}"))
                    }
                }
            }
        }
        Err(e) => out.push(format!("sweep: proxies: FAILED to list: {e}")),
    }
    let vms = crate::paths::default_vms().unwrap_or_else(|e| {
        out.push(format!("sweep: VMs: FAILED to read: {e}"));
        Vec::new()
    });
    for vm in vms {
        match g.vm_info(&vm) {
            Ok(Some(i)) => {
                let own: Vec<String> = crate::vadp::snapshots(&i)
                    .into_iter()
                    .filter(|s| s.name.starts_with(crate::vadp::SNAP_PREFIX))
                    .map(|s| s.name)
                    .collect();
                if own.is_empty() {
                    out.push(format!("sweep: {vm}: no engine snapshot"));
                } else if dry {
                    out.push(format!("sweep: {vm}: would remove {}", own.join(", ")));
                } else {
                    match crate::vadp::remove_own_snapshots(g, &vm, &i) {
                        Ok(n) => out.push(format!("sweep: {vm}: {n} engine snapshot(s) removed")),
                        Err(e) => out.push(format!("sweep: {vm}: FAILED: {e}")),
                    }
                }
            }
            Ok(None) => out.push(format!("sweep: {vm}: not in vCenter")),
            Err(e) => out.push(format!("sweep: {vm}: FAILED to read: {e}")),
        }
        let clone = format!("{}{vm}", crate::paths::CLONE_PREFIX);
        match g.vm_info(&clone) {
            Ok(None) => {}
            Ok(Some(_)) if dry => out.push(format!("sweep: would destroy {clone}")),
            Ok(Some(_)) => match g.destroy_if_present(&clone) {
                Ok(_) => out.push(format!("sweep: {clone} destroyed")),
                Err(e) => out.push(format!("sweep: {clone}: FAILED: {e}")),
            },
            Err(e) => out.push(format!("sweep: {clone}: FAILED to read: {e}")),
        }
    }
    out
}

// ---------------------------------------------------------------- the production remover

pub struct GovcRemover {
    g: OnceCell<Res<Govc>>,
    fix: crate::readyfix::FixUndo,
}

impl GovcRemover {
    pub fn new() -> Self {
        GovcRemover {
            g: OnceCell::new(),
            fix: crate::readyfix::FixUndo::default(),
        }
    }
    fn g(&self) -> Res<&Govc> {
        self.g
            .get_or_init(Govc::from_creds)
            .as_ref()
            .map_err(|e| e.clone())
    }
}

fn store_tmp_matches(root: &Path, dir: &str) -> bool {
    root.join("tmp") == Path::new(dir)
}

/// Deletes the regular files in `dir` modified at or after `since` (a dead writer's packs).
pub fn remove_tmp_files(dir: &Path, since: u64) -> Removal {
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Removal::Gone,
        // Unread is not removed: the row stays open for the next reconcile.
        Err(e) => return Removal::Failed(format!("{}: {e}", dir.display())),
    };
    let mut n = 0;
    for e in rd.flatten() {
        let Ok(m) = e.metadata() else { continue };
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if m.is_file() && mtime + 2 >= since {
            if let Err(x) = fs::remove_file(e.path()) {
                return Removal::Failed(format!("{}: {x}", e.path().display()));
            }
            n += 1;
        }
    }
    Removal::Removed(format!("{n} file(s)"))
}

/// What `restores.json` at `path` says about destroying the `zz-` VM `name`: the outcome when it
/// must stay, None when it may go.
/// An unreadable file holds every restore work VM, as `cleanup` does: which are verified is unknown.
fn restore_hold(path: &Path, name: &str) -> Option<Removal> {
    match crate::util::read_json(path) {
        Ok(v) => v
            .is_some_and(|v| v.get(name).is_some())
            .then(|| Removal::Kept("a verified restore; cleanup renames it".into())),
        Err(e) if name.starts_with(crate::paths::RESTORE_WORK_PREFIX) => Some(Removal::Failed(e)),
        Err(_) => None,
    }
}

impl Remover for GovcRemover {
    fn remove(&self, r: &Resource) -> Removal {
        let res = (|| -> Res<Removal> {
            match r {
                Resource::Snapshot { vm, name } => {
                    let g = self.g()?;
                    let Some(i) = g.vm_info(vm)? else {
                        return Ok(Removal::Gone);
                    };
                    let mine: Vec<_> = crate::vadp::snapshots(&i)
                        .into_iter()
                        .filter(|s| s.name == *name)
                        .collect();
                    if mine.is_empty() {
                        return Ok(Removal::Gone);
                    }
                    for s in &mine {
                        g.run(&["snapshot.remove", "-vm", vm, &s.moref], "snapshot.remove")?;
                    }
                    Ok(Removal::Removed(String::new()))
                }
                Resource::Vm { name } => {
                    let restores = Path::new(crate::paths::STATE_DIR).join("restores.json");
                    if let Some(hold) = restore_hold(&restores, name) {
                        return Ok(hold);
                    }
                    let g = self.g()?;
                    Ok(if g.destroy_if_present(name)? {
                        Removal::Removed(String::new())
                    } else {
                        Removal::Gone
                    })
                }
                Resource::ProxyDisk { proxy, file, link } => {
                    let g = self.g()?;
                    if g.vm_info(proxy)?.is_none() {
                        return Ok(Removal::Gone);
                    }
                    let ops = crate::proxy::GovcOps(g);
                    let disks = crate::proxy::Ops::disks(&ops, proxy)?;
                    let d = disks.iter().find(|d| {
                        if *link {
                            d.parent.as_deref() == Some(file.as_str())
                                && crate::proxy::is_own_delta(proxy, d)
                        } else {
                            d.file == *file && !crate::proxy::is_own_disk(proxy, d)
                        }
                    });
                    let Some(d) = d else {
                        return Ok(Removal::Gone);
                    };
                    crate::proxy::Ops::detach_keep(&ops, proxy, d.key)?;
                    if crate::proxy::is_own_delta(proxy, d) {
                        crate::proxy::Ops::delete_delta(&ops, proxy, &d.file)?;
                    }
                    Ok(Removal::Removed("detached, files kept".into()))
                }
                Resource::ProxyOn { proxy } => {
                    let g = self.g()?;
                    if g.vm_info(proxy)?.is_none() {
                        return Ok(Removal::Gone);
                    }
                    let n = crate::proxy::cleanup(&crate::proxy::GovcOps(g), proxy)?;
                    Ok(Removal::Removed(format!(
                        "{n} disk(s) detached, powered off"
                    )))
                }
                Resource::StoreTmp { dir, since } => {
                    let pool = crate::repository::pin_all()?;
                    let volume = pool
                        .iter()
                        .find(|volume| store_tmp_matches(&volume.path, dir))
                        .ok_or("the journaled repository volume is no longer selected")?;
                    let tmp = volume.directory("tmp")?;
                    Ok(remove_tmp_files(&tmp.io_path(), *since))
                }
                Resource::LocalPath { path } => {
                    let p = Path::new(path);
                    let r = if p.is_dir() {
                        fs::remove_dir_all(p)
                    } else {
                        fs::remove_file(p)
                    };
                    match r {
                        Ok(()) => Ok(Removal::Removed(String::new())),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Removal::Gone),
                        Err(e) => Err(format!("{path}: {e}")),
                    }
                }
                Resource::DatastoreFile { ds, path } => {
                    self.g()?
                        .run(&["datastore.rm", "-ds", ds, "-f", path], "datastore.rm")?;
                    Ok(Removal::Removed(String::new()))
                }
                Resource::StoreSnapshot { name } => {
                    let repo = crate::store::open_default()?;
                    if !repo.list_snapshots()?.iter().any(|n| n == name) {
                        return Ok(Removal::Gone);
                    }
                    repo.delete_snapshot(name)?;
                    Ok(Removal::Removed(String::new()))
                }
                Resource::FixSnapshot { vm, .. } => {
                    // No site file or creds.env login: the snapshot is reverted through vCenter.
                    let logins = crate::readyfix::guest_logins().unwrap_or_default();
                    let login = crate::util::read_credentials(crate::paths::CREDS_ENV)
                        .ok()
                        .and_then(|env| crate::readyfix::login_in(&logins, &env, vm));
                    let vc = match login {
                        Some(login) => crate::readyfix::GovcVc::with_login(self.g()?, login),
                        None => crate::readyfix::GovcVc::vcenter(self.g()?),
                    };
                    Ok(self
                        .fix
                        .remove(&vc, r, unix_now(), &crate::readyfix::state_path()))
                }
                Resource::KvmWork { dir } => Ok(crate::kvm::reconcile_work(
                    Path::new(dir),
                    &crate::kvm::state_path(),
                    unix_now(),
                )),
            }
        })();
        res.unwrap_or_else(Removal::Failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn snap(vm: &str) -> Resource {
        Resource::Snapshot {
            vm: vm.into(),
            name: format!("airgap-engine-20261116-070000-{vm}"),
        }
    }

    fn started(j: &Journal, job: &str, pid: u32) {
        let mut r = Row::new("started", job);
        r.cmd = Some("backup".into());
        r.run = Some("20261116-070000".into());
        r.pid = Some(pid);
        r.pid_start = Some(1);
        r.boot = Some("b".into());
        j.append(&r).unwrap();
    }

    fn acquired(j: &Journal, job: &str, id: u64, res: Resource) {
        let mut r = Row::new("acquired", job);
        r.id = Some(id);
        r.res = Some(res);
        j.append(&r).unwrap();
    }

    fn released(j: &Journal, job: &str, id: u64) {
        let mut r = Row::new("released", job);
        r.id = Some(id);
        r.how = Some("removed".into());
        j.append(&r).unwrap();
    }

    /// Answers from a table and records every call.
    struct Fake {
        calls: RefCell<Vec<Resource>>,
        answer: Box<dyn Fn(&Resource) -> Removal>,
    }

    impl Remover for Fake {
        fn remove(&self, r: &Resource) -> Removal {
            self.calls.borrow_mut().push(r.clone());
            (self.answer)(r)
        }
    }

    #[test]
    fn rows_fold_into_held_and_released_resources_and_a_torn_line_is_skipped() {
        let t = crate::testdir::TempDir::new("journal-fold");
        let j = Journal::at(&t.0);
        started(&j, "a", 1);
        acquired(&j, "a", 1, snap("CertStore"));
        acquired(
            &j,
            "a",
            2,
            Resource::Vm {
                name: "zz-airgap-CertStore".into(),
            },
        );
        released(&j, "a", 2);
        // A crash mid-write leaves half a line; the next row still lands on its own line.
        fs::OpenOptions::new()
            .append(true)
            .open(&j.path)
            .unwrap()
            .write_all(b"{\"row\":\"acqu")
            .unwrap();
        acquired(
            &j,
            "a",
            3,
            Resource::ProxyOn {
                proxy: "airgap-proxy-192.0.2.12".into(),
            },
        );
        let st = j.state().unwrap();
        let a = &st["a"];
        assert_eq!(a.res.len(), 3);
        let open: Vec<u64> = a.unreleased().map(|(i, _)| *i).collect();
        assert_eq!(open, vec![1, 3]);
        assert_eq!(a.res[&2].released.as_deref(), Some("removed"));
    }

    /// A crash or a full disk can cut a row inside a multi-byte character (an error text from
    /// vCenter). Every other row must still be read, or reconcile and leftovers go blind.
    #[test]
    fn a_row_cut_inside_a_character_hides_no_other_row() {
        let t = crate::testdir::TempDir::new("journal-utf8");
        let j = Journal::at(&t.0);
        started(&j, "a", 1);
        acquired(&j, "a", 1, snap("CertStore"));
        let mut torn = br#"{"row":"cleanup-failed","job":"a","id":1,"error":"caf"#.to_vec();
        torn.push(0xC3);
        fs::OpenOptions::new()
            .append(true)
            .open(&j.path)
            .unwrap()
            .write_all(&torn)
            .unwrap();
        acquired(&j, "a", 2, snap("secrets"));
        let open = j.state().unwrap().get("a").map(|s| s.unreleased().count());
        assert_eq!(open, Some(2));
        let p = plan(&j.state().unwrap(), &|_| false);
        assert_eq!(p.remove.len(), 2, "reconcile must see both snapshots");
    }

    /// A journal that cannot be read (here a directory in its place, an I/O error other than
    /// not-found) stops reconcile with an error naming it: nothing is removed, nothing ended,
    /// and nothing that reads it (pending deletions, leftovers, compaction) takes it for empty.
    #[test]
    fn an_unreadable_journal_stops_reconcile_and_is_never_taken_for_empty() {
        let t = crate::testdir::TempDir::new("journal-unreadable");
        let j = Journal::at(&t.0);
        fs::create_dir_all(&j.path).unwrap();
        let mut failed = Vec::new();
        match reconcile_locked(&j, "test") {
            Err(e) if e.contains("journal.jsonl") => {}
            other => failed.push(format!("reconcile: {other:?}")),
        }
        if pending_in(&j).is_ok() {
            failed.push("pending deletions read as none".to_string());
        }
        if leftovers(&j).is_ok() {
            failed.push("leftovers read as none".to_string());
        }
        if j.compact(unix_now()).is_ok() {
            failed.push("compaction went on".to_string());
        }
        if dry_run(&j, false).is_ok() {
            failed.push("dry run reported nothing to do".to_string());
        }
        assert!(j.path.is_dir(), "the journal path was replaced");
        // A tmp directory that cannot be listed is not gone: its row stays open.
        let file = t.0.join("not-a-dir");
        fs::write(&file, b"x").unwrap();
        if !matches!(remove_tmp_files(&file, 0), Removal::Failed(_)) {
            failed.push("an unlistable tmp directory was released as gone".to_string());
        }
        assert!(failed.is_empty(), "{failed:#?}");
    }

    /// A backup killed after any row of its journal: reconcile removes each thing it still held
    /// exactly once, ends the job exactly once, and a second reconcile does nothing.
    #[test]
    fn a_job_killed_after_any_row_is_reconciled_once() {
        let clone = Resource::Vm {
            name: "zz-airgap-monitor".into(),
        };
        let proxy = Resource::ProxyOn {
            proxy: "airgap-proxy-192.0.2.13".into(),
        };
        // (row, id, resource): the sequence a VADP backup of one VM writes, with its `requested`
        // note, a removal that failed once and the VM's result note.
        let script: Vec<(&str, u64, Option<Resource>)> = vec![
            ("started", 0, None),
            ("note", 0, None),
            ("acquired", 1, Some(snap("monitor"))),
            ("acquired", 2, Some(proxy.clone())),
            ("acquired", 3, Some(clone.clone())),
            ("released", 3, None),
            ("cleanup-failed", 2, None),
            ("released", 1, None),
            ("note", 1, None),
            ("released", 2, None),
            ("ended", 0, None),
        ];
        for cut in 1..=script.len() {
            let t = crate::testdir::TempDir::new(&format!("journal-kill-{cut}"));
            let j = Journal::at(&t.0);
            let mut open: Vec<u64> = Vec::new();
            for (row, id, res) in &script[..cut] {
                match *row {
                    "started" => started(&j, "b", 7),
                    "acquired" => {
                        acquired(&j, "b", *id, res.clone().unwrap());
                        open.push(*id);
                    }
                    "released" => {
                        released(&j, "b", *id);
                        open.retain(|x| x != id);
                    }
                    "note" => {
                        let mut n = Row::new("note", "b");
                        n.note = Some(if *id == 0 {
                            json!({"requested": ["monitor"]})
                        } else {
                            json!({"vm_result": {"vm": "monitor", "ok": true}})
                        });
                        j.append(&n).unwrap();
                    }
                    "cleanup-failed" => {
                        let mut f = Row::new("cleanup-failed", "b");
                        f.id = Some(*id);
                        f.error = Some("device.remove: connection reset".into());
                        j.append(&f).unwrap();
                    }
                    _ => {
                        let mut e = Row::new("ended", "b");
                        e.result = Some("ok".into());
                        j.append(&e).unwrap();
                    }
                }
            }
            let fake = Fake {
                calls: RefCell::new(vec![]),
                answer: Box::new(|_| Removal::Removed(String::new())),
            };
            let rep = execute(&j, &plan(&j.state().unwrap(), &|_| false), &fake, "test");
            let mut removed: Vec<u64> = Vec::new();
            for r in fake.calls.borrow().iter() {
                let id = script
                    .iter()
                    .find(|(_, _, x)| x.as_ref() == Some(r))
                    .unwrap()
                    .1;
                removed.push(id);
            }
            let mut want = open.clone();
            want.reverse();
            assert_eq!(
                removed, want,
                "cut after row {cut}: newest first, each once"
            );
            let killed = cut < script.len();
            assert_eq!(rep.ended.len(), usize::from(killed), "cut after row {cut}");
            // The notes survive the reconcile: the dead run's line names what it was asked for.
            let st = j.state().unwrap();
            let notes = &st["b"].notes;
            assert_eq!(
                notes.iter().find_map(|n| n.get("requested").cloned()),
                (cut >= 2).then(|| json!(["monitor"])),
                "cut after row {cut}"
            );
            let again = plan(&j.state().unwrap(), &|_| false);
            assert!(
                again.remove.is_empty() && again.end.is_empty(),
                "cut after row {cut}: a second reconcile has work: {again:?}"
            );
        }
    }

    /// The reconcile decisions: a running job is left alone; a dead job's unreleased resources
    /// are removed newest first and the job is ended; a failed removal stays for next time; a job
    /// that ended with everything released is not touched.
    #[test]
    fn reconcile_removes_what_dead_jobs_left_and_keeps_what_failed() {
        let t = crate::testdir::TempDir::new("journal-reconcile");
        let j = Journal::at(&t.0);
        started(&j, "dead", 100);
        acquired(&j, "dead", 1, snap("monitor"));
        acquired(
            &j,
            "dead",
            2,
            Resource::Vm {
                name: "zz-airgap-monitor".into(),
            },
        );
        acquired(
            &j,
            "dead",
            3,
            Resource::ProxyOn {
                proxy: "airgap-proxy-192.0.2.13".into(),
            },
        );
        released(&j, "dead", 2);
        started(&j, "live", 200);
        acquired(&j, "live", 1, snap("secrets"));
        started(&j, "done", 300);
        acquired(&j, "done", 1, snap("Wiki"));
        released(&j, "done", 1);
        let mut e = Row::new("ended", "done");
        e.result = Some("ok".into());
        j.append(&e).unwrap();
        let alive = |r: &Row| r.pid == Some(200);
        let p = plan(&j.state().unwrap(), &alive);
        assert_eq!(p.running, vec!["live".to_string()]);
        assert_eq!(
            p.remove.iter().map(|x| x.1).collect::<Vec<_>>(),
            vec![3, 1],
            "newest first, the released clone skipped"
        );
        assert_eq!(p.end, vec!["dead".to_string()]);
        let fake = Fake {
            calls: RefCell::new(vec![]),
            answer: Box::new(|r| match r {
                Resource::Snapshot { .. } => Removal::Failed("task in progress".into()),
                _ => Removal::Removed(String::new()),
            }),
        };
        let rep = execute(&j, &p, &fake, "test");
        assert_eq!(fake.calls.borrow().len(), 2);
        assert_eq!(rep.removed.len(), 1);
        assert_eq!(rep.failed.len(), 1);
        assert_eq!(rep.ended, vec!["dead".to_string()]);
        // The next pass: only the failed snapshot is left, the job is not ended twice.
        let st = j.state().unwrap();
        assert_eq!(
            st["dead"].ended.as_ref().unwrap().result.as_deref(),
            Some("killed")
        );
        assert_eq!(
            st["dead"].res[&1].failures,
            vec!["task in progress".to_string()]
        );
        let p2 = plan(&st, &alive);
        assert_eq!(p2.remove.len(), 1);
        assert!(p2.end.is_empty());
        let gone = Fake {
            calls: RefCell::new(vec![]),
            answer: Box::new(|_| Removal::Gone),
        };
        execute(&j, &p2, &gone, "test");
        assert!(plan(&j.state().unwrap(), &alive).remove.is_empty());
    }

    /// The guard test: a journal row naming something the engine never makes (a production VM,
    /// a user's snapshot, a non-proxy, a path outside the seeds) is refused and never acted on.
    #[test]
    fn a_forged_row_naming_production_is_refused() {
        let t = crate::testdir::TempDir::new("journal-forged");
        let j = Journal::at(&t.0);
        started(&j, "x", 1);
        let forged = [
            Resource::Vm {
                name: "secrets".into(),
            },
            Resource::Snapshot {
                vm: "Wiki".into(),
                name: "before-upgrade".into(),
            },
            Resource::ProxyOn {
                proxy: "OtherVm".into(),
            },
            Resource::ProxyDisk {
                proxy: "secrets".into(),
                file: "[local-ds-3] secrets/secrets.vmdk".into(),
                link: false,
            },
            Resource::LocalPath {
                path: "/etc/airgap-engine".into(),
            },
            Resource::DatastoreFile {
                ds: "local-ds-2".into(),
                path: "Wiki/Wiki-flat.vmdk".into(),
            },
            Resource::StoreTmp {
                dir: "/var/backups".into(),
                since: 0,
            },
        ];
        for (i, r) in forged.iter().enumerate() {
            acquired(&j, "x", i as u64 + 1, r.clone());
            assert!(allowed(r).is_err(), "{r:?}");
        }
        let fake = Fake {
            calls: RefCell::new(vec![]),
            answer: Box::new(|_| Removal::Removed(String::new())),
        };
        let p = plan(&j.state().unwrap(), &|_| false);
        let rep = execute(&j, &p, &fake, "test");
        assert!(
            fake.calls.borrow().is_empty(),
            "acted on {:?}",
            fake.calls.borrow()
        );
        assert_eq!(rep.failed.len(), forged.len());
        // Its own things pass.
        for ok in [
            snap("secrets"),
            Resource::Vm {
                name: "zz-bootcheck-secrets".into(),
            },
            Resource::ProxyOn {
                proxy: "airgap-proxy-192.0.2.14".into(),
            },
            Resource::LocalPath {
                path: "/run/airgap-engine/seed-airgap-proxy-192.0.2.14".into(),
            },
            Resource::DatastoreFile {
                ds: "local-ds-4".into(),
                path: "airgap-proxy-192.0.2.14/seed.iso".into(),
            },
        ] {
            assert!(allowed(&ok).is_ok(), "{ok:?}");
        }
    }

    /// A verified restore is never destroyed by reconcile; with restores.json unreadable it is
    /// unknown which restores are verified, so none is destroyed (ENGINE.md: an unreadable state
    /// file is an error, and nothing that depends on it is done).
    #[test]
    fn an_unreadable_restores_file_destroys_no_restore() {
        let t = crate::testdir::TempDir::new("journal-restores");
        let p = t.0.join("restores.json");
        let work = "zz-restore-secrets-20261116-070000";
        assert_eq!(restore_hold(&p, work), None, "missing: nothing verified");
        fs::write(
            &p,
            format!("{{\"{work}\": \"secrets-restored-20261116-070000\"}}"),
        )
        .unwrap();
        assert!(matches!(restore_hold(&p, work), Some(Removal::Kept(_))));
        assert_eq!(restore_hold(&p, "zz-airgap-secrets"), None);
        fs::write(&p, format!("{{\"{work}\": \"secrets-rest")).unwrap();
        let hold = restore_hold(&p, work);
        assert!(
            matches!(hold, Some(Removal::Failed(ref e)) if e.contains("restores.json")),
            "{hold:?}"
        );
        // A snapshot clone is never a restore: it goes as before.
        assert_eq!(restore_hold(&p, "zz-airgap-secrets"), None);
        // JSON of another shape is unreadable, never "nothing verified".
        for wrong in ["[]", "null", "\"x\"", "7"] {
            fs::write(&p, wrong).unwrap();
            let hold = restore_hold(&p, work);
            assert!(
                matches!(hold, Some(Removal::Failed(_))),
                "{wrong}: {hold:?}"
            );
        }
    }

    #[test]
    fn only_the_writers_own_tmp_files_are_removed() {
        let t = crate::testdir::TempDir::new("journal-tmp");
        let old = t.0.join("old.pack");
        fs::write(&old, b"x").unwrap();
        let f = fs::File::options().write(true).open(&old).unwrap();
        f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1000))
            .unwrap();
        drop(f);
        fs::write(t.0.join("new.pack"), b"y").unwrap();
        let since = unix_now() - 60;
        assert_eq!(
            remove_tmp_files(&t.0, since),
            Removal::Removed("1 file(s)".into())
        );
        assert!(old.exists());
        assert!(!t.0.join("new.pack").exists());
    }

    #[test]
    fn compaction_keeps_anything_open_and_drops_old_closed_jobs() {
        let t = crate::testdir::TempDir::new("journal-compact");
        let j = Journal::at(&t.0);
        started(&j, "old", 1);
        let mut e = Row::new("ended", "old");
        e.ts = 1000;
        e.result = Some("ok".into());
        j.append(&e).unwrap();
        started(&j, "leaky", 2);
        acquired(&j, "leaky", 1, snap("monitor"));
        let mut e = Row::new("ended", "leaky");
        e.ts = 1000;
        j.append(&e).unwrap();
        started(&j, "recent", 3);
        let mut e = Row::new("ended", "recent");
        e.result = Some("ok".into());
        j.append(&e).unwrap();
        assert_eq!(j.compact(unix_now()).unwrap(), 1);
        let st = j.state().unwrap();
        assert!(!st.contains_key("old"));
        assert!(st.contains_key("leaky") && st.contains_key("recent"));
        assert_eq!(j.compact(unix_now()).unwrap(), 0);
    }

    #[test]
    fn this_process_is_alive_and_a_made_up_one_is_not() {
        let me = std::process::id();
        let mut r = Row::new("started", "me");
        r.pid = Some(me);
        r.pid_start = pid_start(me);
        r.boot = Some(boot_id());
        assert!(r.pid_start.is_some());
        assert!(alive(&r));
        r.pid_start = Some(r.pid_start.unwrap() + 1);
        assert!(!alive(&r), "a reused pid is not the job");
        r.pid_start = pid_start(me);
        r.boot = Some("another boot".into());
        assert!(!alive(&r));
    }
}
