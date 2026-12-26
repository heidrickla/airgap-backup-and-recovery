//! Failures the engine's state files record beyond what the views show: each VM's newest backup,
//! the newest run of each kind and scope, and backups.json's `health` (free space, GC, packs in
//! quarantine, damaged snapshots) and `leftovers` (what a job made and could not remove), an
//! offsite copy behind, and an instant VM stuck being kept. Every alert is recomputed each pass
//! from the engine's current state, so it clears when its cause does; an absent field is unknown,
//! never ok.

use crate::destinations::capacity;
use crate::engine::{Files, b, s, time, u};
use crate::model::{Alert, Inventory, StoreSpace};
use crate::paths::{BACKUP_DISK, ENGINE_SCRATCH};
use crate::reconnect;
use serde::Serialize;
use serde_json::Value;
use std::{collections::BTreeMap, path::Path};

const DAY: i64 = 86_400;
const GB: u64 = 1_000_000_000;
/// The engine's own limits (engine health.rs): GC deferred for longer than two days, or not
/// finished for longer than three, is an alert.
pub const GC_DEFER_LIMIT_S: i64 = 2 * DAY;
pub const GC_STALE_LIMIT_S: i64 = 3 * DAY;
pub const OFFSITE_PENDING_LIMIT_S: i64 = 2 * DAY;
/// A keep waits at most four hours for vCenter's move; six hours in `keeping` is stuck.
pub const KEEPING_LIMIT_S: i64 = 6 * 3600;
/// A reconcile that refused to remove something it was told to is shown for a week: the row was
/// released and nothing of the engine's is left, so there is no later state that clears it.
pub const REFUSED_SHOWN_S: i64 = 7 * DAY;

/// The engine's thresholds per disk (engine space.rs), for a backups.json that predates them.
const DISKS: [(&str, &str, u64, u64); 3] = [
    ("store", BACKUP_DISK, 15 * GB, 30 * GB),
    ("root", "/", 512_000_000, 2 * GB),
    ("scratch", ENGINE_SCRATCH, 20 * GB, 40 * GB),
];

/// The newest backup result for one VM, from whichever run last included it.
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct VmLatest {
    pub vm: String,
    pub run: String,
    pub ok: Option<bool>,
    pub error: Option<String>,
    pub time: Option<i64>,
}

/// A run's own failure: the open backup run failure, and the newest offsite copy and test run.
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct RunLatest {
    pub scope: String,
    pub run: String,
    pub time: Option<i64>,
    /// A failure of the run itself, beyond any one VM's.
    pub failed: bool,
    /// The run died and reconcile wrote its line (`ended: "killed"`).
    pub killed: bool,
    pub detail: String,
    /// A backup run: the VMs still owed a backup since this run.
    pub owed: Vec<String>,
}

/// A VM a failed run left owed that is no longer configured, so it is no longer owed.
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct NotOwed {
    pub vm: String,
    pub run: String,
}

/// A recovery point whose manifest or required chunks prevent cleanup.
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct GcBlocked {
    pub snapshot: String,
    pub error: String,
    pub since: Option<i64>,
}

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct Pending {
    pub count: u64,
    /// When the oldest pending object became pending (`pending_since`).
    pub since: Option<i64>,
}

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct Space {
    /// store, root or scratch.
    pub name: String,
    pub path: String,
    /// What alerts call it, when its kind and path do not say enough.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub free: Option<u64>,
    pub size: Option<u64>,
    /// Space reserved on this disk. For a standalone disk, bulk writes respect this floor.
    pub floor: u64,
    pub warn: u64,
    pub mounted: Option<bool>,
    /// inventory (the console's df), engine (backups.json `health.space`), or capacity (live pool).
    pub source: String,
    /// The engine could not read the disk's free space.
    pub error: Option<String>,
}

/// backups.json `health.gc`.
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct Gc {
    pub last_finished: Option<i64>,
    pub deferred_since: Option<i64>,
    pub deferred_reason: Option<String>,
    pub failing_since: Option<i64>,
    pub last_error: Option<String>,
    /// gc.json itself is unreadable.
    pub error: Option<String>,
    pub blocked: Option<GcBlocked>,
    pub summary: Option<String>,
}

fn gc_blocked_message(blocked: &Value) -> String {
    let snapshot = s(blocked, "snapshot").unwrap_or_else(|| "unknown".into());
    let reason = s(blocked, "error").unwrap_or_else(|| "Reason unavailable.".into());
    format!("GC blocked by snapshot {snapshot}. {reason}")
}

/// The outcome of a single retention attempt, from command output or a backup run.
pub(crate) fn retention_result(retention: &Value) -> Option<Result<String, String>> {
    let gc = &retention["gc"];
    if let Some(error) = s(retention, "error") {
        return Some(Err(format!("GC failed. {error}")));
    }
    if gc["blocked"].is_object() {
        return Some(Err(gc_blocked_message(&gc["blocked"])));
    }
    if let Some(reason) = s(gc, "deferred") {
        return Some(Err(format!("GC deferred. {reason}")));
    }
    if !gc.is_object() {
        return None;
    }

    let rollup = &retention["rollup"];
    let evidence = [
        (gc, "bytes_freed", "byte freed", "bytes freed"),
        (gc, "packs_deleted", "pack deleted", "packs deleted"),
        (
            rollup,
            "obsolete_points",
            "obsolete recovery point",
            "obsolete recovery points",
        ),
        (
            rollup,
            "shared_chunks_kept",
            "shared chunk kept",
            "shared chunks kept",
        ),
        (
            rollup,
            "authenticated_pack_indexes",
            "pack index authenticated",
            "pack indexes authenticated",
        ),
    ];
    let details: Vec<_> = evidence
        .into_iter()
        .filter_map(|(obj, key, singular, plural)| {
            let count = u(obj, key)?;
            let label = if count == 1 { singular } else { plural };
            Some(format!("{count} {label}"))
        })
        .collect();
    if details.is_empty() {
        return None;
    }
    let mut summary = format!("{}.", details.join(", "));
    let held = crate::engine::strings(&retention["held"]);
    if !held.is_empty() {
        summary.push_str(&format!(
            " Keeping mounted recovery points {}.",
            held.join(", ")
        ));
    }
    let waiting = crate::engine::strings(&retention["copy_held"]);
    if !waiting.is_empty() {
        summary.push_str(&format!(
            " Keeping {} until they are copied.",
            waiting.join(", ")
        ));
    }
    if let Some(reason) = s(gc, "compaction_skipped") {
        summary.push_str(&format!(" Compaction stopped early. {reason}"));
    }
    if let Some(reason) = s(gc, "quarantine_deferred") {
        summary.push_str(&format!(" Pack quarantine deferred. {reason}"));
    }
    if gc["errors"]
        .as_array()
        .is_some_and(|errors| !errors.is_empty())
    {
        summary.push_str(" See the log for reported issues.");
    }
    Some(Ok(format!("GC ran. {summary}")))
}

fn latest_gc(g: &Value) -> Option<String> {
    if let Some(error) = s(g, "error") {
        return Some(format!("GC status unavailable. {error}"));
    }
    if let Some(error) = s(g, "last_error") {
        return Some(format!("GC failed. {error}"));
    }
    if g["blocked"].is_object() {
        return Some(gc_blocked_message(&g["blocked"]));
    }
    if let Some(reason) = s(g, "deferred_reason") {
        return Some(format!("GC deferred. {reason}"));
    }
    retention_result(&g["last"])
        .map(|result| result.unwrap_or_else(std::convert::identity))
        .or_else(|| {
            let finished = time(g, "last_finished")?;
            let mut message = format!("GC last finished at {}.", crate::timefmt::iso(finished));
            if let Some(reason) = s(g, "compaction_skipped") {
                message.push_str(&format!(" Compaction stopped early. {reason}"));
            }
            Some(message)
        })
}

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct Keeping {
    pub vm: String,
    pub since: Option<i64>,
    /// keeping_since, the file's updated, or the instant VM's start.
    pub since_from: String,
}

/// One entry of backups.json `leftovers`: something a job made that is still out there.
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct Leftover {
    pub job: String,
    pub cmd: String,
    pub kind: String,
    pub what: String,
    pub since: Option<i64>,
    pub attempts: u64,
    pub last_error: Option<String>,
}

/// The newest reconcile line whose removals were refused by the engine's rules.
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct Refused {
    pub time: Option<i64>,
    pub items: Vec<String>,
}

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct Health {
    pub vms: Vec<VmLatest>,
    pub runs: Vec<RunLatest>,
    pub offsite_pending: Option<Pending>,
    /// None while backups.json carries no `health` block: unknown, not healthy.
    pub gc: Option<Gc>,
    pub quarantined: Option<Vec<String>>,
    pub unreadable_packs: Option<Vec<String>>,
    pub damaged: Option<Vec<String>>,
    pub unreadable_snapshots: Option<Vec<String>>,
    pub space: Vec<Space>,
    #[serde(skip)]
    pool_alerts: Option<Vec<Alert>>,
    pub keeping: Vec<Keeping>,
    pub leftovers: Vec<Leftover>,
    pub refused: Option<Refused>,
    /// VMs failed runs left owed that are no longer configured.
    pub not_owed: Vec<NotOwed>,
}

impl Health {
    pub(crate) fn apply_capacity(&mut self, network: Result<&Value, &str>) {
        let pool = match network.map_err(str::to_owned).and_then(capacity::pool) {
            Ok(Some(pool)) => pool,
            Ok(None) => return,
            Err(error) => {
                self.pool_alerts = Some(vec![alert(
                    "warn",
                    "Working repository capacity unavailable".into(),
                    error,
                    None,
                    "space:repository-pool".into(),
                )]);
                return;
            }
        };
        let warn = self
            .space
            .iter()
            .find(|sp| sp.name == "store")
            .map_or(DISKS[0].3, |sp| sp.warn);
        let label = self
            .space
            .iter()
            .find(|sp| sp.name == "store")
            .and_then(|sp| sp.label.clone());
        self.space.retain(|sp| sp.name != "store");
        let mut alerts = Vec::new();
        if let Some(primary) = pool.primary {
            if let Some(free) = primary.free_bytes.filter(|free| *free < warn) {
                alerts.push(alert(
                    "warn",
                    format!(
                        "Working primary low on space for repository metadata ({} free)",
                        gb(free)
                    ),
                    format!(
                        "The {} holds repository metadata. Its free-space warning threshold is {}.",
                        label.as_deref().unwrap_or("working primary"),
                        gb(warn)
                    ),
                    None,
                    "space:working-primary".into(),
                ));
            }
            self.space.push(Space {
                name: "store".into(),
                path: pool.primary_path.unwrap_or_default(),
                label,
                free: primary.free_bytes,
                size: primary.total_bytes,
                floor: primary.reserve_bytes.unwrap_or(DISKS[0].2),
                warn,
                mounted: Some(true),
                source: "capacity".into(),
                error: None,
            });
        }
        let detail = match pool.blocked {
            Ok(Some(pack)) => Some(format!(
                "No enabled volume has room for a {} pack above its reserve. Paused volumes cannot receive new packs.",
                gb(pack),
            )),
            Err(error) => Some(error),
            Ok(None) => None,
        };
        if let Some(detail) = detail {
            alerts.push(alert(
                "bad",
                "Working repository pool cannot accept new packs".into(),
                detail,
                None,
                "space:repository-pool".into(),
            ));
        }
        self.pool_alerts = Some(alerts);
    }
}

/// A backup run's line: no `kind` or `kind: "backup"`; offsite and reconcile lines share the file.
pub fn is_backup(row: &Value) -> bool {
    matches!(row["kind"].as_str(), None | Some("backup"))
}

/// The alert scope of an offsite row, by its recorded destination (`engine::offsite_scope`).
/// A row from before runs recorded their destination affects no alert (None): the next
/// production run decides the copy's.
fn offsite_scope(row: &Value) -> Option<&'static str> {
    match crate::engine::offsite_scope(row) {
        "production" => Some("offsite-copy"),
        "unknown" => None,
        "test" => Some("offsite-test"),
        _ => Some("offsite-other"),
    }
}

fn row_time(row: &Value) -> Option<i64> {
    time(row, "finished")
        .or_else(|| time(row, "started"))
        .or_else(|| time(row, "time"))
}

/// The names in a health list: each entry's `name` (packs) or `snapshot`; None when absent.
fn names(v: &Value) -> Option<Vec<String>> {
    v.as_array().map(|a| {
        a.iter()
            .map(|e| {
                s(e, "name")
                    .or_else(|| s(e, "snapshot"))
                    .unwrap_or_else(|| e.to_string())
            })
            .collect()
    })
}

pub fn build(files: &Files, inv: &Inventory) -> Health {
    let rows = files.rows("runs.jsonl");
    let backups: Vec<&Value> = rows.iter().filter(|r| is_backup(r)).collect();
    let mut h = Health::default();

    // Each VM's newest result: a later run without that VM leaves it standing.
    let mut vms: BTreeMap<String, VmLatest> = BTreeMap::new();
    for r in &backups {
        for v in r["vms"].as_array().into_iter().flatten() {
            let Some(vm) = s(v, "vm") else { continue };
            vms.insert(
                vm.clone(),
                VmLatest {
                    vm,
                    run: s(r, "run").unwrap_or_default(),
                    ok: b(v, "ok"),
                    error: s(v, "error"),
                    time: row_time(r),
                },
            );
        }
    }
    h.vms = vms.into_values().collect();

    // Owed VMs. A run that failed as a whole (retention, an early error, killed, or ok false with
    // every VM ok) owes every VM it was asked for (`requested`, which a run that died before
    // finishing them still names, else those it reports), each from the first such run until a
    // later success backs that VM up. A later failure adds what it owes; it never replaces what
    // is owed already, and a one-VM success pays only that VM.
    let vm_set = |r: &Value| -> Vec<String> {
        r["vms"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| s(v, "vm"))
            .collect()
    };
    let asked = |r: &Value| -> Vec<String> {
        match r["requested"].as_array() {
            Some(a) => a
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
            None => vm_set(r),
        }
    };
    let mut origins: Vec<&Value> = Vec::new();
    let mut owed: BTreeMap<String, usize> = BTreeMap::new();
    for r in &backups {
        let vm_failed = r["vms"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|v| b(v, "ok") == Some(false));
        let whole = s(&r["retention"], "error").is_some()
            || s(r, "error").is_some()
            || s(r, "ended").as_deref() == Some("killed");
        if b(r, "ok") == Some(false) && (whole || !vm_failed) {
            origins.push(r);
            for vm in asked(r) {
                owed.entry(vm).or_insert(origins.len() - 1);
            }
        } else {
            for v in r["vms"].as_array().into_iter().flatten() {
                if b(v, "ok") == Some(true)
                    && let Some(vm) = s(v, "vm")
                {
                    owed.remove(&vm);
                }
            }
        }
    }
    // A VM no longer configured is owed nothing; without the list, nothing is dropped.
    let configured: Option<Vec<String>> = files.get("backups.json")["configured_vms"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        });
    if let Some(c) = &configured {
        owed.retain(|vm, i| {
            let keep = c.contains(vm);
            if !keep {
                h.not_owed.push(NotOwed {
                    vm: vm.clone(),
                    run: s(origins[*i], "run").unwrap_or_default(),
                });
            }
            keep
        });
    }
    for (i, r) in origins.iter().enumerate() {
        let vms: Vec<String> = owed
            .iter()
            .filter(|(_, o)| **o == i)
            .map(|(vm, _)| vm.clone())
            .collect();
        if vms.is_empty() {
            continue;
        }
        let killed = s(r, "ended").as_deref() == Some("killed");
        let detail = match (s(&r["retention"], "error"), s(r, "error")) {
            (Some(e), _) => format!("retention: {e}"),
            (None, Some(e)) => e,
            (None, None) => "the run failed with no VM failed".into(),
        };
        h.runs.push(RunLatest {
            scope: "backup".into(),
            run: s(r, "run").unwrap_or_default(),
            time: row_time(r),
            failed: true,
            killed,
            detail,
            owed: vms,
        });
    }

    // Offsite runs from runs.jsonl and offsite.json's last run, the newest per scope.
    let off = files.get("offsite.json");
    let mut newest: BTreeMap<&str, &Value> = BTreeMap::new();
    // offsite.json first, so on a tie the fuller runs.jsonl row of the same run wins.
    let offsite_rows = off["last_run"]
        .is_object()
        .then_some(&off["last_run"])
        .into_iter()
        .chain(
            rows.iter()
                .filter(|r| r["kind"].as_str() == Some("offsite")),
        );
    for r in offsite_rows {
        let Some(scope) = offsite_scope(r) else {
            continue;
        };
        if newest
            .get(scope)
            .is_none_or(|n| row_time(r).unwrap_or(0) >= row_time(n).unwrap_or(0))
        {
            newest.insert(scope, r);
        }
    }
    for (scope, r) in newest {
        let errors = crate::engine::strings(&r["errors"]);
        h.runs.push(RunLatest {
            scope: scope.into(),
            run: s(r, "run").unwrap_or_default(),
            time: row_time(r),
            failed: b(r, "ok") == Some(false),
            killed: false,
            owed: Vec::new(),
            detail: if errors.is_empty() {
                "the run reported failure".into()
            } else {
                errors
                    .iter()
                    .take(3)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" / ")
            },
        });
    }
    if let Some(n) = u(off, "pending").filter(|n| *n > 0) {
        h.offsite_pending = Some(Pending {
            count: n,
            since: time(off, "pending_since"),
        });
    }

    // backups.json: `health`, rewritten with the store's state by every run, `gc` and `list`;
    // `leftovers`, rewritten by those and after every reconcile.
    let bk = files.get("backups.json");
    let health = &bk["health"];
    if health.is_object() {
        let g = &health["gc"];
        h.gc = Some(Gc {
            last_finished: time(g, "last_finished"),
            deferred_since: time(g, "deferred_since"),
            deferred_reason: s(g, "deferred_reason"),
            failing_since: time(g, "failing_since"),
            last_error: s(g, "last_error"),
            error: s(g, "error"),
            blocked: s(&g["blocked"], "snapshot").map(|snapshot| GcBlocked {
                snapshot,
                error: s(&g["blocked"], "error").unwrap_or_default(),
                since: time(g, "blocked_since"),
            }),
            summary: latest_gc(g),
        });
        h.quarantined = names(&health["quarantined_packs"]);
        h.unreadable_packs = names(&health["unreadable_packs"]);
        h.damaged = names(&health["damaged_snapshots"]);
        h.unreadable_snapshots = names(&health["unreadable_snapshots"]);
    }
    h.space = space(&health["space"], inv);
    for l in bk["leftovers"].as_array().into_iter().flatten() {
        h.leftovers.push(Leftover {
            job: s(l, "job").unwrap_or_default(),
            cmd: s(l, "cmd").unwrap_or_default(),
            kind: s(l, "kind").unwrap_or_default(),
            what: s(l, "what").unwrap_or_default(),
            since: time(l, "since"),
            attempts: u(l, "attempts").unwrap_or(0),
            last_error: s(l, "last_error"),
        });
    }

    // The newest reconcile line that refused a removal. Other failures stay in `leftovers`.
    if let Some(r) = rows
        .iter()
        .rev()
        .find(|r| r["kind"].as_str() == Some("reconcile"))
    {
        let items: Vec<String> = r["failed"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|f| s(f, "error").is_some_and(|e| e.starts_with("refused")))
            .map(|f| {
                format!(
                    "{}: {}",
                    s(f, "what").unwrap_or_default(),
                    s(f, "error").unwrap_or_default()
                )
            })
            .collect();
        if !items.is_empty() {
            h.refused = Some(Refused {
                time: row_time(r),
                items,
            });
        }
    }

    let ins = files.get("instant.json");
    for (vm, r) in ins["vms"].as_object().into_iter().flatten() {
        if s(r, "status").as_deref() != Some("keeping") {
            continue;
        }
        let (since, from) = match (
            time(r, "keeping_since"),
            time(ins, "updated"),
            time(r, "since"),
        ) {
            (Some(t), _, _) => (Some(t), "keeping_since"),
            (None, Some(t), _) => (Some(t), "instant.json updated"),
            (None, None, t) => (t, "the instant VM's start"),
        };
        h.keeping.push(Keeping {
            vm: vm.clone(),
            since,
            since_from: from.into(),
        });
    }
    h
}

const STORE_AWAY: &str = "No backup can run until it is back. Check that it is plugged in and switched on. If it is gone for good and you keep copies in a second place, open Back up and choose that place to go on with them.";

/// Free space of the store, root and scratch disks against the engine's thresholds. The reading
/// is the console's own df where the inventory has one (fresher than backups.json, so an alert
/// clears as soon as space is freed), else the engine's. A disk that is not its own mount point
/// is unmounted, never read as its parent's space.
fn space(engine: &Value, inv: &Inventory) -> Vec<Space> {
    let mut out = Vec::new();
    for (name, path, floor, warn) in DISKS {
        if name == "store"
            && let Some(store) = &inv.disk.store
        {
            out.push(moved_store(store));
            continue;
        }
        // The engine names all three disks on every server. Only instant VMs write to this one,
        // so it is missed where it was set up once and not on a server that never had it.
        if name == "scratch" && inv.monitored.is_some_and(|m| !m.scratch) {
            continue;
        }
        let e = &engine[name];
        let mut sp = Space {
            name: name.into(),
            path: s(e, "path").unwrap_or_else(|| path.into()),
            floor: u(e, "floor_bytes").unwrap_or(floor),
            warn: u(e, "warn_bytes").unwrap_or(warn),
            ..Default::default()
        };
        let df = inv.disk.filesystems.iter().find(|f| f.mount == path);
        if let Some(f) = df {
            sp.source = "inventory".into();
            sp.mounted = f.mounted;
            if f.mounted != Some(false) {
                sp.free = Some(f.avail);
                sp.size = Some(f.total);
            }
        } else if e.is_object() {
            sp.source = "engine".into();
            sp.mounted = b(e, "mounted")
                .or_else(|| (s(e, "level").as_deref() == Some("unmounted")).then_some(false));
            sp.free = u(e, "free_bytes");
            sp.size = u(e, "total_bytes");
            if s(e, "level").as_deref() == Some("unreadable") {
                sp.error = Some(s(e, "error").unwrap_or_else(|| "unreadable".into()));
            }
        } else {
            // Neither read it: the inventory reports its own df error.
            continue;
        }
        // A disk that a person connected goes by the name they know.
        if name == "store" && sp.mounted == Some(false) {
            sp.label = Some(reconnect::label(Path::new(&sp.path)));
        }
        out.push(sp);
    }
    out
}

/// The working store on a share, on another disk or beside other data. It has the engine's
/// thresholds: what backups leave free there, and as much again as on the backup disk to warn.
fn moved_store(store: &StoreSpace) -> Space {
    let read = store.error.is_none();
    Space {
        name: "store".into(),
        path: store.path.clone(),
        label: Some(store.label.clone()),
        free: read.then_some(store.avail),
        size: read.then_some(store.total),
        floor: store.reserve,
        warn: store.reserve + (DISKS[0].3 - DISKS[0].2),
        mounted: Some(read),
        source: "inventory".into(),
        error: store.error.clone(),
    }
}

fn gb(b: u64) -> String {
    format!("{:.1} GB", b as f64 / 1e9)
}

fn age(t: i64, since: i64) -> String {
    let h = (t - since).max(0) / 3600;
    if h >= 48 {
        format!("{} days", h / 24)
    } else {
        format!("{h} hours")
    }
}

fn list(names: &[String]) -> String {
    names
        .iter()
        .take(10)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ")
}

fn alert(level: &str, title: String, detail: String, time: Option<i64>, key: String) -> Alert {
    Alert {
        level: level.into(),
        title,
        detail,
        time,
        key,
    }
}

/// The disk or share that holds the store is not there.
pub fn store_away(h: &Health) -> bool {
    (h.space.iter()).any(|sp| sp.name == "store" && sp.mounted == Some(false))
}

pub fn alerts(h: &Health, t: i64) -> Vec<Alert> {
    let mut out = Vec::new();
    for v in h.vms.iter().filter(|v| v.ok == Some(false)) {
        out.push(alert(
            "bad",
            format!("{}: engine backup failed in run {}", v.vm, v.run),
            v.error.clone().unwrap_or_default(),
            v.time,
            format!("engine-backup:{}", v.vm),
        ));
    }
    for r in h.runs.iter().filter(|r| r.failed) {
        let (title, key) = match r.scope.as_str() {
            "backup" if r.killed => (
                format!("engine run {} was killed before it finished", r.run),
                format!("engine-run:{}", r.run),
            ),
            "backup" => (
                format!("engine run {} failed", r.run),
                format!("engine-run:{}", r.run),
            ),
            "offsite-test" => (
                format!("offsite test run {} failed", r.run),
                "offsite-run:test".into(),
            ),
            "offsite-other" => (
                format!("offsite copy {} to another destination failed", r.run),
                "offsite-run:other".into(),
            ),
            _ => (
                format!("offsite copy {} failed", r.run),
                "offsite-run:copy".into(),
            ),
        };
        let detail = if r.owed.is_empty() {
            r.detail.clone()
        } else {
            format!(
                "not backed up since this run: {}; {}",
                list(&r.owed),
                r.detail
            )
        };
        out.push(alert("bad", title, detail, r.time, key));
    }
    if let Some(p) = &h.offsite_pending
        && let Some(since) = p.since
        && t - since > OFFSITE_PENDING_LIMIT_S
    {
        out.push(alert(
            "warn",
            format!("offsite: {} objects pending for {}", p.count, age(t, since)),
            "objects in the store not yet copied to B2".into(),
            Some(since),
            "offsite-pending".into(),
        ));
    }
    if let Some(g) = &h.gc {
        if let Some(e) = &g.error {
            out.push(alert(
                "bad",
                "engine GC state unreadable".into(),
                e.clone(),
                None,
                "engine-gc-failing".into(),
            ));
        } else if let Some(since) = g.failing_since {
            out.push(alert(
                "bad",
                format!("engine GC failing for {}", age(t, since)),
                g.last_error.clone().unwrap_or_default(),
                Some(since),
                "engine-gc-failing".into(),
            ));
        }
        if let Some(since) = g.deferred_since
            && t - since > GC_DEFER_LIMIT_S
        {
            out.push(alert(
                "warn",
                format!("engine GC deferred for {}", age(t, since)),
                g.deferred_reason.clone().unwrap_or_default(),
                Some(since),
                "engine-gc-deferred".into(),
            ));
        }
        if let Some(bl) = &g.blocked {
            out.push(alert(
                "bad",
                format!("engine GC blocked by snapshot {}", bl.snapshot),
                bl.error.clone(),
                bl.since,
                format!("engine-gc-blocked:{}", bl.snapshot),
            ));
        }
        if let Some(done) = g.last_finished
            && t - done > GC_STALE_LIMIT_S
        {
            out.push(alert(
                "warn",
                format!("engine GC has not finished for {}", age(t, done)),
                "it runs after every backup; the store only grows meanwhile".into(),
                Some(done),
                "engine-gc-stale".into(),
            ));
        }
    }
    for (found, what, key) in [
        (&h.quarantined, "packs in quarantine", "quarantined"),
        (&h.unreadable_packs, "packs not loaded", "unreadable-packs"),
        (&h.damaged, "snapshots damaged (chunks missing)", "damaged"),
        (
            &h.unreadable_snapshots,
            "snapshots unreadable",
            "unreadable-snapshots",
        ),
    ] {
        if let Some(names) = found
            && !names.is_empty()
        {
            out.push(alert(
                "bad",
                format!("engine store: {} {what}", names.len()),
                list(names),
                None,
                format!("engine-store:{key}"),
            ));
        }
    }
    out.extend(h.pool_alerts.iter().flatten().cloned());
    for sp in &h.space {
        if sp.name == "store" && h.pool_alerts.is_some() {
            continue;
        }
        let kind = match sp.name.as_str() {
            "store" => "store disk",
            "root" => "root disk",
            _ => "instant scratch disk",
        };
        let label = sp
            .label
            .clone()
            .unwrap_or_else(|| format!("{kind} {}", sp.path));
        let key = format!("space:{}", sp.name);
        if let (Some(false), Some(e)) = (sp.mounted, &sp.error) {
            out.push(alert(
                "bad",
                format!("{label} not available"),
                e.clone(),
                None,
                key,
            ));
        } else if sp.mounted == Some(false) {
            out.push(alert(
                "bad",
                format!("{label} not mounted"),
                match sp.name.as_str() {
                    "scratch" => "an instant VM cannot start until it is mounted".into(),
                    "store" => STORE_AWAY.into(),
                    _ => "the engine cannot write to it until it is mounted".into(),
                },
                None,
                key,
            ));
        } else if let Some(free) = sp.free {
            let (level, word, limit) = if free < sp.floor {
                ("bad", "full", sp.floor)
            } else if free < sp.warn {
                ("warn", "low", sp.warn)
            } else {
                continue;
            };
            out.push(alert(
                level,
                format!("{label} {word}: {} free, under {}", gb(free), gb(limit)),
                format!(
                    "{} of {}; the engine refuses new data below {}; read by the {}",
                    gb(free),
                    sp.size.map(gb).unwrap_or_else(|| "?".into()),
                    gb(sp.floor),
                    sp.source
                ),
                None,
                key,
            ));
        } else if let Some(e) = &sp.error {
            out.push(alert(
                "warn",
                format!("{label}: free space unreadable"),
                e.clone(),
                None,
                key,
            ));
        }
    }
    for k in &h.keeping {
        if let Some(since) = k.since
            && t - since > KEEPING_LIMIT_S
        {
            out.push(alert(
                "warn",
                format!("instant VM {} still being kept after {}", k.vm, age(t, since)),
                format!(
                    "status keeping since {} (from {}); a keep waits at most four hours for vCenter",
                    crate::timefmt::iso(since),
                    k.since_from
                ),
                Some(since),
                format!("instant-keep:{}", k.vm),
            ));
        }
    }
    for l in &h.leftovers {
        out.push(alert(
            "bad",
            format!("engine left {} after {} ({})", l.what, l.cmd, l.job),
            match &l.last_error {
                Some(e) => format!(
                    "{} failed removal(s), the last: {e}; reconcile retries at the start of every job",
                    l.attempts
                ),
                None => "not removed yet; reconcile retries at the start of every job".into(),
            },
            l.since,
            format!("engine-leftover:{}:{}", l.kind, l.what),
        ));
    }
    if let Some(r) = &h.refused
        && r.time.is_none_or(|x| t - x <= REFUSED_SHOWN_S)
    {
        out.push(alert(
            "warn",
            format!(
                "engine reconcile refused {} removal(s) its journal asked for",
                r.items.len()
            ),
            r.items.join(" / "),
            r.time,
            "engine-reconcile-refused".into(),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{load, view};
    use crate::model::Filesystem;
    use std::path::PathBuf;

    // 2026-11-16T12:00:00Z
    const T: i64 = 1_794_830_400;

    fn files() -> Files {
        load(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/samples/engine-robust"))
    }

    fn inv() -> Inventory {
        let mut i = Inventory::default();
        i.disk.filesystems = vec![
            Filesystem {
                mount: "/".into(),
                total: 100_000_000_000,
                avail: 3_000_000_000,
                mounted: Some(true),
            },
            Filesystem {
                mount: ENGINE_SCRATCH.into(),
                mounted: Some(false),
                ..Default::default()
            },
        ];
        i
    }

    fn keys(f: &Files, i: &Inventory, t: i64) -> Vec<String> {
        crate::engine::alerts(&view(f, i, "", vec![]), t)
            .into_iter()
            .map(|a| a.key)
            .collect()
    }

    fn row(v: serde_json::Value) -> Value {
        v
    }

    #[test]
    fn a_failed_vm_stays_until_a_run_covering_it_succeeds() {
        let mut f = files();
        let al = alerts(&build(&f, &inv()), T);
        let z = al.iter().find(|a| a.key == "engine-backup:zabbix").unwrap();
        assert_eq!(
            z.title,
            "zabbix: engine backup failed in run 20261114-070000"
        );
        assert!(z.detail.contains("the VM is busy"));
        // The later one-VM console run of vault left zabbix's failure standing.
        assert!(!al.iter().any(|a| a.key == "engine-backup:vault"));
        // A later run that backed zabbix up clears it.
        f.lines
            .get_mut("runs.jsonl")
            .unwrap()
            .push(row(serde_json::json!(
                {"run": "20261116-110000", "ok": true, "vms": [{"vm": "zabbix", "ok": true}]}
            )));
        let al = alerts(&build(&f, &inv()), T);
        assert!(!al.iter().any(|a| a.key == "engine-backup:zabbix"));
    }

    #[test]
    fn a_run_failure_needs_a_covering_success_to_clear() {
        let mut f = files();
        let al = alerts(&build(&f, &inv()), T);
        let r = al
            .iter()
            .find(|a| a.key == "engine-run:20261114-070000")
            .unwrap();
        assert_eq!(
            r.detail,
            "not backed up since this run: CertManager, Netbox, zabbix; retention: delete 20261101-070000_Netbox: permission denied"
        );
        // A later success over fewer VMs does not clear it; one over all of them does.
        let rows = f.lines.get_mut("runs.jsonl").unwrap();
        rows.push(row(
            serde_json::json!({"run": "20261116-080000", "ok": true,
            "vms": [{"vm": "Netbox", "ok": true}, {"vm": "zabbix", "ok": true}]}),
        ));
        assert!(
            alerts(&build(&f, &inv()), T)
                .iter()
                .any(|a| a.key == "engine-run:20261114-070000")
        );
        f.lines.get_mut("runs.jsonl").unwrap().push(row(serde_json::json!({"run": "20261116-090000", "ok": true,
            "vms": [{"vm": "CertManager", "ok": true}, {"vm": "Netbox", "ok": true}, {"vm": "zabbix", "ok": true}]})));
        assert!(
            !alerts(&build(&f, &inv()), T)
                .iter()
                .any(|a| a.key.starts_with("engine-run:"))
        );
    }

    #[test]
    fn offsite_runs_alert_per_scope() {
        let f = files();
        let al = alerts(&build(&f, &inv()), T);
        let c = al.iter().find(|a| a.key == "offsite-run:copy").unwrap();
        assert_eq!(c.title, "offsite copy 20261116-030000 failed");
        assert!(c.detail.contains("HTTP 503"));
        // The test subset's newer success does not clear the copy's failure.
        assert!(!al.iter().any(|a| a.key == "offsite-run:test"));
        // Nor does a newer success to another bucket with the same prefix, or one whose row
        // predates recorded destinations: production is the recorded destination.
        for later in [
            serde_json::json!({"bucket": "vmimages", "prefix": "airgap-store/", "production": false}),
            serde_json::json!({"prefix": "airgap-store/"}),
        ] {
            let mut f = files();
            let mut row = serde_json::json!({"kind": "offsite", "run": "20261116-050000",
                "started": "2026-11-16T05:00:00Z", "finished": "2026-11-16T05:30:00Z",
                "ok": true, "test_subset": false, "errors": []});
            row.as_object_mut()
                .unwrap()
                .extend(later.as_object().unwrap().clone());
            f.lines.get_mut("runs.jsonl").unwrap().push(row);
            let al = alerts(&build(&f, &inv()), T);
            let c = al.iter().find(|a| a.key == "offsite-run:copy").unwrap();
            assert_eq!(c.title, "offsite copy 20261116-030000 failed", "{later}");
        }
        // Rows from before runs recorded their destination raise nothing: a failure that a
        // later run resolved does not come back after the upgrade.
        let mut f = files();
        f.json.get_mut("offsite.json").unwrap()["last_run"] = serde_json::json!({});
        let rows = f.lines.get_mut("runs.jsonl").unwrap();
        rows.retain(|r| r["kind"].as_str() != Some("offsite"));
        for (run, ok) in [("20261116-050000", false), ("20261116-060000", true)] {
            rows.push(serde_json::json!({"kind": "offsite", "run": run,
                "started": format!("2026-11-16T{}:00:00Z", &run[9..11]), "ok": ok, "errors": []}));
        }
        let al = alerts(&build(&f, &inv()), T);
        assert!(
            !al.iter().any(|a| a.key.starts_with("offsite-run:")),
            "{al:?}"
        );
    }

    #[test]
    fn offsite_pending_over_two_days() {
        let mut f = files();
        let al = alerts(&build(&f, &inv()), T);
        let p = al.iter().find(|a| a.key == "offsite-pending").unwrap();
        assert_eq!(p.title, "offsite: 4 objects pending for 2 days");
        // Without pending_since the age is unknown: no age is guessed from another field.
        let o = f.json.get_mut("offsite.json").unwrap();
        o.as_object_mut().unwrap().remove("pending_since");
        assert!(
            !alerts(&build(&f, &inv()), T + 30 * DAY)
                .iter()
                .any(|a| a.key == "offsite-pending")
        );
    }

    #[test]
    fn a_killed_run_stays_until_a_covering_success() {
        let mut f = files();
        let rows = f.lines.get_mut("runs.jsonl").unwrap();
        // The fixture's own retention failure is settled first: a debt dates from its first run.
        rows.push(row(serde_json::json!({"run": "20261115-180000", "ok": true,
            "vms": [{"vm": "CertManager", "ok": true}, {"vm": "Netbox", "ok": true}, {"vm": "zabbix", "ok": true}]})));
        rows.push(row(serde_json::json!({"run": "20261116-070000", "ok": false, "ended": "killed",
            "error": "the run died before it finished (killed at its time limit, crashed, or the VM restarted); reconcile recorded it",
            "vms": [{"vm": "Netbox", "ok": true}], "cleanup": {"removed": [], "errors": [], "leftovers": []}})));
        let al = alerts(&build(&f, &inv()), T);
        let k = al
            .iter()
            .find(|a| a.key == "engine-run:20261116-070000")
            .unwrap();
        assert_eq!(
            k.title,
            "engine run 20261116-070000 was killed before it finished"
        );
        assert!(k.detail.contains("reconcile recorded it"));
        assert!(!al.iter().any(|a| a.key == "engine-run:20261114-070000"));
        f.lines.get_mut("runs.jsonl").unwrap().push(row(
            serde_json::json!({"run": "20261116-110000", "ok": true,
            "vms": [{"vm": "Netbox", "ok": true}]}),
        ));
        assert!(
            !alerts(&build(&f, &inv()), T)
                .iter()
                .any(|a| a.key.starts_with("engine-run:"))
        );
    }

    /// A killed or failed run names the VMs it was asked for (`requested`), not only those it
    /// finished: a later one-VM success must not clear it while the others stay unbacked.
    #[test]
    fn a_killed_run_needs_a_success_over_every_vm_it_was_asked_for() {
        let mut f = files();
        let rows = f.lines.get_mut("runs.jsonl").unwrap();
        rows.push(row(serde_json::json!({"run": "20261115-180000", "ok": true,
            "vms": [{"vm": "CertManager", "ok": true}, {"vm": "Netbox", "ok": true}, {"vm": "zabbix", "ok": true}]})));
        rows.push(row(serde_json::json!({"run": "20261116-070000", "ok": false, "ended": "killed",
            "error": "the run died before it finished (killed at its time limit, crashed, or the VM restarted); reconcile recorded it",
            "requested": ["CertManager", "Netbox", "zabbix"],
            "vms": [{"vm": "Netbox", "ok": true}], "cleanup": {"removed": [], "errors": [], "leftovers": []}})));
        rows.push(row(
            serde_json::json!({"run": "20261116-110000", "ok": true,
            "requested": ["Netbox"], "vms": [{"vm": "Netbox", "ok": true}]}),
        ));
        assert!(
            alerts(&build(&f, &inv()), T)
                .iter()
                .any(|a| a.key == "engine-run:20261116-070000"),
            "CertManager and zabbix were never backed up by a later run"
        );
        f.lines.get_mut("runs.jsonl").unwrap().push(row(serde_json::json!({"run": "20261116-120000", "ok": true,
            "requested": ["CertManager", "Netbox", "zabbix"],
            "vms": [{"vm": "CertManager", "ok": true}, {"vm": "Netbox", "ok": true}, {"vm": "zabbix", "ok": true}]})));
        assert!(
            !alerts(&build(&f, &inv()), T)
                .iter()
                .any(|a| a.key.starts_with("engine-run:"))
        );
    }

    /// Every engine-derived alert maps to exactly the state files it is derived from, so the
    /// alert mail can hold it while one of them is unreadable. The fixture is pushed until every
    /// kind of alert is raised at least once.
    #[test]
    fn every_engine_alert_maps_to_its_state_file() {
        let mut f = files();
        let bk = f.json.get_mut("backups.json").unwrap();
        bk["health"]["gc"]["failing_since"] = serde_json::json!("2026-11-16T07:30:00Z");
        bk["health"]["gc"]["last_error"] = serde_json::json!("x");
        bk["health"]["gc"]["blocked"] =
            serde_json::json!({"snapshot": "20261110-070000_vm", "error": "x"});
        bk["health"]["unreadable_snapshots"] =
            serde_json::json!([{"snapshot": "20261110-070000_vm", "error": "x"}]);
        bk["health"]["unreadable_packs"] = serde_json::json!([{"name": "ab", "error": "x"}]);
        f.json.get_mut("bootchecks.json").unwrap()["latest"]["zabbix"]["result"] =
            serde_json::json!("fail");
        f.json.insert(
            "workers.json".into(),
            serde_json::json!({"schema": 1, "backends": [{"id": "gpu1", "kind": "gpu", "host": "h",
                "self_test": {"ok": false, "detail": "x", "time": "2026-11-16T07:00:00Z"}}]}),
        );
        let mut i = inv();
        i.disk.filesystems.clear();
        let keys = keys(&f, &i, T);
        let want: &[(&str, &[&str])] = &[
            ("engine-backup:", &["runs.jsonl"]),
            ("engine-run:", &["runs.jsonl", "backups.json"]),
            ("engine-reconcile-refused", &["runs.jsonl"]),
            ("offsite-run:", &["runs.jsonl", "offsite.json"]),
            ("offsite-pending", &["offsite.json"]),
            ("engine-gc-failing", &["backups.json"]),
            ("engine-gc-blocked:", &["backups.json"]),
            ("engine-gc-", &["backups.json"]),
            ("engine-store:unreadable-", &["backups.json"]),
            ("engine-store:", &["backups.json"]),
            ("engine-leftover:", &["backups.json"]),
            ("space:", &["backups.json"]),
            ("instant-keep:", &["instant.json"]),
            ("bootcheck:", &["bootchecks.json"]),
            ("proxy:", &["proxies.json"]),
            ("backend:", &["workers.json"]),
        ];
        let mut failed = Vec::new();
        for k in keys.iter().filter(|k| !k.starts_with("engine-file:")) {
            match want.iter().find(|(p, _)| k.starts_with(p)) {
                Some((_, files)) if crate::engine::alert_sources(k) == *files => {}
                Some((_, files)) => failed.push(format!(
                    "{k} maps to {:?}, not {files:?}",
                    crate::engine::alert_sources(k)
                )),
                None => failed.push(format!("{k} has no expected source in this test")),
            }
        }
        for p in [
            "backend:",
            "bootcheck:",
            "engine-gc-failing",
            "engine-gc-blocked:",
            "offsite-run:",
            "engine-store:unreadable-",
            "engine-backup:",
            "engine-run:",
            "engine-leftover:",
            "space:",
            "proxy:",
        ] {
            if !keys.iter().any(|k| k.starts_with(p)) {
                failed.push(format!("the fixture raised no {p} alert"));
            }
        }
        assert!(failed.is_empty(), "{failed:#?}\n{keys:?}");
    }

    /// A VM a failed or killed run asked for is owed from that run until a later success backs it
    /// up. A later, smaller failure adds what it owes and never replaces what is owed already.
    #[test]
    fn owed_vms_accumulate_and_a_later_smaller_failure_never_replaces_them() {
        let mut f = files();
        let rows = f.lines.get_mut("runs.jsonl").unwrap();
        // Settle the fixture's own failures first.
        rows.push(row(serde_json::json!({"run": "20261115-180000", "ok": true,
            "vms": [{"vm": "CertManager", "ok": true}, {"vm": "Netbox", "ok": true}, {"vm": "zabbix", "ok": true}]})));
        rows.push(row(serde_json::json!({"run": "20261116-070000", "ok": false, "ended": "killed",
            "error": "the run died before it finished", "requested": ["CertManager", "Netbox", "zabbix"],
            "vms": [{"vm": "Netbox", "ok": true}]})));
        rows.push(row(
            serde_json::json!({"run": "20261116-100000", "ok": false,
            "error": "vCenter unreachable", "requested": ["vault"], "vms": []}),
        ));
        rows.push(row(
            serde_json::json!({"run": "20261116-110000", "ok": true,
            "requested": ["Netbox"], "vms": [{"vm": "Netbox", "ok": true}]}),
        ));
        let al = alerts(&build(&f, &inv()), T);
        let runs: Vec<&Alert> = al
            .iter()
            .filter(|a| a.key.starts_with("engine-run:"))
            .collect();
        let killed = runs.iter().find(|a| a.key == "engine-run:20261116-070000");
        let mut failed = Vec::new();
        match killed {
            Some(a)
                if a.detail.contains("CertManager")
                    && a.detail.contains("zabbix")
                    && !a.detail.contains("Netbox") => {}
            other => failed.push(format!("the killed run's owed VMs: {other:?}")),
        }
        match runs.iter().find(|a| a.key == "engine-run:20261116-100000") {
            Some(a) if a.detail.contains("vault") => {}
            other => failed.push(format!("the later failure's owed VM: {other:?}")),
        }
        assert!(failed.is_empty(), "{failed:#?}\n{runs:?}");
        f.lines.get_mut("runs.jsonl").unwrap().push(row(serde_json::json!({"run": "20261116-120000",
            "ok": true, "vms": [{"vm": "CertManager", "ok": true}, {"vm": "zabbix", "ok": true}, {"vm": "vault", "ok": true}]})));
        let al = alerts(&build(&f, &inv()), T);
        assert!(
            !al.iter().any(|a| a.key.starts_with("engine-run:")),
            "{al:?}"
        );
    }

    /// A VM no longer configured (removed from DEFAULT_VMS, renamed, decommissioned) stops being
    /// owed, so a killed run's alert can clear; the page says so in a line.
    #[test]
    fn a_vm_no_longer_configured_stops_being_owed_and_the_page_says_so() {
        let mut f = files();
        let rows = f.lines.get_mut("runs.jsonl").unwrap();
        rows.push(row(serde_json::json!({"run": "20261115-180000", "ok": true,
            "vms": [{"vm": "CertManager", "ok": true}, {"vm": "Netbox", "ok": true}, {"vm": "zabbix", "ok": true}]})));
        rows.push(row(serde_json::json!({"run": "20261116-070000", "ok": false, "ended": "killed",
            "error": "the run died before it finished", "requested": ["Netbox", "oldvm"], "vms": []})));
        rows.push(row(
            serde_json::json!({"run": "20261116-110000", "ok": true,
            "vms": [{"vm": "Netbox", "ok": true}]}),
        ));
        f.json.get_mut("backups.json").unwrap()["configured_vms"] =
            serde_json::json!(["CertManager", "Netbox", "zabbix", "vault"]);
        let h = build(&f, &inv());
        let al = alerts(&h, T);
        assert!(
            !al.iter().any(|a| a.key.starts_with("engine-run:")),
            "{al:?}"
        );
        let page = serde_json::to_value(&h).unwrap();
        assert_eq!(page["not_owed"][0]["vm"], "oldvm", "{}", page["not_owed"]);
        assert_eq!(page["not_owed"][0]["run"], "20261116-070000");
        // Without the configured list nothing is dropped: unknown is not unconfigured.
        f.json
            .get_mut("backups.json")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("configured_vms");
        let al = alerts(&build(&f, &inv()), T);
        assert!(
            al.iter().any(|a| a.key == "engine-run:20261116-070000"),
            "{al:?}"
        );
    }

    /// A manifest that blocks GC is its own alert, standing until a GC runs unblocked.
    #[test]
    fn a_gc_blocked_by_a_manifest_alerts_until_it_runs_unblocked() {
        let mut f = files();
        f.json.get_mut("backups.json").unwrap()["health"]["gc"]["blocked"] =
            serde_json::json!({"snapshot": "20261110-070000_vm", "error": "sealed blob too short"});
        let al = alerts(&build(&f, &inv()), T);
        let b = al
            .iter()
            .find(|a| a.key == "engine-gc-blocked:20261110-070000_vm");
        assert!(
            b.is_some_and(|b| b.level == "bad" && b.detail.contains("sealed blob too short")),
            "{al:?}"
        );
        f.json.get_mut("backups.json").unwrap()["health"]["gc"]["blocked"] = Value::Null;
        let al = alerts(&build(&f, &inv()), T);
        assert!(!al.iter().any(|a| a.key.starts_with("engine-gc-blocked")));
    }

    #[test]
    fn gc_deferred_stale_and_failing_from_the_health_block() {
        let mut f = files();
        let al = alerts(&build(&f, &inv()), T);
        let g = al.iter().find(|a| a.key == "engine-gc-deferred").unwrap();
        assert_eq!(g.title, "engine GC deferred for 2 days");
        assert!(g.detail.contains("20261113-070000_Netbox"));
        let st = al.iter().find(|a| a.key == "engine-gc-stale").unwrap();
        assert_eq!(st.title, "engine GC has not finished for 3 days");
        assert!(!al.iter().any(|a| a.key == "engine-gc-failing"));
        // A GC that finishes clears both: gc.json's times are cleared and backups.json rewritten.
        let gc = &mut f.json.get_mut("backups.json").unwrap()["health"]["gc"];
        gc["deferred_since"] = Value::Null;
        gc["last_finished"] = serde_json::json!("2026-11-16T11:00:00Z");
        let al = alerts(&build(&f, &inv()), T);
        assert!(!al.iter().any(|a| a.key.starts_with("engine-gc")), "{al:?}");
        // A GC that stops is failing until one finishes.
        let gc = &mut f.json.get_mut("backups.json").unwrap()["health"]["gc"];
        gc["failing_since"] = serde_json::json!("2026-11-16T07:30:00Z");
        gc["last_error"] = serde_json::json!("gc stopped: snapshot y is unreadable");
        let al = alerts(&build(&f, &inv()), T);
        let x = al.iter().find(|a| a.key == "engine-gc-failing").unwrap();
        assert_eq!(x.title, "engine GC failing for 4 hours");
        assert_eq!(x.detail, "gc stopped: snapshot y is unreadable");
        // gc.json unreadable is the same alert.
        f.json.get_mut("backups.json").unwrap()["health"]["gc"] =
            serde_json::json!({"error": "state file gc.json is unreadable"});
        let al = alerts(&build(&f, &inv()), T);
        assert_eq!(
            al.iter()
                .find(|a| a.key == "engine-gc-failing")
                .unwrap()
                .title,
            "engine GC state unreadable"
        );
    }

    #[test]
    fn latest_gc_evidence_survives_legacy_state_and_yields_to_a_new_hold() {
        let mut f = files();
        let set_gc =
            |f: &mut Files, gc| f.json.get_mut("backups.json").unwrap()["health"]["gc"] = gc;
        let current = |f: &Files| build(f, &inv()).gc.unwrap().summary.unwrap();
        let finished = "2026-11-16T11:00:00Z";
        set_gc(&mut f, serde_json::json!({"last_finished": finished}));
        assert!(current(&f).starts_with("GC last finished at"));

        let report = serde_json::json!({
            "last_finished": finished,
            "last": {
                "gc": {"bytes_freed": 0, "packs_deleted": 0},
                "rollup": {"obsolete_points": 0, "shared_chunks_kept": 42, "authenticated_pack_indexes": 3}
            }
        });
        set_gc(&mut f, report.clone());
        assert_eq!(
            current(&f),
            "GC ran. 0 bytes freed, 0 packs deleted, 0 obsolete recovery points, 42 shared chunks kept, 3 pack indexes authenticated."
        );

        let mut warnings = report.clone();
        warnings["last"]["gc"]["errors"] = serde_json::json!(["read failed"]);
        set_gc(&mut f, warnings);
        assert!(current(&f).ends_with("See the log for reported issues."));
        let mut held = report;
        held["deferred_reason"] = serde_json::json!("could not acquire cleanup lock");
        set_gc(&mut f, held.clone());
        assert_eq!(current(&f), "GC deferred. could not acquire cleanup lock");

        held["deferred_reason"] = Value::Null;
        held["blocked"] = serde_json::json!({"snapshot": "vm", "error": "required chunk missing"});
        set_gc(&mut f, held);
        assert_eq!(
            current(&f),
            "GC blocked by snapshot vm. required chunk missing"
        );
    }

    #[test]
    fn quarantined_packs_and_damaged_snapshots() {
        let mut f = files();
        let al = alerts(&build(&f, &inv()), T);
        let q = al
            .iter()
            .find(|a| a.key == "engine-store:quarantined")
            .unwrap();
        assert_eq!(q.title, "engine store: 1 packs in quarantine");
        assert_eq!(q.detail, "ef56");
        let d = al.iter().find(|a| a.key == "engine-store:damaged").unwrap();
        assert_eq!(
            d.title,
            "engine store: 2 snapshots damaged (chunks missing)"
        );
        assert_eq!(d.detail, "20261113-070000_Netbox, 20261113-070000_zabbix");
        // Empty lists are no alert; once the engine lists them they are.
        assert!(!al.iter().any(|a| a.key == "engine-store:unreadable-packs"));
        let h = &mut f.json.get_mut("backups.json").unwrap()["health"];
        h["unreadable_packs"] = serde_json::json!([{"name": "aa11", "path": "/x/aa11.pack", "error": "EIO", "damaged": false}]);
        h["unreadable_snapshots"] = serde_json::json!([{"snapshot": "20261110-070000_vault", "error": "manifest does not authenticate"}]);
        h["quarantined_packs"] = serde_json::json!([]);
        let al = alerts(&build(&f, &inv()), T);
        assert!(al.iter().any(|a| a.key == "engine-store:unreadable-packs"));
        let u = al
            .iter()
            .find(|a| a.key == "engine-store:unreadable-snapshots")
            .unwrap();
        assert_eq!(u.detail, "20261110-070000_vault");
        assert!(
            !al.iter().any(|a| a.key == "engine-store:quarantined"),
            "cleared once the quarantine is empty"
        );
    }

    #[test]
    fn free_space_against_the_engine_thresholds() {
        let mut f = files();
        let al = alerts(&build(&f, &inv()), T);
        // The inventory has no store reading: the engine's (20 GB, low below 30).
        let s = al.iter().find(|a| a.key == "space:store").unwrap();
        assert_eq!(s.level, "warn");
        assert_eq!(
            s.title,
            "store disk /var/backups/vmimages low: 20.0 GB free, under 30.0 GB"
        );
        // The inventory's root (3 GB) is over the engine's 2 GB.
        assert!(!al.iter().any(|a| a.key == "space:root"));
        let x = al.iter().find(|a| a.key == "space:scratch").unwrap();
        assert_eq!(
            x.title,
            "instant scratch disk /srv/airgap-scratch not mounted"
        );
        // It is missed only where it was set up. The other two disks every server has.
        let mut chosen = inv();
        for (scratch, missed) in [(false, false), (true, true)] {
            chosen.monitored = Some(crate::model::Monitored {
                scratch,
                ..Default::default()
            });
            let al = alerts(&build(&f, &chosen), T);
            assert_eq!(al.iter().any(|a| a.key == "space:scratch"), missed);
            assert!(al.iter().any(|a| a.key == "space:store"));
        }
        // The console's own df is fresher than backups.json: space freed clears the alert now.
        let mut i = inv();
        i.disk.filesystems.push(Filesystem {
            mount: BACKUP_DISK.into(),
            total: 300_000_000_000,
            avail: 90_000_000_000,
            mounted: Some(true),
        });
        i.disk.filesystems[0].avail = 400_000_000;
        let al = alerts(&build(&f, &i), T);
        assert!(!al.iter().any(|a| a.key == "space:store"));
        let r = al.iter().find(|a| a.key == "space:root").unwrap();
        assert_eq!(
            (r.level.as_str(), r.title.as_str()),
            ("bad", "root disk / full: 0.4 GB free, under 0.5 GB")
        );
        // With neither reading, no verdict; with the engine's unreadable one, a warning.
        let h = &mut f.json.get_mut("backups.json").unwrap()["health"]["space"];
        h["store"] = serde_json::json!({"label": "store disk", "path": "/var/backups/vmimages", "level": "unreadable", "error": "statvfs: EIO", "floor_bytes": 15_000_000_000u64, "warn_bytes": 30_000_000_000u64});
        let al = alerts(&build(&f, &inv()), T);
        let u = al.iter().find(|a| a.key == "space:store").unwrap();
        assert_eq!(u.detail, "statvfs: EIO");
        f.json.get_mut("backups.json").unwrap()["health"]
            .as_object_mut()
            .unwrap()
            .remove("space");
        let al = alerts(&build(&f, &inv()), T);
        assert!(
            !al.iter().any(|a| a.key == "space:store"),
            "no reading, no verdict"
        );
    }

    #[test]
    fn a_lost_store_disk_says_what_to_do() {
        let mut f = files();
        assert!(!store_away(&build(&f, &inv())));
        let h = &mut f.json.get_mut("backups.json").unwrap()["health"]["space"];
        h["store"] = serde_json::json!({"path": "/var/backups/vmimages", "mounted": false});
        let h = build(&f, &inv());
        assert!(store_away(&h));
        let al = alerts(&h, T);
        let lost = al.iter().find(|a| a.key == "space:store").unwrap();
        assert_eq!(lost.level, "bad");
        assert!(lost.title.ends_with("/var/backups/vmimages not mounted"));
        assert!(lost.detail.contains("open Back up"), "{}", lost.detail);
    }

    fn on_the_nas(avail: u64) -> StoreSpace {
        StoreSpace {
            path: "/srv/airgap-destinations/dst-0a1b2c3d/airgap-store/one".into(),
            label: "backup storage Office NAS".into(),
            total: 500 * GB,
            avail,
            reserve: 15 * GB,
            error: None,
        }
    }

    #[test]
    fn a_working_store_on_a_share_warns_with_the_share_s_name() {
        let f = files();
        let mut i = inv();
        // The old backup disk has room, and the engine's last reading is of that disk.
        i.disk.filesystems.push(Filesystem {
            mount: BACKUP_DISK.into(),
            total: 300 * GB,
            avail: 200 * GB,
            mounted: Some(true),
        });
        let mut found = |store| {
            i.disk.store = Some(store);
            let mut al = alerts(&build(&f, &i), T);
            al.retain(|a| a.key == "space:store");
            assert!(al.len() < 2);
            al.pop().map(|a| (a.level, a.title, a.detail))
        };
        assert_eq!(found(on_the_nas(30 * GB)), None);
        let (level, title, detail) = found(on_the_nas(20 * GB)).unwrap();
        assert_eq!(
            (level.as_str(), title.as_str()),
            (
                "warn",
                "backup storage Office NAS low: 20.0 GB free, under 30.0 GB"
            )
        );
        assert!(detail.contains("refuses new data below 15.0 GB"));
        let (level, title, _) = found(on_the_nas(14 * GB)).unwrap();
        assert_eq!(
            (level.as_str(), title.as_str()),
            (
                "bad",
                "backup storage Office NAS full: 14.0 GB free, under 15.0 GB"
            )
        );
        // A store beside other data leaves more free, so the warning comes earlier.
        let shared = StoreSpace {
            reserve: 40 * GB,
            ..on_the_nas(50 * GB)
        };
        assert!(found(shared).unwrap().1.ends_with("under 55.0 GB"));
        let shared = StoreSpace {
            reserve: 40 * GB,
            ..on_the_nas(35 * GB)
        };
        assert!(found(shared).unwrap().1.ends_with("under 40.0 GB"));
    }

    #[test]
    fn a_share_that_is_away_is_not_a_full_one() {
        let why = "Office NAS is not connected: nas does not answer.";
        let mut i = inv();
        i.disk.store = Some(StoreSpace {
            error: Some(why.into()),
            ..Default::default()
        });
        i.disk.store.as_mut().unwrap().label = "backup storage Office NAS".into();
        let al = alerts(&build(&files(), &i), T);
        let a = al.iter().find(|a| a.key == "space:store").unwrap();
        assert_eq!(
            (a.level.as_str(), a.title.as_str(), a.detail.as_str()),
            ("bad", "backup storage Office NAS not available", why)
        );
    }

    #[test]
    fn a_healthy_secondary_accepts_packs_when_primary_metadata_space_is_low() {
        let report = pooled_capacity();
        let mut inventory = inv();
        inventory.disk.filesystems.push(Filesystem {
            mount: BACKUP_DISK.into(),
            total: 300 * GB,
            avail: GB,
            mounted: Some(true),
        });
        let mut engine = view(&files(), &inventory, "", vec![]);
        engine.health.apply_capacity(Ok(&report));
        let store = engine
            .health
            .space
            .iter()
            .find(|sp| sp.name == "store")
            .unwrap();
        assert_eq!(store.free, Some(12 * GB));
        assert_eq!(store.path, "/pool/airgap-store");
        assert_eq!(store.source, "capacity");
        let al = crate::engine::alerts(&engine, T);
        assert!(
            !al.iter()
                .any(|a| ["space:store", "space:repository-pool"].contains(&a.key.as_str()))
        );
        let metadata = al
            .iter()
            .find(|a| a.key == "space:working-primary")
            .unwrap();
        assert_eq!(metadata.level, "warn");
        assert!(metadata.detail.starts_with("The working primary holds"));
        inventory.disk.store = Some(on_the_nas(GB));
        let mut named = build(&files(), &inventory);
        named.apply_capacity(Ok(&report));
        assert!(alerts(&named, T).iter().any(|a| {
            a.key == "space:working-primary"
                && a.detail.starts_with("The backup storage Office NAS holds")
        }));
        assert!(metadata.title.contains("repository metadata"));
        assert!(!metadata.detail.contains("refuses"));
    }

    #[test]
    fn a_pool_needs_one_pack_on_an_enabled_member_and_every_enrolled_member_online() {
        let baseline = pooled_capacity();
        for (path, value, detail) in [
            (
                "/capacity/volumes/1/role",
                serde_json::json!("paused"),
                "No enabled volume",
            ),
            (
                "/capacity/volumes/1/usable_bytes",
                serde_json::json!(GB - 1),
                "No enabled volume",
            ),
            (
                "/capacity/volumes/1/available",
                serde_json::json!(false),
                "Every enrolled",
            ),
            (
                "/capacity/volumes/2/available",
                serde_json::json!(false),
                "Every enrolled",
            ),
            (
                "/capacity/volumes/1/free_bytes",
                Value::Null,
                "free space is unavailable",
            ),
            (
                "/capacity/revision",
                serde_json::json!("incomplete"),
                "revision is unavailable",
            ),
            (
                "/capacity/error",
                serde_json::json!("Missing volume: wrong repository generation"),
                "wrong repository generation",
            ),
            (
                "/capacity/pack_bytes",
                Value::Null,
                "pack size is unavailable",
            ),
        ] {
            let mut report = baseline.clone();
            *report.pointer_mut(path).unwrap() = value;
            let mut health = build(&files(), &inv());
            health.apply_capacity(Ok(&report));
            let al = alerts(&health, T);
            let pool = al
                .iter()
                .find(|a| a.key == "space:repository-pool")
                .unwrap();
            assert_eq!(pool.level, "bad", "{path}");
            assert!(pool.detail.contains(detail), "{path}: {}", pool.detail);
            assert!(!al.iter().any(|a| a.key == "space:store"), "{path}");
        }
    }

    #[test]
    fn a_single_volume_report_keeps_legacy_thresholds() {
        let mut report = pooled_capacity();
        report["capacity"]["volumes"]
            .as_array_mut()
            .unwrap()
            .drain(1..3);
        let mut inventory = inv();
        inventory.disk.filesystems.push(Filesystem {
            mount: BACKUP_DISK.into(),
            total: 300 * GB,
            avail: GB,
            mounted: Some(true),
        });
        let mut health = build(&files(), &inventory);
        health.apply_capacity(Ok(&report));
        let al = alerts(&health, T);
        let store = al.iter().find(|a| a.key == "space:store").unwrap();
        assert_eq!(store.level, "bad");
        assert!(!al.iter().any(|a| a.key == "space:repository-pool"));
    }

    fn pooled_capacity() -> Value {
        let working = "d".repeat(64);
        serde_json::json!({
            "current": working,
            "targets": [{"id": working, "path": "/pool/airgap-store"}],
            "capacity": {
                "revision": "a".repeat(64), "pack_bytes": GB, "error": null, "usable_bytes": GB,
                "volumes": [
                    {"id": working, "role": "primary", "available": true, "free_bytes": 12 * GB,
                        "total_bytes": 100 * GB, "reserve_bytes": 15 * GB, "usable_bytes": 0},
                    {"id": "b".repeat(64), "role": "active", "available": true, "free_bytes": 17 * GB,
                        "total_bytes": 100 * GB, "reserve_bytes": 16 * GB, "usable_bytes": GB},
                    {"id": "c".repeat(64), "role": "paused", "available": true, "free_bytes": 70 * GB,
                        "total_bytes": 100 * GB, "reserve_bytes": 16 * GB, "usable_bytes": 0},
                    {"id": "e".repeat(64), "role": "candidate", "available": true, "free_bytes": 70 * GB,
                        "total_bytes": 100 * GB, "reserve_bytes": 16 * GB, "usable_bytes": 0}
                ],
            }
        })
    }

    #[test]
    fn an_instant_vm_kept_for_over_six_hours() {
        let al = alerts(&build(&files(), &inv()), T);
        let k = al
            .iter()
            .find(|a| a.key == "instant-keep:CertManager")
            .unwrap();
        assert_eq!(
            k.title,
            "instant VM CertManager still being kept after 8 hours"
        );
        // Netbox has no keeping_since: the file's updated (2 hours ago) bounds it, not its start.
        assert!(!al.iter().any(|a| a.key == "instant-keep:Netbox"));
        assert!(
            !al.iter().any(|a| a.key == "instant-keep:zabbix"),
            "running is not keeping"
        );
    }

    #[test]
    fn leftovers_alert_until_reconcile_removes_them() {
        let mut f = files();
        let al = alerts(&build(&f, &inv()), T);
        let l: Vec<&Alert> = al
            .iter()
            .filter(|a| a.key.starts_with("engine-leftover:"))
            .collect();
        assert_eq!(l.len(), 1, "{al:?}");
        assert_eq!(
            l[0].key,
            "engine-leftover:proxy-disk:[ds1] vault/vault.vmdk attached to airgap-proxy-192.0.2.12"
        );
        assert_eq!(
            l[0].title,
            "engine left [ds1] vault/vault.vmdk attached to airgap-proxy-192.0.2.12 after backup (backup-20261115-120000-4242)"
        );
        assert!(
            l[0].detail
                .starts_with("2 failed removal(s), the last: [unknown] device.remove")
        );
        // The run's own cleanup errors raise nothing further: what is still out there is in
        // `leftovers`, and once reconcile removes it the alert is gone.
        f.json.get_mut("backups.json").unwrap()["leftovers"] = serde_json::json!([]);
        let al = alerts(&build(&f, &inv()), T);
        assert!(!al.iter().any(|a| a.key.starts_with("engine-leftover:")));
        assert!(!al.iter().any(|a| a.key.starts_with("engine-cleanup")));
    }

    #[test]
    fn a_refused_removal_is_shown_for_a_week() {
        let f = files();
        let al = alerts(&build(&f, &inv()), T);
        let r = al
            .iter()
            .find(|a| a.key == "engine-reconcile-refused")
            .unwrap();
        assert_eq!(
            r.title,
            "engine reconcile refused 1 removal(s) its journal asked for"
        );
        assert_eq!(
            r.detail,
            "VM Netbox: refused: VM Netbox is not something the engine makes"
        );
        assert!(
            !alerts(&build(&f, &inv()), T + 8 * DAY)
                .iter()
                .any(|a| a.key == "engine-reconcile-refused")
        );
    }

    #[test]
    fn reconcile_lines_are_not_backup_runs() {
        let f = files();
        let v = view(&f, &inv(), "", vec![]);
        assert!(v.runs.iter().all(|r| !r.run.is_empty()), "{:?}", v.runs);
        let deferred = v.runs.iter().find(|r| r.run == "20261115-120000").unwrap();
        assert!(
            deferred
                .gc
                .starts_with("GC deferred. 20261113-070000_Netbox"),
            "{}",
            deferred.gc
        );
    }

    #[test]
    fn a_proxy_broken_with_disks_left_attached() {
        let f = files();
        let al = crate::engine::alerts(&view(&f, &inv(), "", vec![]), T);
        let p = al.iter().find(|a| a.key == "proxy:192.0.2.12").unwrap();
        assert_eq!(p.level, "bad");
        assert_eq!(p.title, "proxy 192.0.2.12: broken: disks left attached");
        assert!(!al.iter().any(|a| a.key == "proxy:192.0.2.13"));
    }

    #[test]
    fn absent_robust_fields_raise_nothing_new() {
        // engine-full predates the robust fields: none of their alerts may appear from absence.
        let f = load(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/samples/engine-full"));
        let k = keys(&f, &Inventory::default(), T);
        let h = build(&f, &Inventory::default());
        assert_eq!(
            (h.gc, h.quarantined, h.damaged),
            (None, None, None),
            "absent is unknown, not zero"
        );
        for p in [
            "space:",
            "engine-store:",
            "engine-gc",
            "instant-keep:",
            "engine-leftover:",
            "engine-reconcile",
            "offsite-pending",
        ] {
            assert!(!k.iter().any(|x| x.starts_with(p)), "{p} in {k:?}");
        }
    }
}
