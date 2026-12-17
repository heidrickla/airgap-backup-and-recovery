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

// A request is checked immediately after the engine exits. Keep receipt lookup bounded
// even when the inventory or the append-only run history has grown for years.
const RECEIPT_BYTES: u64 = 8 * 1024 * 1024;

fn read_json(path: &Path) -> Option<Value> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(RECEIPT_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > RECEIPT_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn local_run(dir: &Path, id: &str, names: &[&str]) -> Option<Value> {
    use std::io::{Seek, SeekFrom};
    let requested = json!(names);
    let matches = |run: &Value| {
        run["job_request"] == id && run["requested"] == requested && run["vms"].is_array()
    };
    if let Some(state) = read_json(&dir.join("backups.json"))
        && let Some(run) = state.get("last_run").filter(|run| matches(run))
    {
        return Some(run.clone());
    }

    // A second job can replace last_run before the first worker reads it.
    let mut file = fs::File::open(dir.join("runs.jsonl")).ok()?;
    let len = file.metadata().ok()?.len();
    let offset = len.saturating_sub(RECEIPT_BYTES + 1);
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut tail = Vec::new();
    file.take(len - offset).read_to_end(&mut tail).ok()?;
    let start = if offset == 0 {
        0
    } else {
        tail.iter().position(|b| *b == b'\n')? + 1
    };
    tail[start..]
        .rsplit(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
        .find(matches)
}

pub(super) struct EngineReceipt {
    run: Value,
    primary_confirmed: bool,
}

impl EngineReceipt {
    pub(super) fn read(id: &str, names: &[&str], primary: Option<&str>) -> Self {
        Self::read_from(
            Path::new(ENGINE_STATE),
            Path::new(STATE_DIR),
            id,
            names,
            primary,
        )
    }

    fn read_from(
        engine: &Path,
        console: &Path,
        id: &str,
        names: &[&str],
        primary: Option<&str>,
    ) -> Self {
        let primary_confirmed = primary.is_none_or(|profile| {
            read_json(&console.join("primary-receipt.json")).is_some_and(|doc| {
                doc["committed"] == true && doc["profile"] == profile && doc["job_request"] == id
            })
        });
        Self {
            run: local_run(engine, id, names).unwrap_or(Value::Null),
            primary_confirmed,
        }
    }

    pub(super) fn record(&self, entry: &mut Entry) {
        let name = &entry.member.name;
        let mut rows = self.run["vms"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|vm| vm["vm"] == *name);
        if let Some(vm) = rows.next().filter(|_| rows.next().is_none()) {
            if vm["ok"] == false && vm["snapshot"].is_null() {
                entry.update(
                    State::Failed,
                    "The engine reported this VM failed. See the engine log.",
                );
                return;
            }
            if vm["ok"] == true
                && let Some(point) = vm["snapshot"].as_str()
                && let Some((stamp, slot)) = crate::engine::split_snapshot(point)
                && self.run["run"] == stamp
                && slot == name
                && crate::validate::snapshot_slot_ok(slot)
            {
                if self.primary_confirmed {
                    entry.point = Some(Point::Engine { id: point.into() });
                    entry.update(State::Done, format!("Committed {point}"));
                } else {
                    entry.update(State::Unconfirmed, format!("The engine committed {point} locally. No matching receipt confirms the selected primary destination."));
                }
                return;
            }
        }
        entry.update(State::Unconfirmed, "No matching receipt confirms this VM backup. Check the engine log and recovery points.");
    }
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
    fn engine_run_survives_replacement_of_the_latest_result() {
        let dir = crate::testdir::TempDir::new("job-engine-receipt");
        let run = json!({"job_request":"mine","requested":["vm"],"run":"20261217-010000",
            "vms":[{"vm":"vm","ok":true,"snapshot":"20261217-010000_vm"}]});
        let mut later = run.clone();
        later["job_request"] = json!("other");
        let mut older = run.clone();
        older["run"] = json!("20261216-010000");
        let mut wrong_members = run.clone();
        wrong_members["requested"] = json!(["other"]);
        fs::write(
            dir.join("backups.json"),
            json!({"last_run":later}).to_string(),
        )
        .unwrap();
        fs::write(
            dir.join("runs.jsonl"),
            format!("{older}\n{run}\n{later}\n{wrong_members}\n{{"),
        )
        .unwrap();
        assert_eq!(local_run(&dir, "mine", &["vm"]), Some(run));
        assert_eq!(local_run(&dir, "unrelated", &["vm"]), None);
    }

    #[test]
    fn engine_history_checks_only_complete_rows_in_the_recent_tail() {
        use std::io::{Seek, SeekFrom, Write};
        let dir = crate::testdir::TempDir::new("job-engine-tail");
        let mut history = fs::File::create(dir.join("runs.jsonl")).unwrap();
        let old = json!({"job_request":"old","requested":["vm"],"vms":[]});
        let mut recent = old.clone();
        recent["job_request"] = json!("recent");
        writeln!(history, "{old}").unwrap();
        history.seek(SeekFrom::Start(RECEIPT_BYTES + 200)).unwrap();
        writeln!(history, "\n{recent}").unwrap();
        assert_eq!(local_run(&dir, "old", &["vm"]), None);
        assert_eq!(local_run(&dir, "recent", &["vm"]), Some(recent));
    }

    fn engine_entry(receipt: &EngineReceipt, name: &str) -> Entry {
        let mut row: Entry = serde_json::from_value(json!({
            "member":{"source":"fixture","object":name,"selection":"pinned","name":name},
            "state":"running","missed":false,"message":"","attempt":1
        }))
        .unwrap();
        receipt.record(&mut row);
        row
    }

    #[test]
    fn successful_vm_receipt_requires_its_own_snapshot_and_run() {
        let mut receipt = EngineReceipt {
            run: json!({"run":"20261217-010000","vms":[{"vm":"_vm_a","ok":true}]}),
            primary_confirmed: true,
        };
        for bad in [
            "20261217-010000_vm_b",
            "20261217-020000__vm_a",
            "snap-a",
            "",
        ] {
            receipt.run["vms"][0]["snapshot"] = json!(bad);
            let row = engine_entry(&receipt, "_vm_a");
            assert_eq!((row.state, row.point), (State::Unconfirmed, None), "{bad}");
        }
        let point = "20261217-010000__vm_a";
        receipt.run["vms"][0]["snapshot"] = json!(point);
        let row = engine_entry(&receipt, "_vm_a");
        assert_eq!(
            (row.state, row.point),
            (State::Done, Some(Point::Engine { id: point.into() }))
        );
        receipt.run["vms"]
            .as_array_mut()
            .unwrap()
            .push(json!({"vm":"_vm_a","ok":false}));
        assert_eq!(engine_entry(&receipt, "_vm_a").state, State::Unconfirmed);
    }

    #[test]
    fn partial_vm_results_require_the_exact_run_and_remote_when_selected() {
        let dir = crate::testdir::TempDir::new("job-engine-primary");
        let names = ["a", "b", "c"];
        let run = json!({"run":"20261217-010000","job_request":"mine","requested":names,"ok":false,
            "vms":[{"vm":"a","ok":true,"snapshot":"20261217-010000_a"},{"vm":"b","ok":false}]});
        let states = |profile: Option<&str>| {
            let receipt = EngineReceipt::read_from(&dir, &dir, "mine", &names, profile);
            names.map(|name| engine_entry(&receipt, name).state)
        };
        use State::{Done, Failed, Unconfirmed};
        assert_eq!(states(None), [Unconfirmed; 3]);
        fs::write(
            dir.join("backups.json"),
            json!({"last_run":run}).to_string(),
        )
        .unwrap();
        assert_eq!(states(None), [Done, Failed, Unconfirmed]);
        assert_eq!(states(Some("primary")), [Unconfirmed, Failed, Unconfirmed]);
        for (job, profile, committed, expected) in [
            ("mine", "primary", true, Done),
            ("later", "primary", true, Unconfirmed),
            ("mine", "other", true, Unconfirmed),
            ("mine", "primary", false, Unconfirmed),
        ] {
            fs::write(
                dir.join("primary-receipt.json"),
                json!({"job_request":job,"profile":profile,
                "committed":committed,"ok":false})
                .to_string(),
            )
            .unwrap();
            assert_eq!(states(Some("primary")), [expected, Failed, Unconfirmed]);
        }
    }
}
