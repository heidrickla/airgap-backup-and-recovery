use super::*;
use crate::cleanup_plan::{tests as made, *};
use std::collections::BTreeMap;

const NOW: i64 = 1_800_000_000;
const INSTANCE: &str = "11111111-1111-1111-1111-111111111111";
const UUID: &str = "22222222-2222-2222-2222-222222222222";

fn infra() -> Value {
    json!({"sources": [{
        "id": "s1", "platform": "vcenter", "label": "vCenter", "instance": INSTANCE, "current": true, "error": null,
        "objects": [
            {"id": "vm-1", "kind": "vm", "name": "web-new", "identity": UUID},
            {"id": "vm-2", "kind": "vm", "name": "lab", "identity": null},
            {"id": "host-1", "kind": "host", "name": "esx1"},
        ],
    }]})
}

fn jobs() -> Value {
    json!({"jobs": [
        {"id": "airgap-engine-backup", "kind": "engine", "name": "Nightly", "rules": [],
         "members": [{"source": "s1", "object": "vm-1", "selection": "x", "name": "web"}]},
        {"id": "ha-config-sync", "kind": "service", "name": "HA"},
    ]})
}

#[test]
fn a_renamed_member_counts_under_both_names() {
    let mut j = jobs();
    let other = json!({"source": "p1", "object": "100", "selection": "x", "name": "pve"});
    j["jobs"][0]["members"].as_array_mut().unwrap().push(other);
    let mut i = infra();
    let pve = json!({"id": "p1", "platform": "proxmox", "label": "PVE", "objects": []});
    i["sources"].as_array_mut().unwrap().push(pve);
    let f = facts(&i, &j);
    assert_eq!((f.problem.as_deref(), f.stale.len()), (None, 0));
    let web = &f.members[0];
    assert_eq!(
        (web.name.as_str(), web.today.as_deref()),
        ("web", Some("web-new"))
    );
    assert!(web.identity.is_some() && web.job == "Nightly" && web.vmware);
    assert!(!f.members[1].vmware && f.members[1].name == "pve");
    assert_eq!(f.known.len(), 2, "hosts are not systems");
}

#[test]
fn a_system_taken_off_the_list_still_exists() {
    let known = |i: &Value| {
        let f = facts(i, &json!({"jobs": []}));
        f.known
            .into_iter()
            .map(|k| (k.name, k.identity))
            .collect::<Vec<_>>()
    };
    let mut hidden = infra();
    let source = &mut hidden["sources"][0];
    let mut vm = source["objects"].as_array_mut().unwrap().remove(0);
    vm["original"] = json!("web-new");
    vm["name"] = json!("Web, as shown");
    source["removed"] = json!([vm]);
    let (mut before, mut after) = (known(&infra()), known(&hidden));
    before.sort_by(|a, b| a.0.cmp(&b.0));
    after.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(before, after);
}

/// Two Linux servers, a Proxmox VM and a volume, as the inventory shows them.
fn mixed() -> Value {
    let server = |id: &str, name: &str| {
        json!({"id": id, "connection": format!("sys-{id}"), "platform": "server", "label": name,
            "instance": format!("m-{id}"), "current": true, "error": null,
            "objects": [{"id": "server", "kind": "server", "name": format!("{name}.lan"), "identity": format!("m-{id}"), "job_type": "native"}]})
    };
    json!({"sources": [
        server("w", "web01"),
        server("n", "nas"),
        {"id": "p", "platform": "proxmox", "label": "PVE", "instance": "c1", "objects": [
            {"id": "qemu:101", "kind": "vm", "name": "mail", "identity": "gen-1", "job_type": "native"},
            {"id": "node/a", "kind": "node", "name": "a"},
        ]},
        {"id": "v", "platform": "storage", "label": "Photos", "instance": "zfs:7",
            "storage": {"driver": "zfs", "name": "photos", "target": "tank/photos"}, "previous_slots": ["zfs-pictures"],
            "objects": [{"id": "volume", "kind": "volume", "name": "Photos", "identity": "7"}]},
    ]})
}

fn one_job(source: &str, object: &str) -> Value {
    // Paused and without a schedule: whoever made the job still counts on it.
    json!({"jobs": [{"id": "job-1", "kind": "managed", "name": "Nightly", "rules": [],
        "timer": {"installed": false, "enabled": false},
        "members": [{"source": source, "object": object, "selection": "x", "name": "m"}]}]})
}

fn slot(platform: &str, source: &str, instance: &str, object: &str, identity: &str) -> String {
    let l = Lineage {
        platform: platform.into(),
        source: source.into(),
        instance: Some(instance.into()),
        object: object.into(),
        identity: identity.into(),
    };
    l.slot().unwrap()
}

#[test]
fn a_member_is_known_by_what_the_store_calls_its_backups() {
    let of = |i: &Value, source: &str, object: &str| {
        let mut f = facts(i, &one_job(source, object));
        assert_eq!(f.problem, None);
        f.members.remove(0).native
    };
    let web = slot("server", "w", "m-w", "server", "m-w");
    let mail = slot("proxmox", "p", "c1", "qemu:101", "gen-1");
    let n = of(&mixed(), "w", "server");
    assert_eq!((n.slots, n.unknown), ([web.clone()].into(), false));
    assert_eq!(n.names, ["web01", "web01.lan"]);
    assert_eq!(of(&mixed(), "p", "qemu:101").slots, [mail].into());
    let volume = of(&mixed(), "v", "volume");
    let both = ["zfs-photos", "zfs-pictures"].map(String::from);
    assert_eq!((volume.slots, volume.unknown), (both.into(), false));
    // Off the list it is the same system.
    let mut hidden = mixed();
    let rows = hidden["sources"][0]["objects"].take();
    hidden["sources"][0]["objects"] = json!([]);
    hidden["sources"][0]["removed"] = rows;
    assert_eq!(of(&hidden, "w", "server").slots, [web].into());
    // One that is gone, or that does not say which machine it is, has no slot anybody knows.
    let gone = of(&mixed(), "p", "qemu:102");
    assert!(gone.unknown && gone.slots.is_empty());
    assert_eq!(
        (gone.source.as_str(), gone.object.as_str()),
        ("p", "qemu:102")
    );
    assert!(of(&mixed(), "nowhere", "server").unknown);
    let mut mute = mixed();
    mute["sources"][2]["objects"][0]["identity"] = Value::Null;
    assert!(of(&mute, "p", "qemu:101").unknown);
    // These never write under a slot: a workstation, and a VM the engine saves by its name.
    mute["sources"][2]["objects"][0]["job_type"] = json!("workstation");
    assert!(!of(&mute, "p", "qemu:101").unknown);
    assert!(!of(&infra(), "s1", "vm-2").unknown);
    assert!(!of(&infra(), "unresolved", "old").unknown);
    let mut primary = infra();
    assert!(of(&primary, "s1", "vm-9").unknown);
    primary["sources"][0]["primary"] = json!(true);
    assert!(!of(&primary, "s1", "vm-9").unknown);
    let f = facts(&mixed(), &json!({"jobs": []}));
    assert_eq!(f.connected.len(), 4, "a node is no system");
}

#[test]
fn what_backs_a_system_up_without_a_job_counts_too() {
    let none = || Ok(vec![]);
    let with = |i: &Value, programs: &[&str], site, plans| {
        let mut f = facts(i, &json!({"jobs": []}));
        let programs = programs.iter().map(|p| (*p).into()).collect();
        beside_jobs(&mut f, i, &programs, site, plans);
        f
    };
    let jobs = |f: &Facts| -> Vec<String> { f.members.iter().map(|m| m.job.clone()).collect() };
    assert!(jobs(&with(&mixed(), &[], none(), Ok(vec![]))).is_empty());
    let f = with(&mixed(), &["sys-n"], none(), Ok(vec![]));
    assert_eq!(jobs(&f), ["its own backup program"]);
    let nas = slot("server", "n", "m-n", "server", "m-n");
    assert_eq!(f.members[0].native.slots, [nas.clone()].into());
    for route in ["job", "workstation"] {
        let mut i = mixed();
        i["sources"][1]["objects"][0]["job_type"] = json!(route);
        let f = with(&i, &[], none(), Ok(vec![]));
        assert_eq!(jobs(&f), ["its own backup service"], "{route}");
    }
    let site = Ok(vec![("Archive".into(), "lvm-archive".into())]);
    let f = with(&mixed(), &[], site, Ok(vec![]));
    assert_eq!(jobs(&f), ["the site file"]);
    assert_eq!(f.members[0].native.slots, ["lvm-archive".into()].into());
    let f = with(&mixed(), &[], Err("x".into()), Ok(vec![]));
    assert!(f.members[0].native.unknown && f.problem.is_none());
    let f = with(&mixed(), &[], none(), Ok(vec![("DR".into(), [nas].into())]));
    assert_eq!(jobs(&f), ["the replica plan DR"]);
    let f = with(&mixed(), &[], none(), Err("no plans".into()));
    assert_eq!(f.problem.as_deref(), Some("no plans"));
}

#[test]
fn anything_unreadable_about_jobs_or_servers_is_said_and_never_read_as_empty() {
    let problem = |i: &Value, j: &Value| facts(i, j).problem;
    let mut j = jobs();
    j["jobs"][0]["membership_error"] = json!("bad rule");
    assert!(problem(&infra(), &j).unwrap().contains("Nightly"));
    assert!(problem(&infra(), &json!({"error": "x", "jobs": []})).is_some());
    assert!(problem(&infra(), &json!({})).is_some());
    assert!(problem(&json!({"error": "x"}), &jobs()).is_some());
    for (field, value) in [
        ("current", json!(false)),
        ("current", Value::Null),
        ("error", json!("no answer")),
    ] {
        let mut i = infra();
        i["sources"][0][field] = value;
        assert_eq!(facts(&i, &jobs()).stale, ["vCenter"], "{field}");
    }
}

fn record() -> Record {
    let file = File {
        bucket: "archive".into(),
        key: "airgap-store/snapshots/PRIVATE".into(),
        versions: vec![Version {
            id: "PRIVATE-ID".into(),
            bytes: 7,
            uploaded: 0,
            hide: false,
            compliance_until_ms: None,
            lock: Lock::Until(NOW + DAY),
            hold: Some(false),
        }],
    };
    Record {
        id: "act".into(),
        by: "sam".into(),
        at: NOW,
        rule: None,
        scope: None,
        choices: vec![Choice {
            id: "u".into(),
            name: "PRIVATE".into(),
            kind: Kind::Engine,
            system: "old".into(),
            time: 0,
            cover: Cover::Unsure { jobs: vec![] },
            local: None,
            at: NOW + DAY,
        }],
        about: BTreeSet::new(),
        steps: vec![Step {
            stage: Stage::Lead,
            of: Some("u".into()),
            file,
            at: NOW + DAY,
        }],
        done: Done::default(),
        note: None,
        checked: None,
        told: Default::default(),
    }
}

#[test]
fn a_person_is_reminded_only_when_no_kept_key_does_it() {
    let mut q = Queue {
        records: vec![record()],
        ..Queue::default()
    };
    assert!(reminders(&q, NOW).is_empty(), "still locked");
    assert_eq!(reminders(&q, NOW + DAY).len(), 1);
    q.kept_keys.insert("archive".into());
    assert!(reminders(&q, NOW + DAY).is_empty());
    assert!(
        reminders(&q, NOW + 2 * DAY)[0]
            .title
            .contains("not removed on time")
    );
}

#[test]
fn the_page_never_gets_a_path_or_a_version() {
    let q = Queue {
        records: vec![record()],
        ..Queue::default()
    };
    let doc = page(None, &q, &[], false, NOW);
    assert!(!doc.to_string().contains("PRIVATE"), "{doc}");
    assert_eq!(
        doc["queue"][0]["later"],
        json!([{"at": NOW + DAY, "bytes": 7}])
    );
}

#[test]
fn the_list_leads_with_systems_no_job_covers() {
    let unit = |system: &str, day: i64, packs: Vec<u32>, kind| Unit {
        id: format!("{system}{day}"),
        kind,
        name: format!("{day}"),
        system: system.into(),
        label: system.into(),
        identity: None,
        native: None,
        time: NOW - day * DAY,
        uploaded: NOW - day * DAY,
        good: true,
        unread: false,
        problem: None,
        lead: vec![],
        rest: vec![],
        packs,
        local: None,
    };
    let file = |key: &str, bytes, lock| File {
        bucket: "archive".into(),
        key: key.into(),
        versions: vec![Version {
            id: format!("PRIVATE-{key}"),
            bytes,
            uploaded: 0,
            hide: false,
            compliance_until_ms: None,
            lock,
            hold: Some(false),
        }],
    };
    let mut units = vec![
        unit("old", 40, vec![0], Kind::Engine),
        unit("old", 39, vec![0], Kind::Engine),
        unit("web", 30, vec![0, 1], Kind::Engine),
        unit("web", 1, vec![0], Kind::Engine),
    ];
    for (i, u) in units.iter_mut().enumerate() {
        u.lead = vec![file(
            &format!("PRIVATE/{i}"),
            10,
            Lock::Until(NOW + (i as i64 + 1) * DAY),
        )];
    }
    let here = Local {
        bytes: 10,
        packs: vec![],
        hold: None,
        map: String::new(),
        mounted: false,
        uncopied: false,
    };
    units[3].local = Some(here);
    let pack = |n: u32| Pack {
        name: format!("PRIVATE{n}"),
        remote: Some(file(&format!("PRIVATE/p{n}"), 1000, Lock::Free)),
        local: None,
    };
    let e = Evidence {
        at: NOW,
        repos: vec![Repo {
            id: "r".into(),
            bucket: Some("archive".into()),
            blocked: None,
            units,
            packs: vec![pack(0), pack(1)],
        }],
        ..Evidence::default()
    };
    let f = facts(&infra(), &jobs());
    let s = survey::survey(&e, &f, NOW);
    assert_eq!(s.systems[0].name, "old");
    let later: BTreeMap<i64, u64> = s.systems[0]
        .sums
        .later
        .iter()
        .map(|l| (l.at, l.bytes))
        .collect();
    assert_eq!(
        later,
        BTreeMap::from([(NOW + DAY, 10), (NOW + 2 * DAY, 10)])
    );
    assert_eq!(s.systems[0].sums.stays[0].bytes, 1000, "shared with web");
    assert_eq!(
        s.systems[1].points[0].places,
        ["This server", "B2 bucket archive"]
    );
    assert!(s.systems[1].points[0].blocked.is_some());
    assert_eq!(
        (
            s.groups.len(),
            s.groups[0].id.as_str(),
            s.groups[0].points.len()
        ),
        (1, "old-points", 1)
    );
    assert!(!serde_json::to_string(&s).unwrap().contains("PRIVATE"));
}

/// The documents the browser test shows, written beside `AIRGAP_UI_FIXTURE`: the real survey,
/// review and page shapes over a made-up estate.
#[test]
fn ui_fixture() {
    let now = crate::timefmt::parse_iso("2026-11-17T02:00:00Z").unwrap();
    const GB: u64 = 1_000_000_000;
    struct Made {
        now: i64,
        repos: Vec<Repo>,
    }
    impl Made {
        fn file(&self, bucket: &str, key: String, bytes: u64, unlock: i64) -> File {
            File {
                bucket: bucket.into(),
                versions: vec![Version {
                    id: format!("PRIVATE-{key}"),
                    bytes,
                    uploaded: 0,
                    hide: false,
                    compliance_until_ms: None,
                    lock: if unlock > 0 {
                        Lock::Until(self.now + unlock * DAY)
                    } else {
                        Lock::Free
                    },
                    hold: Some(false),
                }],
                key,
            }
        }
        /// A backup with one pack of its own and, when `shared`, the pack every point uses.
        fn add(
            &mut self,
            repo: usize,
            kind: Kind,
            system: &str,
            (day, gb, unlock): (i64, u64, i64),
            here: bool,
            shared: bool,
        ) {
            let n = self.repos[repo].packs.len() as u32;
            let bucket = self.repos[repo].bucket.clone().unwrap();
            let key = format!("PRIVATE/{repo}/{system}/{day}");
            let pack = Pack {
                name: format!("PRIVATE{repo}-{n}"),
                remote: Some(self.file(&bucket, format!("{key}/pack"), gb * GB, unlock)),
                local: here.then_some(gb * GB),
            };
            let packs = if shared { vec![0, n] } else { vec![n] };
            let unit = Unit {
                id: crate::repository::checksum(key.as_bytes())[..24].into(),
                kind,
                name: key.clone(),
                system: system.into(),
                label: system.into(),
                identity: None,
                native: None,
                time: self.now - day * DAY,
                uploaded: self.now - day * DAY,
                good: true,
                unread: false,
                problem: None,
                lead: vec![self.file(&bucket, format!("{key}/lead"), 4_000_000, unlock)],
                rest: vec![],
                packs: packs.clone(),
                local: here.then(|| Local {
                    bytes: 4_000_000,
                    packs,
                    hold: None,
                    map: String::new(),
                    mounted: false,
                    uncopied: false,
                }),
            };
            self.repos[repo].packs.push(pack);
            self.repos[repo].units.push(unit);
        }
    }
    let repo = |id: &str, bucket: &str| Repo {
        id: id.into(),
        bucket: Some(bucket.into()),
        blocked: None,
        units: vec![],
        packs: vec![],
    };
    let mut m = Made {
        now,
        repos: vec![
            repo("store", "example-archive"),
            repo("desk", "example-archive"),
            repo("test", "example-archive"),
            repo("images", "example-images"),
        ],
    };
    let shared = m.file("example-archive", "PRIVATE/shared".into(), 9 * GB, 12);
    m.repos[0].packs.push(Pack {
        name: "PRIVATE-shared".into(),
        remote: Some(shared),
        local: Some(9 * GB),
    });
    for (day, gb, unlock, here) in [(63, 14, 5, true), (70, 12, 3, false), (77, 9, 0, false)] {
        m.add(
            0,
            Kind::Engine,
            "Old research",
            (day, gb, unlock),
            here,
            true,
        );
    }
    m.add(3, Kind::Image, "Old research", (66, 48, 0), false, false);
    m.add(0, Kind::Engine, "Lab gateway", (38, 6, 0), false, true);
    m.add(3, Kind::Image, "Lab gateway", (41, 9, 0), false, false);
    let old_server = made::server("sys-1", "m-1", "web01");
    let server = made::server("sys-2", "m-2", "nas");
    let again = made::server("sys-3", "m-3", "Media server");
    let earlier = made::server("sys-0", "m-3", "media");
    let lost = made::server("sys-4", "m-4", "Build box");
    for (n, days) in [
        (&old_server, [12, 19]),
        (&server, [1, 8]),
        (&again, [1, 2]),
        (&earlier, [20, 27]),
        (&lost, [6, 13]),
    ] {
        for day in days {
            m.add(
                0,
                Kind::Engine,
                n.slots.first().unwrap(),
                (day, 3, 0),
                true,
                true,
            );
            let u = m.repos[0].units.last_mut().unwrap();
            u.label.clone_from(&n.names[0]);
            u.native = Some(n.clone());
        }
    }
    for day in [1, 2, 30, 44, 58] {
        let new = day < 3;
        let unlock = if new { 13 } else { 0 };
        m.add(0, Kind::Engine, "CertManager", (day, 2, unlock), new, true);
        m.add(0, Kind::Engine, "netbox", (day, 3, unlock), new, true);
    }
    let desk = "Design workstation";
    m.add(1, Kind::Workstation, desk, (1, 210, 13), false, false);
    m.add(1, Kind::Workstation, desk, (52, 180, 0), false, false);
    m.add(2, Kind::Test, "nvme-a", (33, 21, 0), false, false);
    m.add(2, Kind::Test, "nvme-b", (34, 14, 0), false, false);
    for u in &mut m.repos[2].units {
        u.label = format!("Speed test of {}", u.system);
    }
    let e = Evidence {
        at: now - 1200,
        repos: m.repos,
        managed: vec![
            Managed {
                bucket: "example-images".into(),
                label: "vcenter-dr".into(),
                files: 3,
                bytes: 5 * GB,
            },
            Managed {
                bucket: "example-images".into(),
                label: "device-config".into(),
                files: 40,
                bytes: 61_000_000,
            },
        ],
        ..Evidence::default()
    };
    let member = |name: &str| made::member(name, None, "Nightly backup");
    let lost = Native {
        unknown: true,
        machine: None,
        slots: BTreeSet::new(),
        ..lost
    };
    let f = Facts {
        members: vec![
            member("CertManager"),
            member("netbox"),
            made::runs(server, "Servers"),
            made::runs(again, "Servers"),
            made::runs(lost, "Build box daily"),
        ],
        known: vec![Known {
            name: "Lab gateway".into(),
            identity: None,
        }],
        ..Facts::default()
    };
    let s = survey::survey(&e, &f, now);
    assert!(s.groups.iter().map(|g| g.id.as_str()).eq([
        "old-points",
        "replaced-runs",
        "finished-tests"
    ]));
    let points = |name: &str| -> BTreeSet<String> {
        let system = s.systems.iter().find(|x| x.name == name).unwrap();
        system
            .points
            .iter()
            .filter(|p| p.blocked.is_none())
            .map(|p| p.id.clone())
            .collect()
    };
    let both = &points("Old research") | &points("Lab gateway");
    let reviews: Vec<Value> = [points("Old research"), points("Lab gateway"), both]
        .iter()
        .map(|ids| json!({"ids": ids, "review": reviewed(&plan(&e, &f, now, ids).unwrap(), &Queue::default())}))
        .collect();
    let waiting = |id: &str, system: &str, dates: &[(i64, u64)]| {
        let mut r = record();
        r.id = id.into();
        r.at = now - 6 * DAY;
        r.choices[0].system = system.into();
        r.steps = dates
            .iter()
            .map(|(day, gb)| {
                let mut s = record().steps.remove(0);
                s.file.bucket = "example-archive".into();
                s.file.versions[0].bytes = gb * GB;
                s.at = now + day * DAY;
                s
            })
            .collect();
        r
    };
    let q = Queue {
        records: vec![
            waiting(
                "20261111T020000-aaaaaa",
                "Print server",
                &[(4, 11), (9, 24)],
            ),
            waiting("20261105T020000-bbbbbb", "Old mail", &[(-1, 7)]),
        ],
        ..Queue::default()
    };
    let receipt: Receipt = serde_json::from_value(json!({
        "id": "20261101T020000-cccccc", "by": "sam", "at": now - 16 * DAY, "rule": null,
        "systems": ["Test bench"], "done": Done::default(), "freed": 31 * GB, "left": [],
        "proven": true, "note": null, "cancelled": false,
    }))
    .unwrap();
    let mut receipt = receipt;
    receipt.done.local = vec!["PRIVATE".into()];
    receipt.done.removed = vec![Gone {
        bucket: "example-archive".into(),
        key: "PRIVATE".into(),
        version: "PRIVATE".into(),
        bytes: 31 * GB,
    }];
    let backup = |system: &str, days: i64| Backup {
        system: system.into(),
        time: now - days * DAY,
    };
    receipt.backups = vec![backup("Test bench", 80), backup("Test bench", 73)];
    let mut by_rule = receipt.clone();
    by_rule.id = "timer-20261114-020000".into();
    by_rule.at = now - 2 * DAY;
    by_rule.rule = Some("Old copies in B2 that this server no longer keeps".into());
    by_rule.systems = vec!["CertManager".into(), "netbox".into()];
    by_rule.done.local.clear();
    by_rule.backups = vec![backup("CertManager", 95), backup("netbox", 93)];
    let receipts = [by_rule, receipt];
    let doc = json!({"view": page(Some(s), &q, &receipts, false, now), "reviews": reviews,
        "ask": keys::ask(&["example-archive", "example-images"].map(|b| (b.into(), 0)).into(), Keep::ThisRun)});
    assert!(!doc.to_string().contains("PRIVATE"));
    if let Some(out) = std::env::var_os("AIRGAP_UI_FIXTURE") {
        let out = Path::new(&out).with_file_name("cleanup.json");
        std::fs::write(out, doc.to_string()).unwrap();
    }
}

/// A key is asked for only where one is needed, and never for a review that no longer holds.
#[test]
fn a_key_is_asked_for_only_where_nothing_kept_can_delete() {
    let (mut e, f) = crate::cleanup_plan::tests::fixture();
    let now = crate::cleanup_plan::tests::NOW;
    let ids = crate::cleanup_plan::tests::ids(&e, &[0, 1]);
    let mut q = Queue::default();
    let remove = |e: &Evidence, keep_key| {
        let p = plan(e, &f, now, &ids).unwrap();
        Task::Remove {
            points: ids.iter().cloned().collect(),
            digest: p.digest,
            confirm: p.confirm,
            keep_key,
        }
    };
    let archive = BTreeSet::from(["archive".to_owned()]);
    let wanted = |t: &Task, e: &Evidence, f: &Facts, q: &Queue, now| {
        wanted(t, e, f, q, now).map(|w| w.into_keys().collect::<BTreeSet<_>>())
    };
    let task = remove(&e, false);
    assert_eq!(wanted(&task, &e, &f, &q, now).unwrap(), archive);
    q.kept_keys.insert("archive".into());
    assert!(wanted(&task, &e, &f, &q, now).unwrap().is_empty());
    q.kept_keys.clear();
    // Everything locked: a key only when it is to stay for later.
    let lock = Lock::Until(now + DAY);
    for u in &mut e.repos[0].units {
        u.lead[0].versions[0].lock = lock;
    }
    assert!(
        wanted(&task, &e, &f, &q, now).is_err(),
        "a changed review asks for nothing"
    );
    assert!(
        wanted(&remove(&e, false), &e, &f, &q, now)
            .unwrap()
            .is_empty()
    );
    assert_eq!(wanted(&remove(&e, true), &e, &f, &q, now).unwrap(), archive);
    // The queue asks when a lock has ended, a rule at once.
    q.records.push(record());
    assert!(wanted(&Task::Due {}, &e, &f, &q, NOW).unwrap().is_empty());
    assert_eq!(
        wanted(&Task::Due {}, &e, &f, &q, NOW + DAY).unwrap(),
        archive
    );
    let rule = |scope: &str| Task::Rule {
        scope: scope.into(),
        days: 30,
    };
    assert_eq!(
        wanted(&rule("old-points"), &e, &f, &q, now).unwrap(),
        archive
    );
    // No key is asked for, or made, when the engine would refuse the rule.
    let ctx = Ctx::new(&e, &f, now);
    let id = |c: fn(&Cover) -> bool| {
        let (key, _) = ctx.systems.iter().find(|(_, s)| c(&s.cover)).unwrap();
        system_id(key)
    };
    let retired = rule(&id(|c| matches!(c, Cover::Retired { .. })));
    assert_eq!(wanted(&retired, &e, &f, &q, now).unwrap(), archive);
    let covered = rule(&id(|c| matches!(c, Cover::Covered { .. })));
    let refused = wanted(&covered, &e, &f, &q, now).unwrap_err();
    assert!(refused.contains("is backed up by"), "{refused}");
    assert!(wanted(&rule("nothing"), &e, &f, &q, now).is_err());
    q.records.clear();
    q.rules.push(Rule {
        scope: "old-points".into(),
        name: "Old copies".into(),
        days: 30,
        by: "sam".into(),
        at: now,
    });
    assert!(wanted(&Task::Due {}, &e, &f, &q, now).unwrap().is_empty());
    q.rules_note = Some("The rule did not run.".into());
    assert_eq!(wanted(&Task::Due {}, &e, &f, &q, now).unwrap(), archive);
}

#[test]
fn a_made_key_that_ends_too_soon_is_replaced() {
    let (mut e, f) = crate::cleanup_plan::tests::fixture();
    let now = crate::cleanup_plan::tests::NOW;
    let ids = crate::cleanup_plan::tests::ids(&e, &[0, 1]);
    for u in &mut e.repos[0].units {
        u.lead[0].versions[0].lock = Lock::Until(now + 20 * DAY);
    }
    let p = plan(&e, &f, now, &ids).unwrap();
    let mut q = Queue {
        kept_keys: BTreeSet::from(["archive".into()]),
        ..Queue::default()
    };
    let task = Task::Remove {
        points: ids.iter().cloned().collect(),
        digest: p.digest.clone(),
        confirm: p.confirm.clone(),
        keep_key: true,
    };
    let needs = |q: &Queue| wanted(&task, &e, &f, q, now).unwrap().remove("archive");
    let short = |q: &Queue| reviewed(&p, q)["key_short"].clone();
    // A key a person made has no known end.
    assert_eq!((needs(&q), short(&q)), (None, json!([])));
    q.made_keys.insert("archive".into(), now + 34 * DAY);
    assert_eq!((needs(&q), short(&q)), (None, json!([])));
    q.made_keys.insert("archive".into(), now + 19 * DAY);
    assert_eq!((needs(&q), short(&q)), (Some(34 * DAY), json!(["archive"])));
    // An earlier removal that waits longer counts too, and a rule needs the longest.
    let mut waiting = record();
    waiting.steps[0].at = now + 40 * DAY;
    q.records.push(waiting);
    assert_eq!(needs(&q), Some(54 * DAY));
    let rule = Rule {
        scope: "old-points".into(),
        name: "Old copies".into(),
        days: 30,
        by: "sam".into(),
        at: now,
    };
    let turn_on = Task::Rule {
        scope: rule.scope.clone(),
        days: 30,
    };
    let for_rule = |q: &Queue| wanted(&turn_on, &e, &f, q, now).unwrap().remove("archive");
    q.made_keys.insert("archive".into(), now + 100 * DAY);
    assert_eq!((needs(&q), for_rule(&q)), (None, Some(999 * DAY)));
    q.rules.push(rule);
    assert_eq!(needs(&q), Some(999 * DAY));
    q.made_keys.insert("archive".into(), now + 500 * DAY);
    assert_eq!((needs(&q), for_rule(&q)), (None, None));
}

#[test]
fn an_unfinished_run_always_has_the_hourly_check_behind_it() {
    let went = |queues, said: Res<String>, ctl: Res<()>| {
        let steps = std::cell::RefCell::new(vec![]);
        let run = || {
            steps.borrow_mut().push("run");
            said
        };
        let turn_on = || {
            steps.borrow_mut().push("on");
            ctl
        };
        let out = followed(queues, run, turn_on);
        (steps.into_inner(), out)
    };
    let ok = || Ok("Done.".to_owned());
    // The engine queued its work and then lost B2. Whatever came of a run, the check stays on,
    // since another request may just have queued something.
    let (steps, out) = went(true, Err("B2 did not answer".into()), Ok(()));
    assert_eq!(steps, ["on", "run"]);
    assert_eq!(out.unwrap_err(), "B2 did not answer");
    assert_eq!(went(true, ok(), Ok(())).0, ["on", "run"]);
    // Looking, cancelling and withdrawing queue nothing.
    assert_eq!(went(false, ok(), Ok(())).0, ["run"]);
    let (steps, out) = went(true, ok(), Err("no systemd".into()));
    assert_eq!(steps, ["on"], "nothing starts that nobody would finish");
    assert!(out.unwrap_err().contains("Nothing was deleted"));
}

#[test]
fn rules_and_people_do_not_push_each_other_out() {
    let line = |n: usize, rule: Option<&str>| {
        json!({"id": format!("r{n}"), "by": "sam", "at": n, "rule": rule, "systems": ["old"],
            "backups": [{"system": "old", "time": 5}], "done": Done::default(), "freed": 0,
            "left": [], "proven": true, "note": null, "cancelled": false})
        .to_string()
    };
    let mut lines = vec![line(0, None)];
    lines.extend((1..40).map(|n| line(n, Some("Old copies"))));
    let shown = recent(&lines.join("\n"));
    assert_eq!(shown.len(), RECEIPTS + 1);
    assert_eq!((shown[0].at, shown[RECEIPTS].at), (39, 0));
    let page = page(None, &Queue::default(), &shown, false, NOW);
    assert_eq!(page["receipts"][0]["backups"][0]["system"], "old");
}
