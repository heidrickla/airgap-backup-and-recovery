//! Reconcile queued work from the service or the workstation's own commits.
//! An online machine by itself is never a successful backup.
use super::{
    batch::{Entry, Receipt, State},
    *,
};

pub(super) fn service(unit: &str, row: &mut Entry) {
    let name = format!("{unit}.service");
    let info = super::runner::manager(&[
        "show",
        "--no-pager",
        "--property=Type,LoadState,ActiveState",
        &name,
    ]);
    if let Err(e) = info.as_deref().map_err(Clone::clone).and_then(ready) {
        row.update(State::Missing, e);
        return;
    }
    // Wait for this exact oneshot. systemd may unload a short-lived unit and
    // discard its timestamps immediately after exit, before a polling read.
    let result = super::runner::manager(&["start", "--job-mode=fail", &name])
        .map(|_| "Backup service completed".to_string())
        .map_err(|_| "The assigned backup service failed. Check its service log.".to_string());
    row.complete(result);
}
fn ready(info: &str) -> Res<()> {
    if field(info, "Type") != "oneshot" || field(info, "LoadState") != "loaded" {
        return Err("The mapped backup requires a loaded one-shot service".into());
    }
    if !matches!(field(info, "ActiveState"), "inactive" | "failed") {
        return Err("The mapped service is busy".into());
    }
    Ok(())
}
fn field<'a>(value: &'a str, key: &str) -> &'a str {
    value
        .lines()
        .filter_map(|line| line.split_once('='))
        .find_map(|(k, v)| (k == key).then_some(v))
        .unwrap_or_default()
}

/// Probe immediately before submission. A recent progress heartbeat can outlive
/// an SSH outage. A failed check is always safe to retry, even after a timeout.
pub(super) fn dispatch(alias: &str, host: &str, row: &mut Entry) {
    use crate::workstation_ops::{self, DispatchError, Task};
    let doc = crate::progress::host_status(host, now());
    if doc["fresh"] != true || doc["busy"] != false {
        return row.update(
            State::Missing,
            "Waiting for a current idle workstation report",
        );
    }
    let id = crate::serve::api::new_id(now());
    if let Err(message) = workstation_ops::send(alias, &id, &Task::Check {}) {
        return row.update(
            State::Missing,
            format!("Workstation access check failed. {message}"),
        );
    }
    let ack = Receipt::Workstation {
        host: host.into(),
        previous: doc["points"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|point| point["run"].as_str().map(str::to_string))
            .collect(),
    };
    let id = crate::serve::api::new_id(now());
    match workstation_ops::dispatch(alias, &id, &Task::Backup {}) {
        Ok(_) => {
            row.queued(ack);
            reconcile(row, now());
        }
        Err(DispatchError::NotQueued(message)) => row.update(State::Missing, message),
        Err(DispatchError::Unknown) => {
            row.queued(ack);
            row.message = "No acknowledgement. Checking the workstation for a commit before any further action.".into();
        }
    }
}

fn workstation(doc: &Value, t: i64, previous: &[String]) -> Option<Res<String>> {
    if doc["fresh"] != true || doc["observed_at"].as_i64()? < t {
        return None;
    }
    doc["points"].as_array()?.iter().find_map(|point| {
        let run = point["run"].as_str()?;
        (point["time"].as_i64()? >= t && !run.is_empty() && !previous.iter().any(|old| old == run))
            .then(|| Ok(format!("Committed recovery point {run}")))
    })
}

pub(super) fn reconcile(row: &mut Entry, t: i64) {
    if row.state != State::Queued {
        return;
    }
    let result = match &row.receipt {
        Some(Receipt::Workstation { host, previous }) => workstation(
            &crate::progress::host_status(host, t),
            row.attempt,
            previous,
        ),
        None => Some(Err("Cannot identify the submitted backup".into())),
    };
    if let Some(result) = result {
        row.complete(result)
    } else if t.saturating_sub(row.attempt) > 2 * 86400 {
        row.update(State::Failed,"No matching completion received in 48 hours. Check the backup log before starting another run.")
    }
}

fn read_json(path: &str) -> Option<Value> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// The engine exits nonzero when even one VM failed. Its published run record
/// identifies which individual members committed before that happened.
pub(super) fn engine(id: &str, names: &[&str], primary: Option<&str>) -> Option<Value> {
    let state = read_json(&format!("{ENGINE_STATE}/backups.json"))?;
    let primary_receipt =
        primary.and_then(|_| read_json(&format!("{STATE_DIR}/primary-receipt.json")));
    verified(
        &state["last_run"],
        id,
        names,
        primary,
        primary_receipt.as_ref(),
    )
    .then(|| state["last_run"].clone())
}

fn verified(
    run: &Value,
    id: &str,
    names: &[&str],
    primary: Option<&str>,
    receipt: Option<&Value>,
) -> bool {
    run["job_request"] == id
        && run["requested"] == json!(names)
        && run["vms"].is_array()
        && primary.is_none_or(|profile| {
            receipt.is_some_and(|doc| {
                doc["committed"] == true && doc["profile"] == profile && doc["job_request"] == id
            })
        })
}

pub(super) fn snapshot<'a>(run: &'a Value, name: &str) -> Option<&'a str> {
    let row = run["vms"].as_array()?.iter().find(|v| v["vm"] == name)?;
    if row["ok"] != true {
        return None;
    }
    row["snapshot"].as_str().filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_fresh_new_point_confirms_a_workstation() {
        let mut doc = json!({"fresh":true,"observed_at":1234,"busy":false,"points":[{"time":1200,"run":"first"}]});
        assert!(workstation(&doc, 1201, &[]).is_none());
        assert!(workstation(&doc, 1200, &["first".into()]).is_none());
        assert!(workstation(&doc, 1200, &[]).unwrap().is_ok());
        doc["fresh"] = json!(false);
        assert!(workstation(&doc, 1100, &[]).is_none());
    }
    #[test]
    fn require_a_ready_oneshot_before_waiting_for_completion() {
        let v = "LoadState=loaded\nType=oneshot\nActiveState=inactive";
        assert!(ready(v).is_ok());
        for bad in [
            v.replace("oneshot", "simple"),
            v.replace("loaded", "not-found"),
            v.replace("inactive", "activating"),
            v.replace("inactive", "active"),
        ] {
            assert!(ready(&bad).is_err());
        }
    }
    #[test]
    fn partial_vm_results_require_the_exact_run_and_remote_when_selected() {
        let run = json!({"job_request":"req","requested":["a","b"],"vms":[{"vm":"a","ok":true,"snapshot":"snap-a"},{"vm":"b","ok":false}]});
        assert_eq!(snapshot(&run, "a"), Some("snap-a"));
        assert!(snapshot(&run, "b").is_none());
        assert!(!verified(&run, "stale", &["a", "b"], None, None));
        assert!(!verified(&run, "req", &["a"], None, None));
        assert!(!verified(&run, "req", &["a", "b"], Some("remote"), None));
        let mut receipt = json!({"profile":"remote","committed":true,"job_request":"req"});
        assert!(verified(
            &run,
            "req",
            &["a", "b"],
            Some("remote"),
            Some(&receipt)
        ));
        receipt["job_request"] = json!("older");
        assert!(!verified(
            &run,
            "req",
            &["a", "b"],
            Some("remote"),
            Some(&receipt)
        ));
    }
}
