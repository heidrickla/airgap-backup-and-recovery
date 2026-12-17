use super::*;
use crate::{
    engine, model,
    serve::api::{Gathered, UnitInfo},
};
use serde_json::{Value, json};
use std::os::unix::fs::symlink;

const NOW: i64 = 1_800_000_000;
const PRIVATE: &str = "private-value-that-must-not-reach-report";

fn gathered(t: i64) -> Gathered {
    let began = t - 30;
    let mut inv = model::Inventory {
        generated: t,
        ..Default::default()
    };
    inv.b2.bucket = Some(PRIVATE.into());
    inv.b2.listed_at = Some(t - DAY * 2);
    inv.b2.total_bytes = 1024;
    inv.errors = vec![PRIVATE.into()];
    inv.runs = vec![model::JobRuns {
        job: "backup".into(),
        source: "history".into(),
        runs: vec![
            model::Run {
                started: began,
                duration_s: Some(10),
                result: "success".into(),
                exit: PRIVATE.into(),
            },
            model::Run {
                started: t - 10,
                result: "running".into(),
                ..Default::default()
            },
            model::Run {
                started: t + 10,
                result: "success".into(),
                ..Default::default()
            },
        ],
    }];
    let units = vec![UnitInfo {
        job: "backup".into(),
        description: "Nightly backup".into(),
        started: Some(began),
        exited: Some(began + 10),
        result: "success".into(),
        ..Default::default()
    }];
    let ev = engine::EngineView {
        points: vec![engine::PointView {
            snapshot: "exact-point".into(),
            vm: "Web-host".into(),
            run: "engine-once".into(),
            read_bytes: Some(6_000),
            ..Default::default()
        }],
        runs: vec![engine::RunView {
            run: "engine-once".into(),
            started: Some(began),
            seconds: Some(4.0),
            ok: Some(true),
            stored_bytes: Some(1_100),
            logical_bytes: Some(500_000),
            vms: vec![engine::RunVm {
                vm: "Web-host".into(),
                ok: Some(true),
                error: Some(PRIVATE.into()),
                snapshot: Some("exact-point".into()),
                ..Default::default()
            }],
            ..Default::default()
        }],
        store: Some(engine::StoreView {
            path: PRIVATE.into(),
            bytes: Some(1_100),
            bytes_at: Some(t),
            ..Default::default()
        }),
        ..Default::default()
    };
    Gathered {
        t,
        inv,
        units,
        ev,
        engine_units: vec![],
        extra_backup_units: vec![],
        infrastructure: json!({"sources":[{"id":"vmware","label":"Estate","instance":PRIVATE,
            "current":true,"platform":"vcenter","connection":PRIVATE,
            "objects":[{"id":"vm","identity":PRIVATE,"name":"Web-host"}]}]}),
        job_view: json!({"jobs":[{"id":"backup","name":"Nightly backup","kind":"managed","running":false,
            "members":[{"name":"Web-host","connection":PRIVATE}],
            "timer":{"enabled":true,"active":true,"next":"tomorrow","calendar":["daily"]},
            "last":{"run_id":"batch-once","scheduled":true,"started":began,"time":began+5,
                "ok":true,"results":[{"member":{"name":"Web-host","identity":PRIVATE},"state":"done","error":PRIVATE}]}}]}),
        destinations: json!({"network":{"current":"primary","targets":[{"id":"primary","path":PRIVATE,"kind":"local","available":true}],
            "capacity":{"pack_bytes":10,"volumes":[{"id":"primary","label":PRIVATE,"role":"primary","available":true,
                "free_bytes":20,"total_bytes":2000,"reserve_bytes":15}]}},
            "profiles":[{"id":"archive-p","name":"Archive","provider":"azure","account":PRIVATE,"prefix":PRIVATE,"last_copy":{"time":t-1,"ok":true}}]}),
        workload_protection: json!({
            "repository_available":true,
             "rows":[{"name":"Web-host","source":"vmware","object":"vm","platform":"vcenter","source_label":"Estate",
                 "scope":PRIVATE,"identity":PRIVATE,
                "status":"current","retained_points":4,"retention_met":true,
                "policy":{"max_age_hours":24,"retention_days":7},
                "latest":{"id":"exact-point","time":t-1,"boot_check":"pass"},
                "jobs":[{"name":"Nightly backup","automatic_active":true}],"credential":PRIVATE}],
            "forests":[{"id":"lab","dns_name":"lab.example","backup_compliance":"backup_gap","observed_at":t-1,
                "inventory_complete":true,"total":1,"mapped":1,"compliant":0,
                "domains":[{"dns_name":"lab.example","controllers":[{"guid":PRIVATE,"name":"dc.lab.example",
                    "mapped":true,"status":"overdue","latest":{"time":t-1,"boot_check":"fail"},"retention_met":false}]}]}]
        }),
        assets: vec![],
        actions: vec![],
        archive_actions: vec![],
        alerts: vec![],
        resolved: vec![],
        b2: Default::default(),
        retention: crate::recovery::retention(&crate::recovery::Scripts {
            vm: "",
            vcenter: "",
            ca: "",
        }),
    }
}

fn settled(t: i64) -> ActResult {
    ActResult {
        id: "20261215T010000-abcdef".into(),
        kind: "protection".into(),
        requested_by: "admin@example.com".into(),
        started: t - 20,
        finished: Some(t - 10),
        state: "failed".into(),
        message: PRIVATE.into(),
        summary: PRIVATE.into(),
        ..Default::default()
    }
}

fn observe(ledger: &mut Ledger, g: &Gathered, actions: Vec<ActResult>) {
    let mut limits = ledger.limits_reached.clone();
    ledger.record(source::project(g, console_audit(&actions)), &mut limits);
    ledger.limits_reached = limits;
}

fn report(ledger: &Ledger, filter: Value, t: i64) -> Value {
    let filter: Filter = serde_json::from_value(filter).unwrap();
    filter.validate().unwrap();
    serde_json::to_value(Report::build(ledger, filter, t)).unwrap()
}

fn table<'a>(report: &'a Value, key: &str) -> &'a Value {
    report["tables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["key"] == key)
        .unwrap()
}

#[test]
fn collected_history_keeps_native_evidence_and_drops_private_payloads() {
    let mut ledger = Ledger::default();
    let mut first = gathered(NOW);
    observe(&mut ledger, &first, vec![settled(NOW)]);
    assert_eq!(ledger.sessions.len(), 3);
    assert_eq!(ledger.changes.len(), 1);
    assert_eq!(ledger.coverage.len(), 1);
    let engine = ledger
        .sessions
        .values()
        .find(|run| run.source == "engine")
        .unwrap();
    assert_eq!(engine.read, Some(6_000));
    assert_eq!(engine.stored, Some(1_100));
    assert_eq!(engine.outcome, Outcome::Succeeded);
    assert!(
        ledger
            .latest
            .repos
            .iter()
            .any(|row| row.write_pack == Some(10))
    );
    let encoded = serde_json::to_string(&ledger).unwrap();
    assert!(!encoded.contains(PRIVATE));
    assert!(encoded.contains("admin@example.com"));
    assert!(encoded.contains("Nightly backup"));

    // A repeated pass sees the same run and a waning point cache, while observing a new workload state.
    first.t += 10;
    first.ev.points.clear();
    first.ev.runs[0].ok = None;
    first.workload_protection["rows"][0]["status"] = json!("overdue");
    observe(&mut ledger, &first, vec![settled(NOW)]);
    assert_eq!(
        ledger.sessions.len(),
        4,
        "The formerly future service event is now a valid historical observation."
    );
    let engine = ledger
        .sessions
        .values()
        .find(|run| run.source == "engine")
        .unwrap();
    assert_eq!(engine.read, Some(6_000));
    assert_eq!(engine.outcome, Outcome::Succeeded);
    let change = ledger
        .changes
        .values()
        .find(|row| row.class == "workload_protection")
        .unwrap();
    assert_eq!(change.previous.as_deref(), Some("current"));
    assert_eq!(change.current.as_deref(), Some("overdue"));
    assert_eq!(
        ledger.latest.workloads[0].boot_check.as_deref(),
        Some("pass")
    );

    let detail = json!({"kind":"coverage","detail":ledger.latest.workloads[0].id});
    let drilldown = report(&ledger, detail, first.t);
    assert_eq!(table(&drilldown, "posture_history")["total"], 1);
    assert_eq!(
        table(&drilldown, "point_evidence")["rows"][0]["cells"][2],
        "pass"
    );
    let ad = report(
        &ledger,
        json!({"kind":"forests","detail":ledger.latest.forests[0].id}),
        first.t,
    );
    assert_eq!(
        table(&ad, "controllers")["rows"][0]["cells"][0],
        "dc.lab.example"
    );
    assert_eq!(table(&ad, "controllers")["rows"][0]["cells"][7], "fail");

    // A missed source cannot silently clear the confirmed baseline.
    first.t += DAY;
    first.workload_protection["source_error"] = json!(PRIVATE);
    first.workload_protection["rows"] = json!([]);
    observe(&mut ledger, &first, vec![]);
    assert_eq!(
        ledger
            .changes
            .values()
            .filter(|row| row.class == "workload_protection")
            .count(),
        1
    );
    assert!(!ledger.coverage.last_key_value().unwrap().1.evidence);

    // Older evidence ages out. A clock jump backward cannot rewrite the current observation.
    let newer = first.t + (DAYS + 1) * DAY;
    first.t = newer;
    observe(&mut ledger, &first, vec![]);
    assert!(ledger.sessions.is_empty());
    assert!(ledger.changes.is_empty());
    observe(&mut ledger, &gathered(NOW), vec![]);
    assert_eq!(ledger.latest.at, newer);
}

#[test]
fn jobs_filter_known_metrics_and_capacity_history_keep_separate_observations() {
    let mut ledger = Ledger::default();
    for index in 0..9 {
        let t = NOW - (8 - index) * DAY;
        let mut source = gathered(t);
        source.destinations["network"]["capacity"]["volumes"][0]["free_bytes"] =
            json!(400 - index * 10);
        // The fixture builds unique journal run IDs. Engine runs are repeated state by design.
        observe(&mut ledger, &source, vec![]);
    }
    let jobs = report(
        &ledger,
        json!({"kind":"jobs","basis":"engine","days":30}),
        NOW,
    );
    let row = &table(&jobs, "job_metrics")["rows"][0]["cells"];
    assert_eq!(row[1], "engine");
    assert_eq!(row[2], 1);
    assert_eq!(row[6], 100.0);
    assert_eq!(row[7], 4.0);
    assert_eq!(row[10], 1500.0);
    let no_match = report(
        &ledger,
        json!({"kind":"jobs","basis":"engine","q":"none matches"}),
        NOW,
    );
    assert_eq!(table(&no_match, "sessions")["total"], 0);
    let repositories = report(&ledger, json!({"kind":"repositories","days":30}), NOW);
    let row = &table(&repositories, "repository_capacity")["rows"][0]["cells"];
    assert_eq!(row[8], 305);
    assert_eq!(row[9], 80);
    assert_eq!(row[10], 10.0);
    assert_eq!(row[11], 31);
    let coverage = report(&ledger, json!({"kind":"coverage","days":7}), NOW);
    assert_eq!(table(&coverage, "coverage_trend")["total"], 7);
    assert_eq!(
        table(&coverage, "coverage_trend")["rows"][0]["cells"][7],
        100.0
    );
}

#[test]
fn incomplete_and_missed_work_never_raise_a_success_rate() {
    let mut source = gathered(NOW);
    source.job_view["jobs"][0]["last"]["results"]
        .as_array_mut()
        .unwrap()
        .push(json!({"member":{"name":"Missed target"},"state":"unconfirmed","missed":true}));
    source.ev.runs[0].vms.push(engine::RunVm {
        vm: "Failed target".into(),
        ok: Some(false),
        ..Default::default()
    });
    source.ev.offsite_runs.push(engine::OffsiteRunView {
        run: "partial-offsite".into(),
        started: Some(NOW - 20),
        ok: Some(true),
        scope: "production",
        pending: Some(2),
        verified: Some(5),
        ..Default::default()
    });
    source.inv.runs[0].runs.push(model::Run {
        started: NOW - 45,
        result: "condition".into(),
        ..Default::default()
    });
    let mut ledger = Ledger::default();
    observe(&mut ledger, &source, vec![]);
    let overview = report(&ledger, json!({"kind":"overview"}), NOW);
    let rows = table(&overview, "failures")["rows"].as_array().unwrap();
    assert_eq!(
        rows.iter()
            .filter(|row| row["cells"][3] == "partial")
            .count(),
        3
    );
    assert!(rows.iter().any(|row| row["cells"][3] == "skipped"));
    assert!(rows.iter().any(|row| row["cells"][4] == 1));
    assert!(rows.iter().any(|row| row["cells"][5] == 2));
    let jobs = report(
        &ledger,
        json!({"kind":"jobs","basis":"protection_job"}),
        NOW,
    );
    assert_eq!(table(&jobs, "job_metrics")["rows"][0]["cells"][6], 0.0);
}

#[test]
fn partial_and_stale_coverage_suppress_current_percentages_and_point_claims() {
    let mut source = gathered(NOW);
    source.workload_protection["rows"][0]["source_valid_until"] = json!(NOW + 5);
    source.workload_protection["rows"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name":"Unassessed","source":"vmware","object":"other","status":"unknown"}));
    let mut ledger = Ledger::default();
    observe(&mut ledger, &source, vec![]);
    let current = report(&ledger, json!({"kind":"coverage"}), NOW);
    assert!(table(&current, "coverage_trend")["rows"][0]["cells"][7].is_null());
    assert_eq!(table(&current, "coverage_trend")["rows"][0]["cells"][4], 1);
    let stale = report(
        &ledger,
        json!({"kind":"coverage","state":"succeeded"}),
        NOW + 6,
    );
    assert_eq!(table(&stale, "workloads")["total"], 0);
    let historical = report(
        &ledger,
        json!({"kind":"forests"}),
        NOW + crate::serve::api::INVENTORY_STALE_S + 1,
    );
    assert_eq!(
        table(&historical, "forest_posture")["rows"][0]["cells"][1],
        "inventory_unknown"
    );
}

#[test]
fn coverage_report_keeps_configuration_age_and_volume_retention_distinct() {
    let mut source = gathered(NOW);
    source.workload_protection["rows"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "name":"Ledger","source":"kubernetes","object":"ledger","platform":"export",
            "source_label":"Payments","status":"unknown","configuration_only":true,
            "retained_points":2,"retention_met":null,
            "policy":{"max_age_hours":24,"retention_days":7},
            "latest":{"id":"configuration-bundle","time":NOW-100}
        }));
    let mut ledger = Ledger::default();
    observe(&mut ledger, &source, vec![]);
    let report_view = report(&ledger, json!({"kind":"coverage"}), NOW);
    let trend = &table(&report_view, "coverage_trend")["rows"][0]["cells"];
    assert_eq!(trend[4], 1);
    assert!(trend[7].is_null());
    let workloads = table(&report_view, "workloads")["rows"].as_array().unwrap();
    let ledger_row = workloads
        .iter()
        .find(|row| row["cells"][0] == "Ledger")
        .unwrap();
    assert_eq!(ledger_row["cells"][2], "Kubernetes projection");
    assert_eq!(ledger_row["cells"][3], "unknown");
    assert_eq!(ledger_row["cells"][4], NOW - 100);
    assert!(ledger_row["cells"][5].is_null());
    let row = ledger
        .latest
        .workloads
        .iter()
        .find(|row| row.name == "Ledger")
        .unwrap();
    assert_eq!(row.retained, Some(2));
    let detail = report(&ledger, json!({"kind":"coverage","detail":row.id}), NOW);
    let evidence = table(&detail, "point_evidence");
    assert_eq!(evidence["title"], "Configuration bundle evidence");
    assert_eq!(evidence["rows"][0]["cells"][1], "configuration-bundle");
    assert!(evidence["rows"][0]["cells"][3].is_null());
}

#[test]
fn a_stale_controller_pin_keeps_its_own_coverage_detail_and_csv() {
    let mut gathered = gathered(NOW);
    let mut ledger = Ledger::default();
    observe(&mut ledger, &gathered, vec![]);
    let current_id = source::key(&["workload", "vcenter", "vmware", PRIVATE, "vm", PRIVATE]);
    assert_eq!(ledger.latest.workloads.len(), 1);
    assert_eq!(ledger.latest.workloads[0].id, current_id);

    gathered.workload_protection["rows"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "source":"vmware", "source_label":"vmware", "object":"vm", "platform":"vcenter",
            "scope":PRIVATE, "identity":"original-controller-uuid", "name":"Former DC",
            "status":"not_observed", "domain_controller":true
        }));
    observe(&mut ledger, &gathered, vec![]);
    assert!(ledger.latest.workload_evidence);
    assert_eq!(ledger.latest.workloads.len(), 2);
    assert_eq!(ledger.latest.workloads[0].id, current_id);
    let stale_id = &ledger.latest.workloads[1].id;
    assert_eq!(
        stale_id,
        &source::key(&[
            "workload",
            "vcenter",
            "vmware",
            PRIVATE,
            "vm",
            "original-controller-uuid"
        ])
    );

    let coverage = report(&ledger, json!({"kind":"coverage"}), NOW);
    assert_eq!(coverage["cards"][0]["value"], 1);
    assert_eq!(coverage["cards"][2]["value"], 1);
    assert_eq!(table(&coverage, "workloads")["total"], 2);
    let detail_filter = json!({"kind":"coverage","detail":stale_id});
    let detail = report(&ledger, detail_filter.clone(), NOW);
    assert_eq!(detail["title"], "Former DC protection detail");
    let workloads = table(&detail, "workloads");
    assert_eq!(workloads["total"], 1);
    assert_eq!(workloads["rows"][0]["cells"][3], "not_observed");
    let evidence = &table(&detail, "point_evidence")["rows"][0]["cells"];
    assert!(evidence[1].is_null());
    assert_eq!(evidence[4], true);
    let csv = Report::build(&ledger, serde_json::from_value(detail_filter).unwrap(), NOW)
        .csv("workloads")
        .unwrap();
    assert_eq!(csv.lines().count(), 2);
    assert!(csv.contains("\"Former DC\""));
    assert!(csv.contains("\"not_observed\""));
    assert!(!csv.contains("Web-host"));
}

#[test]
fn duplicate_workload_lineage_is_counted_once_and_marks_scope_incomplete() {
    let mut gathered = gathered(NOW);
    let rows = gathered.workload_protection["rows"].as_array_mut().unwrap();
    rows.push(rows[0].clone());
    let mut ledger = Ledger::default();
    observe(&mut ledger, &gathered, vec![]);
    assert!(!ledger.latest.workload_evidence);
    assert_eq!(ledger.latest.workloads.len(), 1);
    let coverage = report(&ledger, json!({"kind":"coverage"}), NOW);
    assert_eq!(coverage["cards"][0]["value"], 1);
    assert_eq!(table(&coverage, "workloads")["total"], 1);
}

fn replica_fixture(source: &mut Gathered) {
    let t = source.t;
    source.infrastructure["sources"][0]["valid_until"] = json!(t + 100);
    source.infrastructure["sources"].as_array_mut().unwrap().push(json!({
        "id":"destination","instance":"separate-provider","label":"West","current":true,"valid_until":t+100,"objects":[]
    }));
    source.infrastructure["replication"] = json!({"plans":[{
        "id":"replica","label":"West recovery", "origin":{"platform":"vcenter","source":"vmware","instance":PRIVATE,"label":"East"},
        "recovery":{"platform":"esxi","source":"destination","instance":"separate-provider","label":"West"},
        "active":{"side":"origin","guest":{"uid":PRIVATE,"vmware":{"object":"vm"}}},
        "copies":[{"created":t-30,"location":{"side":"recovery"},"point":{
            "snapshot":"20261215-010000_native-point","time":crate::timefmt::iso(t-50),"bytes":2048,"workload":{
                "name":"VM","label":"backup","origin":{"captured":t-2*DAY,"format":"export","kind":"vm"},
                "lineage":{"platform":"vcenter","source":"vmware","instance":PRIVATE,"object":"vm","identity":PRIVATE}
            }
        }}]
    }]});
}

#[test]
fn replica_checks_keep_old_captures_stale_and_never_infer_live_provider_readiness() {
    let mut source = gathered(NOW);
    replica_fixture(&mut source);
    let mut ledger = Ledger::default();
    observe(&mut ledger, &source, vec![]);
    let old = report(&ledger, json!({"kind":"replicas"}), NOW);
    assert_eq!(table(&old, "replicas")["rows"][0]["cells"][4], "overdue");
    source.infrastructure["replication"]["plans"][0]["copies"][0]["point"]["workload"]["origin"] =
        Value::Null;
    observe(&mut ledger, &source, vec![]);
    let prepared = report(&ledger, json!({"kind":"replicas"}), NOW);
    assert_eq!(
        table(&prepared, "replicas")["rows"][0]["cells"][4],
        "replica_unverified"
    );
    let stale = report(&ledger, json!({"kind":"replicas"}), NOW + 101);
    assert_eq!(
        table(&stale, "replicas")["rows"][0]["cells"][4],
        "inventory_unknown"
    );
    source.infrastructure["replication"]["plans"][0]["pending"] =
        json!({"step":{"op":"replicate"},"error":PRIVATE});
    observe(&mut ledger, &source, vec![]);
    let interrupted = report(&ledger, json!({"kind":"replicas","state":"attention"}), NOW);
    assert_eq!(
        table(&interrupted, "replicas")["rows"][0]["cells"][4],
        "replica_interrupted"
    );
    assert!(!interrupted.to_string().contains(PRIVATE));
}

#[test]
fn archive_and_history_respect_file_ownership_permissions_and_paths() {
    let tmp = crate::testdir::TempDir::new("report-store");
    let root = tmp.join("reports");
    let store = store::Store::test(&root);
    assert_eq!(store.ledger().unwrap().first, 0);
    let lock = store.lock().unwrap();
    assert!(store.lock().is_err());
    let mut ledger = Ledger::default();
    observe(&mut ledger, &gathered(NOW), vec![]);
    store.save_ledger(&ledger).unwrap();
    drop(lock);
    assert_eq!(store.ledger().unwrap().first, NOW);
    assert!(store.archive("../../etc/passwd").is_err());
    let file = root.join("history.json");
    let other = tmp.join("original.json");
    std::fs::rename(&file, &other).unwrap();
    symlink(&other, &file).unwrap();
    assert!(store.ledger().is_err());
    let symlink_root = tmp.join("alternate-report-root");
    symlink(&root, &symlink_root).unwrap();
    assert!(store::Store::test(&symlink_root).lock().is_err());
}

// Use the same date as the Console gallery. Keep escaping and pagination
// cases in the browser test data, and run both through the real report code.
fn gallery_coverage() -> Value {
    let now = crate::timefmt::parse_iso("2026-11-17T02:00:00Z").unwrap();
    let mut ledger = Ledger::default();
    let names = [
        "Accounts",
        "Billing",
        "Catalog",
        "Dispatch",
        "Orders",
        "Storefront",
    ];
    for (i, missed) in [2, 2, 1, 0, 0, 1, 1, 3, 2, 1, 0, 0, 0, 1]
        .into_iter()
        .enumerate()
    {
        let t = now - (13 - i as i64) * DAY;
        let mut sample = gathered(t);
        let rows: Vec<_> = names.iter().enumerate().map(|(n,name)| {
            let behind = n < missed;
            json!({
                "source":"retail", "platform":"vcenter", "source_label":"Retail site",
                "object":format!("vm-{n}"), "name":name,
                "policy":{"max_age_hours":24, "retention_days":7},
                "status": if behind {"overdue"} else {"current"},
                "retained_points":14, "retention_met":true,
                "latest":{"id":format!("point-{n}-{i}"), "time":t-3600+n as i64*30-if behind {DAY} else {0}},
                "jobs":[{"name":"Retail VMs","automatic_active":true}]
            })
        }).collect();
        sample.workload_protection["rows"] = json!(rows);
        observe(&mut ledger, &sample, Vec::new());
    }
    report(&ledger, json!({"kind":"coverage"}), now)
}

#[test]
fn ui_fixture() {
    let Some(path) = std::env::var_os("AIRGAP_REPORTING_UI") else {
        return;
    };
    let mut ledger = Ledger::default();
    for day in (0..12).rev() {
        let t = NOW - day * DAY;
        let mut source = gathered(t);
        source.destinations["network"]["capacity"]["volumes"][0]["free_bytes"] =
            json!(400 - (11 - day) * 10);
        source.ev.runs[0].run = format!("engine-at-{t}");
        source.ev.points[0].run = source.ev.runs[0].run.clone();
        source.workload_protection["rows"][0]["name"] = json!("Web-host <img src=x>");
        source.workload_protection["rows"][0]["status"] = json!("overdue");
        source.workload_protection["rows"].as_array_mut().unwrap().push(json!({
            "name":"%2fvmfs%2fvolumes%2f12345678-90abcdef-1234-567890abcdef%2fbuilder%2fbuilder.vmx",
            "source":"vmware", "source_label":"vCenter", "object":"vm-builder",
            "platform":"vcenter", "status":"unknown"
        }));
        replica_fixture(&mut source);
        for n in 0..6 {
            source.inv.runs[0].runs.push(model::Run {
                started: t - (n + 1) * 50,
                duration_s: Some(14),
                result: if n % 5 == 0 { "exit-code" } else { "success" }.into(),
                exit: String::new(),
            });
        }
        observe(&mut ledger, &source, vec![settled(t)]);
    }
    let workload_id = &ledger.latest.workloads[0].id;
    let repository_id = &ledger.latest.repos[0].id;
    let forest_id = &ledger.latest.forests[0].id;
    let replica_id = &ledger.latest.replicas[0].id;
    let session_id = ledger
        .sessions
        .values()
        .find(|row| row.source == "engine" && row.began == NOW - 30)
        .unwrap()
        .id
        .clone();
    let docs = json!({
        "now": NOW,
        "gallery_coverage": gallery_coverage(),
        "overview": report(&ledger, json!({}), NOW),
        "jobs": report(&ledger, json!({"kind":"jobs"}), NOW),
        "jobs_engine": report(&ledger, json!({"kind":"jobs","basis":"engine","days":90}), NOW),
        "jobs_detail": report(&ledger, json!({"kind":"jobs","detail":session_id}), NOW),
        "coverage": report(&ledger, json!({"kind":"coverage"}), NOW),
        "coverage_detail": report(&ledger, json!({"kind":"coverage","detail":workload_id}), NOW),
        "repositories": report(&ledger, json!({"kind":"repositories"}), NOW),
        "repositories_detail": report(&ledger, json!({"kind":"repositories","detail":repository_id}), NOW),
        "forests": report(&ledger, json!({"kind":"forests"}), NOW),
        "forests_detail": report(&ledger, json!({"kind":"forests","detail":forest_id}), NOW),
        "replicas": report(&ledger, json!({"kind":"replicas"}), NOW),
        "replicas_detail": report(&ledger, json!({"kind":"replicas","detail":replica_id}), NOW),
        "changes": report(&ledger, json!({"kind":"changes"}), NOW),
    });
    std::fs::write(path, serde_json::to_vec(&docs).unwrap()).unwrap();
}
