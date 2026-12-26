//! An action whose unit stopped without writing its outcome. `act` saves "running" before it
//! starts, so a killed unit, the 6 h start timeout or a panic (panic = "abort") would leave it
//! running for good, and a request whose unit died before `act` wrote anything would stay queued.
//! Every listing asks systemd about the unit of each running or queued action; the root inventory
//! pass writes the settled outcome back, since the web process cannot write results.

use crate::act::ActResult;
use crate::validate::{self, Request};
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;

/// `systemctl start --no-block` leaves the unit inactive for a moment after the request is written.
pub const QUEUE_GRACE_S: i64 = 120;
const REQUEST_EXPIRY_S: i64 = 86_400;

const PROPS: &[&str] = &[
    "Id",
    "ActiveState",
    "Result",
    "ExecMainStatus",
    "ExecMainExitTimestamp",
    "InvocationID",
];

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UnitState {
    pub active: String,
    pub result: String,
    pub exit: String,
    pub exited: Option<i64>,
    pub invocation: String,
}

pub fn unit_name(id: &str) -> String {
    format!("airgap-act@{id}.service")
}

pub fn show_args(ids: &[String]) -> Vec<String> {
    let mut a = vec!["show".to_string(), "--timestamp=unix".to_string()];
    for p in PROPS {
        a.push("-p".into());
        a.push(p.to_string());
    }
    a.extend(ids.iter().map(|i| unit_name(i)));
    a
}

/// `systemctl show` of act units, keyed by action id.
pub fn states_from_show(text: &str) -> BTreeMap<String, UnitState> {
    crate::parse::systemctl_show(text)
        .into_iter()
        .filter_map(|m| {
            let g = |k: &str| m.get(k).cloned().unwrap_or_default();
            let id = g("Id")
                .strip_prefix("airgap-act@")?
                .strip_suffix(".service")?
                .to_string();
            Some((
                id,
                UnitState {
                    active: g("ActiveState"),
                    result: g("Result"),
                    exit: g("ExecMainStatus"),
                    exited: crate::parse::systemd_time(&g("ExecMainExitTimestamp")),
                    invocation: g("InvocationID"),
                },
            ))
        })
        .collect()
}

/// Why the unit is no longer running, or None while it may still be (a oneshot is
/// "activating" while it runs). A unit systemd has unloaded reads inactive with no invocation.
pub fn stopped(u: &UnitState) -> Option<String> {
    match u.active.as_str() {
        "inactive" if u.invocation.is_empty() => Some("unit inactive, no run on record".into()),
        "inactive" | "failed" => Some(format!(
            "unit {}, result {}, exit status {}",
            u.active,
            if u.result.is_empty() {
                "unknown"
            } else {
                &u.result
            },
            if u.exit.is_empty() {
                "unknown"
            } else {
                &u.exit
            }
        )),
        _ => None,
    }
}

/// The settled outcome of a running or queued action whose unit has stopped; None otherwise,
/// and None when the unit's state is unknown.
pub fn settle_one(a: &ActResult, u: Option<&UnitState>, t: i64) -> Option<ActResult> {
    let u = u?;
    match a.state.as_str() {
        "running" => {}
        "queued" if t - a.requested_at > QUEUE_GRACE_S => {}
        _ => return None,
    }
    let why = stopped(u)?;
    Some(ActResult {
        state: "failed".into(),
        started: if a.started == 0 {
            a.requested_at
        } else {
            a.started
        },
        finished: Some(u.exited.unwrap_or(t)),
        message: format!("the action stopped without a result ({why})"),
        // Nothing listens for the login any more.
        awaiting_secret: None,
        ..a.clone()
    })
}

/// Every action: the results, then the requests no result exists for yet (queued).
pub fn load(results: &str, requests: &str) -> Vec<ActResult> {
    let mut out: Vec<ActResult> = Vec::new();
    let ids = |dir: &str| -> Vec<(String, std::path::PathBuf)> {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                let id = n.strip_suffix(".json")?.to_string();
                validate::id_ok(&id).then(|| (id, e.path()))
            })
            .collect()
    };
    for (_, p) in ids(results) {
        if let Some(r) = std::fs::read_to_string(p)
            .ok()
            .and_then(|t| serde_json::from_str::<ActResult>(&t).ok())
        {
            out.push(r);
        }
    }
    for (id, p) in ids(requests) {
        if out.iter().any(|r| r.id == id) {
            continue;
        }
        if let Some(r) = std::fs::read_to_string(p)
            .ok()
            .and_then(|t| serde_json::from_str::<Request>(&t).ok())
        {
            out.push(ActResult {
                id: r.id.clone(),
                kind: r.action.kind().into(),
                summary: r.action.summary(),
                archive_operation: r.action.archive_operation(),
                requested_by: r.requested_by,
                requested_at: r.requested_at,
                state: "queued".into(),
                ..Default::default()
            });
        }
    }
    out.sort_by(|a, b| b.id.cmp(&a.id));
    out
}

/// The actions with every dead running or queued one settled, and the ids settled. The units
/// are asked first and the files read again after, so an action that finished between the two
/// reads is seen finished, never overwritten.
pub fn settle(
    results: &str,
    requests: &str,
    t: i64,
    units: impl FnOnce(&[String]) -> Option<BTreeMap<String, UnitState>>,
) -> (Vec<ActResult>, Vec<String>) {
    let initial = load(results, requests);
    let open: Vec<String> = initial
        .iter()
        .filter(|a| a.state == "running" || a.state == "queued")
        .map(|a| a.id.clone())
        .collect();
    if open.is_empty() {
        return (initial, vec![]);
    }
    let states = units(&open).unwrap_or_default();
    let mut all = load(results, requests);
    let mut settled = Vec::new();
    for a in all.iter_mut().filter(|a| open.contains(&a.id)) {
        if let Some(s) = settle_one(a, states.get(&a.id), t) {
            settled.push(s.id.clone());
            *a = s;
        }
    }
    (all, settled)
}

/// `systemctl show` of the act units of `ids`; None when systemctl cannot be read.
pub fn query(ids: &[String]) -> Option<BTreeMap<String, UnitState>> {
    let mut c = crate::sys::cmd("systemctl").ok()?;
    c.args(show_args(ids));
    crate::sys::output(&mut c)
        .ok()
        .map(|text| states_from_show(&text))
}

/// Writes each settled outcome as its result file (root only) and removes a settled request,
/// as `act` does when it finishes. Returns one line per action written or not.
pub fn write_back(
    results: &str,
    requests: &str,
    actions: &[ActResult],
    settled: &[String],
    gid: Option<u32>,
) -> Vec<Result<String, String>> {
    actions
        .iter()
        .filter(|a| settled.contains(&a.id))
        .map(|a| {
            let path = format!("{results}/{}.json", a.id);
            let body = serde_json::to_vec_pretty(a).map_err(|e| e.to_string())?;
            crate::sys::write_atomic(&path, &body, 0o640, gid)?;
            let req = format!("{requests}/{}.json", a.id);
            match std::fs::remove_file(&req) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(format!("{}: settled, but {req} not removed: {e}", a.id));
                }
                _ => {}
            }
            Ok(format!("{}: {}", a.id, a.message))
        })
        .collect()
}

/// Removes request files no action will: older than a day, which no action runs for, and not
/// those of an action still open, whose file is the only record of it. Returns their names.
fn prune(requests: &str, actions: &[ActResult], t: i64) -> Vec<String> {
    let open = |name: &str| {
        actions.iter().any(|a| {
            matches!(a.state.as_str(), "running" | "queued")
                && name.strip_suffix(".json") == Some(a.id.as_str())
        })
    };
    std::fs::read_dir(requests)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let m = std::fs::symlink_metadata(entry.path()).ok()?;
            let old = m.is_file() && t.saturating_sub(m.mtime()) > REQUEST_EXPIRY_S;
            (old && !open(&name) && std::fs::remove_file(entry.path()).is_ok()).then_some(name)
        })
        .collect()
}

/// The inventory pass: settle and write back. Failures are printed, never fatal.
pub fn pass(t: i64) {
    use crate::paths::{GROUP, REQUESTS, RESULTS};
    let (all, settled) = settle(RESULTS, REQUESTS, t, query);
    for id in &settled {
        crate::connect::secret::Place::system().discard(id);
    }
    for line in write_back(RESULTS, REQUESTS, &all, &settled, crate::sys::gid_of(GROUP)) {
        match line {
            Ok(m) => println!("action settled: {m}"),
            Err(e) => eprintln!("action not settled: {e}"),
        }
    }
    for name in prune(REQUESTS, &all, t) {
        println!("leftover request removed: {name}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn samples() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/samples/actions")
    }

    /// A copy of the fixture results and requests in a fresh directory, removed on drop.
    struct Dirs {
        _base: crate::testdir::TempDir,
        res: String,
        req: String,
    }

    fn scratch(name: &str) -> Dirs {
        let base = crate::testdir::TempDir::new(&format!("reconcile-{name}"));
        for sub in ["results", "requests"] {
            let dst = base.join(sub);
            std::fs::create_dir_all(&dst).unwrap();
            for e in std::fs::read_dir(samples().join(sub)).unwrap().flatten() {
                std::fs::copy(e.path(), dst.join(e.file_name())).unwrap();
            }
        }
        let p = |s: &str| base.join(s).to_string_lossy().to_string();
        Dirs {
            res: p("results"),
            req: p("requests"),
            _base: base,
        }
    }

    fn show() -> BTreeMap<String, UnitState> {
        states_from_show(
            &std::fs::read_to_string(samples().join("systemctl-show-act.txt")).unwrap(),
        )
    }

    // 2026-11-16T12:00:00Z
    const T: i64 = 1_794_830_400;

    #[test]
    fn unit_states_parse() {
        let s = show();
        assert_eq!(s.len(), 6, "{s:?}");
        let k = &s["20261116T080000-aaaaaa"];
        assert_eq!(
            (k.active.as_str(), k.result.as_str(), k.exit.as_str()),
            ("failed", "signal", "9")
        );
        assert_eq!(s["20261116T090000-bbbbbb"].active, "activating");
        assert!(
            show_args(&["20261116T080000-aaaaaa".into()])
                .contains(&"airgap-act@20261116T080000-aaaaaa.service".to_string())
        );
    }

    #[test]
    fn a_running_action_whose_unit_died_becomes_failed() {
        let d = scratch("dead");
        let (res, req) = (d.res.clone(), d.req.clone());
        let (all, settled) = settle(&res, &req, T, |_| Some(show()));
        let mut ids = settled.clone();
        ids.sort();
        // Killed (signal 9), timed out, and unloaded after a restart; the one still activating stays.
        assert_eq!(
            ids,
            [
                "20261116T053000-cccccc",
                "20261116T080000-aaaaaa",
                "20261116T084000-dddddd",
                "20261116T100500-ffffff"
            ]
        );
        let k = all
            .iter()
            .find(|a| a.id == "20261116T080000-aaaaaa")
            .unwrap();
        assert_eq!(k.state, "failed");
        assert_eq!(
            k.message,
            "the action stopped without a result (unit failed, result signal, exit status 9)"
        );
        assert_eq!(k.finished, Some(1_794_816_300));
        let gone = all
            .iter()
            .find(|a| a.id == "20261116T084000-dddddd")
            .unwrap();
        assert!(
            gone.message.contains("no run on record"),
            "{}",
            gone.message
        );
        let live = all
            .iter()
            .find(|a| a.id == "20261116T090000-bbbbbb")
            .unwrap();
        assert_eq!(live.state, "running");
        // A failed action from the reconciliation alerts like any other.
        let al = crate::serve::api::action_alerts(&all, T);
        assert!(al.iter().any(|a| a.key == "action:20261116T080000-aaaaaa"));
        assert!(
            !al.iter().any(|a| a.key == "action:20261116T090000-bbbbbb"),
            "a running action is no alert"
        );
    }

    #[test]
    fn a_queued_request_whose_unit_died_becomes_failed_after_the_grace() {
        let d = scratch("queued");
        let (res, req) = (d.res.clone(), d.req.clone());
        let (all, settled) = settle(&res, &req, T, |_| Some(show()));
        // 20261116T100500-ffffff was requested at 10:05, its unit failed before act wrote anything.
        assert!(settled.contains(&"20261116T100500-ffffff".to_string()));
        let q = all
            .iter()
            .find(|a| a.id == "20261116T100500-ffffff")
            .unwrap();
        assert_eq!(q.state, "failed");
        assert_eq!(q.summary, "run heartbeat");
        // 20261116T115930-eeeeee was requested 30 s ago: its unit may not have started yet.
        let fresh = all
            .iter()
            .find(|a| a.id == "20261116T115930-eeeeee")
            .unwrap();
        assert_eq!(fresh.state, "queued");
    }

    /// An action that died while it waited for a login must not go on asking for it.
    #[test]
    fn a_dead_action_no_longer_waits_for_a_login() {
        let d = scratch("waiting");
        let id = "20261116T080000-aaaaaa";
        let path = format!("{}/{id}.json", d.res);
        let mut waiting: ActResult =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        waiting.awaiting_secret = Some(crate::connect::secret::Ask::password("lab"));
        std::fs::write(&path, serde_json::to_vec(&waiting).unwrap()).unwrap();
        let (all, settled) = settle(&d.res, &d.req, T, |_| Some(show()));
        write_back(&d.res, &d.req, &all, &settled, None);
        let after: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(after["state"], "failed");
        assert!(after.get("awaiting_secret").is_none(), "{after}");
    }

    #[test]
    fn only_old_requests_of_no_open_action_are_pruned() {
        let base = crate::testdir::TempDir::new("reconcile-prune");
        let requests = base.to_string_lossy().into_owned();
        let aged = |name: &str, age: i64| {
            let path = base.join(name);
            std::fs::write(&path, "{}").unwrap();
            let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs((T - age) as u64);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(at)
                .unwrap();
        };
        let (open, done) = ("20261110T080000-aaaaaa", "20261110T080000-bbbbbb");
        aged(&format!("{open}.json"), 6 * 86_400);
        aged(&format!("{done}.json"), 6 * 86_400);
        aged("unfinished.tmp", REQUEST_EXPIRY_S + 1);
        aged("recent.json", REQUEST_EXPIRY_S);
        std::fs::create_dir(base.join("portable-1")).unwrap();
        let action = |id: &str, state: &str| ActResult {
            id: id.into(),
            state: state.into(),
            ..Default::default()
        };
        let actions = [action(open, "queued"), action(done, "failed")];
        let mut gone = prune(&requests, &actions, T);
        gone.sort();
        assert_eq!(gone, [format!("{done}.json"), "unfinished.tmp".into()]);
        assert_eq!(std::fs::read_dir(&*base).unwrap().count(), 3);
    }

    #[test]
    fn unknown_unit_state_settles_nothing() {
        let d = scratch("unknown");
        let (res, req) = (d.res.clone(), d.req.clone());
        let (all, settled) = settle(&res, &req, T, |_| None);
        assert!(settled.is_empty());
        assert!(all.iter().any(|a| a.state == "running"));
    }

    #[test]
    fn write_back_is_atomic_and_keeps_finished_results() {
        let d = scratch("write");
        let (res, req) = (d.res.clone(), d.req.clone());
        let (all, settled) = settle(&res, &req, T, |_| Some(show()));
        let lines = write_back(&res, &req, &all, &settled, None);
        assert!(lines.iter().all(|l| l.is_ok()), "{lines:?}");
        let read = |id: &str| -> ActResult {
            serde_json::from_str(&std::fs::read_to_string(format!("{res}/{id}.json")).unwrap())
                .unwrap()
        };
        assert_eq!(read("20261116T080000-aaaaaa").state, "failed");
        assert_eq!(read("20261116T100500-ffffff").state, "failed");
        assert!(!std::path::Path::new(&format!("{req}/20261116T100500-ffffff.json")).exists());
        assert_eq!(read("20261116T090000-bbbbbb").state, "running");
        assert_eq!(read("20261116T070000-999999").state, "ok");
        // No temporary file is left beside the results.
        let names: Vec<String> = std::fs::read_dir(&res)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(names.iter().all(|n| n.ends_with(".json")), "{names:?}");
        // A second pass finds nothing left to settle.
        let (_, again) = settle(&res, &req, T, |_| Some(show()));
        assert!(again.is_empty(), "{again:?}");
    }

    #[test]
    fn settlement_preserves_validated_point_identity_and_reads_legacy_results() {
        use crate::validate::{Action, RecoveryPoint};
        use serde_json::json;

        let d = scratch("point");
        let running_id = "20261116T080000-aaaaaa";
        let queued_id = "20261116T100500-ffffff";
        let path = format!("{}/{running_id}.json", d.res);
        let mut running: ActResult =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(running.recovery_point.is_none());
        assert!(
            serde_json::to_value(&running)
                .unwrap()
                .get("recovery_point")
                .is_none()
        );

        let point = "zabbix|20261115-110000";
        running.recovery_point = Some(RecoveryPoint::Vm(point.into()));
        std::fs::write(&path, serde_json::to_vec(&running).unwrap()).unwrap();

        let queued = Request {
            id: queued_id.into(),
            requested_at: T - 600,
            requested_by: "fixture-admin".into(),
            actor: None,
            action: Action::EngineVerify {
                snapshot: "20261115-100005_Example".into(),
            },
        };
        std::fs::write(
            format!("{}/{queued_id}.json", d.req),
            serde_json::to_vec(&queued).unwrap(),
        )
        .unwrap();

        let (all, settled) = settle(&d.res, &d.req, T, |_| Some(show()));
        let lines = write_back(&d.res, &d.req, &all, &settled, None);
        assert!(lines.iter().all(|line| line.is_ok()), "{lines:?}");

        let read = |id| {
            serde_json::from_slice::<serde_json::Value>(
                &std::fs::read(format!("{}/{id}.json", d.res)).unwrap(),
            )
            .unwrap()
        };
        let result = read(running_id);
        assert_eq!(result["state"], "failed");
        assert_eq!(result["recovery_point"], json!({"kind":"vm","key":point}));
        let unvalidated = read(queued_id);
        assert_eq!(unvalidated["state"], "failed");
        assert!(unvalidated.get("recovery_point").is_none());
    }

    #[test]
    fn an_action_that_finished_between_the_reads_is_not_overwritten() {
        let d = scratch("race");
        let (res, req) = (d.res.clone(), d.req.clone());
        let id = "20261116T080000-aaaaaa";
        // The unit query is where act finishes: it writes ok, then the files are read again.
        let (all, settled) = settle(&res, &req, T, |_| {
            let p = format!("{res}/{id}.json");
            let mut r: ActResult =
                serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
            r.state = "ok".into();
            std::fs::write(&p, serde_json::to_vec(&r).unwrap()).unwrap();
            Some(show())
        });
        assert!(!settled.contains(&id.to_string()));
        assert_eq!(all.iter().find(|a| a.id == id).unwrap().state, "ok");
    }
}
