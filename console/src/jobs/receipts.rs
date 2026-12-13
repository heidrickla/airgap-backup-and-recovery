//! Reconcile queued work from the service or the workstation's own commits.
//! An online machine by itself is never a successful backup.
use super::{
    batch::{Entry, Point, Receipt, State},
    *,
};

pub(super) fn service(unit: &str, row: &mut Entry) {
    let name = format!("{unit}.service");
    if let Err(e) = access::service_ready(unit) {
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

/// Probe immediately before submission. A recent progress heartbeat can outlive
/// an SSH outage. A failed check is always safe to retry, even after a timeout.
pub(super) fn prepare_workstation(alias: &str, host: &str) -> Res<Receipt> {
    use crate::workstation_ops::{self, Task};
    let doc = crate::progress::host_status(host, now());
    if doc["fresh"] != true || doc["busy"] != false {
        return Err("Waiting for a current idle workstation report".into());
    }
    let id = crate::serve::api::new_id(now());
    workstation_ops::send(alias, &id, &Task::Check {})
        .map_err(|message| format!("Workstation access check failed. {message}"))?;
    Ok(Receipt::Workstation {
        host: host.into(),
        request: Some(crate::serve::api::new_id(now())),
        previous: doc["points"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|point| point["run"].as_str().map(str::to_string))
            .collect(),
    })
}

pub(super) fn dispatch(alias: &str, row: &mut Entry) {
    use crate::workstation_ops::{self, DispatchError, Task};
    let Some(Receipt::Workstation {
        request: Some(id), ..
    }) = &row.receipt
    else {
        row.update(
            State::Failed,
            "The workstation request was not saved before dispatch.",
        );
        return;
    };
    match workstation_ops::dispatch(alias, id, &Task::Backup {}) {
        Ok(_) => {
            row.update(
                State::Queued,
                "The workstation accepted the request. Waiting for its receipt.",
            );
            reconcile(row, now());
        }
        Err(DispatchError::NotQueued(message)) => {
            row.receipt = None;
            row.update(State::Missing, message);
        }
        Err(DispatchError::Unknown) => {
            row.update(State::Queued,"No acknowledgement. Wait for the workstation receipt before taking further action.");
        }
    }
}

fn observed_point(doc: &Value, t: i64, previous: &[String]) -> Option<String> {
    let mut recent = doc["points"].as_array()?.iter().filter_map(|point| {
        let run = point["run"].as_str()?;
        (point["time"].as_i64()? >= t && !run.is_empty() && !previous.iter().any(|old| old == run))
            .then(|| run.to_string())
    });
    let point = recent.next()?;
    recent.next().is_none().then_some(point)
}

pub(super) fn reconcile(row: &mut Entry, t: i64) {
    if row.state != State::Queued && (row.state != State::Failed || row.receipt.is_none()) {
        return;
    }
    let Some(Receipt::Workstation { host, .. }) = &row.receipt else {
        row.update(
            State::Unconfirmed,
            "No receipt identifies the submitted backup. Check the workstation log.",
        );
        return;
    };
    reconcile_workstation(row, &crate::progress::host_status(host, t), t);
}

fn reconcile_workstation(row: &mut Entry, report: &Value, t: i64) {
    let Some(Receipt::Workstation {
        previous, request, ..
    }) = &row.receipt
    else {
        return;
    };
    let fresh = report["fresh"] == true
        && report["observed_at"]
            .as_i64()
            .is_some_and(|n| n >= row.attempt);
    if fresh
        && let Some(proof) = request
            .as_deref()
            .and_then(|id| crate::progress::request_receipt(report, id, row.attempt))
    {
        row.update(
            State::Done,
            format!("Verified workstation recovery point {}", proof.run),
        );
        row.point = Some(Point::Workstation {
            id: proof.run,
            invocation: proof.invocation,
            sha256: proof.sha256,
        });
        return;
    }
    // Idle and a later point describe the workstation. Neither proves which
    // invocation produced that point or even that this particular request started.
    let idle = fresh
        && report["busy"] == false
        && report["observed_at"]
            .as_i64()
            .is_some_and(|n| n - row.attempt >= 120);
    let legacy = request.is_none() || report["request_receipts"] != true;
    if (legacy && idle) || t.saturating_sub(row.attempt) > 2 * 86400 {
        row.point = fresh
            .then(|| observed_point(report, row.attempt, previous))
            .flatten()
            .map(|id| Point::Tree { id });
        let message = if row.point.is_some() {
            "The workstation reported a newer recovery point. Its report cannot link that point to this request."
        } else if idle {
            "The workstation is idle. No completion receipt confirms this request."
        } else {
            "No completion receipt arrived within 48 hours. Check the workstation log."
        };
        row.update(State::Unconfirmed, message);
    }
}

pub(super) fn correct_legacy_observation(row: &mut Entry) -> bool {
    if row.state != State::Done {
        return false;
    }
    let id = match &row.point {
        Some(Point::Tree { id }) => Some(id.clone()),
        _ => row
            .message
            .strip_prefix("Committed recovery point ")
            .filter(|id| !id.is_empty())
            .map(str::to_owned),
    };
    if let Some(id) = id {
        row.point = Some(Point::Tree { id });
        row.update(State::Unconfirmed, "The workstation reported a recovery point. Its report cannot link that point to this request.");
        true
    } else {
        false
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
    fn a_later_point_is_observed_without_confirming_the_request() {
        let workstation = Receipt::Workstation {
            host: "fixture".into(),
            previous: vec!["older".into()],
            request: None,
        };
        let mut row = Entry {
            member: Member {
                source: "fixture".into(),
                object: "pc".into(),
                selection: "selected".into(),
                name: "Workstation".into(),
            },
            state: State::Queued,
            missed: true,
            message: "Accepted".into(),
            attempt: 1000,
            receipt: Some(workstation.clone()),
            point: None,
            retry_action: None,
            worker: None,
        };
        let mut report = json!({"fresh":true,"observed_at":1300,"busy":true,"points":[
            {"time":1250,"run":"unrelated"},{"time":1010,"run":"older"},{"time":999,"run":"old"}
        ]});
        reconcile_workstation(&mut row, &report, 1300);
        assert_eq!(row.state, State::Queued);
        report["busy"] = false.into();
        let mut expired = row.clone();
        reconcile_workstation(&mut expired, &json!({"fresh":false}), 200000);
        assert_eq!(expired.state, State::Unconfirmed);
        assert!(expired.point.is_none());
        let mut ambiguous = report.clone();
        ambiguous["points"]
            .as_array_mut()
            .unwrap()
            .push(json!({"time":1280,"run":"unrelated-2"}));
        let mut declined = row.clone();
        reconcile_workstation(&mut declined, &ambiguous, 1300);
        assert_eq!(declined.state, State::Unconfirmed);
        assert!(declined.point.is_none());

        reconcile_workstation(&mut row, &report, 1300);
        assert_eq!(row.state, State::Unconfirmed);
        assert!(row.missed);
        assert_eq!(row.receipt, Some(workstation));
        assert_eq!(
            row.point,
            Some(Point::Tree {
                id: "unrelated".into()
            })
        );

        row.update(State::Done, "Committed recovery point legacy");
        row.point = None;
        assert!(correct_legacy_observation(&mut row));
        assert_eq!(row.state, State::Unconfirmed);
        assert_eq!(
            row.point,
            Some(Point::Tree {
                id: "legacy".into()
            })
        );
        assert!(!correct_legacy_observation(&mut row));

        let request = "20261213T010203-abcdef";
        row.receipt = Some(Receipt::Workstation {
            host: "fixture".into(),
            previous: vec!["older".into()],
            request: Some(request.into()),
        });
        row.update(State::Queued, "Waiting");
        report["request_receipts"] = true.into();
        report["receipts"] = json!([{"request":"20261213T010203-deadbe","time":1250,
            "invocation":"c".repeat(32),"run":"20261213-010203-abcdef12","sha256":"d".repeat(64)}]);
        reconcile_workstation(&mut row, &report, 1300);
        assert_eq!(row.state, State::Queued);
        report["receipts"][0]["request"] = request.into();
        reconcile_workstation(&mut row, &report, 1300);
        assert_eq!(row.state, State::Done);
        assert!(!row.missed && !correct_legacy_observation(&mut row));
        assert_eq!(
            row.point,
            Some(Point::Workstation {
                id: "20261213-010203-abcdef12".into(),
                invocation: "c".repeat(32),
                sha256: "d".repeat(64),
            })
        );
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
