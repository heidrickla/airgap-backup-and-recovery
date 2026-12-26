use super::*;
use crate::engine::{EngineView, Files, load, view};
use serde_json::json;

pub(crate) const NOW: i64 = 1_798_200_000; // 2026-12-25T12:00:00Z
const WEB: &str = "20261225T080000-0a1b2c";

fn lineage(source: &str, identity: &str) -> Lineage {
    Lineage {
        platform: "server".into(),
        source: source.into(),
        instance: Some(identity.into()),
        object: "server".into(),
        identity: identity.into(),
    }
}

/// A row of `backups.json` as the engine writes it for a server.
fn row(source: &str, identity: &str, label: &str, t: i64) -> Value {
    let lineage = lineage(source, identity);
    json!({
        "snapshot":format!("{}_{}", timefmt::stamp(t), lineage.slot().unwrap()),
        "time":timefmt::iso(t), "bytes":1_250_000_000u64,
        "workload":{"lineage":lineage,"name":"web01","label":label,"consistency":"read-while-running",
            "server":{"filesystems":[{"mount":"/","kind":"ext4","read":"live","why":"unsupported","changed":1,"vanished":0}],
                "changed":1,"vanished":0}},
    })
}

fn source(id: &str, identity: &str, label: &str, address: &str) -> Value {
    json!({"id":id,"platform":"server","label":label,"address":address,"instance":identity,"current":true,
        "objects":[{"id":"server","kind":"server","name":"web01","identity":identity,"address":address,
            "job_type":"native","job_available":true,"selection":"s"}]})
}

fn job(source: &str, schedule: Value, enabled: bool, ok: Value) -> Value {
    json!({"id":"airgap-job@0123456789abcdef","name":"Backup of web01","kind":"managed","rules":[],
        "members":[{"source":source,"object":"server","selection":"s","name":"web01"}],
        "timer":{"installed":true,"enabled":enabled,"active":enabled,"schedule":schedule},"last":{"ok":ok}})
}

fn nightly() -> Value {
    json!({"days":[1,2,3,4,5,6,7],"time":"02:00","zone":"local","every_hours":0})
}

/// What a server holds that has only ever backed up one Linux server, twice.
pub(crate) struct Newcomer {
    pub files: Files,
    pub inv: Inventory,
    pub infra: Value,
    pub jobs: Value,
}

pub(crate) fn newcomer() -> Newcomer {
    let dir = crate::testdir::TempDir::new("newcomer");
    let native = [
        row(WEB, "machine-1", "10.77.0.11", NOW - 3 * 3600),
        row(WEB, "machine-1", "10.77.0.11", NOW - 3600),
    ];
    let doc = json!({"vms":{},"native":native,"native_version":1,
        "store":{"bytes_at":timefmt::iso(NOW - 3600),"path":"/var/backups/vmimages/airgap","bytes":900_000_000u64,"packs":14,
            "chunks":2100,"format":"airgap-store v1","compression":"zstd-3","cipher":"xchacha20poly1305",
            "policy":{"daily":7,"weekly":4,"monthly":6,"annual":1}},
        "health":{"space":{"scratch":{"label":"scratch","path":"/srv/airgap-scratch","mounted":false,"level":"unmounted"}},
            "damaged_snapshots":[],"unreadable_snapshots":[]}});
    std::fs::write(dir.join("backups.json"), doc.to_string()).unwrap();
    let mut inv = Inventory {
        generated: NOW - 60,
        monitored: Some(crate::model::Monitored {
            store: true,
            local_disk: true,
            ..Default::default()
        }),
        ..Default::default()
    };
    inv.engine.listed = true;
    inv.engine.snapshots = native
        .iter()
        .map(|p| p["snapshot"].as_str().unwrap().into())
        .collect();
    let points: Vec<_> = native
        .iter()
        .map(|p| {
            json!({"snapshot":p["snapshot"],"time":p["time"],"committed":p["time"],"bytes":p["bytes"],
                "name":"web01","source":WEB,"source_label":"web01","object":"server","identity":"machine-1",
                "instance":"machine-1","platform":"server","consistency":"read-while-running",
                "restore":{"label":"A folder on this backup server","revision":"local"},
                "server":p["workload"]["server"]})
        })
        .collect();
    Newcomer {
        files: load(&dir.0),
        inv,
        infra: json!({"choices":[],"sources":[source(WEB, "machine-1", "web01", "10.77.0.11")],
            "native_points":points,"replication":{"plans":[]}}),
        jobs: json!({"admin":true,"jobs":[job(WEB, nightly(), true, json!(true))]}),
    }
}

fn seen(n: &Newcomer) -> EngineView {
    let mut ev = view(&n.files, &n.inv, "", vec![]);
    name(&mut ev.systems, &n.infra);
    ev
}

fn rows(ev: &EngineView, infra: &Value, jobs: &Value) -> Vec<Asset> {
    let mut assets = vec![];
    merge_assets(&mut assets, &ev.systems, infra, jobs, NOW);
    assets
}

#[test]
fn only_the_whole_shape_is_a_connected_system() {
    let digest = "0123456789abcdef0123456789abcdef01234567";
    assert!(is_slot(&format!("native-{digest}")));
    // What restores a VM refuses it as well.
    assert!(crate::media::non_vm_snapshot(&format!(
        "20261225-110000_native-{digest}"
    )));
    assert!(!crate::media::non_vm_snapshot("20261225-110000_native-app"));
    for vm in [
        "native-app".to_string(),
        digest.to_string(),
        format!("native-{digest}0"),
        format!("native-{}", digest.to_uppercase()),
        format!("my-native-{digest}"),
    ] {
        assert!(!is_slot(&vm), "{vm}");
    }
}

#[test]
fn a_connected_server_is_one_system_by_name_and_never_a_vm() {
    let n = newcomer();
    let ev = seen(&n);
    assert!(ev.points.is_empty() && ev.vms.is_empty());
    assert_eq!(ev.systems.len(), 2);
    let newest = &ev.systems[0];
    assert_eq!(
        (newest.name.as_str(), newest.kind, newest.group),
        ("web01", "Linux server", "computer")
    );
    assert_eq!(newest.address.as_deref(), Some("10.77.0.11"));
    assert_eq!(newest.time, Some(NOW - 3600));
    assert!(newest.files);
    // Its runs are in the chart, with a size nobody recorded.
    let runs: usize = ev.activity.iter().map(|h| h.runs).sum();
    let unknown: usize = ev.activity.iter().map(|h| h.unknown).sum();
    // The chart is cut by the clock of the machine the test runs on.
    let recent = (timefmt::now() - NOW).abs() < 14 * DAY && timefmt::now() >= NOW;
    if recent {
        assert_eq!((runs, unknown), (2, 2));
    }

    let mut assets = vec![];
    crate::engine::merge_assets(&mut assets, &ev, NOW);
    assert!(assets.is_empty());
    merge_assets(&mut assets, &ev.systems, &n.infra, &n.jobs, NOW);
    let [web] = &assets[..] else {
        panic!("{assets:?}");
    };
    assert_eq!(
        (web.name.as_str(), web.kind.as_str()),
        ("web01", "Linux server")
    );
    assert_eq!((web.points, web.last_good), (2, Some(NOW - 3600)));
    assert_eq!((web.objective_s, web.state.as_str()), (Some(2 * DAY), "ok"));
    assert_eq!(web.note, "2 backups");
    assert_eq!(web.address.as_deref(), Some("10.77.0.11"));
}

#[test]
fn the_runs_of_connected_systems_are_counted_beside_the_engines() {
    let point = |t| SystemPoint {
        run: timefmt::stamp(t),
        bytes: (t == NOW - 3600).then_some(894),
        ..Default::default()
    };
    let lines = [json!({"started":timefmt::iso(NOW - 7200),"ok":true,"stored_bytes":5})];
    let systems = [point(NOW - 7200), point(NOW - 3600), point(NOW - 40 * DAY)];
    let hours = crate::engine::activity(&lines, &systems, NOW);
    let sum = |of: fn(&crate::engine::ActivityHour) -> usize| hours.iter().map(of).sum::<usize>();
    assert_eq!(
        (sum(|h| h.runs), sum(|h| h.unknown), sum(|h| h.systems)),
        (3, 2, 2)
    );
    // What a system holds is known, and is not what the store grew by.
    assert_eq!(hours.iter().map(|h| h.stored_bytes).sum::<u64>(), 5);
    assert_eq!(hours.iter().map(|h| h.system_bytes).sum::<u64>(), 894);
}

#[test]
fn the_target_follows_the_schedule() {
    let limit = |days: &[u8], every_hours| {
        target(&Schedule {
            days: days.into(),
            time: "02:00".into(),
            zone: "local".into(),
            every_hours,
        })
    };
    assert_eq!(limit(&[1, 2, 3, 4, 5, 6, 7], 0), 2 * DAY);
    assert_eq!(limit(&[1, 2, 3, 4, 5, 6, 7], 6), 12 * 3600);
    assert_eq!(limit(&[3], 0), 8 * DAY);
    // Friday to Monday is the longest wait.
    assert_eq!(limit(&[1, 2, 3, 4, 5], 0), 4 * DAY);
    assert_eq!(limit(&[1, 3], 8), 6 * DAY);
}

#[test]
fn a_system_is_overdue_waiting_or_without_a_target_as_its_job_says() {
    let mut n = newcomer();
    let ev = seen(&n);
    let state = |ev: &EngineView, infra: &Value, jobs: Value| {
        let assets = rows(ev, infra, &json!({"jobs":[jobs]}));
        assert_eq!(assets.len(), 1, "{assets:?}");
        (assets[0].state.clone(), assets[0].note.clone())
    };
    let every = |hours: u8| json!({"days":[1,2,3,4,5,6,7],"time":"02:00","zone":"local","every_hours":hours});
    let mut late = seen(&n);
    for p in &mut late.systems {
        p.time = p.time.map(|t| t - 2 * DAY);
    }
    assert_eq!(
        state(&late, &n.infra, job(WEB, nightly(), true, json!(true))).0,
        "bad"
    );
    assert_eq!(
        state(&ev, &n.infra, job(WEB, every(1), true, json!(true))).0,
        "ok"
    );
    assert_eq!(
        state(&ev, &n.infra, job(WEB, nightly(), false, json!(true))),
        ("off".into(), "Not on a schedule".into())
    );
    assert_eq!(
        state(
            &ev,
            &json!({"sources":[]}),
            job(WEB, nightly(), true, json!(true))
        ),
        ("off".into(), "No longer connected".into())
    );
    // While the inventory is not current it does not say how a job reads the server.
    n.infra["sources"][0]["objects"][0]["job_type"] = Value::Null;
    assert_eq!(
        state(&ev, &n.infra, job(WEB, nightly(), true, json!(true))).0,
        "ok"
    );

    let mut n = newcomer();
    n.files = Files::default();
    n.inv.engine.snapshots.clear();
    let none = seen(&n);
    assert_eq!(
        state(&none, &n.infra, job(WEB, nightly(), true, Value::Null)),
        ("pending".into(), "Waiting for its first backup".into())
    );
    assert_eq!(
        state(&none, &n.infra, job(WEB, nightly(), true, json!(false))),
        ("bad".into(), "No backup yet".into())
    );
}

#[test]
fn the_listing_decides_what_is_in_the_store() {
    let mut n = newcomer();
    // Deleted from the store, and the index not written again yet.
    let old = n.inv.engine.snapshots.remove(0);
    assert!(seen(&n).systems.iter().all(|p| p.snapshot != old));
    // Filed after the listing was read.
    n.inv.engine.snapshots.clear();
    n.inv.generated = NOW - 2 * 3600;
    assert_eq!(seen(&n).systems.len(), 1);

    // Listed and not in the index: the backup is there, by the name its system has.
    let mut n = newcomer();
    let slot = lineage(WEB, "machine-1").slot().unwrap();
    n.inv
        .engine
        .snapshots
        .push(format!("{}_{slot}", timefmt::stamp(NOW - 600)));
    let ev = seen(&n);
    assert_eq!(ev.systems.len(), 3);
    assert!(ev.points.is_empty());
    assert_eq!(
        (ev.systems[0].name.as_str(), ev.systems[0].bytes),
        ("web01", None)
    );
    n.files = Files::default();
    n.infra = json!({});
    let ev = seen(&n);
    assert_eq!(ev.systems[0].name, "Connected system");
    assert!(ev.points.is_empty());
}

#[test]
fn cleaning_up_after_a_connected_system_leaves_no_vm_behind() {
    let mut n = newcomer();
    let slot = lineage(WEB, "machine-1").slot().unwrap();
    n.files.lines.insert(
        "runs.jsonl".into(),
        vec![
            json!({"started":timefmt::iso(NOW - 7200),"ok":true,"requested":["Netbox"],
            "retention":{"deleted":[format!("20261201-020000_{slot}"), "20261201-020000_Old-VM"]}}),
        ],
    );
    let names: Vec<_> = crate::engine::backup_history(&n.files, &[])
        .into_iter()
        .collect();
    assert_eq!(names, ["Netbox", "Old-VM"]);
}

#[test]
fn a_request_names_the_system_and_not_its_place_in_the_store() {
    let n = newcomer();
    let ev = seen(&n);
    let mut text = format!("download /srv/notes.txt from {}", ev.systems[0].snapshot);
    say(&mut text, &ev.systems);
    assert_eq!(text, "download /srv/notes.txt from web01");
    let mut other = "download /srv/notes.txt from 20261224-020000_app".to_string();
    say(&mut other, &ev.systems);
    assert_eq!(other, "download /srv/notes.txt from 20261224-020000_app");
}

#[test]
fn two_systems_of_one_name_show_their_addresses() {
    let mut n = newcomer();
    let other = "20261225T090000-0a1b2d";
    n.infra["sources"].as_array_mut().unwrap().push(source(
        other,
        "machine-2",
        "web01",
        "10.77.0.12",
    ));
    let slot = lineage(other, "machine-2").slot().unwrap();
    n.inv
        .engine
        .snapshots
        .push(format!("{}_{slot}", timefmt::stamp(NOW - 7200)));
    let names: BTreeSet<_> = seen(&n).systems.into_iter().map(|p| p.name).collect();
    assert_eq!(
        names.into_iter().collect::<Vec<_>>(),
        ["web01 (10.77.0.11)", "web01 (10.77.0.12)"]
    );
}

#[test]
fn a_server_that_backs_up_vms_gets_no_row_it_did_not_have() {
    let infra = json!({"sources":[{"id":"primary","platform":"vcenter","label":"vCenter","instance":"vc-1",
        "objects":[{"id":"vm-1","kind":"vm","name":"Netbox","identity":"u-1","job_type":"engine","selection":"s"}]}]});
    let jobs = json!({"jobs":[{"id":"engine","kind":"engine","rules":[],"last":{"ok":true},
        "members":[{"source":"primary","object":"vm-1","selection":"s","name":"Netbox"}],
        "timer":{"enabled":true,"schedule":nightly()}}]});
    let before = vec![Asset {
        name: "Netbox".into(),
        kind: "engine snapshot".into(),
        last_good: None,
        points: 0,
        target: "engine store".into(),
        objective_s: None,
        state: "off".into(),
        note: String::new(),
        compression: String::new(),
        compression_note: String::new(),
        address: None,
    }];
    let mut assets = before.clone();
    merge_assets(&mut assets, &[], &infra, &jobs, NOW);
    assert_eq!(assets, before);
    assert!(!json!(before).to_string().contains("address"));
}
