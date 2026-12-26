//! The backup engine's state files (`/var/lib/airgap-engine/`, ENGINE.md "State files for the
//! dashboard"), read as loosely typed JSON so an older or newer schema shows what it can instead
//! of nothing. `view` turns them into what the page shows; nothing here writes anything.

use crate::model::{Alert, Asset, Inventory};
use crate::ratio;
use crate::timefmt;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub mod native;

/// The schema the console was written against. A newer one is read as far as it matches.
pub const KNOWN_SCHEMA: u64 = 1;
/// Engine snapshots older than this are outside their objective once the daily timer runs.
pub const RPO_ENGINE: i64 = 2 * 86_400;

pub const STATE_FILES: &[&str] = &[
    "backups.json",
    "runs.jsonl",
    "bench-history.jsonl",
    "bootchecks.json",
    "point-checks.json",
    "cbt-changes.jsonl",
    "mounts.json",
    "readiness.json",
    "transports.json",
    "vcenter.json",
    "workers.json",
    "proxies.json",
    "instant.json",
    "offsite.json",
    "readyfix.json",
    "kvm-restores.json",
];

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct FileNote {
    pub file: String,
    /// ok, missing, unreadable, old (`old_format`) or newer.
    pub state: String,
    pub detail: String,
    pub updated: Option<i64>,
}

/// The raw files, each parsed once.
#[derive(Default, Debug)]
pub struct Files {
    pub json: BTreeMap<String, Value>,
    pub lines: BTreeMap<String, Vec<Value>>,
    pub notes: Vec<FileNote>,
    bad_run_lines: usize,
}

impl Files {
    pub(crate) fn get(&self, name: &str) -> &Value {
        self.json.get(name).unwrap_or(&Value::Null)
    }
    pub(crate) fn rows(&self, name: &str) -> &[Value] {
        self.lines.get(name).map(Vec::as_slice).unwrap_or(&[])
    }
}

pub fn load(dir: &Path) -> Files {
    let mut f = Files::default();
    for name in STATE_FILES {
        let path = dir.join(name);
        // Bytes, not a string: one line cut inside a character must not cost the whole file.
        let text = match std::fs::read(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                f.notes.push(note(name, "missing", "not written yet", None));
                continue;
            }
            Err(e) => {
                f.notes.push(note(name, "unreadable", &e.to_string(), None));
                continue;
            }
        };
        if name.ends_with(".jsonl") {
            let (rows, bad) = parse_jsonl(&text);
            if *name == "runs.jsonl" {
                f.bad_run_lines = bad;
            }
            let detail = if bad > 0 {
                format!("{} lines, {bad} unreadable and skipped", rows.len() + bad)
            } else {
                format!("{} lines", rows.len())
            };
            let updated = rows
                .last()
                .and_then(|r| time(r, "time").or(time(r, "finished")));
            f.notes.push(note(
                name,
                if bad > 0 && rows.is_empty() {
                    "unreadable"
                } else {
                    "ok"
                },
                &detail,
                updated,
            ));
            f.lines.insert(name.to_string(), rows);
        } else {
            match serde_json::from_slice::<Value>(&text) {
                Ok(v)
                    if v.is_object()
                        && let Some(why) = old_format(name, &v) =>
                {
                    f.notes.push(note(name, "old", why, time(&v, "updated")));
                }
                Ok(v) if v.is_object() => {
                    let schema = v["schema"].as_u64();
                    let updated = time(&v, "updated");
                    match schema {
                        Some(s) if s > KNOWN_SCHEMA => f.notes.push(note(
                            name,
                            "newer",
                            &format!("schema {s}; the console reads {KNOWN_SCHEMA} and shows what matches"),
                            updated,
                        )),
                        None => f.notes.push(note(name, "ok", "no schema field (early format)", updated)),
                        _ => f.notes.push(note(name, "ok", "", updated)),
                    }
                    f.json.insert(name.to_string(), v);
                }
                Ok(_) => f
                    .notes
                    .push(note(name, "unreadable", "not a JSON object", None)),
                Err(e) => f.notes.push(note(name, "unreadable", &e.to_string(), None)),
            }
        }
    }
    // An optional supplement. It never modifies the signed or sealed backup data.
    if let Ok(data) = std::fs::read(dir.join("snapshot-power.json"))
        && let Ok(proof) = serde_json::from_slice::<Value>(&data)
        && proof["schema"] == 1
        && proof["points"].is_object()
    {
        f.json.insert("snapshot-power.json".into(), proof);
    }
    // A missing file another one proves the engine wrote was removed or lost: what is derived
    // from it is unknown, not clear, so it counts as unreadable.
    let rows = f.rows("runs.jsonl");
    let proof = |name: &str| -> Option<&'static str> {
        match name {
            "backups.json" => rows
                .iter()
                .any(crate::health::is_backup)
                .then_some("runs.jsonl records backup runs"),
            "runs.jsonl" => {
                let bk = f.get("backups.json");
                (bk["last_run"].is_object() || bk["vms"].as_object().is_some_and(|m| !m.is_empty()))
                    .then_some("backups.json names backup runs")
            }
            "offsite.json" => rows
                .iter()
                .any(|r| r["kind"].as_str() == Some("offsite"))
                .then_some("runs.jsonl records offsite runs"),
            _ => None,
        }
    };
    let found: Vec<(usize, &'static str)> = f
        .notes
        .iter()
        .enumerate()
        .filter(|(_, n)| n.state == "missing")
        .filter_map(|(i, n)| proof(&n.file).map(|p| (i, p)))
        .collect();
    for (i, p) in found {
        let n = &mut f.notes[i];
        n.state = "unreadable".into();
        n.detail = format!("missing, but {p}: removed or lost");
    }
    f
}

/// A file an engine from before the upgrade wrote: it lacks a field the current engine always
/// writes. Nothing in it is read, so everything derived from it is unknown until the engine
/// rewrites the file; no field is mapped over from the old format.
fn old_format(name: &str, v: &Value) -> Option<&'static str> {
    match name {
        "backups.json" if v["store"]["bytes_at"].as_str().is_none() => Some(
            "written before the store size carried its read time; unknown until a backup, gc or list rewrites it",
        ),
        "offsite.json" if v["bucket"].as_str().is_none_or(str::is_empty) => Some(
            "written before the engine recorded the copy's destination; unknown until the next production copy rewrites it",
        ),
        _ => None,
    }
}

fn note(file: &str, state: &str, detail: &str, updated: Option<i64>) -> FileNote {
    FileNote {
        file: file.into(),
        state: state.into(),
        detail: detail.into(),
        updated,
    }
}

pub fn parse_jsonl(text: &[u8]) -> (Vec<Value>, usize) {
    let mut rows = Vec::new();
    let mut bad = 0;
    for l in text
        .split(|b| *b == b'\n')
        .filter(|l| !l.trim_ascii().is_empty())
    {
        match serde_json::from_slice::<Value>(l) {
            Ok(v) if v.is_object() => rows.push(v),
            _ => bad += 1,
        }
    }
    (rows, bad)
}

// ---------- loose field access ----------

pub(crate) fn s(v: &Value, k: &str) -> Option<String> {
    match &v[k] {
        Value::String(x) if !x.is_empty() => Some(x.clone()),
        _ => None,
    }
}

pub(crate) fn f(v: &Value, k: &str) -> Option<f64> {
    v[k].as_f64().filter(|x| x.is_finite())
}

pub(crate) fn u(v: &Value, k: &str) -> Option<u64> {
    v[k].as_u64()
        .or_else(|| v[k].as_f64().filter(|x| *x >= 0.0).map(|x| x as u64))
}

pub(crate) fn b(v: &Value, k: &str) -> Option<bool> {
    v[k].as_bool()
}

/// RFC 3339 text or epoch seconds.
pub(crate) fn time(v: &Value, k: &str) -> Option<i64> {
    match &v[k] {
        Value::String(x) => timefmt::parse_iso(x),
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

pub(crate) fn strings(v: &Value) -> Vec<String> {
    match v {
        Value::Array(a) => a
            .iter()
            .filter_map(|x| match x {
                Value::String(s) => Some(s.clone()),
                Value::Null => None,
                o => Some(o.to_string()),
            })
            .collect(),
        Value::String(s) if !s.is_empty() => vec![s.clone()],
        _ => vec![],
    }
}

/// `<run>_<vm>`: (run, vm), with the run a `YYYYMMDD-HHMMSS` stamp.
pub fn split_snapshot(name: &str) -> Option<(&str, &str)> {
    let (run, vm) = name.split_once('_')?;
    (crate::parse::is_stamp(run) && !vm.is_empty()).then_some((run, vm))
}

// ---------- the view ----------

#[derive(Serialize, Clone, Debug, Default)]
pub struct StoreView {
    pub path: String,
    pub bytes: Option<u64>,
    /// When `bytes` was read: the engine's `bytes_at`.
    pub bytes_at: Option<i64>,
    pub packs: Option<u64>,
    pub chunks: Option<u64>,
    pub format: String,
    pub compression: String,
    pub cipher: String,
    pub policy: String,
}

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct PointView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollup: Option<Value>,
    pub media: bool,
    pub vm: String,
    pub snapshot: String,
    pub run: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) vmware_identity: Option<crate::vmware_identity::VmwareIdentity>,
    pub time: Option<i64>,
    pub in_store: bool,
    /// The VM's disks, the size a read is measured against.
    pub logical_bytes: Option<u64>,
    /// What the run read from vSphere (changed blocks only on a CBT run).
    pub read_bytes: Option<u64>,
    pub new_bytes: Option<u64>,
    pub stored_bytes: Option<u64>,
    pub chunks: Option<u64>,
    pub new_chunks: Option<u64>,
    pub seconds: Option<f64>,
    pub ingest_mb_per_s: Option<f64>,
    pub hash_backend: Option<String>,
    pub transport: Option<String>,
    /// Capture-time power or guest consistency, when supported by evidence.
    pub consistency: Option<String>,
    pub consistency_note: String,
    /// Disk size against what the run added to the store: dedup and compression together.
    pub dedup_ratio: Option<f64>,
    /// New chunk bytes against their stored size: zstd alone.
    pub compression_ratio: Option<f64>,
    pub ok: Option<bool>,
    pub error: Option<String>,
    pub disks: Vec<String>,
    pub mounted: bool,
    pub bootcheck: Option<String>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct RunVm {
    pub vm: String,
    pub ok: Option<bool>,
    pub error: Option<String>,
    /// Where the VM's backup failed (engine runs since 2026-11-17).
    pub step: Option<String>,
    pub snapshot: Option<String>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct RunView {
    pub run: String,
    pub started: Option<i64>,
    pub seconds: Option<f64>,
    pub ok: Option<bool>,
    pub logical_bytes: Option<u64>,
    pub stored_bytes: Option<u64>,
    pub dedup_ratio: Option<f64>,
    pub repo_bytes: Option<u64>,
    pub deleted: Vec<String>,
    pub gc: String,
    pub vms: Vec<RunVm>,
}

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct TrendPoint {
    pub time: i64,
    pub end_to_end_gb_per_s: Option<f64>,
    pub hash_gb_per_s: Option<f64>,
    pub network_mb_per_s: Option<f64>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct BackendView {
    pub id: String,
    pub kind: String,
    pub host: String,
    pub gpu: Option<String>,
    pub available: Option<bool>,
    pub status: String,
    pub reason: String,
    pub checked: Option<i64>,
    pub hash_gb_per_s: Option<f64>,
    pub network_mb_per_s: Option<f64>,
    pub end_to_end_gb_per_s: Option<f64>,
    pub measured: Option<i64>,
    pub last_run: Option<String>,
    pub last_run_used: Option<bool>,
    pub last_run_chunks: Option<u64>,
    pub sample_checked: Option<u64>,
    pub sample_mismatched: Option<u64>,
    pub self_test_ok: Option<bool>,
    pub self_test_time: Option<i64>,
    pub self_test_detail: String,
    pub alerts: Vec<String>,
    pub trend: Vec<TrendPoint>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct BackendsView {
    pub updated: Option<i64>,
    pub selected: Option<String>,
    pub ingest_mb_per_s: Option<f64>,
    pub local_only_vms: Vec<String>,
    pub rows: Vec<BackendView>,
    pub remote_deployed: bool,
    pub remote_note: String,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct TransportView {
    pub name: String,
    pub status: String,
    pub detail: String,
    pub is_default: bool,
    pub mb_per_s: Option<f64>,
    pub last_time: Option<i64>,
    pub last_vm: Option<String>,
    pub read_bytes: Option<u64>,
    pub seconds: Option<f64>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct TransportsView {
    pub updated: Option<i64>,
    pub default: Option<String>,
    pub rows: Vec<TransportView>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct ProxyView {
    pub host: String,
    pub vm: String,
    pub state: String,
    pub version: Option<String>,
    pub last_run: Option<String>,
    pub last_run_time: Option<i64>,
    pub read_mb_per_s: Option<f64>,
    pub errors: Vec<String>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct ProxiesView {
    pub deployed: bool,
    pub note: String,
    pub updated: Option<i64>,
    pub rows: Vec<ProxyView>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct BootRow {
    pub vm: String,
    pub run: Option<String>,
    pub result: String,
    pub reason: Option<String>,
    pub host: Option<String>,
    pub datastore: Option<String>,
    pub started: Option<i64>,
    pub restore_seconds: Option<f64>,
    pub heartbeat_seconds: Option<f64>,
    pub restored_bytes: Option<u64>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct BootView {
    pub updated: Option<i64>,
    /// The network every restored VM is on: a port group with no uplink.
    pub port_group: Option<String>,
    pub heartbeat_limit_s: Option<u64>,
    pub rows: Vec<BootRow>,
    pub history: usize,
}

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct Missing {
    pub item: String,
    pub fix: String,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct ReadyRow {
    pub vm: String,
    pub inspected: bool,
    pub os: Option<String>,
    pub firmware: Option<String>,
    pub snapshot: Option<String>,
    pub kernel: Option<String>,
    pub verdict: String,
    pub ready: bool,
    pub missing: Vec<Missing>,
    pub notes: Vec<String>,
    /// What the card says: ready, not ready, not inspected, fixing, "fixed, waiting for the next
    /// backup" (a live fix newer than the inspected snapshot), or "ready by conversion".
    pub state: String,
    /// `convert` when the VM is marked for virt-v2v-in-place at `restore-kvm`.
    pub mark: Option<String>,
    /// The newest live fix (readyfix.json).
    pub live: Option<LiveFix>,
    /// creds.env held a guest login for the VM at its last inspection.
    pub live_fix_login: bool,
    /// The creds.env names that login needs, as the engine's table names them; empty when the VM
    /// has no login configured.
    pub login_keys: Vec<String>,
    /// What must be typed to confirm a live fix (the VM's name), when one is needed.
    pub confirm: Option<String>,
}

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct LiveFix {
    pub status: String,
    pub at: Option<i64>,
    pub step: Option<String>,
    pub error: Option<String>,
    pub steps: Vec<String>,
    pub left: Vec<String>,
    pub note: Option<String>,
    pub reverted: bool,
    pub snapshot_kept: bool,
    /// The fix stopped and reconcile has not finished undoing it; it tries again each pass.
    pub pending: bool,
}

/// The card's state, from the report and readyfix.json. A live fix counts until a snapshot taken
/// after it is inspected; then that snapshot's verdict decides.
fn ready_state(
    inspected: bool,
    ready: bool,
    snapshot: Option<&str>,
    live: Option<&LiveFix>,
    at_stamp: Option<&str>,
    mark: Option<&str>,
) -> String {
    let after_snapshot = |stamp: &str| {
        snapshot
            .and_then(split_snapshot)
            .is_none_or(|(run, _)| run < stamp)
    };
    if !inspected {
        "not inspected"
    } else if ready {
        "ready"
    } else if live.is_some_and(|l| l.status == "running") {
        "fixing"
    } else if live.is_some_and(|l| l.status == "fixed") && at_stamp.is_some_and(after_snapshot) {
        "fixed, waiting for the next backup"
    } else if mark == Some("convert") {
        "ready by conversion"
    } else {
        "not ready"
    }
    .into()
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct ReadinessView {
    pub updated: Option<i64>,
    pub target: Option<String>,
    pub rows: Vec<ReadyRow>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct HostRow {
    pub id: String,
    pub path: String,
    pub memory_mb: Option<u64>,
    pub memory_used_mb: Option<u64>,
    pub cpu_used_mhz: Option<u64>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct DatastoreRow {
    pub name: String,
    pub kind: String,
    pub capacity: Option<u64>,
    pub free: Option<u64>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct VcVm {
    pub vm: String,
    pub host: String,
    pub datastore: Option<String>,
    pub power: Option<String>,
    pub cbt: Option<bool>,
    pub tools: Option<String>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct VcenterView {
    pub updated: Option<i64>,
    pub notices: Vec<String>,
    pub hosts: Vec<HostRow>,
    pub datastores: Vec<DatastoreRow>,
    pub vms: Vec<VcVm>,
}

/// An instant-recovery VM: `starting`, `running` from NFS, `keeping` (being moved onto a host datastore), or `kept` (moved and renamed).
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct InstantView {
    pub vm: String,
    pub status: String,
    pub run: String,
    pub name: String,
    pub host: String,
    pub datastore: String,
    pub since: Option<i64>,
}

/// One `restore-kvm`: `working`, `ready` (images in `dir`, converted when `convert`), or `failed`.
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct KvmRestoreView {
    pub name: String,
    pub vm: String,
    pub run: String,
    pub status: String,
    pub dir: String,
    pub convert: bool,
    pub error: String,
    pub updated: Option<i64>,
}

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct MountView {
    pub snapshot: String,
    pub vm: String,
    pub run: String,
    pub path: String,
    /// Disks of this snapshot whose guest file system is open (libguestfs).
    pub guest: Vec<String>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct CbtView {
    pub time: Option<i64>,
    pub vm: String,
    pub changes: Vec<String>,
    pub reversal: String,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct TimerView {
    pub unit: String,
    pub installed: bool,
    pub enabled: String,
    pub calendar: Vec<String>,
    pub next: Option<i64>,
    pub last: Option<i64>,
}

/// A compact rollup keeps the activity chart independent of the run table limit.
/// A quarter of an hour, because some zones start their day at half past or a quarter to. The
/// browser groups the rows by the server's date.
#[derive(Serialize, Clone, Debug, Default)]
pub struct ActivityHour {
    pub started: i64,
    pub runs: usize,
    pub failed: usize,
    pub unknown: usize,
    pub stored_bytes: u64,
    /// The runs among these that were of a connected system.
    #[serde(skip_serializing_if = "is_zero")]
    pub systems: usize,
    /// The size of what those hold, which is not what they added to the store.
    pub system_bytes: u64,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct EngineView {
    /// Backups of connected systems, which the store holds beside the VMs' (`native.rs`).
    pub systems: Vec<native::SystemPoint>,
    /// Any state file was found.
    pub present: bool,
    pub files: Vec<FileNote>,
    pub store: Option<StoreView>,
    pub points: Vec<PointView>,
    pub runs: Vec<RunView>,
    pub activity: Vec<ActivityHour>,
    pub backends: BackendsView,
    pub transports: TransportsView,
    pub proxies: ProxiesView,
    pub bootchecks: BootView,
    pub readiness: ReadinessView,
    pub vcenter: VcenterView,
    pub mounts: Vec<MountView>,
    pub cbt_changes: Vec<CbtView>,
    pub timers: Vec<TimerView>,
    /// VMs an engine backup or boot check may be asked for (the inventory's).
    pub vms: Vec<String>,
    #[serde(skip)]
    pub(crate) objective_vms: Option<BTreeSet<String>>,
    #[serde(skip)]
    pub(crate) first_backup: Option<(i64, BTreeSet<String>)>,
    /// Remote workers a self-test may be asked for.
    pub workers: Vec<String>,
    pub instant: Vec<InstantView>,
    /// KVM restores (`kvm-restores.json`), oldest first.
    pub kvm_restores: Vec<KvmRestoreView>,
    pub oci_restore_targets: Vec<crate::oci_restore::Choice>,
    /// One read-only line from `offsite.json`: the B2 copy, its lock state and the last run.
    pub offsite: String,
    /// The offsite runs (`runs.jsonl` kind offsite), newest first: what the engine uploaded to
    /// B2, for the Backblaze page.
    pub offsite_runs: Vec<OffsiteRunView>,
    /// The newest production run over the whole history, however many test or other runs came
    /// after it: the Backblaze page's headline.
    pub offsite_production: Option<OffsiteRunView>,
    /// The store's size after each backup run within 31 days of the newest one, oldest first,
    /// over every row of runs.jsonl (the run table keeps only 50).
    pub store_sizes: Vec<(i64, u64)>,
    /// What the alerts are computed from beyond the views: newest result per VM and per run
    /// kind, store damage, free space, GC deferral, a stuck keep, cleanup leftovers.
    pub health: crate::health::Health,
}

/// Everything the page shows about the engine. `mountinfo` is `/proc/self/mountinfo`.
pub fn view(files: &Files, inv: &Inventory, mountinfo: &str, timers: Vec<TimerView>) -> EngineView {
    let mounts = mounts(files, mountinfo);
    let boot = bootchecks(files.get("bootchecks.json"));
    let checked = point_checks(files, &boot);
    let mut points = points(files, inv);
    for p in &mut points {
        p.mounted = mounts.iter().any(|m| m.snapshot == p.snapshot);
        p.bootcheck = checked.get(&p.snapshot).map(|r| r.result.clone());
    }
    let mut vms: BTreeSet<String> = inv.b2.vms.iter().map(|v| v.name.clone()).collect();
    vms.extend(
        points
            .iter()
            .filter(|p| p.in_store && !p.media)
            .map(|p| p.vm.clone()),
    );
    let now = timefmt::now();
    let (objective_vms, first_backup) = if let Some(timer) = daily_timer(&timers) {
        let site_vms = crate::site::string_list("vms").ok();
        let history = backup_history(files, &points);
        let mut known_vms = vms.clone();
        known_vms.extend(history.iter().cloned());
        known_vms.extend(site_vms.iter().flatten().cloned());
        match crate::jobs::engine_enrollment(&known_vms) {
            Some(enrollment) => {
                let first = first_scheduled_backup(&enrollment, timer, files, &history, now);
                (Some(enrollment.names), first)
            }
            None => (site_vms.map(|vms| vms.into_iter().collect()), None),
        }
    } else {
        (None, None)
    };
    let backends = backends(files);
    let systems = native::points(&files.get("backups.json")["native"], inv);
    EngineView {
        present: !files.json.is_empty() || !files.lines.is_empty(),
        files: files.notes.clone(),
        store: store(files.get("backups.json")),
        runs: runs(files.rows("runs.jsonl")),
        activity: activity(files.rows("runs.jsonl"), &systems, now),
        systems,
        transports: transports(files.get("transports.json")),
        proxies: proxies(files.json.get("proxies.json")),
        readiness: readiness(
            files.get("readiness.json"),
            files.get("readyfix.json"),
            &points,
        ),
        vcenter: vcenter(files.get("vcenter.json")),
        cbt_changes: files
            .rows("cbt-changes.jsonl")
            .iter()
            .rev()
            .map(|r| CbtView {
                time: time(r, "time"),
                vm: s(r, "vm").unwrap_or_default(),
                changes: strings(&r["changes"]),
                reversal: s(r, "reversal").unwrap_or_default(),
            })
            .collect(),
        workers: backends
            .rows
            .iter()
            .filter(|b| b.kind != "cpu")
            .map(|b| b.id.clone())
            .collect(),
        backends,
        bootchecks: boot,
        mounts,
        timers,
        vms: vms.into_iter().collect(),
        objective_vms,
        first_backup,
        points,
        instant: instant(files.get("instant.json")),
        kvm_restores: kvm_restores(files.get("kvm-restores.json")),
        oci_restore_targets: crate::site::value(crate::oci_restore::KEY)
            .and_then(crate::oci_restore::Site::from_value)
            .map(|site| site.choices())
            .unwrap_or_default(),
        offsite: offsite(files.json.get("offsite.json")),
        offsite_runs: offsite_runs(files.rows("runs.jsonl")),
        offsite_production: offsite_production(files.rows("runs.jsonl")),
        store_sizes: store_sizes(files.rows("runs.jsonl")),
        health: crate::health::build(files, inv),
    }
}

/// Every KVM restore, oldest first (the name ends in its stamp).
fn kvm_restores(v: &Value) -> Vec<KvmRestoreView> {
    let mut out: Vec<KvmRestoreView> = v["restores"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, r)| KvmRestoreView {
            name: name.clone(),
            vm: s(r, "vm").unwrap_or_default(),
            run: s(r, "run").unwrap_or_default(),
            status: s(r, "status").unwrap_or_default(),
            dir: s(r, "dir").unwrap_or_default(),
            convert: r["convert"].as_bool().unwrap_or(false),
            error: s(r, "error").unwrap_or_default(),
            updated: time(r, "updated"),
        })
        .collect();
    out.sort_by(|a, b| {
        let stamp = |n: &str| n.rsplit_once("-kvm-").map(|(_, t)| t.to_string());
        stamp(&a.name)
            .cmp(&stamp(&b.name))
            .then(a.name.cmp(&b.name))
    });
    out
}

/// Instant VMs that exist: starting, running, being kept, or kept. Removed ones are left out.
fn instant(v: &Value) -> Vec<InstantView> {
    let mut out: Vec<InstantView> = v["vms"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(vm, r)| {
            let status = s(r, "status")?;
            ["starting", "running", "keeping", "kept"]
                .contains(&status.as_str())
                .then(|| InstantView {
                    vm: vm.clone(),
                    run: s(r, "run").unwrap_or_default(),
                    name: s(r, "vm").unwrap_or_default(),
                    host: s(r, "host")
                        .map(|h| h.rsplit('/').next().unwrap_or("").to_string())
                        .unwrap_or_default(),
                    datastore: s(r, "datastore").unwrap_or_default(),
                    since: time(r, "since"),
                    status,
                })
        })
        .collect();
    // A later instant recovery can replace the per-source entry. The kept map
    // retains the names of the VMs that were moved onto their own datastores.
    let listed: BTreeSet<_> = out.iter().map(|i| i.name.clone()).collect();
    for (name, row) in v["kept"].as_object().into_iter().flatten() {
        if name.is_empty() || listed.contains(name) {
            continue;
        }
        if let (Some(vm), Some(run)) = (s(row, "vm"), s(row, "run")) {
            out.push(InstantView {
                vm,
                run,
                name: name.clone(),
                status: "kept".into(),
                host: String::new(),
                datastore: s(row, "datastore").unwrap_or_default(),
                since: time(row, "since"),
            });
        }
    }
    out.sort_by(|a, b| a.vm.cmp(&b.vm).then_with(|| b.since.cmp(&a.since)));
    out
}

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct OffsiteRunView {
    pub run: String,
    pub started: Option<i64>,
    pub seconds: Option<f64>,
    pub ok: Option<bool>,
    pub bucket: String,
    pub prefix: String,
    /// Compare only the matching B2 repository with this engine store.
    pub repository: Option<String>,
    pub test_subset: bool,
    /// `offsite_scope`: production, test, other or unknown.
    pub scope: &'static str,
    pub uploaded: Option<u64>,
    pub uploaded_bytes: Option<u64>,
    pub verified: Option<u64>,
    /// Objects whose retention was extended.
    pub extended: Option<u64>,
    pub mb_per_s: Option<f64>,
    pub pending: Option<u64>,
    pub errors: usize,
}

/// The run's destination class, as the engine recorded it with the run's bucket and prefix:
/// `production` (the store's prefix in the production bucket), `test` (a test subset), `other`
/// (any other destination) or `unknown` (a row written before runs recorded their destination).
pub fn offsite_scope(l: &Value) -> &'static str {
    match (b(l, "test_subset"), b(l, "production")) {
        (Some(true), _) => "test",
        (_, Some(true)) => "production",
        (_, Some(false)) => "other",
        _ => "unknown",
    }
}

fn offsite_rows(lines: &[Value]) -> Vec<&Value> {
    let mut rows: Vec<&Value> = lines
        .iter()
        .filter(|l| l["kind"].as_str() == Some("offsite"))
        .collect();
    rows.sort_by_key(|l| std::cmp::Reverse(time(l, "started")));
    rows
}

fn offsite_row(l: &Value) -> OffsiteRunView {
    OffsiteRunView {
        run: s(l, "run").unwrap_or_default(),
        started: time(l, "started"),
        seconds: f(l, "seconds"),
        ok: b(l, "ok"),
        bucket: s(l, "bucket").unwrap_or_default(),
        prefix: s(l, "prefix").unwrap_or_default(),
        repository: l["prefix"]
            .as_str()
            .and_then(crate::b2meta::archive::repository_name),
        test_subset: b(l, "test_subset").unwrap_or(false),
        scope: offsite_scope(l),
        uploaded: u(l, "uploaded"),
        uploaded_bytes: u(l, "uploaded_bytes"),
        verified: u(l, "verified"),
        extended: u(l, "extended"),
        mb_per_s: f(l, "mb_per_s"),
        pending: u(l, "pending"),
        errors: l["errors"].as_array().map_or(0, Vec::len),
    }
}

/// The newest 30 offsite runs; a line without a byte count (before the counts existed) shows
/// what it has.
fn offsite_runs(lines: &[Value]) -> Vec<OffsiteRunView> {
    offsite_rows(lines)
        .into_iter()
        .take(30)
        .map(offsite_row)
        .collect()
}

/// The newest production run, chosen before any cap on the history.
fn offsite_production(lines: &[Value]) -> Option<OffsiteRunView> {
    offsite_rows(lines)
        .into_iter()
        .find(|l| offsite_scope(l) == "production")
        .map(offsite_row)
}

const ACTIVITY_SLOT: i64 = 900;

fn slot(hours: &mut BTreeMap<i64, ActivityHour>, started: i64) -> &mut ActivityHour {
    let at = started.div_euclid(ACTIVITY_SLOT) * ACTIVITY_SLOT;
    let hour = hours.entry(at).or_default();
    hour.started = at;
    hour
}

fn activity(lines: &[Value], systems: &[native::SystemPoint], now: i64) -> Vec<ActivityHour> {
    let mut hours = BTreeMap::<i64, ActivityHour>::new();
    let range = now.saturating_sub(15 * 86_400)..=now;
    for row in lines.iter().filter(|r| crate::health::is_backup(r)) {
        let Some(started) = time(row, "started").filter(|x| range.contains(x)) else {
            continue;
        };
        let hour = slot(&mut hours, started);
        hour.runs += 1;
        hour.failed += usize::from(b(row, "ok") == Some(false));
        match u(row, "stored_bytes") {
            Some(bytes) => hour.stored_bytes = hour.stored_bytes.saturating_add(bytes),
            None => hour.unknown += 1,
        }
    }
    // The run history has no line for a connected system. Its backup is the record of the run,
    // and what it added to the store was not written down.
    for (started, bytes) in systems
        .iter()
        .filter_map(|p| Some((timefmt::parse_stamp(&p.run)?, p.bytes)))
        .filter(|(at, _)| range.contains(at))
    {
        let hour = slot(&mut hours, started);
        hour.runs += 1;
        hour.unknown += 1;
        hour.systems += 1;
        hour.system_bytes = hour.system_bytes.saturating_add(bytes.unwrap_or(0));
    }
    hours.into_values().collect()
}

/// Store size after each backup run within 31 days of the newest such run.
fn store_sizes(lines: &[Value]) -> Vec<(i64, u64)> {
    let mut v: Vec<(i64, u64)> = lines
        .iter()
        .filter(|l| crate::health::is_backup(l))
        .filter_map(|l| Some((time(l, "finished")?, u(l, "repo_bytes")?)))
        .collect();
    v.sort();
    let newest = v.last().map_or(0, |x| x.0);
    v.retain(|x| newest - x.0 <= 31 * 86_400);
    v
}

/// `offsite.json` (ENGINE.md, The offsite leg) as one line.
fn offsite(o: Option<&Value>) -> String {
    let Some(o) = o else {
        return "offsite: no copy in B2 yet (offsite.json not written)".into();
    };
    let r = &o["last_run"];
    let last = match (s(r, "finished"), b(r, "ok")) {
        (Some(t), Some(ok)) => format!(
            "; last run {t} {}{}",
            if ok { "ok" } else { "FAILED" },
            u(r, "uploaded")
                .filter(|n| *n > 0)
                .map(|n| format!(
                    ", {n} uploaded at {:.1} MB/s",
                    f(r, "mb_per_s").unwrap_or(0.0)
                ))
                .unwrap_or_default()
        ),
        _ => String::new(),
    };
    format!(
        "offsite: {} objects, {} in B2 under {}, {} pending; Object Lock {}{last}",
        u(o, "remote_objects").unwrap_or(0),
        gbs(u(o, "remote_bytes")),
        s(o, "prefix").unwrap_or_else(|| "?".into()),
        u(o, "pending").map_or("?".into(), |n| n.to_string()),
        s(o, "lock").unwrap_or_else(|| "unknown".into()),
    )
}

fn store(b: &Value) -> Option<StoreView> {
    let st = &b["store"];
    if !st.is_object() {
        return None;
    }
    let p = &st["policy"];
    let policy = ["daily", "weekly", "monthly", "annual"]
        .iter()
        .filter_map(|k| u(p, k).map(|n| format!("{n} {k}")))
        .collect::<Vec<_>>()
        .join(", ");
    Some(StoreView {
        path: s(st, "path").unwrap_or_default(),
        bytes: u(st, "bytes"),
        bytes_at: time(st, "bytes_at"),
        packs: u(st, "packs"),
        chunks: u(st, "chunks"),
        format: s(st, "format").unwrap_or_default(),
        compression: s(st, "compression").unwrap_or_default(),
        cipher: s(st, "cipher").unwrap_or_default(),
        policy,
    })
}

/// backups.json `vms`: `{vm: [row, ...]}`.
pub fn backup_rows(b: &Value) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    if let Some(m) = b["vms"].as_object() {
        for (vm, a) in m {
            if let Some(a) = a.as_array() {
                out.extend(a.iter().map(|r| (vm.clone(), r.clone())));
            }
        }
    }
    out
}

/// Disk parts of a backup row: `disk0` from `disk0.raw`.
fn disks_of(row: &Value) -> Vec<String> {
    row["files"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|f| s(f, "name"))
                .filter_map(|n| n.strip_suffix(".raw").map(str::to_string))
                .filter(|d| crate::validate::disk_ok(d))
                .collect()
        })
        .unwrap_or_default()
}

const CONSISTENCY_UNRECORDED: &str = "not recorded for this recovery point";

fn consistency_label(code: Option<&str>) -> &'static str {
    match code {
        Some("powered-off") => "Powered off",
        Some("suspended") => "Suspended",
        Some("quiesced") => "Quiesced",
        Some("running-no-tools") => "Crash-consistent",
        Some("tools-stopped") => "Tools stopped",
        Some("quiesce-failed") => "Quiesce failed",
        Some("crash" | "crash-consistent" | "running-unquiesced" | "not-quiesced") => {
            "Not quiesced"
        }
        _ => "consistency not recorded",
    }
}

/// Optional, read-only vCenter event evidence for points from older engines. Never
/// use today's VM state, a clone's power, or a VM name alone to relabel a point.
fn historical_shutdown(
    files: &Files,
    name: &str,
    run_row: Option<&(Value, Value)>,
) -> Option<String> {
    let (run, vm) = split_snapshot(name)?;
    let (line, row) = run_row?;
    let proof = &files.get("snapshot-power.json")["points"][name];
    if proof["vm"] != vm
        || proof["run"] != run
        || proof["source"] != "vcenter-events"
        || line["run"] != run
        || row["snapshot"] != name
        || row["vm"] != vm
        || row["ok"] != true
    {
        return None;
    }
    let off = proof["powered_off_at"].as_i64()?;
    let through = proof["checked_through"].as_i64()?;
    let start = time(line, "started")?;
    let end = time(line, "finished")?;
    if !(0 < off && off <= start && start <= end && end <= through) {
        return None;
    }
    Some(format!(
        "vCenter recorded power off at {}. The VM stayed off through this backup. This label uses event history because the original point recorded only that guest writes were not quiesced.",
        timefmt::iso(off)
    ))
}

fn consistency_of(rows: &[&Value]) -> Option<String> {
    rows.iter().find_map(|r| {
        s(r, "consistency")
            .or_else(|| s(&r["meta"], "consistency"))
            .or_else(|| s(&r["stats"], "consistency"))
    })
}

// Copy only the engine's aggregate evidence for this particular map.
fn map_protection(point: &Value, mirror: &Value, snapshot: &str) -> Option<Value> {
    let r = &point["rollup"];
    let status = r["status"].as_str()?;
    if !matches!(status, "eligible" | "active" | "expired" | "unknown") {
        return None;
    }
    let latest = &mirror["last_run"];
    let verified = latest["production"] == true
        && latest["ok"] == true
        && latest["dependency_locks_verified"] == true
        && mirror["lock"] == "enabled";
    let key = format!("snapshots/{snapshot}.snap");
    let matching_map = point["map_fingerprint"]
        .as_str()
        .is_some_and(|digest| !digest.is_empty() && latest["map_fingerprints"][&key] == digest);
    let until = time(&latest["verified_maps"], &key).filter(|t| {
        verified && matching_map && Some(*t) == time(&mirror["objects"][&key], "retain_until")
    });
    Some(serde_json::json!({
        "status":status,"reason":s(r,"reason"),
        "until":u(r,"until"), "requested_until":u(r,"requested_until"), "days":u(r,"days"),
        "original_cbt_reused_bytes":u(r,"original_cbt_reused_bytes"),
        "verified_at":u(r,"verified_at"),"verification_scope":s(r,"verification_scope"),
        "authenticated_pack_indexes":u(r,"authenticated_pack_indexes"),
        "inherited_bytes":u(r,"inherited_bytes"),
        "logical_bytes_shared_with_older_vm_points":u(r,"logical_bytes_shared_with_older_vm_points"),
        "offsite_until":until
    }))
}

fn points(files: &Files, inv: &Inventory) -> Vec<PointView> {
    // Every snapshot named anywhere: the store listing, backups.json and the run history.
    let now = timefmt::now();
    let mut by_name: BTreeMap<String, PointView> = BTreeMap::new();
    let backup = backup_rows(files.get("backups.json"));
    let mut deleted: BTreeSet<String> = BTreeSet::new();
    let mut run_rows: BTreeMap<String, (Value, Value)> = BTreeMap::new();
    for line in files.rows("runs.jsonl") {
        deleted.extend(strings(&line["retention"]["deleted"]));
        for v in line["vms"].as_array().into_iter().flatten() {
            if let Some(n) = s(v, "snapshot") {
                run_rows.insert(n, (line.clone(), v.clone()));
            }
        }
    }
    let listed: BTreeSet<&String> = inv.engine.snapshots.iter().collect();
    let names: BTreeSet<String> = listed
        .iter()
        .map(|x| x.to_string())
        .chain(backup.iter().filter_map(|(_, r)| s(r, "snapshot")))
        .chain(run_rows.keys().cloned())
        .collect();
    for name in names {
        // A connected system's backup is no VM. `native::points` lists it under its own name.
        let Some((run, vm)) = split_snapshot(&name).filter(|(_, slot)| !native::is_slot(slot))
        else {
            continue;
        };
        let brow = backup
            .iter()
            .find(|(_, r)| s(r, "snapshot").as_deref() == Some(name.as_str()))
            .map(|(_, r)| r);
        let rrow = run_rows.get(&name);
        let in_store = if inv.engine.listed {
            listed.contains(&name)
        } else {
            brow.is_some()
                || (!deleted.contains(&name)
                    && rrow.is_some_and(|(_, v)| b(v, "ok") != Some(false)))
        };
        let stats = brow.map(|r| &r["stats"]).unwrap_or(&Value::Null);
        let vrow = rrow.map(|(_, v)| v).unwrap_or(&Value::Null);
        let logical = u(vrow, "logical_bytes").or_else(|| {
            brow.and_then(|r| {
                // backups.json counts the small files too; the disks alone are the measure.
                let disks: u64 = r["files"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter(|f| s(f, "name").is_some_and(|n| n.ends_with(".raw")))
                            .filter_map(|f| u(f, "bytes"))
                            .sum()
                    })
                    .unwrap_or(0);
                if disks > 0 {
                    Some(disks)
                } else {
                    u(r, "logical_bytes")
                }
            })
        });
        let new_bytes = u(vrow, "new_bytes").or(u(stats, "new_bytes"));
        let stored = u(vrow, "stored_bytes").or(u(stats, "stored_bytes"));
        let read = u(vrow, "read_bytes").or(u(stats, "bytes"));
        let ingest = f(vrow, "ingest_bytes_per_s")
            .or_else(|| brow.and_then(|r| f(r, "ingest_bytes_per_s")))
            .map(|x| x / 1e6);
        let mut src: Vec<&Value> = vec![vrow];
        if let Some(r) = brow {
            src.push(r);
        }
        let mut consistency = consistency_of(&src);
        let mut consistency_note = String::new();
        if consistency.is_none() {
            consistency_note = CONSISTENCY_UNRECORDED.into();
        } else if matches!(consistency.as_deref(), Some("crash" | "crash-consistent"))
            && let Some(note) = historical_shutdown(files, &name, rrow)
        {
            consistency = Some("powered-off".into());
            consistency_note = note;
        }
        let transport = src
            .iter()
            .find_map(|r| s(r, "transport").or_else(|| s(&r["meta"], "transport")));
        let p = PointView {
            rollup: brow
                .filter(|_| in_store)
                .and_then(|row| map_protection(row, files.get("offsite.json"), &name)),
            media: crate::media::non_vm_snapshot(&name),
            vm: vm.to_string(),
            snapshot: name.clone(),
            run: run.to_string(),
            vmware_identity: brow
                .and_then(|r| serde_json::from_value(r["vmware_identity"].clone()).ok()),
            // A VM may take hours to copy. Show its snapshot time, as Inventory
            // does. Older manifests only recorded when the copy finished.
            time: brow
                .and_then(|r| r["captured_at"].as_i64())
                .filter(|at| {
                    timefmt::parse_stamp(run).is_some_and(|start| (start..=now).contains(at))
                })
                .or_else(|| brow.and_then(|r| time(r, "time")))
                .or_else(|| rrow.and_then(|(l, _)| time(l, "finished")))
                .or_else(|| timefmt::parse_stamp(run)),
            in_store,
            logical_bytes: logical,
            read_bytes: read,
            new_bytes,
            stored_bytes: stored,
            chunks: u(vrow, "chunks").or(u(stats, "chunks")),
            new_chunks: u(vrow, "new_chunks").or(u(stats, "new_chunks")),
            seconds: f(vrow, "seconds"),
            ingest_mb_per_s: ingest,
            hash_backend: s(vrow, "hash_backend")
                .or_else(|| brow.and_then(|r| s(r, "hash_backend"))),
            transport,
            consistency_note,
            consistency,
            dedup_ratio: ratio::ratio(logical, stored),
            compression_ratio: ratio::ratio(new_bytes, stored),
            ok: b(vrow, "ok"),
            error: s(vrow, "error"),
            disks: brow
                .map(disks_of)
                .filter(|d| !d.is_empty())
                .or_else(|| inv.engine.disks.get(&name).cloned())
                .unwrap_or_default(),
            mounted: false,
            bootcheck: None,
        };
        by_name.insert(name, p);
    }
    let mut v: Vec<PointView> = by_name.into_values().collect();
    v.sort_by(|a, b| b.run.cmp(&a.run).then(a.vm.cmp(&b.vm)));
    v
}

fn runs(lines: &[Value]) -> Vec<RunView> {
    // Offsite and reconcile lines share runs.jsonl (by `kind`); this table is the backup runs.
    lines
        .iter()
        .filter(|l| crate::health::is_backup(l))
        .rev()
        .take(50)
        .map(|l| {
            let r = &l["retention"];
            let gc = if s(l, "ended").as_deref() == Some("killed") {
                "killed before it finished".into()
            } else {
                crate::health::retention_result(r)
                    .map(|result| result.unwrap_or_else(std::convert::identity))
                    .unwrap_or_default()
            };
            RunView {
                run: s(l, "run").unwrap_or_default(),
                started: time(l, "started"),
                seconds: f(l, "seconds"),
                ok: b(l, "ok"),
                logical_bytes: u(l, "logical_bytes"),
                stored_bytes: u(l, "stored_bytes"),
                dedup_ratio: f(l, "dedup_ratio"),
                repo_bytes: u(l, "repo_bytes"),
                deleted: strings(&r["deleted"]),
                gc,
                vms: l["vms"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|v| RunVm {
                        vm: s(v, "vm").unwrap_or_default(),
                        ok: b(v, "ok"),
                        error: s(v, "error"),
                        step: s(v, "step"),
                        snapshot: s(v, "snapshot"),
                    })
                    .collect(),
            }
        })
        .collect()
}

fn backends(files: &Files) -> BackendsView {
    let w = files.get("workers.json");
    let history = files.rows("bench-history.jsonl");
    let rows: Vec<BackendView> = w["backends"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| {
            let id = s(e, "id").unwrap_or_default();
            let st = &e["self_test"];
            let bench = &e["bench"];
            let lr = &e["last_run"];
            let mut alerts = strings(&e["alerts"]);
            let status = s(e, "status").unwrap_or_else(|| match b(e, "available") {
                Some(true) => "free".into(),
                Some(false) => "unavailable".into(),
                None => "unknown".into(),
            });
            let self_ok = b(st, "ok");
            let detail = s(st, "detail").unwrap_or_default();
            if self_ok == Some(false) && !alerts.iter().any(|a| a.contains("self-test")) {
                alerts.push(format!("self-test failed: {detail}"));
            }
            if status == "unreachable" && !alerts.iter().any(|a| a.contains("unreachable")) {
                alerts.push(format!(
                    "unreachable: {}",
                    s(e, "reason").unwrap_or_default()
                ));
            }
            let mismatched = u(&e["sample_checks"], "mismatched");
            if mismatched.unwrap_or(0) > 0 && !alerts.iter().any(|a| a.contains("mismatch")) {
                alerts.push(format!(
                    "{} sample checks mismatched the CPU",
                    mismatched.unwrap_or(0)
                ));
            }
            let mut trend: Vec<TrendPoint> = history
                .iter()
                .filter(|h| s(h, "id").as_deref() == Some(id.as_str()))
                .filter_map(|h| {
                    Some(TrendPoint {
                        time: time(h, "time")?,
                        end_to_end_gb_per_s: f(h, "end_to_end_gb_per_s"),
                        hash_gb_per_s: f(h, "hash_gb_per_s"),
                        network_mb_per_s: f(h, "network_mb_per_s"),
                    })
                })
                .collect();
            trend.sort_by_key(|t| t.time);
            let keep = trend.len().saturating_sub(30);
            trend.drain(..keep);
            BackendView {
                kind: s(e, "kind").unwrap_or_else(|| {
                    if id == "cpu" {
                        "cpu".into()
                    } else {
                        "remote-gpu".into()
                    }
                }),
                host: s(e, "host").unwrap_or_default(),
                gpu: s(e, "gpu"),
                available: b(e, "available"),
                reason: s(e, "reason").unwrap_or_default(),
                checked: time(e, "checked"),
                hash_gb_per_s: f(bench, "hash_gb_per_s"),
                network_mb_per_s: f(bench, "network_mb_per_s"),
                end_to_end_gb_per_s: f(bench, "end_to_end_gb_per_s"),
                measured: time(bench, "measured"),
                last_run: s(lr, "run"),
                last_run_used: b(lr, "used"),
                last_run_chunks: u(lr, "chunks"),
                sample_checked: u(&e["sample_checks"], "checked"),
                sample_mismatched: mismatched,
                self_test_ok: self_ok,
                self_test_time: time(st, "time"),
                self_test_detail: detail,
                status,
                alerts,
                trend,
                id,
            }
        })
        .collect();
    let remote_deployed = rows.iter().any(|r| r.kind != "cpu");
    BackendsView {
        updated: time(w, "updated"),
        selected: s(w, "selected"),
        ingest_mb_per_s: f(w, "ingest_mb_per_s"),
        local_only_vms: strings(&w["local_only_vms"]),
        remote_note: if remote_deployed {
            String::new()
        } else {
            "not deployed: no remote GPU worker is configured (no worker key or binary is installed yet)".into()
        },
        remote_deployed,
        rows,
    }
}

fn transports(t: &Value) -> TransportsView {
    let default = s(t, "default");
    let mut rows: Vec<TransportView> = t["transports"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, v)| {
            let last = &v["last"];
            TransportView {
                name: name.clone(),
                status: s(v, "status").unwrap_or_else(|| "unknown".into()),
                detail: s(v, "how").or_else(|| s(v, "reason")).unwrap_or_default(),
                is_default: default.as_deref() == Some(name.as_str()),
                mb_per_s: f(last, "mb_per_s").or_else(|| f(v, "mb_per_s")),
                last_time: time(last, "time"),
                last_vm: s(last, "vm"),
                read_bytes: u(last, "read_bytes"),
                seconds: f(last, "seconds"),
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        b.is_default.cmp(&a.is_default).then(
            b.mb_per_s
                .unwrap_or(0.0)
                .total_cmp(&a.mb_per_s.unwrap_or(0.0)),
        )
    });
    TransportsView {
        updated: time(t, "updated"),
        default,
        rows,
    }
}

/// `proxies.json` (DESIGN.md): `{schema, updated, proxies: [{host, vm, state, version,
/// last_run: {run, time, read_mb_per_s}, errors: [text]}]}`; a map keyed by host is read too.
fn proxies(p: Option<&Value>) -> ProxiesView {
    let Some(p) = p else {
        return ProxiesView {
            note: "not deployed: no proxies.json (the per-host proxies are designed, not built)"
                .into(),
            ..Default::default()
        };
    };
    let entries: Vec<(Option<String>, &Value)> = match &p["proxies"] {
        Value::Array(a) => a.iter().map(|v| (None, v)).collect(),
        Value::Object(m) => m.iter().map(|(k, v)| (Some(k.clone()), v)).collect(),
        _ => vec![],
    };
    let rows: Vec<ProxyView> = entries
        .into_iter()
        .map(|(key, v)| {
            let lr = &v["last_run"];
            let mut errors = strings(&v["errors"]);
            if errors.is_empty()
                && let Some(n) = u(v, "errors").filter(|n| *n > 0)
            {
                errors.push(format!("{n} errors"));
            }
            if let Some(e) = s(v, "error") {
                errors.push(e);
            }
            ProxyView {
                host: s(v, "host").or(key).unwrap_or_default(),
                vm: s(v, "vm").or_else(|| s(v, "name")).unwrap_or_default(),
                state: s(v, "state")
                    .or_else(|| s(v, "status"))
                    .unwrap_or_else(|| "unknown".into()),
                version: s(v, "version"),
                last_run: s(lr, "run").or_else(|| s(v, "last_run")),
                last_run_time: time(lr, "time").or_else(|| time(v, "last_run_time")),
                read_mb_per_s: f(lr, "read_mb_per_s")
                    .or_else(|| f(lr, "mb_per_s"))
                    .or_else(|| f(v, "read_mb_per_s")),
                errors,
            }
        })
        .collect();
    ProxiesView {
        deployed: !rows.is_empty(),
        note: if rows.is_empty() {
            "not deployed: proxies.json lists no proxy".into()
        } else {
            String::new()
        },
        updated: time(p, "updated"),
        rows,
    }
}

fn boot_row(c: &Value) -> BootRow {
    BootRow {
        vm: s(c, "vm").unwrap_or_default(),
        run: s(c, "run"),
        result: s(c, "result").unwrap_or_else(|| "unknown".into()),
        reason: s(c, "reason").map(|r| r.trim().to_string()),
        host: s(c, "host"),
        datastore: s(c, "datastore"),
        started: time(c, "started"),
        restore_seconds: f(c, "restore_seconds"),
        heartbeat_seconds: f(c, "heartbeat_seconds"),
        restored_bytes: u(c, "restored_bytes"),
    }
}

/// The newest evidence belongs to an exact VM and run. A manual check can
/// update a point badge without replacing the scheduled VM health result.
pub(crate) fn coverage_checks(files: &Files) -> BTreeMap<String, String> {
    point_checks(files, &bootchecks(files.get("bootchecks.json")))
        .into_iter()
        .map(|(snapshot, check)| (snapshot, check.result))
        .collect()
}

fn point_checks(files: &Files, boot: &BootView) -> BTreeMap<String, BootRow> {
    let mut checked = BTreeMap::<String, BootRow>::new();
    let history = ["bootchecks.json", "point-checks.json"]
        .into_iter()
        .flat_map(|file| files.get(file)["history"].as_array().into_iter().flatten())
        .map(boot_row);
    for row in history.chain(boot.rows.iter().cloned()) {
        let Some(run) = &row.run else { continue };
        let key = format!("{run}_{}", row.vm);
        if checked
            .get(&key)
            .is_none_or(|old| old.started <= row.started)
        {
            checked.insert(key, row);
        }
    }
    checked
}

fn bootchecks(v: &Value) -> BootView {
    let history: Vec<&Value> = v["history"]
        .as_array()
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    let mut rows: Vec<BootRow> = match v["latest"].as_object() {
        Some(m) => m.values().map(boot_row).collect(),
        // Without `latest`, the newest history row per VM.
        None => {
            let mut m: BTreeMap<String, BootRow> = BTreeMap::new();
            for c in &history {
                let r = boot_row(c);
                if m.get(&r.vm).is_none_or(|x| x.started <= r.started) {
                    m.insert(r.vm.clone(), r);
                }
            }
            m.into_values().collect()
        }
    };
    rows.sort_by(|a, b| a.vm.cmp(&b.vm));
    BootView {
        updated: time(v, "updated"),
        port_group: s(v, "isolated_port_group"),
        heartbeat_limit_s: u(v, "heartbeat_limit_seconds"),
        history: history.len(),
        rows,
    }
}

const FIX_INITRAMFS: &str = "Debian and Ubuntu: add virtio_blk, virtio_scsi, virtio_net and virtio_pci to /etc/initramfs-tools/modules, then update-initramfs -u -k all. dracut: add_drivers+=\" virtio_blk virtio_scsi virtio_net virtio_pci \" in /etc/dracut.conf.d/virtio.conf, then dracut -f --regenerate-all";
const FIX_UUID: &str = "replace /dev/sdXN in /etc/fstab with UUID=$(blkid -s UUID -o value /dev/sdXN), keep GRUB_DISABLE_LINUX_UUID unset, then update-grub";
const FIX_MAC: &str = "netplan: give the interface match: {macaddress: <mac>} and set-name: <name>; NetworkManager: mac-address=; or a systemd .link file naming it by MAC";

/// What a report without a `missing` list (the early format) is missing, with each fix.
fn derived_missing(r: &Value) -> Vec<Missing> {
    let mut out = Vec::new();
    if let Some(m) = r["kernel"]["modules"].as_object() {
        for (k, v) in m {
            if v.as_str() == Some("missing") {
                out.push(Missing {
                    item: format!("{k} neither built in nor in the initramfs"),
                    fix: FIX_INITRAMFS.into(),
                });
            }
        }
    }
    for e in strings(&r["fstab_by_name"]) {
        out.push(Missing {
            item: format!("fstab mounts by device name: {e}"),
            fix: FIX_UUID.into(),
        });
    }
    if b(r, "boot_root_stable") == Some(false) {
        out.push(Missing {
            item: format!(
                "boot entry root={} is a device name",
                s(r, "boot_root").unwrap_or_default()
            ),
            fix: FIX_UUID.into(),
        });
    }
    for e in strings(&r["network_by_name"]) {
        out.push(Missing {
            item: format!("network matched by interface name: {e}"),
            fix: FIX_MAC.into(),
        });
    }
    out
}

fn readiness(v: &Value, fixes: &Value, points: &[PointView]) -> ReadinessView {
    let mut latest = BTreeMap::<&str, &str>::new();
    for p in points.iter().filter(|p| p.in_store && !p.media) {
        let name = p.snapshot.as_str();
        latest
            .entry(&p.vm)
            .and_modify(|old| *old = name.max(*old))
            .or_insert(name);
    }
    let mut rows: Vec<ReadyRow> = v["vms"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(vm, r)| {
            if let Some(name) = latest.remove(vm.as_str())
                && r["snapshot"].as_str() != Some(name)
            {
                return uninspected(vm, name, fixes, "The latest backup needs a new inspection.");
            }
            let missing: Vec<Missing> = match r["missing"].as_array() {
                Some(a) => a
                    .iter()
                    .map(|m| match m {
                        Value::String(t) => Missing {
                            item: t.clone(),
                            fix: String::new(),
                        },
                        o => Missing {
                            item: s(o, "item").unwrap_or_default(),
                            fix: s(o, "fix").unwrap_or_default(),
                        },
                    })
                    .collect(),
                None => derived_missing(r),
            };
            let verdict = s(r, "verdict").unwrap_or_else(|| {
                if missing.is_empty() {
                    "ready".into()
                } else {
                    "not ready".into()
                }
            });
            let mut notes = strings(&r["vmware_packages"]);
            if let Some(e) = s(r, "error") {
                notes.push(e);
            }
            if b(r, "qemu_guest_agent") == Some(false) {
                notes.push("no QEMU guest agent (a Proxmox restore can live without it)".into());
            }
            let inspected = verdict != "not inspected";
            let ready = verdict == "ready" && missing.is_empty();
            let mut row = ReadyRow {
                vm: vm.clone(),
                inspected,
                os: s(r, "os"),
                firmware: s(r, "firmware"),
                snapshot: s(r, "snapshot"),
                kernel: s(&r["kernel"], "kernel"),
                ready,
                verdict,
                missing,
                notes,
                live_fix_login: b(r, "live_fix_login").unwrap_or(false),
                login_keys: strings(&r["live_fix_login_keys"]),
                ..Default::default()
            };
            fix_fields(&mut row, &fixes["vms"][vm.as_str()]);
            row
        })
        .collect();
    for (vm, name) in latest {
        rows.push(uninspected(vm, name, fixes, "no readiness report yet"));
    }
    rows.sort_by(|a, b| a.vm.cmp(&b.vm));
    ReadinessView {
        updated: time(v, "updated"),
        target: s(v, "target"),
        rows,
    }
}

fn uninspected(vm: &str, name: &str, fixes: &Value, note: &str) -> ReadyRow {
    let mut row = ReadyRow {
        vm: vm.into(),
        snapshot: Some(name.into()),
        verdict: "not inspected".into(),
        notes: vec![note.into()],
        ..Default::default()
    };
    fix_fields(&mut row, &fixes["vms"][vm]);
    row
}

/// The readyfix.json fields of one card, and its state.
fn fix_fields(row: &mut ReadyRow, f: &Value) {
    let l = &f["live"];
    row.live = l.is_object().then(|| LiveFix {
        status: s(l, "status").unwrap_or_default(),
        at: time(l, "at"),
        step: s(l, "step"),
        error: s(l, "error"),
        steps: strings(&l["steps"]),
        left: strings(&l["left"]),
        note: s(l, "note"),
        reverted: b(l, "reverted").unwrap_or(false),
        snapshot_kept: b(l, "snapshot_kept").unwrap_or(false),
        pending: b(l, "pending").unwrap_or(false),
    });
    row.mark = s(f, "mark");
    row.confirm = crate::validate::fix_needs_confirm(&row.vm).then(|| row.vm.clone());
    row.state = ready_state(
        row.inspected,
        row.ready,
        row.snapshot.as_deref(),
        row.live.as_ref(),
        s(l, "at_stamp").as_deref(),
        row.mark.as_deref(),
    );
}

fn vcenter(v: &Value) -> VcenterView {
    let hosts: BTreeMap<String, &Value> = v["hosts"]
        .as_object()
        .map(|m| m.iter().map(|(k, x)| (k.clone(), x)).collect())
        .unwrap_or_default();
    let host_path = |r: &str| {
        hosts
            .get(r)
            .and_then(|h| s(h, "path"))
            .unwrap_or_else(|| r.to_string())
    };
    VcenterView {
        updated: time(v, "updated"),
        notices: strings(&v["notices"]),
        hosts: hosts
            .iter()
            .map(|(id, h)| HostRow {
                id: id.clone(),
                path: s(h, "path").unwrap_or_default(),
                memory_mb: u(h, "memory_mb"),
                memory_used_mb: u(h, "memory_used_mb"),
                cpu_used_mhz: u(h, "cpu_used_mhz"),
            })
            .collect(),
        datastores: v["datastores"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(n, d)| DatastoreRow {
                name: n.clone(),
                kind: s(d, "type").unwrap_or_default(),
                capacity: u(d, "capacity"),
                free: u(d, "free"),
            })
            .collect(),
        vms: v["vms"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(n, x)| VcVm {
                vm: n.clone(),
                host: host_path(&s(x, "host").unwrap_or_default()),
                datastore: s(x, "datastore"),
                power: s(x, "power"),
                cbt: b(x, "cbt"),
                tools: s(&x["guest"], "tools"),
            })
            .collect(),
    }
}

/// Engine snapshot mounts from mounts.json, with the guest file systems open beneath
/// `/run/airgap-engine/guest/<vm>/<run>/<disk>` read from mountinfo.
fn mounts(files: &Files, mountinfo: &str) -> Vec<MountView> {
    let guest = guest_mounts(mountinfo);
    let mut out: Vec<MountView> = files.get("mounts.json")["mounts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let snapshot = s(m, "snapshot")?;
            let (run, vm) = split_snapshot(&snapshot)?;
            Some(MountView {
                vm: s(m, "vm").unwrap_or_else(|| vm.into()),
                run: s(m, "run").unwrap_or_else(|| run.into()),
                path: s(m, "path").unwrap_or_default(),
                guest: guest
                    .iter()
                    .filter(|(r, v, _)| r == run && v == vm)
                    .map(|(_, _, d)| d.clone())
                    .collect(),
                snapshot,
            })
        })
        .collect();
    out.sort_by(|a, b| a.snapshot.cmp(&b.snapshot));
    out
}

/// (run, vm, disk) of each guest mount under the engine's guest directory.
pub fn guest_mounts(mountinfo: &str) -> Vec<(String, String, String)> {
    let base = format!("{}/", crate::paths::ENGINE_GUEST);
    mountinfo
        .lines()
        .filter_map(|l| l.split(' ').nth(4))
        .filter_map(|mp| mp.strip_prefix(&base))
        .filter_map(|rest| {
            let mut p = rest.split('/');
            let (vm, run, disk) = (p.next()?, p.next()?, p.next()?);
            (p.next().is_none() && crate::parse::is_stamp(run))
                .then(|| (run.to_string(), vm.to_string(), disk.to_string()))
        })
        .collect()
}

/// Whether anything is mounted exactly at `dir`.
pub fn is_mount_point(mountinfo: &str, dir: &str) -> bool {
    mountinfo
        .lines()
        .filter_map(|l| l.split(' ').nth(4))
        .any(|mp| mp == dir)
}

// ---------- alerts and assets ----------

pub fn alerts(v: &EngineView, t: i64) -> Vec<Alert> {
    let mut out = Vec::new();
    for be in &v.backends.rows {
        for a in &be.alerts {
            out.push(Alert {
                level: "bad".into(),
                title: format!("hash backend {}: {a}", be.id),
                detail: format!(
                    "{} {}; status {}: {}",
                    be.kind, be.host, be.status, be.reason
                ),
                time: be.self_test_time.or(be.checked),
                key: format!("backend:{}:{}", be.id, backend_alert_kind(a)),
            });
        }
    }
    out.extend(crate::health::alerts(&v.health, t));
    for c in &v.bootchecks.rows {
        if c.result == "fail" {
            out.push(Alert {
                level: "bad".into(),
                title: format!("{}: boot check failed", c.vm),
                detail: c.reason.clone().unwrap_or_default(),
                time: c.started,
                key: format!("bootcheck:{}", c.vm),
            });
        }
    }
    for p in &v.proxies.rows {
        // proxy.rs writes "broken: disks left attached"; any "broken" state is one.
        let broken =
            p.state.starts_with("broken") || matches!(p.state.as_str(), "failed" | "error");
        if broken || !p.errors.is_empty() {
            out.push(Alert {
                level: if broken { "bad" } else { "warn" }.into(),
                title: format!("proxy {}: {}", p.host, p.state),
                detail: p.errors.join(" / "),
                time: p.last_run_time,
                key: format!("proxy:{}", p.host),
            });
        }
    }
    // A failed KVM restore stays an alert until a later restore of the same VM is ready.
    for (i, k) in v.kvm_restores.iter().enumerate() {
        let later_ok = v.kvm_restores[i + 1..]
            .iter()
            .any(|x| x.vm == k.vm && x.status == "ready");
        if k.status == "failed" && !later_ok {
            out.push(Alert {
                level: "bad".into(),
                title: format!("{}: KVM restore {} failed", k.vm, k.name),
                detail: format!(
                    "{} Nothing was booted and the backup is untouched; a conversion that failed is kept as {}.failed with its log. Never import it; restore again.",
                    k.error, k.name
                ),
                time: k.updated,
                key: format!("kvm-restore:{}", k.name),
            });
        }
    }
    for n in &v.files {
        let what = match n.state.as_str() {
            "unreadable" => "unreadable",
            "old" => "from before the upgrade, so unknown",
            _ => continue,
        };
        out.push(Alert {
            level: "warn".into(),
            title: format!("engine state {} {what}", n.file),
            detail: n.detail.clone(),
            time: Some(t),
            key: format!("engine-file:{}", n.file),
        });
    }
    out
}

/// The engine state files an alert key is derived from. While one of them is unreadable or old
/// (an `engine-file:<file>` alert) the alert's cause is unknown, so the alert mail keeps it open
/// instead of calling it cleared.
pub fn alert_sources(key: &str) -> &'static [&'static str] {
    let starts = |p: &str| key.starts_with(p);
    if starts("engine-run:") {
        // Owed VMs come from the runs; the configured list that ends a debt from backups.json.
        &["runs.jsonl", "backups.json"]
    } else if starts("engine-backup:") || key == "engine-reconcile-refused" {
        &["runs.jsonl"]
    } else if starts("offsite-run:") {
        &["runs.jsonl", "offsite.json"]
    } else if key == "offsite-pending" {
        &["offsite.json"]
    } else if starts("engine-gc-")
        || starts("engine-store:")
        || starts("engine-leftover:")
        || starts("space:")
    {
        // A space reading the inventory supplied is held too while backups.json is unreadable:
        // holding an alert that cleared is the safe side.
        &["backups.json"]
    } else if starts("instant-keep:") {
        &["instant.json"]
    } else if starts("kvm-restore:") {
        &["kvm-restores.json"]
    } else if starts("bootcheck:") {
        &["bootchecks.json"]
    } else if starts("proxy:") {
        &["proxies.json"]
    } else if starts("backend:") {
        &["workers.json"]
    } else {
        &[]
    }
}

/// The kind of a backend alert, without the detail or count that changes while it stays:
/// "self-test failed: <detail>" is "self-test failed", "3 sample checks mismatched" is "mismatch".
fn backend_alert_kind(a: &str) -> String {
    if a.contains("mismatch") {
        return "mismatch".into();
    }
    a.split(':').next().unwrap_or(a).trim().to_string()
}

fn daily_timer(timers: &[TimerView]) -> Option<&TimerView> {
    timers.iter().find(|timer| {
        timer.unit == "airgap-engine-backup.timer"
            && matches!(timer.enabled.as_str(), "enabled" | "enabled-runtime")
    })
}

fn backup_runs(files: &Files) -> impl Iterator<Item = &Value> {
    files
        .rows("runs.jsonl")
        .iter()
        .chain(std::iter::once(&files.get("backups.json")["last_run"]))
        .filter(|r| r.is_object() && crate::health::is_backup(r))
}

fn backup_history(files: &Files, points: &[PointView]) -> BTreeSet<String> {
    let mut names: BTreeSet<_> = points
        .iter()
        .filter(|point| !point.media)
        .map(|point| point.vm.clone())
        .collect();
    if let Some(vms) = files.get("backups.json")["vms"].as_object() {
        names.extend(vms.keys().cloned());
    }
    for run in backup_runs(files) {
        names.extend(strings(&run["requested"]));
        names.extend(
            run["vms"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|vm| s(vm, "vm")),
        );
        names.extend(
            strings(&run["retention"]["deleted"])
                .iter()
                .filter_map(|name| split_snapshot(name).map(|(_, vm)| vm.to_string())),
        );
    }
    // Cleanup deletes the backups of connected systems too.
    names.retain(|name| !native::is_slot(name));
    names
}

fn first_scheduled_backup(
    enrollment: &crate::jobs::EngineEnrollment,
    timer: &TimerView,
    files: &Files,
    history: &BTreeSet<String>,
    now: i64,
) -> Option<(i64, BTreeSet<String>)> {
    let (previous, next, saved_at) = (timer.last?, timer.next?, enrollment.saved_at?);
    if !timer.installed
        || !(0 < previous && previous < saved_at && saved_at <= now && now < next)
        || next - previous > RPO_ENGINE
        || files.bad_run_lines > 0
        || files.notes.iter().any(|note| {
            matches!(note.file.as_str(), "runs.jsonl" | "backups.json") && note.state != "ok"
        })
    {
        return None;
    }
    let mut names: BTreeSet<_> = enrollment.names.difference(history).cloned().collect();
    // The previous invocation establishes what was scheduled before the definition changed.
    // An engine run can omit preflight misses, while the managed batch records all its members.
    match enrollment.previous.as_ref().ok()? {
        Some((started, members))
            if previous <= *started
                && *started < saved_at
                && *started - previous <= 60
                && !members.is_empty() =>
        {
            names.retain(|vm| !members.contains(vm));
        }
        None if files.rows("runs.jsonl").iter().any(|run| {
            crate::health::is_backup(run)
                && run["job_request"].is_null()
                && time(run, "started") == Some(previous)
                && time(run, "finished").is_some_and(|end| previous <= end && end < saved_at)
                && run["requested"].as_array().is_some_and(|vms| {
                    !vms.is_empty()
                        && vms
                            .iter()
                            .all(|vm| vm.as_str().is_some_and(|name| !name.is_empty()))
                })
        }) => {}
        _ => return None,
    }
    Some((next, names))
}

/// Put engine rows after their image rows. Retained points remain visible after removal from a job.
pub fn merge_assets(assets: &mut Vec<Asset>, v: &EngineView, t: i64) {
    let scheduled = daily_timer(&v.timers).is_some();
    let mut vms: BTreeSet<String> = v
        .points
        .iter()
        .filter(|p| p.in_store && !p.media)
        .map(|p| p.vm.clone())
        .collect();
    if scheduled {
        match &v.objective_vms {
            Some(enrolled) => vms.extend(enrolled.iter().cloned()),
            None => vms.extend(v.vms.iter().cloned()),
        }
    }
    for vm in vms {
        let pts: Vec<&PointView> = v
            .points
            .iter()
            .filter(|p| p.vm == vm && p.in_store && !p.media)
            .collect();
        let newest = pts.iter().max_by_key(|p| p.time.unwrap_or(0));
        let last = newest.and_then(|p| p.time);
        let tracked = scheduled
            && v.objective_vms
                .as_ref()
                .is_none_or(|enrolled| enrolled.contains(&vm));
        let awaiting = pts.is_empty()
            && v.first_backup
                .as_ref()
                .is_some_and(|(next, names)| t < *next && names.contains(&vm));
        let objective = tracked.then_some(RPO_ENGINE);
        let count = snapshots(pts.len());
        let (state, note) = match (tracked, last, awaiting) {
            (true, Some(last), _) if t - last <= RPO_ENGINE => ("ok", count),
            (true, None, true) => ("pending", "Awaiting first scheduled backup".into()),
            (true, _, _) => ("bad", count),
            (false, _, _) if scheduled => ("off", format!("{count}; outside the engine schedule")),
            (false, _, _) => ("off", format!("{count}; engine schedule is inactive")),
        };
        let row = Asset {
            address: None,
            name: vm.clone(),
            kind: "engine snapshot".into(),
            last_good: last,
            points: pts.len(),
            target: "engine store".into(),
            objective_s: objective,
            state: state.into(),
            note,
            compression: ratio::label(newest.and_then(|p| p.dedup_ratio)),
            compression_note: newest
                .map(|p| point_note(p))
                .unwrap_or_else(|| "n/a: no engine snapshot yet".into()),
        };
        let at = assets
            .iter()
            .rposition(|a| a.name == vm)
            .map(|i| i + 1)
            .unwrap_or(assets.len());
        assets.insert(at, row);
    }
}

fn snapshots(n: usize) -> String {
    if n == 1 {
        "1 engine snapshot".into()
    } else {
        format!("{n} engine snapshots")
    }
}

fn gbs(b: Option<u64>) -> String {
    b.map(|x| format!("{:.2} GB", x as f64 / 1e9))
        .unwrap_or_else(|| "?".into())
}

pub fn point_note(p: &PointView) -> String {
    format!(
        "{}: read {} of {} disk; {} new stored as {} (compression {}); disk against stored {}; {}",
        p.snapshot,
        gbs(p.read_bytes),
        gbs(p.logical_bytes),
        gbs(p.new_bytes),
        gbs(p.stored_bytes),
        ratio::label(p.compression_ratio),
        ratio::label(p.dedup_ratio),
        consistency_label(p.consistency.as_deref())
    )
}

/// The engine's timers from `systemctl show` (LoadState not-found: not installed).
pub fn timers_from_show(text: &str) -> Vec<TimerView> {
    crate::parse::systemctl_show(text)
        .into_iter()
        .filter_map(|m| {
            let unit = m.get("Id")?.clone();
            Some(TimerView {
                installed: m.get("LoadState").map(String::as_str) != Some("not-found"),
                enabled: m.get("UnitFileState").cloned().unwrap_or_default(),
                calendar: crate::parse::calendars(
                    m.get("TimersCalendar").map(String::as_str).unwrap_or(""),
                ),
                next: crate::parse::systemd_time(
                    m.get("NextElapseUSecRealtime")
                        .map(String::as_str)
                        .unwrap_or(""),
                ),
                last: crate::parse::systemd_time(
                    m.get("LastTriggerUSec").map(String::as_str).unwrap_or(""),
                ),
                unit,
            })
        })
        .collect()
}

/// The engine's services, whose failed state is an alert like a job's. The offsite leg has no
/// unit yet; a unit that is not installed reads as inactive.
pub const ENGINE_UNITS: &[&str] = &[
    "airgap-engine-backup",
    "airgap-engine-bootcheck",
    "airgap-engine-worker-test",
    "airgap-engine-offsite",
];

pub const TIMERS: &[&str] = &[
    "airgap-engine-backup.timer",
    "airgap-engine-bootcheck.timer",
    "airgap-engine-worker-test.timer",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;
    use std::path::PathBuf;

    fn samples(set: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/samples")
            .join(set)
    }

    fn live() -> EngineView {
        view(
            &load(&samples("engine-live")),
            &Inventory::default(),
            "",
            vec![],
        )
    }

    #[test]
    fn vm_picker_preserves_capture_time_and_falls_back_for_legacy_or_invalid_rows() {
        let dir = crate::testdir::TempDir::new("capture-time");
        let start = timefmt::parse_stamp("20251011-020000").unwrap();
        let finish = start + 3600;
        for (capture, expected) in [
            (Some(start + 43), start + 43),
            (Some(start - 1), finish),
            (Some(i64::MAX), finish),
            (None, finish),
        ] {
            let row = serde_json::json!({
                "snapshot":"20251011-020000_example", "time":timefmt::iso(finish),
                "captured_at":capture
            });
            let index = serde_json::json!({
                "vms":{"example":[row]}, "store":{"bytes_at":timefmt::iso(finish)}
            });
            std::fs::write(dir.join("backups.json"), index.to_string()).unwrap();
            let p = points(&load(&dir), &Inventory::default()).remove(0);
            assert_eq!(p.time, Some(expected));
        }
    }

    #[test]
    fn legacy_power_needs_exact_evidence_covering_a_successful_point() {
        let dir = crate::testdir::TempDir::new("snapshot-power");
        let name = "20261213-070000_example";
        let start = timefmt::parse_stamp("20261213-070000").unwrap();
        let line = serde_json::json!({"run":"20261213-070000", "started": start, "finished":start+30,
          "vms":[{"vm":"example","ok":true,"snapshot":name,"consistency":"crash"}]});
        std::fs::write(dir.join("runs.jsonl"), line.to_string()).unwrap();
        let mut inv = Inventory::default();
        inv.engine.snapshots.push(name.into());
        let read = || points(&load(&dir), &inv).remove(0);
        let file = dir.join("snapshot-power.json");
        let proof = serde_json::json!({"source":"vcenter-events","run":"20261213-070000","vm":"example",
            "powered_off_at":start-60,"checked_through":start+31});
        let write = |entry: Value| {
            std::fs::write(
                &file,
                serde_json::json!({"schema":1,"points":{(name):entry}}).to_string(),
            )
            .unwrap()
        };
        assert_eq!(read().consistency.as_deref(), Some("crash"));
        write(proof.clone());
        let point = read();
        assert_eq!(point.consistency.as_deref(), Some("powered-off"));
        assert!(point.consistency_note.contains("vCenter"));
        assert!(point_note(&point).contains("Powered off"));
        for (key, value) in [
            ("checked_through", Value::from(start + 29)),
            ("powered_off_at", Value::from(start + 1)),
            ("run", Value::from("20261213-065959")),
            ("vm", Value::from("other")),
            ("source", Value::Null),
        ] {
            let mut bad = proof.clone();
            bad[key] = value;
            write(bad);
            assert_eq!(read().consistency.as_deref(), Some("crash"));
        }
        write(proof);
        let mut newer = line.clone();
        newer["vms"][0]["consistency"] = "quiesced".into();
        std::fs::write(dir.join("runs.jsonl"), newer.to_string()).unwrap();
        assert_eq!(read().consistency.as_deref(), Some("quiesced"));
        let mut failed = line;
        failed["vms"][0]["ok"] = false.into();
        std::fs::write(dir.join("runs.jsonl"), failed.to_string()).unwrap();
        assert_eq!(read().consistency.as_deref(), Some("crash"));
        assert_eq!(
            consistency_label(Some("running-no-tools")),
            "Crash-consistent"
        );
        assert_eq!(consistency_label(Some("crash-consistent")), "Not quiesced");
    }

    /// Running, keeping and kept instant VMs show; a removed one does not.
    #[test]
    fn kept_machines_survive_later_recoveries_without_duplicates() {
        let rows = instant(&serde_json::json!({
            "vms":{"one":{"status":"starting","vm":"test","run":"r2"},"two":{"status":"kept","vm":"saved-two","run":"r2"}},
            "kept":{"saved-one":{"vm":"one","run":"r1","datastore":"disk1","since":100},
                    "saved-two":{"vm":"two","run":"r2","datastore":"disk1","since":101}}
        }));
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().any(|r| r.name == "saved-one"
            && r.status == "kept"
            && r.datastore == "disk1"
            && r.run == "r1"));
        assert!(
            rows.iter()
                .any(|r| r.name == "test" && r.status == "starting")
        );
    }

    #[test]
    fn boot_results_remain_specific_to_the_vm_and_run() {
        let mut files = Files::default();
        files.json.insert(
            "bootchecks.json".into(),
            serde_json::json!({"history":[
                {"vm":"site","run":"20261116-102030","result":"fail","started":30},
                {"vm":"site","run":"20261117-102030","result":"fail","started":50}
            ]}),
        );
        files.json.insert(
            "point-checks.json".into(),
            serde_json::json!({"history":[
                {"vm":"site","run":"20261116-102030","result":"pass","started":60},
                {"vm":"site","run":"20261117-102030","result":"pass","started":40},
                {"vm":"site-2","run":"20261117-102030","result":"pass","started":65}
            ]}),
        );
        let boot = bootchecks(files.get("bootchecks.json"));
        let results = point_checks(&files, &boot);
        assert_eq!(results["20261116-102030_site"].result, "pass");
        assert_eq!(results["20261117-102030_site"].result, "fail");
        assert_eq!(results["20261117-102030_site-2"].result, "pass");
        assert_eq!(boot.rows[0].result, "fail");
    }

    #[test]
    fn instant_vms() {
        let v = serde_json::json!({"vms": {
            "CertManager": {"status": "running", "run": "20261116-023648", "vm": "zz-instant-CertManager",
                            "host": "/DC1/host/Cluster 2/192.0.2.14", "datastore": "esxi-4-local",
                            "since": "2026-11-16T05:36:01Z"},
            "Netbox": {"status": "removed", "vm": "zz-instant-Netbox"},
            "authentik": {"status": "keeping", "vm": "zz-instant-authentik", "run": "y"},
            "vault": {"status": "kept", "vm": "vault-restored-20261116-054300", "run": "x"}}});
        let r = instant(&v);
        assert_eq!(r.len(), 3);
        assert_eq!(r[1].vm, "authentik");
        assert_eq!(r[1].status, "keeping");
        assert_eq!(r[0].vm, "CertManager");
        assert_eq!(r[0].host, "192.0.2.14");
        assert_eq!(r[0].name, "zz-instant-CertManager");
        assert!(r[0].since.is_some());
        assert_eq!(r[2].status, "kept");
        assert!(live().instant.is_empty());
    }

    #[test]
    fn live_files_parse() {
        let f = load(&samples("engine-live"));
        let missing: Vec<&str> = f
            .notes
            .iter()
            .filter(|n| n.state == "missing")
            .map(|n| n.file.as_str())
            .collect();
        // The live capture predates exact boot checks, proxies, offsite copies and readiness fixes.
        assert_eq!(
            missing,
            [
                "point-checks.json",
                "proxies.json",
                "offsite.json",
                "readyfix.json",
                "kvm-restores.json"
            ]
        );
        assert!(
            f.notes.iter().all(|n| n.state != "unreadable"),
            "{:?}",
            f.notes
        );
        let v = live();
        assert!(v.present);
        let st = v.store.as_ref().unwrap();
        assert_eq!(st.packs, Some(79));
        assert_eq!(st.policy, "7 daily, 4 weekly, 6 monthly, 1 annual");
    }

    #[test]
    fn rollup_offsite_requires_a_matching_managed_copy_and_proof() {
        let point = serde_json::json!({"map_fingerprint":"selected","rollup":{"status":"active","until":1800000000u64,"inherited_bytes":17}});
        let mut mirror = serde_json::json!({"lock":"enabled","objects":{"snapshots/s.snap":{"retain_until":"2026-11-15T00:00:00Z"}},
            "last_run":{"production":true,"ok":true,"dependency_locks_verified":true,
             "map_fingerprints":{"snapshots/s.snap":"selected"},
             "verified_maps":{"snapshots/s.snap":"2026-11-15T00:00:00Z"}}});
        let mut replaced = point.clone();
        replaced["map_fingerprint"] = serde_json::json!("old");
        assert!(map_protection(&replaced, &mirror, "s").unwrap()["offsite_until"].is_null());
        let proof = map_protection(&point, &mirror, "s").unwrap();
        assert_eq!(proof["inherited_bytes"], 17);
        assert_eq!(proof["offsite_until"], 1794700800);
        assert!(map_protection(&point, &mirror, "different").unwrap()["offsite_until"].is_null());
        let mut stale = mirror.clone();
        stale["objects"]["snapshots/different.snap"] =
            mirror["objects"]["snapshots/s.snap"].clone();
        assert!(map_protection(&point, &stale, "different").unwrap()["offsite_until"].is_null());
        stale["last_run"]["verified_maps"]["snapshots/s.snap"] =
            serde_json::json!("2026-11-16T00:00:00Z");
        assert!(map_protection(&point, &stale, "s").unwrap()["offsite_until"].is_null());
        for key in ["ok", "production", "dependency_locks_verified"] {
            mirror["last_run"][key] = Value::Bool(false);
            assert!(map_protection(&point, &mirror, "s").unwrap()["offsite_until"].is_null());
            mirror["last_run"][key] = Value::Bool(true);
        }
        mirror["lock"] = serde_json::json!("disabled");
        assert!(map_protection(&point, &mirror, "s").unwrap()["offsite_until"].is_null());
        assert!(map_protection(&Value::Null, &mirror, "s").is_none());
    }

    #[test]
    fn live_points_measure_reads_against_disks() {
        let v = live();
        // Two snapshots in the store; run 1 of CertManager was deleted by retention.
        let stored: Vec<&str> = v
            .points
            .iter()
            .filter(|p| p.in_store)
            .map(|p| p.snapshot.as_str())
            .collect();
        assert_eq!(
            stored,
            ["20261116-011729_Netbox", "20261116-005413_CertManager"]
        );
        let gone = v
            .points
            .iter()
            .find(|p| p.snapshot == "20261116-005230_CertManager")
            .unwrap();
        assert!(!gone.in_store);
        let c = v
            .points
            .iter()
            .find(|p| p.vm == "CertManager" && p.in_store)
            .unwrap();
        assert_eq!(c.read_bytes, Some(12_595_438));
        assert_eq!(c.logical_bytes, Some(42_949_672_960));
        assert_eq!(c.disks, ["disk0"]);
        assert_eq!(c.bootcheck.as_deref(), Some("pass"));
        let n = v.points.iter().find(|p| p.vm == "Netbox").unwrap();
        assert_eq!(ratio::label(n.dedup_ratio), "18.0:1");
        assert_eq!(ratio::label(n.compression_ratio), "2.8:1");
        assert_eq!(n.hash_backend.as_deref(), Some("cpu"));
        assert!((n.ingest_mb_per_s.unwrap() - 76.59).abs() < 0.01);
        // The live files do not say how consistent the snapshot is: shown as not recorded.
        assert_eq!(n.consistency, None);
        assert!(n.consistency_note.starts_with("not recorded"));
    }

    #[test]
    fn live_backends_transports_and_the_rest() {
        let v = live();
        assert_eq!(v.backends.rows.len(), 1);
        assert!(!v.backends.remote_deployed);
        assert!(v.backends.remote_note.starts_with("not deployed"));
        let cpu = &v.backends.rows[0];
        assert_eq!(cpu.trend.len(), 4);
        assert_eq!(cpu.end_to_end_gb_per_s, Some(17.223));
        assert!(cpu.alerts.is_empty());
        assert_eq!(v.transports.default.as_deref(), Some("http-range"));
        assert_eq!(v.transports.rows[0].name, "http-range");
        assert!((v.transports.rows[0].mb_per_s.unwrap() - 76.6).abs() < 0.1);
        assert_eq!(v.transports.rows.len(), 4);
        assert!(!v.proxies.deployed);
        assert!(v.proxies.note.starts_with("not deployed"));
        assert_eq!(v.bootchecks.rows.len(), 1);
        assert_eq!(v.bootchecks.rows[0].heartbeat_seconds, Some(50.0));
        assert_eq!(v.bootchecks.port_group.as_deref(), Some("airgap-isolated"));
        // Netbox inspected and ready; CertManager has a snapshot but no report in this file.
        let r: Vec<(&str, &str)> = v
            .readiness
            .rows
            .iter()
            .map(|r| (r.vm.as_str(), r.verdict.as_str()))
            .collect();
        assert_eq!(r, [("CertManager", "not inspected"), ("Netbox", "ready")]);
        assert!(v.vcenter.notices.is_empty());
        assert_eq!(v.vcenter.datastores.len(), 6);
        assert_eq!(v.vcenter.vms[0].host, "/DC1/host/Cluster 2/192.0.2.12");
        assert_eq!(v.cbt_changes.len(), 1);
        assert!(alerts(&v, 0).is_empty(), "{:?}", alerts(&v, 0));
    }

    /// A failed KVM restore is an alert that says nothing was booted and the backup is untouched,
    /// until a later restore of that VM is ready; a ready or working one is none. The alert is
    /// held while kvm-restores.json is unreadable.
    #[test]
    fn a_failed_kvm_restore_alerts_until_a_later_one_is_ready() {
        let mut f = Files::default();
        f.json.insert(
            "kvm-restores.json".into(),
            serde_json::json!({"schema": 1, "restores": {
                "zabbix-kvm-20261117-090000": {"vm": "zabbix", "status": "failed", "convert": true,
                    "error": "virt-v2v-in-place exited 1: no root", "updated": "2026-11-17T09:10:00Z"},
                "Netbox-kvm-20261117-080000": {"vm": "Netbox", "status": "failed", "error": "killed"},
                "Netbox-kvm-20261117-100000": {"vm": "Netbox", "status": "ready"},
                "authentik-kvm-20261117-110000": {"vm": "authentik", "status": "working"},
            }}),
        );
        let v = view(&f, &Inventory::default(), "", vec![]);
        assert_eq!(v.kvm_restores.len(), 4);
        assert_eq!(v.kvm_restores[0].name, "Netbox-kvm-20261117-080000");
        let al: Vec<_> = alerts(&v, 0)
            .into_iter()
            .filter(|a| a.key.starts_with("kvm-restore:"))
            .collect();
        assert_eq!(al.len(), 1, "{al:?}");
        assert_eq!(al[0].key, "kvm-restore:zabbix-kvm-20261117-090000");
        assert!(al[0].detail.contains("no root") && al[0].detail.contains("backup is untouched"));
        assert_eq!(alert_sources(&al[0].key), ["kvm-restores.json"]);
    }

    #[test]
    fn remote_workers_proxies_and_alerts() {
        let v = view(
            &load(&samples("engine-full")),
            &Inventory::default(),
            "",
            vec![],
        );
        assert!(v.backends.remote_deployed);
        assert_eq!(v.workers, ["worker-a", "worker-b", "worker-c"]);
        let busy = v.backends.rows.iter().find(|b| b.id == "worker-a").unwrap();
        assert_eq!(busy.status, "busy");
        assert!(busy.alerts.is_empty(), "busy is not an alert");
        assert_eq!(busy.trend.len(), 2);
        let bad = v.backends.rows.iter().find(|b| b.id == "worker-b").unwrap();
        assert!(
            bad.alerts.iter().any(|a| a.starts_with("self-test failed")),
            "{:?}",
            bad.alerts
        );
        let gone = v.backends.rows.iter().find(|b| b.id == "worker-c").unwrap();
        assert!(gone.alerts.iter().any(|a| a.contains("unreachable")));
        let al = alerts(&v, 0);
        assert!(al.iter().any(|a| {
            a.title
                .starts_with("hash backend worker-b: self-test failed")
        }));
        assert!(
            al.iter()
                .any(|a| a.title.starts_with("hash backend worker-c"))
        );
        assert!(!al.iter().any(|a| a.title.contains("worker-a")));
        assert!(al.iter().any(|a| a.title == "zabbix: boot check failed"));
        assert!(al.iter().any(|a| a.title.starts_with("proxy 192.0.2.12")));
        // Mail keys name the subject, not the detail that changes while the failure stays.
        assert!(
            al.iter()
                .any(|a| a.key == "backend:worker-b:self-test failed")
        );
        assert!(al.iter().any(|a| a.key == "bootcheck:zabbix"));
        assert!(al.iter().any(|a| a.key == "proxy:192.0.2.12"));
        // zabbix failed in that run: the alert is the VM's, not the run's.
        assert!(al.iter().any(|a| a.key == "engine-backup:zabbix"));
        assert!(!al.iter().any(|a| a.key.starts_with("engine-run:")));
        assert_eq!(
            backend_alert_kind("12 sample checks mismatched the CPU"),
            "mismatch"
        );
        assert!(
            al.iter()
                .any(|a| a.title == "zabbix: engine backup failed in run 20261117-010000")
        );
        assert_eq!(v.proxies.rows.len(), 2);
        let p = &v.proxies.rows[0];
        assert_eq!(
            (p.host.as_str(), p.version.as_deref(), p.read_mb_per_s),
            ("192.0.2.11", Some("0.2.0"), Some(212.5))
        );
        assert_eq!(v.vcenter.notices.len(), 2);
        let c = v
            .readiness
            .rows
            .iter()
            .find(|r| r.vm == "CertManager")
            .unwrap();
        assert!(!c.ready);
        assert_eq!(c.missing.len(), 1);
        assert!(c.missing[0].fix.contains("macaddress"));
        let q = v
            .points
            .iter()
            .find(|p| p.snapshot == "20261117-010000_CertManager")
            .unwrap();
        assert_eq!(q.consistency.as_deref(), Some("quiesced"));
        assert_eq!(q.transport.as_deref(), Some("vadp-http-range"));
        assert!(
            v.points
                .iter()
                .any(|p| p.consistency.as_deref() == Some("crash-consistent"))
        );
    }

    /// A runs.jsonl line cut inside a multi-byte character (a crash or a full disk mid-append)
    /// costs that line only: every other run row is read, so the run alerts and their clearing
    /// still see the history.
    #[test]
    fn a_torn_line_cut_inside_a_character_costs_only_that_line() {
        let d = crate::testdir::TempDir::new("torn");
        let mut body = br#"{"run":"20261115-070000","ok":false,"error":"x","vms":[]}"#.to_vec();
        body.extend_from_slice(b"\n");
        body.extend_from_slice(br#"{"run":"20261116-070000","error":"caf"#);
        body.push(0xC3);
        body.extend_from_slice(b"\n");
        body.extend_from_slice(br#"{"run":"20261117-070000","ok":true,"vms":[]}"#);
        body.extend_from_slice(b"\n");
        std::fs::write(d.join("runs.jsonl"), &body).unwrap();
        let f = load(&d);
        let runs: Vec<String> = f
            .rows("runs.jsonl")
            .iter()
            .filter_map(|r| s(r, "run"))
            .collect();
        assert_eq!(runs, ["20261115-070000", "20261117-070000"]);
        let n = f.notes.iter().find(|n| n.file == "runs.jsonl").unwrap();
        assert_eq!(n.state, "ok", "{}", n.detail);
        assert!(n.detail.contains("1 unreadable"), "{}", n.detail);
    }

    /// A state file that other files prove the engine wrote, now missing, was removed or lost:
    /// it is unreadable, not "not written yet", so the alerts derived from it are held, not
    /// mailed as cleared.
    #[test]
    fn a_removed_state_file_the_engine_wrote_is_unreadable() {
        let d = crate::testdir::TempDir::new("removed");
        let src = samples("engine-robust");
        for name in ["runs.jsonl", "backups.json", "offsite.json"] {
            std::fs::copy(src.join(name), d.join(name)).unwrap();
        }
        // As every run leaves it: backups.json names the last run.
        let mut bk: Value =
            serde_json::from_slice(&std::fs::read(d.join("backups.json")).unwrap()).unwrap();
        bk["last_run"] = serde_json::json!({"run": "20261115-120000", "ok": true});
        std::fs::write(d.join("backups.json"), bk.to_string()).unwrap();
        let mut failed = Vec::new();
        for gone in ["backups.json", "runs.jsonl", "offsite.json"] {
            let keep = std::fs::read(d.join(gone)).unwrap();
            std::fs::remove_file(d.join(gone)).unwrap();
            let f = load(&d);
            std::fs::write(d.join(gone), keep).unwrap();
            match f.notes.iter().find(|n| n.file == gone) {
                Some(n) if n.state == "unreadable" => {}
                other => failed.push(format!("{gone}: {other:?}")),
            }
        }
        // A file nothing proves was written is only missing.
        let f = load(&d);
        let n = f.notes.iter().find(|n| n.file == "instant.json").unwrap();
        assert_eq!(n.state, "missing");
        assert!(failed.is_empty(), "{failed:#?}");
    }

    /// A failed VM's step reaches the run's detail box.
    #[test]
    fn a_failed_vm_carries_the_step_it_failed_at() {
        let v = view(
            &load(&samples("engine-full")),
            &Inventory::default(),
            "",
            vec![],
        );
        let z = v
            .runs
            .iter()
            .flat_map(|r| &r.vms)
            .find(|x| x.vm == "zabbix")
            .unwrap();
        assert_eq!(z.step.as_deref(), Some("vadp: snapshot"));
    }

    /// R4-02: a metadata-only rewrite moves `updated`, never the store size's read time. A
    /// backups.json without `store.bytes_at` is from before the upgrade and reads as unknown.
    #[test]
    fn a_store_size_is_as_old_as_its_own_read_time() {
        let d = crate::testdir::TempDir::new("bytes-at");
        let store = r#"{"bytes": 7600000000, "packs": 110}"#;
        std::fs::write(
            d.0.join("backups.json"),
            format!(r#"{{"schema": 1, "updated": "2026-11-17T01:19:00Z", "store": {store}, "vms": {{}}}}"#),
        )
        .unwrap();
        let v = view(&load(&d.0), &Inventory::default(), "", vec![]);
        assert!(v.store.is_none(), "{:?}", v.store);
        std::fs::write(
            d.0.join("backups.json"),
            r#"{"schema": 1, "updated": "2026-11-17T01:19:00Z", "store": {"bytes": 7600000000, "bytes_at": "2026-11-14T01:20:00Z"}, "vms": {}}"#,
        )
        .unwrap();
        let v = view(&load(&d.0), &Inventory::default(), "", vec![]);
        let s = v.store.unwrap();
        assert_eq!(s.bytes, Some(7_600_000_000));
        assert_eq!(
            s.bytes_at,
            time(&serde_json::json!({"t": "2026-11-14T01:20:00Z"}), "t")
        );
    }

    #[test]
    fn older_schema_still_shows() {
        let f = load(&samples("engine-old"));
        assert!(
            f.notes
                .iter()
                .any(|n| n.file == "bench-history.jsonl" && n.detail.contains("1 unreadable"))
        );
        assert!(
            f.notes
                .iter()
                .any(|n| n.file == "workers.json" && n.state == "newer")
        );
        let v = view(&f, &Inventory::default(), "", vec![]);
        // backups.json from before the store size carried its read time: nothing in it is read.
        assert!(
            f.notes
                .iter()
                .any(|n| n.file == "backups.json" && n.state == "old")
        );
        assert!(!v.points.iter().any(|p| p.in_store), "{:?}", v.points);
        assert!(v.store.is_none());
        assert!(
            alerts(&v, 0)
                .iter()
                .any(|a| a.key == "engine-file:backups.json")
        );
        // workers.json without status, sample checks or a self-test.
        let cpu = &v.backends.rows[0];
        assert_eq!(cpu.status, "free");
        assert_eq!(cpu.self_test_ok, None);
        // readiness without `missing`: derived from the findings, each with its fix.
        let r = &v.readiness.rows[0];
        assert!(!r.ready);
        let items: Vec<&str> = r.missing.iter().map(|m| m.item.as_str()).collect();
        assert_eq!(items.len(), 3, "{items:?}");
        assert!(r.missing.iter().all(|m| !m.fix.is_empty()));
        // bootchecks without `latest`: the newest history row per VM.
        assert_eq!(v.bootchecks.rows.len(), 1);
        assert_eq!(v.bootchecks.rows[0].result, "pass");
        // transports with no `last`.
        assert_eq!(v.transports.rows[0].mb_per_s, None);
    }

    /// Each card's state: a live fix counts as "fixed, waiting for the next backup" until a
    /// snapshot taken after it is inspected (an Inspect of the old snapshot right after the fix
    /// still waits); then that snapshot's verdict decides. A conversion mark makes the card
    /// "ready by conversion"; a listed VM's live fix asks for its name.
    #[test]
    fn readiness_requires_the_newest_stored_point() {
        let report = serde_json::json!({"vms": {
            "a": {"verdict":"ready","snapshot":"01_a"},
            "b": {"verdict":"not ready","snapshot":"01_b","live_fix_login":true},
            "c": {"verdict":"ready","snapshot":"02_c","missing":[]},
            "d": {"verdict":"ready"}
        }});
        let points =
            ["02_a", "01_a", "02_b", "03_c", "02_c", "02_d", "02_e"].map(|name| PointView {
                vm: name[3..].into(),
                snapshot: name.into(),
                in_store: name != "03_c",
                ..Default::default()
            });
        let rows = readiness(&report, &Value::Null, &points).rows;
        assert_eq!(rows.len(), 5);
        for row in rows {
            assert_eq!(row.snapshot.unwrap(), format!("02_{}", row.vm));
            assert_eq!(row.ready, row.vm == "c");
            assert_eq!(row.inspected, row.vm == "c");
            assert!(!row.live_fix_login);
        }
    }

    #[test]
    fn readiness_cards_follow_the_live_fix_and_the_conversion_mark() {
        let _site = crate::site::TestSite::new(Some(r#"{"confirm_fix_vms": ["vault"]}"#));
        let nr = |snap: &str| {
            serde_json::json!({"verdict": "not ready", "snapshot": snap,
            "missing": [{"item": "/etc/fstab mounts /boot by /dev/sda2", "kind": "fstab"}]})
        };
        let mut report = serde_json::json!({"vms": {
            "Netbox": nr("20261116-011729_Netbox"),
            "vault": nr("20261118-000000_vault"),
            "zabbix": nr("20261116-011729_zabbix"),
            "authentik": nr("20261116-011729_authentik"),
            "androiddev": nr("20261116-011729_androiddev"),
            "CertManager": {"verdict": "ready", "snapshot": "20261116-011729_CertManager", "missing": []},
        }});
        report["vms"]["Netbox"]["live_fix_login"] = serde_json::json!(true);
        report["vms"]["zabbix"]["live_fix_login_keys"] =
            serde_json::json!(["GUEST_ZABBIX_PASSWORD"]);
        let fixes = serde_json::json!({"vms": {
            "Netbox": {"live": {"status": "fixed", "at": "2026-11-17T01:00:00Z", "at_stamp": "20261117-010000", "steps": ["/etc/fstab mounts /dev/sda2 by UUID"]}},
            "vault": {"live": {"status": "fixed", "at": "2026-11-17T01:00:00Z", "at_stamp": "20261117-010000"}},
            "zabbix": {"live": {"status": "failed", "step": "grub", "error": "update-grub failed", "reverted": true}},
            "authentik": {"mark": "convert"},
            "androiddev": {"live": {"status": "running"}},
            "CertManager": {"mark": "convert"},
        }});
        let v = readiness(&report, &fixes, &[]);
        let row = |vm: &str| v.rows.iter().find(|r| r.vm == vm).unwrap();
        let states: Vec<(&str, &str)> = v
            .rows
            .iter()
            .map(|r| (r.vm.as_str(), r.state.as_str()))
            .collect();
        assert_eq!(
            states,
            [
                ("CertManager", "ready"),
                ("Netbox", "fixed, waiting for the next backup"),
                ("androiddev", "fixing"),
                ("authentik", "ready by conversion"),
                ("vault", "not ready"),
                ("zabbix", "not ready"),
            ]
        );
        let n = row("Netbox");
        assert!(n.live_fix_login && n.confirm.is_none());
        assert!(n.login_keys.is_empty());
        assert_eq!(row("zabbix").login_keys, ["GUEST_ZABBIX_PASSWORD"]);
        assert_eq!(row("vault").confirm.as_deref(), Some("vault"));
        assert!(!row("zabbix").live_fix_login);
        let z = row("zabbix").live.clone().unwrap();
        assert_eq!((z.step.as_deref(), z.reverted), (Some("grub"), true));
        // A fix reconcile could not finish undoing no longer reads as fixing, and says so.
        let stuck = serde_json::json!({"vms": {"androiddev": {"live": {"status": "failed",
            "pending": true, "snapshot_kept": true, "error": "reconcile could not finish undoing it"}}}});
        let v = readiness(&report, &stuck, &[]);
        let a = v.rows.iter().find(|r| r.vm == "androiddev").unwrap();
        assert_eq!(a.state, "not ready");
        let l = a.live.as_ref().unwrap();
        assert!(l.pending && l.snapshot_kept);
        // No readyfix.json at all: the plain verdicts.
        let v = readiness(&report, &Value::Null, &[]);
        assert!(
            v.rows
                .iter()
                .all(|r| r.state == r.verdict && r.live.is_none())
        );
    }

    #[test]
    fn offsite_runs_newest_first_with_their_counts() {
        let v = view(
            &load(&samples("engine-robust")),
            &Inventory::default(),
            "",
            vec![],
        );
        let r = &v.offsite_runs;
        assert!(r.len() >= 3, "{r:?}");
        assert!(r.windows(2).all(|w| w[0].started >= w[1].started));
        let failed = r.iter().find(|x| x.run == "20261116-030000").unwrap();
        assert_eq!(
            (failed.ok, failed.uploaded, failed.pending, failed.errors),
            (Some(false), Some(1), Some(4), 2)
        );
        assert!(r.iter().any(|x| x.test_subset));
    }

    /// The headline is the newest run the engine recorded as production, past later runs to
    /// other destinations, legacy rows and however many test runs fill the 30-row table.
    #[test]
    fn the_production_offsite_run_is_found_by_destination() {
        let mut f = load(&samples("engine-full"));
        let rows = f.lines.entry("runs.jsonl".into()).or_default();
        // Newer: a copy to another bucket with the same prefix, and a row from before runs
        // recorded their destination. Neither is the production copy.
        rows.push(serde_json::json!({"kind": "offsite", "run": "20261117-000000",
            "started": "2026-11-17T00:00:00Z", "ok": true, "bucket": "vmimages",
            "prefix": "airgap-store/", "production": false, "test_subset": false, "uploaded": 1500}));
        rows.push(serde_json::json!({"kind": "offsite", "run": "20261117-010000",
            "started": "2026-11-17T01:00:00Z", "ok": true, "prefix": "airgap-store/", "test_subset": false}));
        for n in 0..40 {
            rows.push(
                serde_json::json!({"kind": "offsite", "run": format!("20261118-{n:06}"),
                "started": format!("2026-11-18T00:{:02}:{:02}Z", n / 60, n % 60), "ok": true,
                "prefix": "airgap-offsite-test/", "production": false, "test_subset": true}),
            );
        }
        let v = view(&f, &Inventory::default(), "", vec![]);
        assert_eq!(v.offsite_runs.len(), 30);
        assert!(v.offsite_runs.iter().all(|r| r.scope == "test"));
        let p = v.offsite_production.unwrap();
        assert_eq!(
            (p.run.as_str(), p.scope, p.bucket.as_str()),
            ("20261116-073000", "production", "airgap-lock")
        );
        let n = f.rows("runs.jsonl").len();
        assert_eq!(offsite_row(&f.rows("runs.jsonl")[n - 42]).scope, "other");
        assert_eq!(offsite_row(&f.rows("runs.jsonl")[n - 41]).scope, "unknown");
    }

    /// 30-day store growth reads every backup row, not the 50-row run table, each size at the
    /// time its run finished, when the size was read.
    #[test]
    fn store_sizes_cover_the_month_past_the_run_table() {
        let at = |n: i64, d: i64| crate::timefmt::iso(1_795_600_000 + n * 6 * 3600 + d);
        let rows: Vec<Value> = (0..200)
            .map(|n| serde_json::json!({"run": format!("r{n}"), "started": at(n, 0), "finished": at(n, 1800), "repo_bytes": 1000 + n}))
            .collect();
        let sizes = store_sizes(&rows);
        assert_eq!(
            sizes.last(),
            Some(&(1_795_600_000 + 199 * 6 * 3600 + 1800, 1199))
        );
        // Four rows a day: the newest and the 124 before it are within 31 days.
        assert_eq!(sizes.len(), 125);
        assert_eq!(runs(&rows).len(), 50);
    }

    #[test]
    fn activity_counts_every_backup_without_sending_unbounded_details() {
        let now = 1_795_600_000;
        let mut rows =
            vec![serde_json::json!({"started":now-7200,"stored_bytes":100,"ok":true}); 65];
        rows.extend([
            serde_json::json!({"started":now-10,"ok":false}),
            serde_json::json!({"started":now-10,"kind":"offsite","ok":false}),
            serde_json::json!({"started":now-16*86400,"stored_bytes":42}),
            serde_json::json!({"started":now+1,"stored_bytes":1000}),
        ]);
        let a = activity(&rows, &[], now);
        assert_eq!(a.len(), 2);
        assert_eq!((a[0].runs, a[0].stored_bytes, a[0].unknown), (65, 6500, 0));
        assert_eq!((a[1].runs, a[1].failed, a[1].unknown), (1, 1, 1));
    }

    #[test]
    fn offsite_line_and_runs() {
        let v = view(
            &load(&samples("engine-full")),
            &Inventory::default(),
            "",
            vec![],
        );
        assert_eq!(
            v.offsite,
            "offsite: 3 objects, 0.13 GB in B2 under airgap-store/, 0 pending; Object Lock unreadable; last run 2026-11-16T20:00:41Z ok, 3 uploaded at 41.2 MB/s"
        );
        let n = runs(&[
            serde_json::json!({"run": "20261116-010000", "ok": true}),
            serde_json::json!({"kind": "offsite", "run": "20261116-020000", "ok": true}),
        ]);
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].run, "20261116-010000");
        let none = view(
            &load(&samples("engine-live")),
            &Inventory::default(),
            "",
            vec![],
        );
        assert!(none.offsite.contains("not written"));
    }

    #[test]
    fn missing_directory_is_calm() {
        let f = load(Path::new("/nonexistent/airgap-engine"));
        assert!(f.notes.iter().all(|n| n.state == "missing"));
        let v = view(&f, &Inventory::default(), "", vec![]);
        assert!(!v.present);
        assert!(v.points.is_empty());
        assert!(!v.backends.remote_deployed);
        assert!(!v.proxies.deployed);
        assert!(alerts(&v, 0).is_empty());
    }

    #[test]
    fn store_listing_decides_what_is_a_point() {
        let mut inv = Inventory::default();
        inv.engine.listed = true;
        inv.engine.snapshots = vec!["20261116-011729_Netbox".into()];
        let v = view(&load(&samples("engine-live")), &inv, "", vec![]);
        let stored: Vec<&str> = v
            .points
            .iter()
            .filter(|p| p.in_store)
            .map(|p| p.snapshot.as_str())
            .collect();
        assert_eq!(stored, ["20261116-011729_Netbox"]);
    }

    #[test]
    fn mounts_and_guest_disks() {
        let mi = "50 25 0:40 / /run/airgap-engine/mnt/CertManager/20261116-005413 ro - fuse airgap:20261116-005413_CertManager ro\n\
                  51 25 0:41 / /run/airgap-engine/guest/CertManager/20261116-005413/disk0 ro - fuse /dev/fuse ro\n\
                  52 25 0:42 / /run/airgap-engine/guest/image/x ro - fuse /dev/fuse ro\n";
        let v = view(
            &load(&samples("engine-full")),
            &Inventory::default(),
            mi,
            vec![],
        );
        assert_eq!(v.mounts.len(), 1);
        assert_eq!(v.mounts[0].guest, ["disk0"]);
        assert!(
            v.points
                .iter()
                .any(|p| p.snapshot == "20261116-005413_CertManager" && p.mounted)
        );
        assert!(is_mount_point(
            mi,
            "/run/airgap-engine/guest/CertManager/20261116-005413/disk0"
        ));
        assert!(!is_mount_point(
            mi,
            "/run/airgap-engine/guest/CertManager/20261116-005413"
        ));
    }

    #[test]
    fn engine_assets_follow_their_vm() {
        let v = live();
        let mut a = vec![
            Asset {
                address: None,
                name: "CertManager".into(),
                kind: "VM image".into(),
                last_good: None,
                points: 1,
                target: String::new(),
                objective_s: None,
                state: "ok".into(),
                note: String::new(),
                compression: String::new(),
                compression_note: String::new(),
            },
            Asset {
                address: None,
                name: "Root CA".into(),
                kind: "UCM backup".into(),
                last_good: None,
                points: 1,
                target: String::new(),
                objective_s: None,
                state: "ok".into(),
                note: String::new(),
                compression: String::new(),
                compression_note: String::new(),
            },
        ];
        merge_assets(&mut a, &v, 0);
        let names: Vec<(&str, &str)> = a
            .iter()
            .map(|x| (x.name.as_str(), x.kind.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("CertManager", "VM image"),
                ("CertManager", "engine snapshot"),
                ("Root CA", "UCM backup"),
                ("Netbox", "engine snapshot")
            ]
        );
        assert_eq!(
            a[1].state, "off",
            "no objective until the engine timer runs"
        );
        // With the daily timer enabled, a VM with no snapshot is outside its objective.
        let mut v2 = v.clone();
        v2.vms = vec!["CertManager".into(), "zabbix".into()];
        v2.timers = vec![TimerView {
            unit: "airgap-engine-backup.timer".into(),
            installed: true,
            enabled: "enabled".into(),
            ..Default::default()
        }];
        let mut b2 = vec![];
        merge_assets(
            &mut b2,
            &v2,
            timefmt::parse_iso("2026-11-16T12:00:00Z").unwrap(),
        );
        let z = b2.iter().find(|x| x.name == "zabbix").unwrap();
        assert_eq!((z.state.as_str(), z.points), ("bad", 0));
        assert_eq!(
            b2.iter().find(|x| x.name == "CertManager").unwrap().state,
            "ok"
        );
    }

    fn first_backup_fixture() -> (Files, crate::jobs::EngineEnrollment, TimerView) {
        let previous = timefmt::parse_iso("2026-12-13T07:00:00Z").unwrap();
        let files = Files {
            lines: BTreeMap::from([(
                "runs.jsonl".into(),
                vec![
                    serde_json::json!({
                        "started": previous - 86_400,
                        "finished": previous - 85_000,
                        "requested": ["failed"],
                        "vms": [],
                        "ok": false
                    }),
                    serde_json::json!({
                        "started": previous,
                        "finished": previous + 740,
                        "requested": ["daily"],
                        "vms": [{"vm": "daily", "ok": true}],
                        "retention": {"deleted": ["20261130-070000_erased"]},
                        "ok": true
                    }),
                ],
            )]),
            ..Default::default()
        };
        let enrollment = crate::jobs::EngineEnrollment {
            names: ["new", "daily", "failed", "erased", "missing", "stale"]
                .map(String::from)
                .into(),
            saved_at: Some(previous + 955),
            previous: Ok(None),
        };
        let timer = TimerView {
            unit: "airgap-engine-backup.timer".into(),
            installed: true,
            enabled: "enabled".into(),
            last: Some(previous),
            next: Some(previous + 86_400),
            ..Default::default()
        };
        (files, enrollment, timer)
    }

    #[test]
    fn engine_objectives_follow_enrollment_and_wait_only_for_the_first_trigger() {
        let (files, enrollment, timer) = first_backup_fixture();
        let now = enrollment.saved_at.unwrap() + 300;
        let next = timer.next.unwrap();
        let stored = |vm: &str, time| PointView {
            vm: vm.into(),
            time: Some(time),
            in_store: true,
            ..Default::default()
        };
        let points = vec![
            stored("daily", now - 3_600),
            stored("retained", now - RPO_ENGINE - 1),
            stored("stale", now - RPO_ENGINE - 1),
            PointView {
                in_store: false,
                ..stored("missing", now - 3_600)
            },
        ];
        let history = backup_history(&files, &points);
        let v = EngineView {
            first_backup: first_scheduled_backup(&enrollment, &timer, &files, &history, now),
            objective_vms: Some(enrollment.names),
            timers: vec![timer],
            points,
            vms: vec!["image-only".into(), "retained".into()],
            ..Default::default()
        };
        let mut assets = Vec::new();
        merge_assets(&mut assets, &v, now);
        let asset = |name| assets.iter().find(|a| a.name == name).unwrap();
        let new = asset("new");
        assert_eq!(new.state, "pending");
        assert_eq!(new.note, "Awaiting first scheduled backup");
        assert_eq!(
            (new.points, new.last_good, new.objective_s),
            (0, None, Some(RPO_ENGINE))
        );
        for name in ["failed", "erased", "missing", "stale"] {
            assert_eq!(asset(name).state, "bad", "{name}");
        }
        assert_eq!(asset("daily").state, "ok");
        assert_eq!(asset("retained").state, "off");
        assert_eq!(asset("retained").points, 1);
        assert_eq!(asset("retained").objective_s, None);
        assert!(!assets.iter().any(|a| a.name == "image-only"));
        assert!(v.vms.iter().any(|vm| vm == "image-only"));

        assets.clear();
        merge_assets(&mut assets, &v, next);
        assert_eq!(
            assets.iter().find(|a| a.name == "new").unwrap().state,
            "bad"
        );
    }

    #[test]
    fn first_backup_requires_current_schedule_and_the_previous_membership() {
        let (mut files, mut enrollment, mut timer) = first_backup_fixture();
        let latest = timer.last.unwrap();
        let next = timer.next.unwrap();
        let now = enrollment.saved_at.unwrap() + 300;
        let history = backup_history(&files, &[]);
        let pending =
            |enrollment: &crate::jobs::EngineEnrollment, timer: &TimerView, files: &Files, now| {
                first_scheduled_backup(enrollment, timer, files, &history, now)
            };

        assert!(pending(&enrollment, &timer, &files, next).is_none());
        timer.next = None;
        assert!(pending(&enrollment, &timer, &files, now).is_none());
        timer.next = Some(latest + RPO_ENGINE + 1);
        assert!(pending(&enrollment, &timer, &files, now).is_none());
        timer.next = Some(next);
        timer.last = None;
        assert!(pending(&enrollment, &timer, &files, now).is_none());
        timer.last = Some(latest);

        enrollment.previous = Ok(Some((
            latest + 1,
            ["daily", "new"].map(String::from).into(),
        )));
        let (_, names) = pending(&enrollment, &timer, &files, now).unwrap();
        assert!(
            !names.contains("new"),
            "a preflight miss was enrolled already"
        );

        enrollment.previous = Ok(Some((latest + 1, ["daily"].map(String::from).into())));
        let (_, names) = pending(&enrollment, &timer, &files, now).unwrap();
        assert!(names.contains("new"));

        enrollment.previous = Err("invalid batch".into());
        assert!(pending(&enrollment, &timer, &files, now).is_none());
        enrollment.previous = Ok(None);
        files.bad_run_lines = 1;
        assert!(pending(&enrollment, &timer, &files, now).is_none());
        files.bad_run_lines = 0;

        enrollment.saved_at = Some(latest - 1);
        assert!(pending(&enrollment, &timer, &files, now).is_none());
        enrollment.saved_at = Some(latest + 955);
        let run = &mut files.lines.get_mut("runs.jsonl").unwrap()[1];
        let requested = std::mem::replace(&mut run["requested"], serde_json::json!([]));
        assert!(pending(&enrollment, &timer, &files, now).is_none());
        files.lines.get_mut("runs.jsonl").unwrap()[1]["requested"] = requested;

        timer.last = Some(next);
        timer.next = Some(next + 86_400);
        assert!(pending(&enrollment, &timer, &files, next + 1).is_none());
        enrollment.saved_at = Some(next + 60);
        assert!(pending(&enrollment, &timer, &files, next + 90).is_none());
        enrollment.previous = Ok(Some((latest + 1, ["daily"].map(String::from).into())));
        assert!(pending(&enrollment, &timer, &files, next + 90).is_none());
    }

    #[test]
    fn timers_not_installed() {
        let t = "Id=airgap-engine-backup.timer\nLoadState=not-found\nUnitFileState=\nTimersCalendar=\n\nId=airgap-engine-worker-test.timer\nLoadState=loaded\nUnitFileState=enabled\nTimersCalendar={ OnCalendar=*-*-* 06:30:00 ; next_elapse=n/a }\nNextElapseUSecRealtime=1779000000\n";
        let v = timers_from_show(t);
        assert_eq!(v.len(), 2);
        assert!(!v[0].installed);
        assert!(v[1].installed && v[1].enabled == "enabled");
    }
}
