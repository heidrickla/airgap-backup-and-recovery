//! The page, the read API and action requests.

use super::auth::{self, user};
use super::{PAGE, Shared};
use crate::act::ActResult;
use crate::alertmail;
use crate::engine;
use crate::model::{Alert, Asset, Inventory};
use crate::parse;
use crate::paths::*;
use crate::ratio;
use crate::timefmt::{self, now};
use crate::validate::{self, Action, RUNNABLE_JOBS, Request};
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::os::unix::fs::OpenOptionsExt;

const DAY: i64 = 86_400;
/// Recovery point objectives (DESIGN.md).
pub const RPO_VM: i64 = 8 * DAY;
pub const RPO_VCENTER: i64 = 8 * DAY;
pub const RPO_MIRRORS: i64 = 2 * DAY;
pub const RPO_HA: i64 = 2 * DAY;
pub const RPO_CA: i64 = 2 * DAY;
pub(crate) const INVENTORY_STALE_S: i64 = 40 * 60;

/// Set to a reason to switch the VM deploy off on the page; None when the measured route works.
pub const DEPLOY_DISABLED: Option<&str> = None;

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error": "sign in at /auth/login"})),
    )
        .into_response()
}

pub(super) fn guard(state: &Shared, headers: &HeaderMap) -> Result<String, Box<Response>> {
    user(state, headers).ok_or_else(|| Box::new(unauthorized()))
}

/// A state-changing request must come from the page: a custom header (which a cross-site form
/// cannot send) and, when the browser names one, an Origin matching the Host.
pub(super) fn guard_write(state: &Shared, headers: &HeaderMap) -> Result<String, Box<Response>> {
    let u = guard(state, headers)?;
    if headers
        .get("x-airgap-request")
        .and_then(|v| v.to_str().ok())
        != Some("1")
    {
        return Err(Box::new(
            (
                StatusCode::FORBIDDEN,
                Json(json!({"error": "missing request header"})),
            )
                .into_response(),
        ));
    }
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        let host = headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if origin != format!("https://{host}") {
            return Err(Box::new(
                (
                    StatusCode::FORBIDDEN,
                    Json(json!({"error": "cross-origin request refused"})),
                )
                    .into_response(),
            ));
        }
    }
    Ok(u)
}

fn bad(msg: impl Into<String>) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error": msg.into()}))).into_response()
}

pub async fn page(State(state): State<Shared>, headers: HeaderMap) -> Response {
    if user(&state, &headers).is_none() {
        return Redirect::to("/auth/login").into_response();
    }
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        in_zone(PAGE, &timefmt::server_zone()),
    )
        .into_response()
}

/// The page shows every time in the zone its schedules run in, which is this server's.
fn in_zone(page: &str, zone: &str) -> String {
    page.replacen(PAGE_ZONE, &format!("data-zone=\"{zone}\""), 1)
}

/// The zone as the page file has it, for the tests that open the file itself.
const PAGE_ZONE: &str = "data-zone=\"America/Chicago\"";

fn load_inventory() -> Option<Inventory> {
    crate::inventory::current()
}

#[derive(Serialize, Default, Clone, Debug)]
pub struct UnitInfo {
    pub job: String,
    pub description: String,
    pub calendars: Vec<String>,
    pub monotonic: Vec<String>,
    pub next: Option<i64>,
    pub last_trigger: Option<i64>,
    pub timer_active: String,
    pub enabled: String,
    pub active: String,
    pub sub: String,
    #[serde(skip)]
    pub control_group: String,
    pub result: String,
    pub exit: String,
    pub started: Option<i64>,
    pub exited: Option<i64>,
}

const PROPS: &[&str] = &[
    "Id",
    "Description",
    "TimersCalendar",
    "TimersMonotonic",
    "NextElapseUSecRealtime",
    "LastTriggerUSec",
    "ActiveState",
    "SubState",
    "ControlGroup",
    "UnitFileState",
    "Result",
    "ExecMainStatus",
    "ExecMainStartTimestamp",
    "ExecMainExitTimestamp",
];

/// One row per name in `names`, each from its `<name>.timer` and `<name>.service` blocks.
pub fn units_from_show(text: &str, names: &[&str]) -> Vec<UnitInfo> {
    let blocks = parse::systemctl_show(text);
    let find = |id: &str| {
        blocks
            .iter()
            .find(|b| b.get("Id").map(String::as_str) == Some(id))
    };
    names
        .iter()
        .map(|job| {
            let t = find(&format!("{job}.timer"));
            let s = find(&format!("{job}.service"));
            let g = |m: Option<&std::collections::HashMap<String, String>>, k: &str| {
                m.and_then(|m| m.get(k)).cloned().unwrap_or_default()
            };
            UnitInfo {
                job: job.to_string(),
                description: g(s, "Description"),
                calendars: parse::calendars(&g(t, "TimersCalendar")),
                monotonic: parse::monotonic(&g(t, "TimersMonotonic")),
                next: parse::systemd_time(&g(t, "NextElapseUSecRealtime")),
                last_trigger: parse::systemd_time(&g(t, "LastTriggerUSec")),
                timer_active: g(t, "ActiveState"),
                enabled: g(t, "UnitFileState"),
                active: g(s, "ActiveState"),
                sub: g(s, "SubState"),
                control_group: g(s, "ControlGroup"),
                result: g(s, "Result"),
                exit: g(s, "ExecMainStatus"),
                started: parse::systemd_time(&g(s, "ExecMainStartTimestamp")),
                exited: parse::systemd_time(&g(s, "ExecMainExitTimestamp")),
            }
        })
        .collect()
}

/// systemctl without the credentials: the alert mail gathers the page's data inside the root
/// inventory, whose environment holds creds.env.
fn systemctl() -> Result<tokio::process::Command, String> {
    crate::sys::tokio_cmd("systemctl")
}

/// The scheduler, engine and supplementary backup services, read in one call.
async fn units() -> (Vec<UnitInfo>, Vec<UnitInfo>, Vec<UnitInfo>) {
    let out = match systemctl() {
        Ok(mut c) => {
            c.arg("show").arg("--timestamp=unix");
            for p in PROPS {
                c.arg("-p").arg(p);
            }
            for j in RUNNABLE_JOBS.iter().chain(engine::ENGINE_UNITS) {
                c.arg(format!("{j}.timer")).arg(format!("{j}.service"));
            }
            for j in crate::progress::EXTRA_JOBS {
                c.arg(format!("{j}.service"));
            }
            c.output()
                .await
                .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
                .unwrap_or_default()
        }
        Err(e) => {
            eprintln!("units: {e}");
            String::new()
        }
    };
    (
        units_from_show(&out, RUNNABLE_JOBS),
        units_from_show(&out, engine::ENGINE_UNITS),
        units_from_show(&out, crate::progress::EXTRA_JOBS),
    )
}

fn age_state(last: Option<i64>, objective: i64, t: i64) -> &'static str {
    match last {
        Some(l) if t - l <= objective => "ok",
        _ => "bad",
    }
}

fn gib(b: u64) -> String {
    format!("{:.2} GB", b as f64 / 1e9)
}

/// `out_of_scope_groups` from the console's config file: groups whose backups are kept but no
/// longer watched (a decommissioned system's repositories). None when the file or the key is
/// absent or unreadable.
pub fn out_of_scope() -> Vec<String> {
    std::fs::read_to_string(CONSOLE_CONFIG)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| {
            v["out_of_scope_groups"].as_array().map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
        })
        .unwrap_or_default()
}

/// A group key (`gitea/retired-org`, `retired-org`) or VM name one of whose parts is listed.
fn is_out_of_scope(key: &str, out_of_scope: &[String]) -> bool {
    key.split('/')
        .any(|part| out_of_scope.iter().any(|o| o == part))
}

/// An out-of-scope asset is shown, with no objective, so it raises no objective alert.
fn set_out_of_scope(a: &mut Asset) {
    a.objective_s = None;
    a.state = "off".into();
    a.note = format!(
        "out of scope (console.json out_of_scope_groups); {}",
        a.note
    );
}

pub fn assets(inv: &Inventory, units: &[UnitInfo], t: i64, out_of_scope: &[String]) -> Vec<Asset> {
    let mut out = Vec::new();
    for vm in &inv.b2.vms {
        let complete: Vec<_> = vm
            .points
            .iter()
            .filter(|p| p.complete == Some(true))
            .collect();
        let last = complete.iter().map(|p| p.time).max();
        let newest = vm
            .points
            .iter()
            .filter(|p| p.export_status.is_none())
            .max_by_key(|p| p.time);
        let mut state = age_state(last, RPO_VM, t).to_string();
        let mut note = format!("{} complete of {} points", complete.len(), vm.points.len());
        if let Some(n) = newest
            && n.complete != Some(true)
        {
            note = format!("newest point {} is incomplete; {note}", n.stamp);
            if state == "ok" {
                state = "warn".into();
            }
        }
        if let Some(status) = vm.points.iter().find_map(|p| p.export_status) {
            let progress = match status {
                crate::model::ExportStatus::Uploading => "Image export in progress",
                crate::model::ExportStatus::AwaitingListing => {
                    "Export finished, awaiting next inventory"
                }
            };
            if newest.is_none() {
                state = "pending".into();
                note = progress.into();
            } else {
                note = format!("{progress}. {note}");
            }
        }
        let measured = vm
            .points
            .iter()
            .filter(|p| p.ratio.is_some())
            .max_by_key(|p| p.time);
        out.push(Asset {
            address: None,
            name: vm.name.clone(),
            kind: "VM image".into(),
            last_good: last,
            points: vm.points.len(),
            target: "B2 crypt".into(),
            objective_s: Some(RPO_VM),
            state,
            note,
            compression: ratio::label(measured.and_then(|p| p.ratio)),
            compression_note: measured
                .map(|p| {
                    format!(
                        "{}: {} used on disk, {} exported; {}",
                        p.stamp,
                        gib(p.used_bytes.unwrap_or(0)),
                        gib(p.bytes),
                        p.ratio_note
                    )
                })
                .unwrap_or_else(|| {
                    vm.points
                        .iter()
                        .max_by_key(|p| p.time)
                        .map(|p| p.ratio_note.clone())
                        .unwrap_or_default()
                }),
        });
        if is_out_of_scope(&vm.name, out_of_scope)
            && let Some(a) = out.last_mut()
        {
            set_out_of_scope(a);
        }
    }
    if inv.monitored.is_none_or(|s| s.vcenter) || !inv.b2.vcenter.is_empty() {
        let vc_last = inv.b2.vcenter.iter().map(|a| a.time).max();
        out.push(Asset {
        address: None,
        name: "vCenter appliance".into(),
        kind: "VAMI archive".into(),
        last_good: vc_last,
        points: inv.b2.vcenter.len(),
        target: "B2 crypt".into(),
        objective_s: Some(RPO_VCENTER),
        state: age_state(vc_last, RPO_VCENTER, t).into(),
        note: inv.b2.vcenter.iter().max_by_key(|a| a.time).map(|a| format!("{} ({})", a.name, gib(a.bytes))).unwrap_or_default(),
        compression: "n/a".into(),
        compression_note: "n/a: the VAMI set is already gzip-compressed by vCenter and the job records no uncompressed size; the tar adds no compression".into(),
    });
    }
    for g in &inv.mirrors.groups {
        let (label, objective) = match g.source.as_str() {
            "forge" => (
                format!("Forge repos, {}", g.key.trim_start_matches("gitea/")),
                Some(RPO_MIRRORS),
            ),
            "github" => (format!("GitHub repos, {}", g.key), Some(RPO_MIRRORS)),
            _ => (format!("Archive, {}", g.key), None),
        };
        let source_has_objective = objective.is_some();
        let (raw, stored, r) = ratio::total(g.repos.iter().map(|m| (m.raw_bytes, m.stored_bytes)));
        out.push(Asset {
            address: None,
            name: format!("{label} ({})", g.repos.len()),
            kind: "git mirror".into(),
            last_good: g.newest_fetch,
            points: g.repos.len(),
            target: "local /srv".into(),
            objective_s: objective,
            state: match objective {
                Some(o) => age_state(g.newest_fetch, o, t).into(),
                None => "off".into(),
            },
            note: if objective.is_none() {
                "frozen archive, not refreshed".into()
            } else {
                "newest fetch in the group".into()
            },
            compression: ratio::label(r),
            compression_note: if r.is_some() {
                format!(
                    "{} of objects stored in {} of packs and loose objects",
                    gib(raw),
                    gib(stored)
                )
            } else {
                "n/a: object sizes unreadable".into()
            },
        });
        if source_has_objective
            && is_out_of_scope(&g.key, out_of_scope)
            && let Some(a) = out.last_mut()
        {
            set_out_of_scope(a);
        }
    }
    if inv.monitored.is_none_or(|s| s.ha) || inv.ha.count > 0 {
        let sync = units.iter().find(|u| u.job == "ha-config-sync");
        let ha_last = sync
            .filter(|u| u.result == "success")
            .and_then(|u| u.exited)
            .or(inv.ha.commits.first().map(|c| c.time));
        out.push(Asset {
            address: None,
            name: "Home Assistant config".into(),
            kind: "git history".into(),
            last_good: ha_last,
            points: inv.ha.count,
            target: "GitHub + local".into(),
            objective_s: Some(RPO_HA),
            state: age_state(ha_last, RPO_HA, t).into(),
            note: "last successful ha-config-sync".into(),
            compression: ratio::label(inv.ha.ratio),
            compression_note: match (inv.ha.tree_bytes, inv.ha.git_bytes) {
                (Some(a), Some(b)) if inv.ha.ratio.is_some() => {
                    format!(
                        "working tree {} against .git {} holding {} versions",
                        gib(a),
                        gib(b),
                        inv.ha.count
                    )
                }
                _ => "n/a: sizes unreadable".into(),
            },
        });
    }
    if inv.monitored.is_none_or(|s| s.ca) || !inv.ca.is_empty() {
        let ca_last = inv.ca.iter().map(|c| c.time).max();
        out.push(Asset {
            address: None,
            name: "Root CA".into(),
            kind: "UCM backup".into(),
            last_good: ca_last,
            points: inv.ca.len(),
            target: "local".into(),
            objective_s: Some(RPO_CA),
            state: age_state(ca_last, RPO_CA, t).into(),
            note: inv.ca.last().map(|c| c.file.clone()).unwrap_or_default(),
            compression: "n/a".into(),
            compression_note:
                "n/a: UCM writes an encrypted archive and no uncompressed size is recorded".into(),
        });
    }
    out
}

/// A job or engine unit taken out of service: its timer disabled (or masked) and not running.
/// Such a unit raises no alert, whatever its last run left.
pub fn out_of_service(u: &UnitInfo) -> bool {
    matches!(u.enabled.as_str(), "disabled" | "masked") && u.timer_active != "active"
}

/// Whether a unit's failure stands now: systemd holds it failed, or the newest history row
/// failed and systemd, when it can be read, has not since recorded success (a later good run or
/// `systemctl reset-failed` both leave Result=success).
fn unit_failure_stands(u: &UnitInfo, row_failed: bool) -> bool {
    !out_of_service(u)
        && (u.active == "failed" || (row_failed && (u.active.is_empty() || u.result != "success")))
}

/// The backups of a VM that was taken off the Inventory list stay visible, without a warning
/// about their age.
fn leave_out_removed(assets: &mut [Asset], removed: &[String]) {
    for a in assets {
        if matches!(a.kind.as_str(), "VM image" | "engine snapshot") && removed.contains(&a.name) {
            a.objective_s = None;
            a.state = "off".into();
            a.note = format!("taken off the Inventory list; {}", a.note);
        }
    }
}

pub fn alerts(inv: &Inventory, units: &[UnitInfo], assets: &[Asset], t: i64) -> Vec<Alert> {
    let mut out = Vec::new();
    for u in units {
        let hist = inv
            .runs
            .iter()
            .find(|r| r.job == u.job)
            .and_then(|r| r.runs.last());
        let failed_unit = u.active == "failed";
        let row_failed = hist.is_some_and(|r| r.result != "success" && r.result != "running");
        if !unit_failure_stands(u, row_failed) {
            continue;
        }
        let tail = inv
            .failed_tail
            .get(&u.job)
            .map(|l| l.join(" / "))
            .unwrap_or_default();
        let what = unit_failure(u);
        out.push(Alert {
            level: "bad".into(),
            title: format!(
                "{}: {}",
                u.job,
                if failed_unit {
                    format!("failed ({what})")
                } else {
                    "last run not successful".into()
                }
            ),
            detail: if tail.is_empty() {
                u.description.clone()
            } else {
                tail
            },
            time: u.exited.or(hist.map(|h| h.started)),
            key: format!("unit:{}", u.job),
        });
    }
    for a in assets {
        match a.state.as_str() {
            "bad" => out.push(Alert {
                level: "bad".into(),
                title: format!("{}: older than its objective", a.name),
                detail: format!(
                    "last good {}; objective {}",
                    a.last_good
                        .map(timefmt::iso)
                        .unwrap_or_else(|| "never".into()),
                    match a.objective_s.unwrap_or(0) {
                        limit if limit % DAY == 0 => format!("{} days", limit / DAY),
                        limit => format!("{} hours", limit / 3600),
                    }
                ),
                time: a.last_good,
                key: format!("objective:{}", a.name),
            }),
            "warn" => out.push(Alert {
                level: "warn".into(),
                title: a.name.clone(),
                detail: a.note.clone(),
                time: a.last_good,
                key: format!("asset:{}", a.name),
            }),
            _ => {}
        }
    }
    for e in &inv.errors {
        // The source is the text before the first colon ("B2: ...", "/var/backups/ucm: ...").
        let source = e.split(':').next().unwrap_or(e).trim();
        out.push(Alert {
            level: "warn".into(),
            title: "inventory source unreadable".into(),
            detail: e.clone(),
            time: Some(inv.generated),
            key: format!("inventory-source:{source}"),
        });
    }
    if (inv.generated != 0 || inv.monitored.is_none()) && t - inv.generated > INVENTORY_STALE_S {
        out.push(Alert {
            level: "warn".into(),
            title: "inventory is stale".into(),
            detail: format!("last written {}", timefmt::iso(inv.generated)),
            time: Some(inv.generated),
            key: "inventory-stale".into(),
        });
    }
    out
}

/// While the store is away, its own alert says what to do. The inventory's failure to read it is
/// the same fault.
fn one_alert_for_the_store(alerts: &mut Vec<Alert>, health: &crate::health::Health) {
    if crate::health::store_away(health) {
        alerts.retain(|a| !a.key.starts_with("inventory-source:engine repository"));
    }
}

/// How a failed unit ended: its exit status, or systemd's result (signal, timeout, core-dump).
fn unit_failure(u: &UnitInfo) -> String {
    if u.exit.is_empty() || u.exit == "0" {
        u.result.clone()
    } else {
        format!("exit {}", u.exit)
    }
}

/// An engine unit in the failed state (killed, timed out, a panic or a nonzero exit) is an alert
/// whatever its state files say, since a run that dies writes no row.
pub fn engine_unit_alerts(inv: &Inventory, units: &[UnitInfo]) -> Vec<Alert> {
    units
        .iter()
        .filter(|u| unit_failure_stands(u, false))
        .map(|u| Alert {
            level: "bad".into(),
            title: format!("{}: failed ({})", u.job, unit_failure(u)),
            detail: inv
                .failed_tail
                .get(&u.job)
                .map(|l| l.join(" / "))
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| u.description.clone()),
            time: u.exited,
            key: format!("unit:{}", u.job),
        })
        .collect()
}

/// A personal access token this close to expiry is a warning.
pub const GITHUB_TOKEN_WARN_S: i64 = 14 * DAY;

/// The backup jobs' GitHub credential, from `github-token.json` (absent: no alert; present but
/// unreadable: a warning). A failed last answer is bad; a personal access token within 14 days
/// of expiry is a warning.
pub fn github_token_alert(read: Result<Option<&str>, &str>, t: i64) -> Option<Alert> {
    let alert = |level: &str, title: String, detail: String, time: Option<i64>| Alert {
        level: level.into(),
        title,
        detail,
        time,
        key: "github-token".into(),
    };
    let text = match read {
        Ok(text) => text?,
        Err(e) => {
            return Some(alert(
                "warn",
                "GitHub token state unreadable".into(),
                format!("{GITHUB_TOKEN_STATE}: {e}"),
                None,
            ));
        }
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
        return Some(alert(
            "warn",
            "GitHub token state unreadable".into(),
            format!("{GITHUB_TOKEN_STATE} is not JSON"),
            None,
        ));
    };
    let get = |k: &str| v[k].as_str().filter(|s| !s.is_empty());
    let checked = get("checked_at").and_then(timefmt::parse_iso);
    if let Some(st) = get("last_status")
        && st != "ok"
    {
        let detail = get("detail").map(|d| format!("{d}; ")).unwrap_or_default();
        return Some(alert(
            "bad",
            format!("GitHub token: {st}"),
            format!("{detail}replace the token in machine/github/GH_TOKEN or fix the GitHub App"),
            checked,
        ));
    }
    if get("kind") == Some("pat")
        && let Some(exp) = get("expires_at").and_then(timefmt::parse_iso)
        && exp - t <= GITHUB_TOKEN_WARN_S
    {
        let left = exp - t;
        return Some(alert(
            "warn",
            if left <= 0 {
                format!("GitHub token expired {}", timefmt::iso(exp))
            } else {
                format!("GitHub token expires in {} days", (left + DAY - 1) / DAY)
            },
            format!(
                "personal access token expiring {}; replace the token in machine/github/GH_TOKEN or set up the GitHub App",
                timefmt::iso(exp)
            ),
            Some(exp),
        ));
    }
    None
}

/// A console action that failed within this long is an alert; after that it is only in the log.
pub const ACTION_ALERT_S: i64 = DAY;

/// Requests made by tests on the live console; their failures are never alerts.
pub const TEST_REQUESTER: &str = "automated-test";

// A successful inspection can also report missing drivers. Only the exact
// ready verdict for this same VM verifies a previously failed repair.
fn verified_ready(failed: &ActResult, check: &ActResult) -> bool {
    failed.kind == "engine-ready-fix"
        && check.kind == "engine-readiness"
        && check.requested_by != TEST_REQUESTER
        && check.requested_at > failed.finished.unwrap_or(failed.started)
        && failed
            .summary
            .strip_prefix("live readiness fix of ")
            .is_some_and(|vm| {
                check.summary == format!("readiness of {vm}")
                    && check.message == format!("{vm}: ready")
            })
}

// A relay self-test has an audited outcome and cannot trigger another message.
fn alertable_failure(a: &ActResult) -> bool {
    a.state == "failed"
        && !a.refused
        && a.requested_by != TEST_REQUESTER
        // The person connecting something is reading its error; a mistyped password is no alert.
        && a.kind != "connect"
        && a.kind != "test-alert-delivery"
}

fn failure_open(a: &ActResult, actions: &[ActResult]) -> bool {
    alertable_failure(a)
        && !actions.iter().any(|b| {
            b.state == "ok"
                && (b.requested_at, &b.id) > (a.requested_at, &a.id)
                && ((b.kind == a.kind && b.summary == a.summary) || verified_ready(a, b))
        })
}

/// Keys of failed actions a later success resolved: their cleared line is mailed, unlike an
/// action that only aged off the page.
pub fn resolved_action_keys(actions: &[ActResult]) -> Vec<String> {
    actions
        .iter()
        .filter(|a| alertable_failure(a) && !failure_open(a, actions))
        .map(|a| format!("action:{}", a.id))
        .collect()
}

pub fn action_alerts(actions: &[ActResult], t: i64) -> Vec<Alert> {
    actions
        .iter()
        .filter(|a| failure_open(a, actions))
        .filter(|a| t - a.finished.unwrap_or(a.started) <= ACTION_ALERT_S)
        .map(|a| Alert {
            level: "bad".into(),
            title: format!("action failed: {}", a.summary),
            detail: a.message.clone(),
            time: a.finished.or(Some(a.started)),
            key: format!("action:{}", a.id),
        })
        .collect()
}

/// The alert mail's own trouble, from its state file: the last mail could not be sent.
fn mail_alert(path: &str) -> Option<Alert> {
    let st = alertmail::load(path).ok()?;
    let m = st.last_mail?;
    (!m.ok).then(|| Alert {
        level: "warn".into(),
        title: "alert mail not delivered".into(),
        detail: m.error,
        time: Some(m.time),
        key: format!("{}failed", alertmail::MAIL_KEY_PREFIX),
    })
}

/// What the page and the alert mail both read, gathered once.
pub struct Gathered {
    pub t: i64,
    pub inv: Inventory,
    pub units: Vec<UnitInfo>,
    pub engine_units: Vec<UnitInfo>,
    pub extra_backup_units: Vec<UnitInfo>,
    pub ev: engine::EngineView,
    pub(crate) infrastructure: Value,
    pub(crate) job_view: Value,
    pub(crate) destinations: Value,
    pub(crate) workload_protection: Value,
    pub assets: Vec<Asset>,
    pub actions: Vec<ActResult>,
    pub archive_actions: Vec<ActResult>,
    pub alerts: Vec<Alert>,
    /// Keys of failed actions a later success resolved, for the alert mail's cleared line.
    pub resolved: Vec<String>,
    /// The B2 metrics file, read on its own: a file that does not decode is not read.
    pub b2: crate::b2meta::B2Meta,
    /// Each job's default retention, read from its installed script.
    pub retention: crate::recovery::Retention,
}

pub async fn gather() -> Gathered {
    gather_inner(false).await.0
}

pub(super) async fn gather_inventory(
    record_reports: bool,
) -> (Gathered, Vec<crate::reports::Change>) {
    gather_inner(record_reports).await
}

async fn gather_inner(record_reports: bool) -> (Gathered, Vec<crate::reports::Change>) {
    let network = tokio::task::spawn_blocking(crate::repository::choices);
    let inv = load_inventory().unwrap_or_else(|| {
        let mut initial=Inventory::default();
        // Never classify a broken snapshot as an empty first run.
        if crate::site::auto_inventory() && matches!(std::fs::symlink_metadata(INVENTORY),Err(e) if e.kind()==std::io::ErrorKind::NotFound) {
            initial.monitored=Some(crate::model::Monitored::default());
        }
        initial
    });
    let (units, engine_units, extra_backup_units) = units().await;
    let t = now();
    let mut ev = engine_view(&inv).await;
    let network = network
        .await
        .unwrap_or_else(|_| Err("Cannot load working repository capacity.".into()));
    ev.health
        .apply_capacity(network.as_ref().map_err(String::as_str));
    let mut assets = assets(&inv, &units, t, &out_of_scope());
    engine::merge_assets(&mut assets, &ev, t);
    leave_out_removed(&mut assets, &crate::sources::removed_vms());
    let (infrastructure, job_view, destinations) = super::protection::views(network).await;
    engine::native::name(&mut ev.systems, &infrastructure);
    engine::native::merge_assets(&mut assets, &ev.systems, &infrastructure, &job_view, t);
    let settled = settled_actions().await;
    let audit = if record_reports {
        crate::reports::console_audit(&settled)
    } else {
        vec![]
    };
    let (mut actions, archive_actions) = action_views(settled, t);
    let mut alerts = alerts(&inv, &units, &assets, t);
    alerts.extend(engine_unit_alerts(&inv, &engine_units));
    alerts.extend(engine::alerts(&ev, t));
    one_alert_for_the_store(&mut alerts, &ev.health);
    alerts.extend(action_alerts(&actions, t));
    let resolved = resolved_action_keys(&actions);
    // Only now: a success resolves a failure of the same backup, which the full text tells apart.
    for text in (actions.iter_mut().map(|a| &mut a.summary))
        .chain(alerts.iter_mut().map(|alert| &mut alert.title))
    {
        engine::native::say(text, &ev.systems);
    }
    let token = match std::fs::read_to_string(GITHUB_TOKEN_STATE) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    };
    alerts.extend(github_token_alert(
        token.as_ref().map(Option::as_deref).map_err(String::as_str),
        t,
    ));
    alerts.extend(crate::jobs::alerts());
    alerts.extend(crate::cleanup::alerts(t));
    alerts.extend(mail_alert(ALERT_STATE));
    let mut workload_protection =
        crate::jobs::coverage::view(&infrastructure, &job_view, Some(&inv), t);
    crate::sources::service_recovery::annotate(
        &infrastructure,
        &mut workload_protection,
        &inv,
        &units,
        t,
        job_view["admin"] == true,
    );
    alerts.extend(crate::jobs::coverage::forest_alerts(&workload_protection));
    (
        Gathered {
            b2: crate::b2meta::load(crate::b2meta::B2_METRICS),
            t,
            inv,
            units,
            engine_units,
            extra_backup_units,
            ev,
            infrastructure,
            job_view,
            destinations,
            workload_protection,
            assets,
            actions,
            archive_actions,
            alerts,
            resolved,
            retention: crate::recovery::retention(&crate::recovery::INSTALLED),
        },
        audit,
    )
}

pub async fn overview(State(state): State<Shared>, headers: HeaderMap) -> Response {
    match guard(&state, &headers) {
        Ok(who) => Json(build_overview(&who).await).into_response(),
        Err(r) => *r,
    }
}

/// The read-only summary another service polls (Mission Control's Backups tile): each asset's
/// newest good point and its verdict, the production offsite copy, and the open alerts with the
/// keys the alert mail uses, judged here so no reader recomputes them. A bearer token whose
/// SHA-256 is in `STATUS_TOKEN_SHA256` reads it; no session, no write.
pub async fn status(headers: HeaderMap) -> Response {
    let expected = std::fs::read_to_string(STATUS_TOKEN_SHA256).unwrap_or_default();
    if !status_reader(&headers, expected.trim()) {
        return unauthorized();
    }
    let g = gather().await;
    let mut doc = status_doc(&g);
    doc["protection"] = super::protection::summary(&g.job_view, &g.destinations);
    let coverage = &g.workload_protection;
    let mut forests = std::collections::BTreeMap::<&str, usize>::new();
    for row in coverage["forests"].as_array().into_iter().flatten() {
        if let Some(state) = row["backup_compliance"].as_str() {
            *forests.entry(state).or_default() += 1;
        }
    }
    doc["protection"]["workload_coverage"] = json!({
        "counts":coverage["counts"],
        "repository_available":coverage["repository_available"],
        "sources_available":coverage["source_error"].is_null(),
        "jobs_available":coverage["jobs_error"].is_null(),
        "roles_available":coverage["roles_error"].is_null(),
        "forest_settings_available":coverage["forest_error"].is_null(),
        "forests":forests,
    });
    Json(doc).into_response()
}

/// A bearer token whose SHA-256, in hex, is `expected`; an empty `expected` admits nobody.
pub fn status_reader(headers: &HeaderMap, expected: &str) -> bool {
    let Some(token) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    else {
        return false;
    };
    let digest = ring::digest::digest(&ring::digest::SHA256, token.trim().as_bytes());
    let hex: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    !expected.is_empty() && hex == expected.to_ascii_lowercase()
}

pub fn status_doc(g: &Gathered) -> serde_json::Value {
    // The verdicts hold until the first in-objective asset leaves its objective or the inventory
    // turns stale, whichever comes first.
    let valid_until = g
        .assets
        .iter()
        .filter(|a| a.state == "ok")
        .filter_map(|a| Some(a.last_good? + a.objective_s?))
        .chain([g.inv.generated + INVENTORY_STALE_S])
        .min();
    let copy_alert = g
        .alerts
        .iter()
        .any(|a| a.key == "offsite-run:copy" || a.key == "offsite-pending");
    let offsite = g.ev.offsite_production.as_ref().map(|r| {
        json!({
            "finished": r.started.map(|s| s + r.seconds.unwrap_or(0.0) as i64),
            "ok": r.ok,
            "in_objective": r.ok.map(|ok| ok && !copy_alert),
        })
    });
    json!({
        "now": g.t,
        "valid_until": valid_until,
        "assets": g.assets.iter().map(|a| json!({
            "name": a.name, "kind": a.kind, "last_good": a.last_good,
            "objective_s": a.objective_s, "state": a.state,
        })).collect::<Vec<_>>(),
        "offsite": offsite,
        "alerts": g.alerts.iter().map(|a| json!({
            "key": a.key, "level": a.level, "title": a.title, "time": a.time,
        })).collect::<Vec<_>>(),
    })
}

/// Everything the page shows, in one document.
pub async fn build_overview(who: &str) -> serde_json::Value {
    let g = gather().await;
    let mut doc = overview_doc(&g, who);
    doc["backup_progress"] = json!(backup_progress(&g, CONSOLE_CONFIG, BACKUP_PROGRESS));
    doc["maintenance"] = crate::maintenance::menu(&g.inv);
    doc["updates"] = crate::maintenance::updates::view();
    doc["media"] = crate::media::menu(&g.inv);
    doc["workload_protection"] = g.workload_protection;
    doc["infrastructure"] = g.infrastructure;
    doc["protection"] = g.job_view;
    doc["destinations"] = g.destinations;
    doc
}

fn backup_progress(g: &Gathered, config: &str, state_dir: &str) -> crate::progress::View {
    crate::progress::view(
        g.t,
        g.units
            .iter()
            .chain(&g.engine_units)
            .chain(&g.extra_backup_units),
        &g.inv.runs,
        &g.actions,
        config,
        state_dir,
    )
}

/// The overview document from what was gathered: the one shape the page reads, which the UI
/// test's fixture is built with too.
pub fn overview_doc(g: &Gathered, who: &str) -> serde_json::Value {
    let backblaze = crate::b2meta::estimate(&g.b2, g.t);
    let recovery = crate::recovery::summary(&g.inv, &g.ev, &g.assets, g.t, &g.retention);
    // Freshness is judged once, here: the page shows the whole overview as stale from the
    // first moment a figure it shows as current would stop being so.
    let valid_until = recovery
        .types
        .iter()
        .flat_map(|x| [x.count.expires(g.t), x.bytes.expires(g.t)])
        .chain([crate::b2meta::expires(&g.b2, g.t), backblaze.valid_until])
        .chain(
            g.workload_protection["rows"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|row| row["workstation_recovery"]["valid_until"].as_i64()),
        )
        .flatten()
        .min();
    json!({
        "valid_until": valid_until,
        "engine": g.ev,
        "now": g.t,
        "user": who,
        "inventory": g.inv,
        "units": g.units,
        "engine_units": g.engine_units,
        "assets": g.assets,
        "alerts": g.alerts,
        "actions": g.actions,
        "archive_actions": g.archive_actions,
        "jobs": RUNNABLE_JOBS,
        "deploy_disabled": DEPLOY_DISABLED,
        "forge_push_disabled": (!g.inv.forge_write_token).then_some(crate::validate::FORGE_PUSH_DISABLED),
        "b2meta": g.b2,
        "backblaze": backblaze,
        "recovery": recovery,
    })
}

async fn engine_view(inv: &Inventory) -> engine::EngineView {
    let show = match systemctl() {
        Ok(mut c) => {
            c.arg("show").arg("--timestamp=unix");
            for p in [
                "Id",
                "LoadState",
                "UnitFileState",
                "TimersCalendar",
                "NextElapseUSecRealtime",
                "LastTriggerUSec",
            ] {
                c.arg("-p").arg(p);
            }
            c.args(engine::TIMERS);
            c.output()
                .await
                .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
                .unwrap_or_default()
        }
        Err(e) => {
            eprintln!("engine timers: {e}");
            String::new()
        }
    };
    let files = engine::load(std::path::Path::new(ENGINE_STATE));
    let mi = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    engine::view(&files, inv, &mi, engine::timers_from_show(&show))
}

/// Every action with each dead running or queued one settled (in memory: the web process
/// cannot write results; the root inventory pass writes them back).
async fn settled_actions() -> Vec<ActResult> {
    tokio::task::spawn_blocking(|| {
        crate::reconcile::settle(RESULTS, REQUESTS, now(), crate::reconcile::query).0
    })
    .await
    .unwrap_or_default()
}

const ARCHIVE_WINDOW: i64 = 7200;

/// Keep active and downloadable work visible even after unrelated actions
/// push the original request off the short activity log.
fn action_views(mut actions: Vec<ActResult>, t: i64) -> (Vec<ActResult>, Vec<ActResult>) {
    let mut archive = vec![];
    for action in &mut actions {
        action.listing = None;
        if action.archive_operation.is_some()
            && action.kind == "archive-recovery"
            && !action.refused
            && (matches!(action.state.as_str(), "running" | "queued")
                || action
                    .finished
                    .is_some_and(|at| t.saturating_sub(at) < ARCHIVE_WINDOW))
        {
            archive.push(action.clone());
        }
    }
    actions.truncate(40);
    (actions, archive)
}

pub async fn actions(State(state): State<Shared>, headers: HeaderMap) -> Response {
    if let Err(r) = guard(&state, &headers) {
        return *r;
    }
    Json(action_views(settled_actions().await, now()).0).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewAction {
    action: Action,
}

pub fn new_id(t: i64) -> String {
    let s = timefmt::stamp(t).replace('-', "T");
    format!("{s}-{}", auth::random_hex(3))
}

/// Whether systemd starts the unit by itself. No answer is no.
pub(super) async fn unit_enabled(unit: &str) -> bool {
    match crate::sys::tokio_cmd("systemctl") {
        Ok(mut cmd) => (cmd.args(["is-enabled", "--quiet", unit]).status().await)
            .is_ok_and(|status| status.success()),
        Err(_) => false,
    }
}

pub(super) async fn start_unit(unit: &str) -> Result<(), String> {
    let out = crate::sys::tokio_cmd("systemctl")?
        .args(["start", "--no-block", unit])
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr)
            .lines()
            .next()
            .unwrap_or("systemctl failed")
            .to_string())
    }
}

pub async fn create_action(
    State(state): State<Shared>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let who = match guard_write(&state, &headers) {
        Ok(u) => u,
        Err(r) => return *r,
    };
    let Ok(n) = serde_json::from_slice::<NewAction>(&body) else {
        return bad("unknown or malformed action");
    };
    if matches!(n.action, Action::DeployVm { .. })
        && let Some(why) = DEPLOY_DISABLED
    {
        return bad(why);
    }
    let t = now();
    let req = Request {
        id: new_id(t),
        requested_by: who,
        requested_at: t,
        actor: auth::session(&state, &headers).map(|session| session.actor),
        action: n.action,
    };
    let req = match blocking_read(move || {
        let mut inv = load_inventory().unwrap_or_default();
        req.validate_current(&mut inv, HA_REPO.as_ref())?;
        Ok(req)
    })
    .await
    {
        Ok(req) => req,
        Err(e) => return bad(e),
    };
    if let Err(why) = crate::approvals::refuse_connect(&req.action) {
        return bad(why);
    }
    let approval_required = match crate::approvals::required(&req.action) {
        Ok(required) => required,
        Err(error) => return bad(error),
    };
    let path = format!("{REQUESTS}/{}.json", req.id);
    let write = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o640)
        .open(&path)
        .and_then(|mut f| {
            std::io::Write::write_all(&mut f, &serde_json::to_vec(&req).unwrap_or_default())
        });
    if let Err(e) = write {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("cannot write request: {e}")})),
        )
            .into_response();
    }
    if let Err(e) = start_unit(&format!("airgap-act@{}.service", req.id)).await {
        let _ = std::fs::remove_file(&path);
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("cannot start the action: {e}")})),
        )
            .into_response();
    }
    println!(
        "action {} {} by {}",
        req.id,
        req.action.summary(),
        req.requested_by
    );
    Json(json!({"id": req.id, "summary": req.action.summary(), "approval_required": approval_required})).into_response()
}

pub async fn approvals(State(state): State<Shared>, headers: HeaderMap) -> Response {
    let Some(session) = auth::session(&state, &headers) else {
        return unauthorized();
    };
    match blocking_read(move || crate::approvals::list(&session.actor, now())).await {
        Ok(queue) => Json(queue).into_response(),
        Err(error) => bad(error),
    }
}

pub async fn cleanrooms(State(state): State<Shared>, headers: HeaderMap) -> Response {
    if auth::session(&state, &headers).is_none() {
        return unauthorized();
    }
    match blocking_read(crate::cleanroom::list).await {
        Ok(records) => Json(records).into_response(),
        Err(error) => bad(error),
    }
}

/// The systems and destinations of the Back up a system page.
pub async fn start(State(state): State<Shared>, headers: HeaderMap) -> Response {
    if let Err(r) = guard(&state, &headers) {
        return *r;
    }
    let actor = auth::session(&state, &headers).map(|session| session.actor);
    let read = move || {
        let mut view = crate::jobs::protect::start()?;
        view["open"] = json!(open_connects(
            std::path::Path::new(REQUESTS),
            actor.as_deref().unwrap_or_default(),
            |id| {
                let bytes = std::fs::read(crate::act::result_path(id)).ok()?;
                Some(serde_json::from_slice::<ActResult>(&bytes).ok()?.state)
            },
        ));
        Ok(view)
    };
    match blocking_read(read).await {
        Ok(view) => Json(view).into_response(),
        Err(e) => bad(e),
    }
}

/// The steps this person started that still run, so that a page that was reloaded finds the
/// question one of them waits with. A request file stays for as long as its action runs.
fn open_connects(
    requests: &std::path::Path,
    actor: &str,
    state: impl Fn(&str) -> Option<String>,
) -> Vec<Value> {
    let files = std::fs::read_dir(requests).into_iter().flatten().flatten();
    let mut open: Vec<_> = files
        .filter_map(|file| {
            let request: Request =
                serde_json::from_slice(&std::fs::read(file.path()).ok()?).ok()?;
            let Action::Connect { task } = &request.action else {
                return None;
            };
            let mine = !actor.is_empty() && request.actor.as_deref() == Some(actor);
            let runs = state(&request.id).is_none_or(|s| s == "running");
            (mine && runs).then(|| json!({"id":request.id,"task":task}))
        })
        .collect();
    open.sort_by_key(|step| step["id"].as_str().map(str::to_owned));
    open
}

/// How one system would be backed up to one destination.
pub async fn plan(
    State(state): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<crate::jobs::protect::Query>,
) -> Response {
    if let Err(r) = guard(&state, &headers) {
        return *r;
    }
    match blocking_read(move || crate::jobs::protect::preview(&q)).await {
        Ok(view) => Json(view).into_response(),
        Err(e) => bad(e),
    }
}

pub async fn membership_preview(
    State(state): State<Shared>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Err(r) = guard_write(&state, &headers) {
        return *r;
    }
    let Ok(request) = serde_json::from_slice(&body) else {
        return bad("Invalid membership preview request");
    };
    match blocking_read(move || crate::jobs::membership::preview(request)).await {
        Ok(preview) => Json(preview).into_response(),
        Err(e) => bad(e),
    }
}

pub async fn cleanup(State(state): State<Shared>, headers: HeaderMap) -> Response {
    if let Err(r) = guard(&state, &headers) {
        return *r;
    }
    match blocking_read(|| crate::cleanup::view(now())).await {
        Ok(view) => Json(view).into_response(),
        Err(e) => bad(e),
    }
}

/// What a choice would delete, free and keep. It changes nothing; the digest it returns is
/// what the action has to match later.
pub async fn cleanup_review(
    State(state): State<Shared>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Err(r) = guard_write(&state, &headers) {
        return *r;
    }
    let Ok(ask) = serde_json::from_slice::<crate::cleanup::Review>(&body) else {
        return bad("That choice is not valid. Open the page again.");
    };
    match blocking_read(move || crate::cleanup::review(&ask, now())).await {
        Ok(review) => Json(review).into_response(),
        Err(e) => bad(e),
    }
}

pub async fn refresh(State(state): State<Shared>, headers: HeaderMap) -> Response {
    if let Err(r) = guard_write(&state, &headers) {
        return *r;
    }
    match start_unit("airgap-inventory.service").await {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e}))).into_response(),
    }
}

/// One action's result, with a browser listing when it has one.
pub async fn action_result(
    State(state): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = guard(&state, &headers) {
        return *r;
    }
    if !validate::id_ok(&id) {
        return bad("bad id");
    }
    // A completed point listing or restore needs no systemd query or log scan.
    let completed = tokio::fs::read(crate::act::result_path(&id))
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice::<ActResult>(&bytes).ok())
        .filter(|r| r.id == id && matches!(r.state.as_str(), "ok" | "failed" | "pending-approval"));
    let result = match completed {
        Some(r) => Some(r),
        None => settled_actions().await.into_iter().find(|r| r.id == id),
    };
    match result {
        Some(r) if r.kind == "application-recovery" && r.state == "ok" && r.id == id => {
            let mut response = json!(r);
            if let Some(report) = r
                .finished
                .and_then(|finished| crate::application::report(&id, finished, now()))
            {
                response["application"] = report;
            }
            Json(response).into_response()
        }
        Some(r) if r.kind == "archive-recovery" && r.state == "ok" && r.id == id => {
            let mut response = json!(r);
            if let Ok(bytes) = tokio::fs::read(crate::destinations::recovery::page_path(&id)).await
                && let Ok(page) = serde_json::from_slice::<serde_json::Value>(&bytes)
            {
                response["recovery"] = page;
            }
            Json(response).into_response()
        }
        Some(r) => Json(r).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "no such action"})),
        )
            .into_response(),
    }
}

pub async fn action_log(
    State(state): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = guard(&state, &headers) {
        return *r;
    }
    if !validate::id_ok(&id) {
        return bad("bad id");
    }
    let text = std::fs::read(crate::act::log_path(&id)).unwrap_or_default();
    let start = text.len().saturating_sub(256 * 1024);
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        String::from_utf8_lossy(&text[start..]).to_string(),
    )
        .into_response()
}

fn safe_filename(s: &str) -> String {
    let f: String = s
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "._-".contains(*c))
        .collect();
    if f.is_empty() { "download".into() } else { f }
}

pub async fn download(
    State(state): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = guard(&state, &headers) {
        return *r;
    }
    if !validate::id_ok(&id) {
        return bad("bad id");
    }
    let Some(r) = std::fs::read_to_string(crate::act::result_path(&id))
        .ok()
        .and_then(|t| serde_json::from_str::<ActResult>(&t).ok())
    else {
        return (StatusCode::NOT_FOUND, "no such action").into_response();
    };
    let archive =
        r.kind == "archive-recovery" && r.download.as_deref() == Some(&format!("{id}.archive"));
    let Some(file) = r.download.filter(|f| {
        r.id == id
            && r.state == "ok"
            && (archive
                || f == &format!("{id}.bundle")
                || f == &format!("{id}.ucmbkp")
                || f == &format!("{id}.file"))
    }) else {
        return (StatusCode::NOT_FOUND, "nothing to download").into_response();
    };
    let folder = if archive {
        match crate::workspace::Workspace::current() {
            Ok(place) => place.downloads(),
            Err(e) => return bad(e),
        }
    } else {
        DOWNLOADS.into()
    };
    let Ok(f) = tokio::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(folder.join(file.as_str()))
        .await
    else {
        return (
            StatusCode::GONE,
            "the download has expired; run the action again",
        )
            .into_response();
    };
    let Ok(meta) = f.metadata().await else {
        return bad("cannot read download metadata");
    };
    if !meta.is_file()
        || (archive
            && r.finished
                .is_none_or(|time| now().saturating_sub(time) >= ARCHIVE_WINDOW))
    {
        return (
            StatusCode::GONE,
            "the download has expired; run the action again",
        )
            .into_response();
    }
    let len = meta.len();
    let name = safe_filename(&r.download_name.unwrap_or(file));
    (
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
            (header::CONTENT_LENGTH, len.to_string()),
        ],
        Body::from_stream(tokio_util::io::ReaderStream::new(f)),
    )
        .into_response()
}

pub(super) async fn blocking_read<T: Send + 'static>(
    read: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(read)
        .await
        .map_err(|_| "Cannot finish reading backup data.")?
}

#[derive(Deserialize)]
pub struct HistoryQuery {
    anchor: String,
    offset: u32,
}

pub async fn ha_history(
    State(state): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<HistoryQuery>,
) -> Response {
    if let Err(r) = guard(&state, &headers) {
        return *r;
    }
    match blocking_read(move || crate::ha_history::page(HA_REPO.as_ref(), q.anchor, q.offset)).await
    {
        Ok(page) => Json(page).into_response(),
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
pub struct FilesQuery {
    rev: String,
}

pub async fn ha_files(
    State(state): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<FilesQuery>,
) -> Response {
    if let Err(r) = guard(&state, &headers) {
        return *r;
    }
    match blocking_read(move || crate::ha_history::files(HA_REPO.as_ref(), &q.rev)).await {
        Ok(files) => Json(files).into_response(),
        Err(e) => bad(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reloaded_page_finds_only_its_own_steps_that_still_run() {
        let dir = crate::testdir::TempDir::new("open");
        let look = json!({"kind":"connect","task":{"op":"list-disks"}});
        for (n, actor, action) in [
            (1, "sam", look.clone()),
            (2, "somebody", look.clone()),
            (3, "sam", look),
            (4, "sam", json!({"kind":"inventory-rescan","source":"s"})),
        ] {
            let id = format!("20261225T100000-00000{n}");
            let request = json!({"id":id,"requested_by":actor,"requested_at":1,"actor":actor,"action":action});
            std::fs::write(dir.join(format!("{id}.json")), request.to_string()).unwrap();
        }
        let open = |actor: &str| -> Vec<_> {
            open_connects(&dir, actor, |id| {
                Some(if id.ends_with('3') { "ok" } else { "running" }.into())
            })
        };
        assert_eq!(
            open("sam"),
            [json!({"id":"20261225T100000-000001","task":{"op":"list-disks"}})]
        );
        assert!(open("").is_empty());
        assert!(open_connects(&dir.join("none"), "sam", |_| None).is_empty());
    }

    #[test]
    fn archive_downloads_outlive_the_log_but_expire_with_the_file() {
        let t = 50000;
        let mut actions = vec![ActResult::default(); 55];
        for (id, state, finished) in [
            ("active", "running", None),
            ("ready", "ok", Some(t - 7199)),
            ("old", "ok", Some(t - 7200)),
            ("bad", "failed", Some(t)),
        ] {
            actions.push(ActResult {
                kind: "archive-recovery".into(),
                id: id.into(),
                state: state.into(),
                finished,
                archive_operation: Some(crate::destinations::recovery::Operation {
                    stage: "20261117T030405-a1b2c3".into(),
                    snapshot: "20261117-010101_vm".into(),
                    member: Some(0),
                }),
                ..Default::default()
            });
        }
        let (recent, activity) = action_views(actions, t);
        assert_eq!(recent.len(), 40);
        assert_eq!(
            activity.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            ["active", "ready", "bad"]
        );
    }
    use crate::model::*;

    fn inv(t: i64) -> Inventory {
        let mut i = Inventory {
            generated: t,
            ..Default::default()
        };
        i.b2.vms.push(VmAsset {
            name: "zabbix".into(),
            points: vec![
                VmPoint {
                    stamp: "a".into(),
                    time: t - 10 * DAY,
                    complete: Some(true),
                    ..Default::default()
                },
                VmPoint {
                    stamp: "b".into(),
                    time: t - DAY,
                    complete: Some(false),
                    ..Default::default()
                },
            ],
        });
        i.ca.push(CaBackup {
            file: "c".into(),
            time: t - DAY,
            bytes: Some(1),
        });
        i
    }

    #[test]
    fn in_flight_images_never_erase_an_objective_or_previous_failure() {
        use crate::model::ExportStatus;
        let t = 2_000_000_000;
        let mut i = inv(t);
        let view = |i: &Inventory| {
            assets(i, &[], t, &[])
                .into_iter()
                .find(|a| a.name == "zabbix")
                .unwrap()
        };
        let warning = |i: &Inventory| {
            alerts(i, &[], &[view(i)], t)
                .iter()
                .any(|a| a.title.starts_with("zabbix"))
        };
        i.b2.vms[0].points[1].export_status = Some(ExportStatus::Uploading);
        assert_eq!(view(&i).state, "bad");
        assert!(warning(&i));
        i.b2.vms[0].points[0].time = t - 2 * DAY;
        assert_eq!(view(&i).state, "ok");
        assert!(!warning(&i));
        i.b2.vms[0].points.push(VmPoint {
            stamp: "failed".into(),
            time: t - DAY - 100,
            complete: Some(false),
            ..Default::default()
        });
        assert_eq!(view(&i).state, "warn");
        assert!(view(&i).note.contains("failed is incomplete"));
        assert!(warning(&i));
        i.b2.vms[0].points.pop();
        i.b2.vms[0].points.remove(0);
        for status in [ExportStatus::Uploading, ExportStatus::AwaitingListing] {
            i.b2.vms[0].points[0].export_status = Some(status);
            assert_eq!(view(&i).state, "pending");
            assert_eq!(view(&i).last_good, None);
            assert!(!warning(&i));
        }
        i.b2.vms[0].points[0].export_status = None;
        assert_eq!(view(&i).state, "bad");
        assert!(warning(&i));
    }

    #[test]
    fn guided_install_only_expects_selected_or_previously_seen_sources() {
        let t = 2_000_000_000;
        let mut fresh = Inventory {
            monitored: Some(crate::model::Monitored::default()),
            ..Default::default()
        };
        let page = |i: &Inventory| alerts(i, &[], &assets(i, &[], t, &[]), t);
        assert!(page(&fresh).is_empty());
        fresh.monitored.as_mut().unwrap().ha = true;
        assert_eq!(page(&fresh).len(), 1);
        assert!(page(&fresh)[0].title.contains("Home Assistant"));
        fresh.generated = t - 3600;
        assert!(page(&fresh).iter().any(|a| a.key == "inventory-stale"));
        fresh.monitored = None;
        assert_eq!(page(&fresh).len(), 4);
    }

    #[test]
    fn objective_and_incomplete_points() {
        let t = 2_000_000_000;
        let a = assets(&inv(t), &[], t, &[]);
        let z = a.iter().find(|x| x.name == "zabbix").unwrap();
        // The newest complete point is 10 days old: outside the 8-day objective.
        assert_eq!(z.state, "bad");
        assert_eq!(z.last_good, Some(t - 10 * DAY));
        assert!(z.note.starts_with("newest point b is incomplete"));
        assert_eq!(a.iter().find(|x| x.name == "Root CA").unwrap().state, "ok");
        let al = alerts(&inv(t), &[], &a, t);
        assert!(al.iter().any(|x| x.title.starts_with("zabbix: older than")));
        assert!(
            al.iter()
                .any(|x| x.title.starts_with("vCenter appliance: older")),
            "no archive at all is outside the objective"
        );
    }

    #[test]
    fn failed_units_alert() {
        let t = 2_000_000_000;
        let u = UnitInfo {
            job: "heartbeat".into(),
            active: "failed".into(),
            result: "exit-code".into(),
            exit: "1".into(),
            ..Default::default()
        };
        let mut i = inv(t);
        i.failed_tail
            .insert("heartbeat".into(), vec!["NOT-CHECKED=7".into()]);
        let al = alerts(&i, &[u], &[], t);
        assert_eq!(al[0].title, "heartbeat: failed (exit 1)");
        assert_eq!(al[0].detail, "NOT-CHECKED=7");
        let stale = alerts(&i, &[], &[], t + 3600);
        assert!(stale.iter().any(|x| x.title == "inventory is stale"));
        // The mail keys on the job, so another exit code is the same alert.
        assert_eq!(al[0].key, "unit:heartbeat");
        i.errors = vec!["B2: timeout".into(), "/var/backups/ucm: gone".into()];
        let keys: Vec<String> = alerts(&i, &[], &[], t)
            .into_iter()
            .map(|a| a.key)
            .filter(|k| k.starts_with("inventory-source:"))
            .collect();
        assert_eq!(
            keys,
            ["inventory-source:B2", "inventory-source:/var/backups/ucm"]
        );
        // A store that is away has an alert of its own.
        i.errors = vec!["engine repository: gone".into(), "B2: timeout".into()];
        let mut health = crate::health::Health::default();
        for (mounted, left) in [(Some(true), 2), (Some(false), 1)] {
            health.space = vec![crate::health::Space {
                name: "store".into(),
                mounted,
                ..Default::default()
            }];
            let mut al = alerts(&i, &[], &[], t);
            one_alert_for_the_store(&mut al, &health);
            assert_eq!(al.len(), left, "{al:?}");
        }
    }

    #[test]
    fn only_a_later_ready_verdict_for_the_same_guest_clears_a_failed_fix() {
        let failure = ActResult {
            id: "before".into(),
            state: "failed".into(),
            kind: "engine-ready-fix".into(),
            summary: "live readiness fix of dev".into(),
            finished: Some(12),
            ..Default::default()
        };
        let mut check = ActResult {
            id: "after".into(),
            state: "ok".into(),
            kind: "engine-readiness".into(),
            summary: "readiness of dev".into(),
            message: "dev: ready".into(),
            requested_at: 13,
            ..Default::default()
        };
        let open = |a: &ActResult| failure_open(&failure, std::slice::from_ref(a));
        assert!(!open(&check));
        check.requested_at = 11;
        assert!(open(&check));
        check.requested_at = 13;
        check.message = "dev: not ready, 2 to fix before a move".into();
        assert!(open(&check));
        check.summary = "readiness of dev2".into();
        check.message = "dev2: ready".into();
        assert!(open(&check));
    }

    #[test]
    fn failed_actions_alert_for_a_day() {
        let t = 2_000_000_000;
        let r = |id: &str, state: &str, finished: i64| ActResult {
            id: id.into(),
            summary: format!("stage {id}"),
            state: state.into(),
            started: finished - 60,
            finished: Some(finished),
            message: "rclone check: 1 differences".into(),
            ..Default::default()
        };
        let al = action_alerts(
            &[
                r("a", "failed", t - 3600),
                r("b", "ok", t - 3600),
                r("c", "failed", t - ACTION_ALERT_S - 1),
                r("d", "running", t),
            ],
            t,
        );
        assert_eq!(al.len(), 1);
        assert_eq!(al[0].title, "action failed: stage a");
        assert_eq!(al[0].key, "action:a");
    }

    #[test]
    fn ids_are_valid() {
        let id = new_id(timefmt::parse_stamp("20261115-231500").unwrap());
        assert!(validate::id_ok(&id), "{id}");
        assert!(id.starts_with("20261115T231500-"));
    }

    #[test]
    fn filenames() {
        assert_eq!(safe_filename("a\"; b/../c.bundle"), "ab..c.bundle");
        assert_eq!(safe_filename("\"\""), "download");
    }

    fn sample(name: &str) -> String {
        std::fs::read_to_string(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/samples")
                .join(name),
        )
        .unwrap()
    }

    #[test]
    fn failed_engine_units_alert() {
        let show = sample("systemctl-show-engine.txt");
        let units = units_from_show(&show, engine::ENGINE_UNITS);
        assert_eq!(units.len(), 4);
        let mut i = inv(2_000_000_000);
        i.failed_tail.insert(
            "airgap-engine-backup".into(),
            vec!["Main process killed: timeout".into()],
        );
        let al = engine_unit_alerts(&i, &units);
        let keys: Vec<&str> = al.iter().map(|a| a.key.as_str()).collect();
        // Killed by its time limit, and a panic's abort; inactive and not installed are no alert.
        assert_eq!(
            keys,
            [
                "unit:airgap-engine-backup",
                "unit:airgap-engine-worker-test"
            ]
        );
        assert_eq!(al[0].title, "airgap-engine-backup: failed (timeout)");
        assert_eq!(al[0].detail, "Main process killed: timeout");
        assert_eq!(al[1].title, "airgap-engine-worker-test: failed (exit 6)");
        assert_eq!(al[1].detail, "airgap-engine worker self-test");
        // The engine units stay out of the jobs list, whose Run buttons are for the jobs.
        assert!(
            units_from_show(&show, RUNNABLE_JOBS)
                .iter()
                .all(|u| u.active.is_empty())
        );
    }

    #[test]
    fn github_token_alerts() {
        let t = timefmt::parse_iso("2026-11-16T12:00:00Z").unwrap();
        assert_eq!(github_token_alert(Ok(None), t), None, "no file, no alert");
        let a = github_token_alert(Ok(Some(&sample("github-token-app-failed.json"))), t).unwrap();
        assert_eq!(
            (a.level.as_str(), a.title.as_str(), a.key.as_str()),
            ("bad", "GitHub token: http-404", "github-token")
        );
        assert!(a.detail.contains("uninstalled"));
        assert!(
            a.detail
                .ends_with("replace the token in machine/github/GH_TOKEN or fix the GitHub App")
        );
        let w = github_token_alert(Ok(Some(&sample("github-token-pat-expiring.json"))), t).unwrap();
        assert_eq!(
            (w.level.as_str(), w.title.as_str(), w.key.as_str()),
            ("warn", "GitHub token expires in 9 days", "github-token")
        );
        assert_eq!(
            github_token_alert(Ok(Some(&sample("github-token-pat-ok.json"))), t),
            None
        );
        let rejected =
            r#"{"kind": "pat", "last_status": "rejected", "expires_at": "2026-11-20T00:00:00Z"}"#;
        assert_eq!(
            github_token_alert(Ok(Some(rejected)), t).unwrap().level,
            "bad"
        );
        let gone = github_token_alert(
            Ok(Some(&sample("github-token-pat-expiring.json"))),
            t + 10 * DAY,
        )
        .unwrap();
        assert!(
            gone.title.starts_with("GitHub token expired"),
            "{}",
            gone.title
        );
        // A file the web process cannot read is a warning, never silence.
        let denied = github_token_alert(Err("Permission denied (os error 13)"), t).unwrap();
        assert_eq!(
            (denied.level.as_str(), denied.key.as_str()),
            ("warn", "github-token")
        );
    }

    fn unit(job: &str, active: &str, result: &str) -> UnitInfo {
        UnitInfo {
            job: job.into(),
            active: active.into(),
            result: result.into(),
            enabled: "enabled".into(),
            timer_active: "active".into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_unit_alert_clears_with_its_cause() {
        let t = 2_000_000_000;
        let mut i = inv(t);
        i.runs.push(JobRuns {
            job: "git-mirror-backup".into(),
            source: "history".into(),
            runs: vec![Run {
                started: t - 3600,
                result: "exit-code".into(),
                ..Default::default()
            }],
        });
        let has = |u: UnitInfo| {
            alerts(&i, &[u], &[], t)
                .iter()
                .any(|a| a.key == "unit:git-mirror-backup")
        };
        assert!(has(unit("git-mirror-backup", "failed", "exit-code")));
        // systemd cannot be read: the history row stands.
        assert!(has(unit("git-mirror-backup", "", "")));
        // A later good run, or reset-failed, leaves Result=success: the failed row is history.
        assert!(!has(unit("git-mirror-backup", "inactive", "success")));
        // Engine units clear the same way.
        let e = unit("airgap-engine-backup", "inactive", "success");
        assert!(engine_unit_alerts(&i, &[e]).is_empty());
    }

    #[test]
    fn an_out_of_service_unit_is_no_alert() {
        let t = 2_000_000_000;
        let i = inv(t);
        // heartbeat with its timer disabled and inactive and its last run failed.
        let mut u = unit("heartbeat", "failed", "exit-code");
        u.enabled = "disabled".into();
        u.timer_active = "inactive".into();
        assert!(
            !alerts(&i, std::slice::from_ref(&u), &[], t)
                .iter()
                .any(|a| a.key.starts_with("unit:"))
        );
        let mut e = unit("airgap-engine-bootcheck", "failed", "exit-code");
        e.enabled = "disabled".into();
        e.timer_active = "inactive".into();
        assert!(engine_unit_alerts(&i, &[e]).is_empty());
        // Enabled again, its failure alerts.
        u.enabled = "enabled".into();
        assert!(
            alerts(&i, &[u], &[], t)
                .iter()
                .any(|a| a.key == "unit:heartbeat")
        );
    }

    #[test]
    fn refused_test_and_resolved_actions_raise_no_alert() {
        let t = 1_794_830_400;
        let acts: Vec<ActResult> = serde_json::from_str(&sample("actions-history.json")).unwrap();
        let keys: Vec<String> = action_alerts(&acts, t).into_iter().map(|a| a.key).collect();
        // Netbox's stage of 20261115 failed and nothing staged that point since; the zabbix
        // failure was followed by the same stage succeeding; the deploy was refused at its
        // confirmation; the engine backup was a test's.
        assert_eq!(keys, ["action:20261116T091000-c3c3c3"]);
        assert_eq!(
            resolved_action_keys(&acts),
            ["action:20261116T080000-a1a1a1"]
        );
        // A refused request still shows in the action log.
        assert!(acts.iter().any(|a| a.refused && a.state == "failed"));
    }

    #[test]
    fn the_old_backups_of_a_removed_vm_raise_no_warning() {
        let asset = |name: &str, kind: &str| Asset {
            address: None,
            name: name.into(),
            kind: kind.into(),
            last_good: Some(0),
            points: 1,
            target: String::new(),
            objective_s: Some(DAY),
            state: "bad".into(),
            note: "1 snapshot".into(),
            compression: String::new(),
            compression_note: String::new(),
        };
        let mut a = [
            asset("build-02", "VM image"),
            asset("build-02", "engine snapshot"),
            asset("build-02", "git mirror"),
            asset("web", "VM image"),
        ];
        leave_out_removed(&mut a, &["build-02".into()]);
        let states: Vec<_> = a.iter().map(|a| a.state.as_str()).collect();
        assert_eq!(states, ["off", "off", "bad", "bad"]);
        assert_eq!((a[0].objective_s, a[0].points), (None, 1));
    }

    #[test]
    fn out_of_scope_groups_raise_no_objective_alert() {
        let t = 2_000_000_000;
        let mut i = inv(t);
        for (key, source) in [
            ("gitea/retired-org", "forge"),
            ("retired-org", "github"),
            ("gitea/example", "forge"),
        ] {
            i.mirrors.groups.push(MirrorGroup {
                key: key.into(),
                source: source.into(),
                newest_fetch: Some(t - 10 * DAY),
                ..Default::default()
            });
        }
        let scope = vec!["retired-org".to_string()];
        let a = assets(&i, &[], t, &scope);
        let keys: Vec<String> = alerts(&i, &[], &a, t)
            .into_iter()
            .map(|x| x.key)
            .filter(|k| k.starts_with("objective:") && k.contains("repos"))
            .collect();
        assert_eq!(keys, ["objective:Forge repos, example (0)"]);
        let m = a
            .iter()
            .find(|x| x.name == "GitHub repos, retired-org (0)")
            .unwrap();
        assert_eq!((m.state.as_str(), m.objective_s), ("off", None));
        assert!(m.note.starts_with("out of scope"));
        // An empty list puts them back in scope.
        let a = assets(&i, &[], t, &[]);
        assert_eq!(
            alerts(&i, &[], &a, t)
                .iter()
                .filter(|x| x.key.starts_with("objective:") && x.key.contains("repos"))
                .count(),
            3
        );
    }

    #[test]
    fn status_reader_needs_the_token_whose_hash_is_configured() {
        let mut h = HeaderMap::new();
        // SHA-256 of "abc".
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(!status_reader(&h, abc));
        h.insert(header::AUTHORIZATION, "Bearer abc".parse().unwrap());
        assert!(status_reader(&h, abc));
        assert!(!status_reader(&h, ""));
        h.insert(header::AUTHORIZATION, "Bearer abd".parse().unwrap());
        assert!(!status_reader(&h, abc));
    }

    /// The overview the headless UI test (`tools/gate.sh ui-test`) loads: the console's own
    /// composition (`overview_doc`) over the sample unit, engine and action files, so its shape
    /// is the page's. A job's newest log is long enough that its box scrolls. With
    /// `AIRGAP_UI_FIXTURE` set it is written there.
    #[test]
    fn ui_fixture() {
        let t = timefmt::parse_iso("2026-11-17T02:00:00Z").unwrap();
        let _site = crate::site::TestSite::new(Some(r#"{"confirm_fix_vms": ["vault"]}"#));
        // The jobs' scripts as installed, for the retention the recovery points page states.
        let d = crate::testdir::TempDir::new("ui-scripts");
        let scripts = [
            (
                "vm_image_backup.py",
                "p.add_argument(\"--keep\", type=int, default=2)\n",
            ),
            ("vcsa_offsite.py", "KEEP = 3\n"),
            ("ucm-backup-pull.sh", "KEEP=\"${UCM_KEEP:-14}\"\n"),
        ]
        .map(|(name, body)| {
            let p = d.join(name);
            std::fs::write(&p, body).unwrap();
            p.to_string_lossy().to_string()
        });
        let mut i = inv(t);
        // Two days of Backblaze readings, so the page's storage chart has a line.
        let earlier = crate::b2meta::testing::meta(t - 3 * DAY);
        let b2 = crate::b2meta::testing::collect(
            &crate::b2meta::testing::keys(),
            &mut crate::b2meta::testing::files(&[]),
            &earlier,
            t,
        );
        // Sizes and points of every type, so the recovery points ring has each arc.
        for (n, p) in i.b2.vms[0].points.iter_mut().enumerate() {
            p.bytes = 3_400_000_000 + n as u64 * 120_000_000;
        }
        i.b2.vcenter.push(VcArchive {
            name: "vcsa-20261115-030000.tar.gz.enc".into(),
            version: "8.0.3".into(),
            time: t - 2 * DAY,
            bytes: 1_900_000_000,
        });
        i.mirrors.groups.push(MirrorGroup {
            key: "gitea/example".into(),
            source: "gitea".into(),
            repos: ["repo-a", "repo-b"]
                .iter()
                .enumerate()
                .map(|(n, r)| Mirror {
                    path: format!("gitea/example/{r}.git"),
                    name: (*r).into(),
                    fetched: Some(t - 3600 * (n as i64 + 1)),
                    // The second mirror's size could not be read.
                    stored_bytes: (n == 0).then_some(182_000_000),
                    ..Default::default()
                })
                .collect(),
            newest_fetch: Some(t - 3600),
        });
        i.ha = HaConfig {
            commits: (0..6)
                .map(|n| HaCommit {
                    rev: format!("{n}abcdef0123456789"),
                    time: t - n * DAY,
                    subject: format!("nightly {n}"),
                })
                .collect(),
            // The whole history is longer than the list: the span and 30-day count come from it.
            count: 412,
            at: Some(t - 600),
            oldest: Some(t - 400 * DAY),
            newest: Some(t),
            recent: (0..31).map(|n| t - n * DAY).collect(),
            tree_bytes: Some(40_000_000),
            git_bytes: Some(260_000_000),
            ratio: None,
        };
        // Every source read this pass but the engine store's listing, so its membership is
        // inferred.
        i.b2.listed_at = Some(t - 600);
        i.mirrors.listed_at = Some(t - 600);
        i.ca_listed_at = Some(t - 600);
        i.runs.push(JobRuns {
            job: "vm-image-backup".into(),
            source: "history".into(),
            runs: (0..6)
                .map(|n| Run {
                    started: t - (6 - n) * DAY,
                    duration_s: Some(3600 + n * 60),
                    result: if n == 5 { "failed" } else { "success" }.into(),
                    exit: if n == 5 { "1" } else { "0" }.into(),
                })
                .collect(),
        });
        i.vm_runs.push(VmRun {
            vm: "Netbox".into(),
            run_epoch: t - DAY,
            outcome: "failed".into(),
            detail: "export: the host refused the NFC lease".into(),
        });
        i.run_logs.insert(
            "vm-image-backup".into(),
            RunLog {
                active: "failed".into(),
                lines: (0..200)
                    .map(|n| format!("Nov 17 01:{:02}:00 backups vm-image-backup[4242]: line {n} of the newest run's log", n % 60))
                    .collect(),
            },
        );
        let units = units_from_show(&sample("systemctl-show.txt"), RUNNABLE_JOBS);
        let engine_units =
            units_from_show(&sample("systemctl-show-engine.txt"), engine::ENGINE_UNITS);
        let samples = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/samples");
        let ev = engine::view(
            &engine::load(&samples.join("engine-full")),
            &i,
            "",
            engine::timers_from_show(&sample("systemctl-show-engine.txt")),
        );
        let mut assets = assets(&i, &units, t, &[]);
        engine::merge_assets(&mut assets, &ev, t);
        let mut actions: Vec<ActResult> = std::fs::read_dir(samples.join("actions/results"))
            .unwrap()
            .map(|e| {
                serde_json::from_str(&std::fs::read_to_string(e.unwrap().path()).unwrap()).unwrap()
            })
            .collect();
        actions.sort_by_key(|a| std::cmp::Reverse(a.requested_at));
        let mut al = alerts(&i, &units, &assets, t);
        al.extend(engine_unit_alerts(&i, &engine_units));
        al.extend(engine::alerts(&ev, t));
        al.extend(action_alerts(&actions, t));
        let g = Gathered {
            t,
            inv: i,
            units,
            engine_units,
            extra_backup_units: vec![],
            ev,
            infrastructure: Value::Null,
            job_view: Value::Null,
            destinations: Value::Null,
            workload_protection: Value::Null,
            assets,
            actions,
            archive_actions: vec![],
            alerts: al,
            resolved: vec![],
            b2,
            retention: crate::recovery::retention(&crate::recovery::Scripts {
                vm: &scripts[0],
                vcenter: &scripts[1],
                ca: &scripts[2],
            }),
        };
        let mut doc = overview_doc(&g, "ui-test");
        let capture = crate::testdir::TempDir::new("progress-fixture");
        let config = capture.join("config.json");
        let desktop = capture.join("desktop");
        std::fs::create_dir(&desktop).unwrap();
        std::fs::write(
            &config,
            r#"{"backup_progress_hosts":{"desktop":"Workstation","next":"Project files","offline":"Offsite worker"}}"#,
        )
        .unwrap();
        std::fs::write(desktop.join("status.json"), json!({
            "observed_at": t - 5,
            "job": {"phase": "running", "started": t - 600, "read_bytes": 18_000_000_000u64, "written_bytes": 6_000_000_000u64},
        }).to_string()).unwrap();
        let next = capture.join("next");
        std::fs::create_dir(&next).unwrap();
        std::fs::write(next.join("status.json"), json!({
            "observed_at": t - 5,
            "job": {"phase":"running", "started":t-600, "work":{
                "phase":"processing", "sampled_at":t-10, "bytes":{"done":18_000_000_000u64,"total":36_000_000_000u64},
                "entries":{"done":1500,"total":6750},"packs":null,"eta_seconds":130,"completion_eta_seconds":245
            }},
        }).to_string()).unwrap();
        let job = g
            .units
            .iter()
            .find(|u| u.job == "vm-image-backup")
            .unwrap()
            .clone();
        let mut g = g;
        let job = UnitInfo {
            active: "activating".into(),
            sub: "start".into(),
            started: Some(t - 60),
            ..job
        };
        // Recent, same-unit runs are comparable. The remote writer has no historical estimate.
        g.extra_backup_units.push(job);
        g.inv.runs.retain(|h| h.job != "vm-image-backup");
        g.inv.runs.push(crate::model::JobRuns {
            job: "vm-image-backup".into(),
            source: "history".into(),
            runs: (1..=3)
                .map(|i| crate::model::Run {
                    started: t - i * 1000,
                    duration_s: Some(180),
                    result: "success".into(),
                    ..Default::default()
                })
                .collect(),
        });
        for (index, action) in g
            .actions
            .iter_mut()
            .filter(|action| action.kind == "engine-backup" && action.state == "running")
            .enumerate()
        {
            action.summary = format!("Example VM {}", index + 1);
        }
        doc["backup_progress"] = json!(backup_progress(
            &g,
            config.to_str().unwrap(),
            capture.0.to_str().unwrap()
        ));
        // The status summary carries the alert mail's keys and each asset's own verdict.
        let st = status_doc(&g);
        assert_eq!(st["alerts"].as_array().unwrap().len(), g.alerts.len());
        assert!(
            st["alerts"]
                .as_array()
                .unwrap()
                .iter()
                .all(|a| a["key"].as_str().is_some_and(|k| !k.is_empty()))
        );
        assert_eq!(st["assets"][0]["state"], g.assets[0].state.as_str());
        assert!(st["valid_until"].as_i64().unwrap() <= g.inv.generated + INVENTORY_STALE_S);
        // What the UI test opens: a job row with a scrolling log, and an engine run with a
        // failed VM and the step it failed at.
        assert!(
            doc["units"]
                .as_array()
                .unwrap()
                .iter()
                .any(|u| u["job"] == "vm-image-backup")
        );
        let failed = doc["engine"]["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["run"] == "20261117-010000")
            .unwrap();
        assert!(
            failed["vms"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v["step"] == "vadp: snapshot"),
            "{failed}"
        );
        assert!(!doc["actions"].as_array().unwrap().is_empty());
        // The Backblaze and recovery points pages have data, and no B2 key or token is in it.
        assert_eq!(doc["b2meta"]["buckets"].as_array().unwrap().len(), 2);
        assert!(doc["recovery"]["arcs"].as_array().unwrap().len() >= 3);
        assert!(doc["backblaze"]["usd_per_month"].is_number());
        // The first figure to expire is the inventory's, read 10 minutes before, current for an hour.
        assert_eq!(doc["valid_until"], t - 600 + 3600);
        let text = doc.to_string();
        for k in crate::b2meta::testing::keys() {
            assert!(!text.contains(&k.key_id) && !text.contains(&k.app_key));
        }
        assert!(!text.contains(crate::b2meta::testing::TOKEN));
        assert!(!text.contains(crate::b2meta::testing::TOKEN2));
        assert!(!text.contains(crate::b2meta::testing::ACCOUNT));
        if let Ok(out) = std::env::var("AIRGAP_STATUS_FIXTURE") {
            std::fs::write(&out, serde_json::to_string_pretty(&st).unwrap()).unwrap();
        }
        if let Ok(out) = std::env::var("AIRGAP_UI_FIXTURE") {
            std::fs::write(out, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
        }
    }

    /// The overview of a server that has only ever backed up one connected Linux server, beside
    /// the other one as `newcomer.json`.
    #[test]
    fn newcomer_ui_fixture() {
        let _site = crate::site::TestSite::new(Some(r#"{"console":{"inventory":"auto"}}"#));
        let n = engine::native::tests::newcomer();
        let t = engine::native::tests::NOW;
        let mut ev = engine::view(&n.files, &n.inv, "", vec![]);
        engine::native::name(&mut ev.systems, &n.infra);
        let mut assets = assets(&n.inv, &[], t, &[]);
        engine::merge_assets(&mut assets, &ev, t);
        engine::native::merge_assets(&mut assets, &ev.systems, &n.infra, &n.jobs, t);
        let mut found = alerts(&n.inv, &[], &assets, t);
        found.extend(engine::alerts(&ev, t));
        // Nothing here was ever set up for instant VMs, so their disk is not missing.
        assert!(
            found.iter().all(|a| !a.key.starts_with("space:")),
            "{found:?}"
        );
        let g = Gathered {
            t,
            inv: n.inv,
            units: vec![],
            engine_units: vec![],
            extra_backup_units: vec![],
            ev,
            infrastructure: n.infra,
            job_view: n.jobs,
            destinations: json!({"profiles":[],"network":{"current":"local",
                "targets":[{"id":"local","kind":"local","label":"This server","available":true,"path":"/var/backups/vmimages"}],
                "capacity":{"pack_bytes":67_108_864u64,"usable_bytes":28_000_000_000u64,"error":null,"volumes":[
                    {"id":"local","label":"This server","role":"primary","available":true,"free_bytes":43_000_000_000u64,
                     "total_bytes":43_000_000_000u64,"reserve_bytes":15_000_000_000u64,"usable_bytes":28_000_000_000u64}]}}}),
            workload_protection: json!({"rows":[]}),
            assets,
            actions: vec![],
            archive_actions: vec![],
            alerts: found,
            resolved: vec![],
            b2: Default::default(),
            retention: crate::recovery::retention(&crate::recovery::Scripts {
                vm: "/nonexistent",
                vcenter: "/nonexistent",
                ca: "/nonexistent",
            }),
        };
        let mut doc = overview_doc(&g, "ui-test");
        let types = doc["recovery"]["types"].as_array().unwrap();
        let of = |id: &str| types.iter().find(|x| x["id"] == id).unwrap();
        assert_eq!(of("engine")["count"]["value"], 0);
        assert_eq!(of("system")["count"]["value"], 2);
        assert_eq!(of("system")["state"], "ok");
        assert!(!doc["recovery"]["left_out"].to_string().contains("Servers"));
        assert_eq!(
            doc["assets"].as_array().unwrap().len(),
            1,
            "{}",
            doc["assets"]
        );
        doc["backup_progress"] = json!({"jobs":[],"unavailable":[]});
        doc["media"] = json!({"sources":[],"restore":[],"restore_kvm":[]});
        doc["workload_protection"] = g.workload_protection;
        doc["infrastructure"] = g.infrastructure;
        doc["protection"] = g.job_view;
        doc["destinations"] = g.destinations;
        if let Ok(out) = std::env::var("AIRGAP_UI_FIXTURE") {
            let beside = std::path::Path::new(&out).with_file_name("newcomer.json");
            std::fs::write(beside, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
        }
    }

    #[test]
    fn the_page_is_served_in_the_servers_zone() {
        // The page file names the zone once, where the server puts its own.
        assert_eq!(PAGE.matches(PAGE_ZONE).count(), 1);
        assert_eq!(in_zone(PAGE, "America/Chicago"), PAGE);
        let page = in_zone(PAGE, "Europe/Berlin");
        assert!(page.contains("data-zone=\"Europe/Berlin\"") && !page.contains(PAGE_ZONE));
    }

    #[test]
    fn an_age_limit_under_a_day_is_named_in_hours() {
        let asset = |limit| Asset {
            address: None,
            name: "web01".into(),
            kind: "Linux server".into(),
            last_good: None,
            points: 0,
            target: String::new(),
            objective_s: Some(limit),
            state: "bad".into(),
            note: String::new(),
            compression: String::new(),
            compression_note: String::new(),
        };
        let said = |limit| alerts(&inv(0), &[], &[asset(limit)], 0)[0].detail.clone();
        assert_eq!(said(2 * DAY), "last good never; objective 2 days");
        assert_eq!(said(12 * 3600), "last good never; objective 12 hours");
    }
}
