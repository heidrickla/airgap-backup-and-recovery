//! Project committed workstation points onto their enrolled inventory objects.

use super::{CommittedPoint, FRESH_S, HISTORY_S, Rollup, fresh, valid_run};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Serialize)]
struct WorkstationRecovery {
    observed_at: Option<i64>,
    fresh: bool,
    valid_until: Option<i64>,
    latest: Option<RecoveryPoint>,
}

#[derive(Serialize)]
struct RecoveryPoint {
    run: String,
    captured_at: i64,
    committed_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    rollup: Option<Rollup>,
}

fn report_key(source: &Value) -> Option<&str> {
    let address = source["address"].as_str()?;
    let connection = source["connection"].as_str()?;
    (source["platform"] == "server"
        && source["report"]
            .as_str()
            .is_some_and(|label| !label.is_empty())
        && !address.is_empty()
        && address
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && connection.strip_prefix("report-") == Some(address))
    .then_some(address)
}

fn latest_point(status: &Value, observed_at: i64, t: i64) -> Option<RecoveryPoint> {
    let start = t.saturating_sub(HISTORY_S).max(1);
    status["points"]
        .as_array()?
        .iter()
        .filter_map(|point| {
            let record: CommittedPoint = serde_json::from_value(point.clone()).ok()?;
            if !(start..=t.min(observed_at)).contains(&record.time) || !valid_run(&record.run) {
                return None;
            }
            let captured_at = crate::timefmt::parse_stamp(&record.run[..15])?;
            if !(1..=record.time).contains(&captured_at) {
                return None;
            }
            let rollup = record.rollup.filter(|proof| proof.valid_for(&record.run));
            Some(RecoveryPoint {
                run: record.run,
                captured_at,
                committed_at: record.time,
                rollup,
            })
        })
        .max_by(|a, b| {
            (a.captured_at, a.committed_at, &a.run).cmp(&(b.captured_at, b.committed_at, &b.run))
        })
}

pub(crate) fn append(infra: &Value, doc: &mut Value, t: i64) {
    let (Some(sources), Some(rows)) = (
        infra["sources"].as_array(),
        doc.get_mut("rows").and_then(Value::as_array_mut),
    ) else {
        return;
    };
    for source in sources {
        let (Some(key), Some(source_id)) = (report_key(source), source["id"].as_str()) else {
            continue;
        };
        if source_id.is_empty()
            || sources.iter().filter(|s| s["id"] == source_id).count() != 1
            || sources
                .iter()
                .filter(|s| report_key(s).is_some_and(|other| other.eq_ignore_ascii_case(key)))
                .count()
                != 1
        {
            continue;
        }
        // Report enrollment produces a single canonical server object.
        let Some([object]) = source["objects"].as_array().map(Vec::as_slice) else {
            continue;
        };
        if object["kind"] != "server" || object["id"] != "server" || object["address"] != key {
            continue;
        }
        let mut matched = rows.iter_mut().filter(|row| {
            row["source"] == source_id
                && row["object"] == object["id"]
                && row["platform"] == "server"
                && row["kind"] == "server"
        });
        let (Some(row), None) = (matched.next(), matched.next()) else {
            continue;
        };
        let status = &source["status"];
        let observed_at = status["observed_at"]
            .as_i64()
            .filter(|at| (1..=t.saturating_add(10)).contains(at));
        let fresh = status["fresh"] == true && observed_at.is_some_and(|at| fresh(t, at));
        row["workstation_recovery"] = json!(WorkstationRecovery {
            observed_at,
            fresh,
            valid_until: observed_at
                .filter(|_| fresh)
                .map(|at| at.saturating_add(FRESH_S)),
            latest: observed_at.and_then(|at| latest_point(status, at, t)),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::progress::PACK_MARGIN;

    fn time(stamp: &str) -> i64 {
        crate::timefmt::parse_stamp(stamp).unwrap()
    }

    fn source(observed_at: i64, points: Value) -> Value {
        json!({
            "id": "source-record", "platform": "server",
            "connection": "report-worker-a", "address": "worker-a", "report": "Friendly label",
            "objects": [{"id":"server","kind":"server","address":"worker-a"}],
            "status": {"observed_at": observed_at, "fresh": true, "points": points}
        })
    }

    fn row() -> Value {
        json!({
            "source":"source-record", "object":"server", "platform":"server", "kind":"server",
            "status":"unknown", "latest":null, "jobs":[], "service_recovery":[]
        })
    }

    #[test]
    fn latest_capture_matches_existing_workstation_history_with_its_rollup() {
        let t = time("20261110-120000");
        let notice = time("20261109-110000");
        let committed_at = time("20261108-180000");
        let until = u64::try_from(time("20261130-100000")).unwrap();
        let infra = json!({"sources":[source(t - 3, json!([
            {"run":"20261107-100000-0000abcd", "time": notice},
            {"run":"20261108-100000-0000abcd", "time": committed_at,
             "rollup":{"run":"20261108-100000-0000abcd","packs":1991,"bytes":9000,
                       "until":until,"pack_until":until + PACK_MARGIN}}
        ]))]});
        let vm = json!({"source":"source-record","object":"vm-3","platform":"vcenter","kind":"vm","latest":{"kind":"engine"}});
        let mut doc = json!({"rows":[row(), vm]});
        append(&infra, &mut doc, t);
        let result = &doc["rows"][0]["workstation_recovery"];
        assert_eq!(result["observed_at"], t - 3);
        assert_eq!(result["valid_until"], t - 3 + FRESH_S);
        assert_eq!(result["fresh"], true);
        assert_eq!(result["latest"]["run"], "20261108-100000-0000abcd");
        assert_eq!(result["latest"]["captured_at"], time("20261108-100000"));
        assert_eq!(result["latest"]["committed_at"], committed_at);
        assert_eq!(result["latest"]["rollup"]["packs"], 1991);
        assert_eq!(
            result["latest"]["rollup"]["pack_until"],
            until + PACK_MARGIN
        );
        let mut actual = doc["rows"][0].clone();
        actual
            .as_object_mut()
            .unwrap()
            .remove("workstation_recovery");
        assert_eq!(actual, row());
        assert_eq!(doc["rows"][1], vm);
    }

    #[test]
    fn stale_report_keeps_recent_history_without_promoting_it_to_current() {
        let t = time("20261110-120000");
        let observed_at = t - FRESH_S - 1;
        let infra = json!({"sources":[source(observed_at, json!([
            {"run":"20261108-100000-0000abcd", "time": observed_at - 7}
        ]))]});
        let mut doc = json!({"rows":[row()]});
        append(&infra, &mut doc, t);
        let result = &doc["rows"][0]["workstation_recovery"];
        assert_eq!(result["fresh"], false);
        assert!(result["valid_until"].is_null());
        assert_eq!(result["observed_at"], observed_at);
        assert_eq!(result["latest"]["run"], "20261108-100000-0000abcd");
    }

    #[test]
    fn only_recent_committed_points_are_shown_instead_of_checkpoints() {
        let t = time("20261110-120000");
        let mut report = source(
            t,
            json!([
                {"run":"20260908-100000-0000abcd", "time": time("20260908-180000")},
                {"run":"20261110-110000-0000abcd", "time": t + 1},
                {"run":"20261110-110000-0000abce", "time": t - 4_000}
            ]),
        );
        report["status"]["receipts"] = json!([{"run":"20261110-100000-0000abcd","time":t - 1}]);
        let mut doc = json!({"rows":[row()]});
        append(&json!({"sources":[report]}), &mut doc, t);
        let result = &doc["rows"][0]["workstation_recovery"];
        assert_eq!(result["fresh"], true);
        assert!(result["latest"].is_null());
    }

    #[test]
    fn duplicate_enrollment_and_unrelated_rows_do_not_receive_evidence() {
        let t = time("20261110-120000");
        let primary = source(t, json!([]));
        let mut duplicate = primary.clone();
        duplicate["id"] = json!("different-source");
        let mut doc = json!({"rows":[row()]});
        append(&json!({"sources":[primary, duplicate]}), &mut doc, t);
        assert_eq!(doc["rows"][0], row());

        let mut unrelated = row();
        unrelated["source"] = json!("unrelated-record");
        let mut doc = json!({"rows":[unrelated]});
        append(&json!({"sources":[source(t, json!([]))]}), &mut doc, t);
        assert_eq!(doc["rows"][0], unrelated);
    }

    #[test]
    fn an_unbound_rollup_is_omitted_without_hiding_the_committed_point() {
        let t = time("20261110-120000");
        let until = u64::try_from(time("20261130-100000")).unwrap();
        let infra = json!({"sources":[source(t, json!([
            {"run":"20261108-100000-0000abcd", "time": t-1,
             "rollup":{"run":"20261108-100000-0000abce", "packs":7,"bytes":128,
                       "until":until,"pack_until":until + PACK_MARGIN}}
        ]))]});
        let mut doc = json!({"rows":[row()]});
        append(&infra, &mut doc, t);
        let result = &doc["rows"][0]["workstation_recovery"];
        assert_eq!(result["latest"]["run"], "20261108-100000-0000abcd");
        assert!(result["latest"].get("rollup").is_none());
    }
}
