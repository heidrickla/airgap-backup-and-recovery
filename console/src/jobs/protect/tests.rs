use super::*;
use crate::plan::{Offer, State, System, Way};

const VC: &str = "20261212T192138-ab1234";
const PC: &str = "20261212T192138-ab1235";

fn member(source: &str, object: &str) -> Member {
    Member {
        source: source.into(),
        object: object.into(),
        selection: "a".repeat(64),
        name: "web01".into(),
    }
}

fn job(name: &str, members: Vec<Member>) -> Job {
    Job {
        name: name.into(),
        window_minutes: 90,
        members,
        rules: vec![],
        options: BackupOptions::default(),
        coverage: coverage::Policy::default(),
        destinations: vec![],
    }
}

/// web01, reached as a VM and by its own login.
fn web() -> Known {
    let offer = |source: &str, object: &str, method: &str, way| Offer {
        source: source.into(),
        object: object.into(),
        method: method.into(),
        way,
        state: State::Ready,
    };
    let bind = |source, object, method: &str| Binding {
        method: method.into(),
        member: member(source, object),
        revision: String::new(),
        assigned: true,
        checked: true,
    };
    Known {
        plan: System {
            source: VC.into(),
            object: "vm-1".into(),
            name: "web01".into(),
            running: Some(true),
            often_off: false,
            bytes: Some(40_000_000_000),
            offers: vec![
                offer(PC, "server", "native", Way::Files { snapshot: None }),
                offer(VC, "vm-1", "engine", Way::ChangedBlocks),
            ],
        },
        kind: "VMware VM",
        label: "Lab".into(),
        address: None,
        note: None,
        bindings: vec![bind(VC, "vm-1", "engine"), bind(PC, "server", "native")],
        connections: vec!["lab-vcenter".into(), "sys-1a2b3c4d".into()],
        program: None,
        reached: vec![(VC.into(), "vm-1".into()), (PC.into(), "server".into())],
    }
}

fn nas() -> Destination {
    Destination {
        id: "nas".into(),
        name: "NAS".into(),
        kind: Kind::Share,
        role: Role::Working,
        first: None,
        beside: None,
        issue: None,
        free_bytes: None,
    }
}

fn facts(jobs: Vec<(String, Job)>) -> Facts {
    let jobs: Jobs = jobs.into_iter().collect();
    Facts {
        systems: vec![web()],
        members: jobs
            .iter()
            .map(|(id, j)| (id.clone(), Ok(j.members.clone())))
            .collect(),
        sources: BTreeMap::new(),
        jobs,
        destinations: vec![nas()],
        disks: vec![],
        copies: BTreeSet::new(),
        keeps: plan::KEEPS,
        enrolled: Enrolled {
            revision: "0".repeat(32),
            ..Enrolled::default()
        },
    }
}

fn timers(facts: &Facts, next: &str) -> BTreeMap<String, Value> {
    facts
        .jobs
        .keys()
        .map(|id| {
            let schedule =
                json!({"days":[1,2,3,4,5,6,7],"time":"04:00","zone":"local","every_hours":0});
            (
                id.clone(),
                json!({"installed":true,"enabled":true,"next":next,"schedule":schedule}),
            )
        })
        .collect()
}

fn plan_of(facts: &Facts, choice: &str) -> Value {
    let timers = timers(facts, "Sat 2026-12-26 02:00:00 CST");
    compose(facts, &facts.systems[0], "nas", choice, &timers)
        .unwrap()
        .view
}

fn request(facts: &Facts) -> Protect {
    let view = plan_of(facts, "");
    Protect {
        source: VC.into(),
        object: "vm-1".into(),
        destination: "nas".into(),
        method: format!("{VC}|vm-1|engine"),
        schedule: serde_json::from_value(view["schedule"].clone()).unwrap(),
        revision: view["revision"].as_str().unwrap().into(),
    }
}

fn accept(request: &Protect, facts: &Facts) -> Res<(Binding, Method)> {
    let timers = timers(facts, "Sat 2026-12-26 02:00:00 CST");
    request.accept(compose(
        facts,
        &facts.systems[0],
        &request.destination,
        &request.method,
        &timers,
    )?)
}

#[test]
fn a_new_system_gets_the_best_way_every_night() {
    let facts = facts(vec![]);
    let view = plan_of(&facts, "");
    assert_eq!(view["ready"], true);
    assert_eq!(view["method"]["method"], "engine");
    assert_eq!(view["alternatives"][0]["method"], "native");
    assert_eq!(view["schedule"]["time"], "02:00");
    assert_eq!(view["schedule"]["days"].as_array().unwrap().len(), 7);
    assert_eq!(view["copies"], json!(["NAS"]));
    accept(&request(&facts), &facts).unwrap();
}

#[test]
fn a_system_reached_another_way_later_still_has_one_job() {
    // The job was made when web01 was known only by its own login.
    let id = own_id(PC, "server");
    let facts = facts(vec![(
        id.clone(),
        job("Backup of web01", vec![member(PC, "server")]),
    )]);
    match own(&facts.jobs, &facts.systems[0]) {
        Own::Made(found, _) => assert_eq!(found, id),
        _ => panic!("the job was not found again"),
    }
    let view = plan_of(&facts, "");
    // It keeps the way and the time it has until the person changes them.
    assert_eq!(view["method"]["method"], "native");
    assert_eq!(view["schedule"]["time"], "04:00");
    // Choosing the VM image moves the same job over.
    let saved = &facts.jobs[&id];
    let moved = job_for(
        Some(saved),
        "web01",
        member(VC, "vm-1"),
        Some("nas".into()),
        &facts.jobs,
    );
    assert_eq!(moved.members, [member(VC, "vm-1")]);
    assert_eq!(moved.window_minutes, 90, "settings made in Jobs stay");
    assert_eq!(moved.destinations, ["nas"]);
}

#[test]
fn only_a_verified_backup_of_this_system_counts_as_done() {
    let own = own_id(VC, "vm-1");
    let facts = facts(vec![
        (
            own.clone(),
            job("Backup of web01", vec![member(VC, "vm-1")]),
        ),
        (
            ENGINE.into(),
            job("VM backups", vec![member(VC, "vm-1"), member(VC, "vm-2")]),
        ),
    ]);
    let row = |object: &str, state: &str| json!({"member":member(VC, object),"state":state,"attempt":110});
    let last =
        |rows: Vec<Value>, ok: bool| json!({"started":100,"time":160,"ok":ok,"results":rows});
    let seen = |running, mine: Value, others: Value| {
        let runs = BTreeMap::from([
            (own.clone(), (running, mine)),
            (ENGINE.to_string(), (running, others)),
        ]);
        let view = start_view(&facts, &runs)["systems"][0].clone();
        (
            view["job"]["run"]["state"].clone(),
            view["in_jobs"][0]["state"].clone(),
        )
    };
    // The job is saved, and nothing ran yet.
    assert_eq!(
        seen(false, Value::Null, Value::Null),
        (Value::Null, Value::Null)
    );
    for (state, expected) in [
        ("done", "done"),
        ("failed", "failed"),
        ("missing", "failed"),
        ("unconfirmed", "failed"),
        ("queued", "sent"),
    ] {
        // The other system of the shared job says nothing about this one.
        let shared = last(vec![row("vm-2", "done"), row("vm-1", state)], false);
        assert_eq!(
            seen(false, last(vec![row("vm-1", state)], false), shared),
            (json!(expected), json!(expected)),
            "{state}"
        );
    }
    let half = last(vec![row("vm-1", "done"), row("vm-2", "running")], false);
    assert_eq!(seen(true, Value::Null, half).1, "done");
    let new = last(vec![row("vm-2", "done")], true);
    assert_eq!(seen(false, Value::Null, new).1, Value::Null);
}

#[test]
fn a_new_job_needs_room_and_an_old_one_does_not() {
    let full = |own: Option<&str>| {
        let mut jobs: Vec<_> = (0..MAX_JOBS - usize::from(own.is_some()))
            .map(|n| {
                (
                    format!("airgap-job@{n:016x}"),
                    job(&format!("Job {n}"), vec![]),
                )
            })
            .collect();
        jobs.extend(own.map(|id| (id.to_string(), job("Mine", vec![member(VC, "vm-1")]))));
        facts(jobs)
    };
    let none_left = full(None);
    let error = accept(&request(&none_left), &none_left).err().unwrap();
    assert!(
        error.contains("256 jobs") && error.contains("Open Jobs"),
        "{error}"
    );
    // Another job that has this system does not hide the limit.
    let mut shared = full(None);
    let covered = shared.jobs.keys().next().unwrap().clone();
    shared.members.insert(covered, Ok(vec![member(VC, "vm-1")]));
    assert!(accept(&request(&shared), &shared).is_err());
    let own = own_id(VC, "vm-1");
    let mine = full(Some(&own));
    accept(&request(&mine), &mine).unwrap();
    assert!(admit(&mine.jobs, &own).is_ok() && admit(&mine.jobs, "").is_err());
}

#[test]
fn the_way_stays_while_a_job_cannot_say_whom_it_backs_up() {
    let too_many = "This job selects more than 128 systems.";
    let ruled = |source: &str| {
        let rule = json!({"source":source,"kind":"folder","id":"f","label":"Dev","exclude":false});
        let folder = Job {
            rules: vec![serde_json::from_value(rule).unwrap()],
            ..job("Folder", vec![])
        };
        let mut facts = facts(vec![(ENGINE.into(), folder)]);
        facts.members.insert(ENGINE.into(), Err(too_many.into()));
        let offers = &mut facts.systems[0].plan.offers;
        let other = Offer {
            method: "job.lab".into(),
            way: Way::Service,
            ..offers[1].clone()
        };
        offers.push(other);
        facts.systems[0].bindings.push(Binding {
            method: "job.lab".into(),
            member: member(VC, "vm-1"),
            revision: String::new(),
            assigned: false,
            checked: true,
        });
        facts
    };
    let ask = |facts: &Facts, method: &str| {
        let method = format!("{VC}|vm-1|{method}");
        let mut asked = request(facts);
        asked.revision = plan_of(facts, &method)["revision"].as_str().unwrap().into();
        asked.method = method;
        accept(&asked, facts)
    };
    let unclear = ruled(VC);
    // The way it uses now changes nothing for that job.
    ask(&unclear, "engine").unwrap();
    assert!(
        plan_of(&unclear, "")["steps"]
            .to_string()
            .contains("cannot tell")
    );
    let error = ask(&unclear, "job.lab").err().unwrap();
    assert!(
        error.contains("“Folder”") && error.contains(too_many),
        "{error}"
    );
    // A rule about another source cannot choose this system.
    ask(&ruled("20261212T192138-ab9999"), "job.lab").unwrap();
}

#[test]
fn only_the_job_made_for_one_system_goes_with_it() {
    let id = own_id(VC, "vm-1");
    let mine = || job("Backup of web01", vec![member(VC, "vm-1")]);
    let check = |jobs: Vec<(String, Job)>, own: Option<&str>, running: bool| {
        unused_source(&jobs.into_iter().collect(), VC, own, |_| running)
    };
    check(vec![(id.clone(), mine())], Some(&id), false).unwrap();
    let error = check(vec![(id.clone(), mine())], None, false).unwrap_err();
    assert!(error.contains("Backup of web01"));
    let error = check(vec![(id.clone(), mine())], Some(&id), true).unwrap_err();
    assert!(error.contains("is running"));
    // Not when another job needs the system as well, or the job backs up more by now.
    let night = (ENGINE.to_string(), job("Nightly", vec![member(VC, "vm-1")]));
    let both = vec![(id.clone(), mine()), night.clone()];
    assert!(
        check(both, Some(&id), false)
            .unwrap_err()
            .contains("Nightly")
    );
    let mut wider = mine();
    wider.members.push(member(VC, "vm-2"));
    assert!(check(vec![(id.clone(), wider)], Some(&id), false).is_err());
    // A job made in Jobs is never deleted, whatever the request says.
    assert!(check(vec![night], Some(ENGINE), false).is_err());

    // Only the job of what is leaving: a request cannot name the job of another system.
    let jobs = Jobs::from([(id.clone(), mine())]);
    let drop = |object: &str| may_drop(&jobs, &id, |m| m.object == object, |_| false).unwrap();
    assert!(drop("vm-1") && !drop("vm-2"));

    // Moved to another way to read the same machine, it is still this machine's job.
    let first = own_id(PC, "server");
    assert!(!made_for_one(&first, &mine(), &[]));
    assert!(made_for_one(&first, &mine(), &[web()]));

    let mut facts = facts(vec![(id.clone(), mine())]);
    facts.sources.insert("sys-1a2b3c4d".into(), vec![VC.into()]);
    assert_eq!(
        facts.using("sys-1a2b3c4d"),
        [json!({"id":id,"name":"Backup of web01","only_this":true})]
    );
    assert!(facts.using("sys-0000000e").is_empty());
}

#[test]
fn a_job_that_got_other_systems_is_left_alone() {
    let id = own_id(VC, "vm-1");
    let facts = facts(vec![(
        id,
        job("Web servers", vec![member(VC, "vm-1"), member(VC, "vm-2")]),
    )]);
    let view = plan_of(&facts, "");
    assert_eq!(view["ready"], false);
    let text = view["steps"].to_string();
    assert!(text.contains("Web servers") && text.contains("Open Jobs"));
    assert!(accept(&request(&facts), &facts).is_err());
}

#[test]
fn a_system_another_job_covers_is_not_scheduled_twice_or_switched_over() {
    let facts = facts(vec![(
        ENGINE.into(),
        job("VM backups", vec![member(VC, "vm-1")]),
    )]);
    let view = plan_of(&facts, "");
    assert_eq!(view["schedule"], Value::Null);
    assert_eq!(view["ready"], true);
    assert!(view["steps"].to_string().contains("also in “VM backups”"));
    // Another way on the same Inventory entry would change what that job does.
    let mut known = web();
    known.plan.offers.push(Offer {
        method: "job.lab".into(),
        way: Way::Service,
        ..known.plan.offers[1].clone()
    });
    let mut other = facts;
    other.systems = vec![known];
    let view = plan_of(&other, &format!("{VC}|vm-1|job.lab"));
    assert_eq!(view["ready"], false);
    assert!(
        view["method"]["missing"]
            .as_str()
            .unwrap()
            .contains("VM backups")
    );
}

#[test]
fn a_plan_that_changed_since_it_was_shown_is_refused() {
    let shown = facts(vec![]);
    let asked = request(&shown);
    accept(&asked, &shown).unwrap();
    for (what, change) in [
        (
            "identity",
            (|f| f.systems[0].bindings[0].member.selection = "b".repeat(64)) as fn(&mut Facts),
        ),
        ("access", |f| {
            f.systems[0].bindings[0].revision = "later".into()
        }),
        ("another job", |f| {
            let j = job("Night", vec![member(VC, "vm-1")]);
            f.members.insert(ENGINE.into(), Ok(j.members.clone()));
            f.jobs.insert(ENGINE.into(), j);
        }),
        ("where backups go first", |f| {
            f.destinations[0].id = "other".into()
        }),
    ] {
        let mut now = facts(vec![]);
        change(&mut now);
        let mut asked = asked.clone();
        asked.destination.clone_from(&now.destinations[0].id);
        assert!(accept(&asked, &now).is_err(), "{what}");
    }
}

#[test]
fn a_plan_that_is_not_ready_is_refused_with_what_to_do() {
    let mut facts = facts(vec![]);
    facts.destinations[0].issue = Some("Switch it on.".into());
    let error = accept(&request(&facts), &facts).err().unwrap();
    assert!(error.contains("NAS cannot be used") && error.contains("Switch it on."));
    facts.destinations[0].issue = None;
    let mut asked = request(&facts);
    asked.destination = "gone".into();
    assert!(accept(&asked, &facts).is_err());
    asked = request(&facts);
    asked.method = format!("{VC}|vm-1|ssh");
    assert!(accept(&asked, &facts).is_err());
}

#[test]
fn leaving_the_schedule_out_is_an_error_and_null_means_only_when_asked() {
    let facts = facts(vec![]);
    let mut body = serde_json::to_value(crate::validate::Action::Protect(request(&facts))).unwrap();
    assert_eq!(body["kind"], "protect");
    let read = |v: &Value| serde_json::from_value::<crate::validate::Action>(v.clone());
    read(&body).unwrap();
    body["schedule"] = Value::Null;
    read(&body).unwrap();
    body["password"] = json!("x");
    assert!(read(&body).is_err());
    body.as_object_mut().unwrap().remove("password");
    body.as_object_mut().unwrap().remove("schedule");
    assert!(read(&body).is_err());
}

#[test]
fn a_job_saved_before_it_could_choose_a_place_reads_and_writes_the_same() {
    let old = json!({"name":"Nightly","window_minutes":240,"members":[],"options":{},
        "coverage":{"max_age_hours":24,"retention_days":0,"automatic":false}});
    let read: Job = serde_json::from_value(old).unwrap();
    assert!(read.destinations.is_empty());
    assert!(
        !serde_json::to_string(&read)
            .unwrap()
            .contains("destinations")
    );
}

#[test]
fn a_new_job_gets_a_free_name_that_fits() {
    let all = Jobs::from([("x".into(), job("backup of WEB01", vec![]))]);
    let made = |name: &str| job_for(None, name, member(VC, "vm-1"), None, &all);
    assert_eq!(made("web01").name, "Backup of web01 (2)");
    assert_eq!(made("db").name, "Backup of db");
    assert!(made("db").destinations.is_empty());
    let long = made(&"ü".repeat(200)).name;
    assert!(long.len() <= 96 && long.starts_with("Backup of ü"));
}

#[test]
fn a_saved_job_keeps_its_settings_and_enrolls_nobody_once_its_system_changes() {
    let mut saved = job("Mine", vec![member(PC, "server")]);
    saved.coverage.automatic = true;
    saved.window_minutes = 30;
    let again = |object: &str| {
        let member = if object == "vm-1" {
            member(VC, object)
        } else {
            member(PC, object)
        };
        job_for(
            Some(&saved),
            "web01",
            member,
            Some("nas".into()),
            &Jobs::new(),
        )
    };
    let same = again("server");
    assert_eq!((same.name.as_str(), same.window_minutes), ("Mine", 30));
    assert_eq!(same.destinations, ["nas"]);
    assert!(same.coverage.automatic);
    assert!(!again("vm-1").coverage.automatic);
}

#[test]
fn a_run_is_described_by_its_own_result() {
    let last = |state: &str| {
        json!({"started":100,"time":160,"ok":state=="done",
        "results":[{"state":state,"attempt":110,"message":"text"}]})
    };
    for (running, state, expected) in [
        (true, "waiting", "starting"),
        (true, "running", "running"),
        (false, "done", "done"),
        (false, "queued", "sent"),
        (false, "failed", "failed"),
        (false, "missing", "failed"),
        (false, "unconfirmed", "failed"),
    ] {
        let view = run_view(running, &last(state), Some(0));
        assert_eq!(view["state"], expected);
        assert_eq!(view["started"], 110);
        assert_eq!(view["finished"].is_null(), running);
        assert!(view["stored_bytes"].is_null());
    }
    assert_eq!(run_view(false, &Value::Null, None), Value::Null);
    assert_eq!(run_view(true, &Value::Null, None)["state"], "starting");
    assert_eq!(
        run_view(
            false,
            &json!({"ok":false,"message":"Service result: timeout"}),
            None
        )["state"],
        "failed"
    );
}

#[test]
fn a_cloud_place_and_missing_disks_are_listed_as_what_they_are() {
    let network = json!({"current":"abc","capacity":{"usable_bytes":5,"error":null},"targets":[
        {"id":"abc","kind":"nfs","label":"NFS at /mnt/nas","path":"/mnt/nas/x","available":true},
        {"id":"def","kind":"cifs","label":"CIFS at /mnt/old","path":"/mnt/old/x","available":false}]});
    let mut registry = cloud::Registry::default();
    registry.profiles.insert(
        "0123456789abcdef".into(),
        cloud::Profile {
            connection: "b2".into(),
            name: "Offsite".into(),
            prefix: "x".into(),
            binding: cloud::Connection::B2 {
                credential: "B2".into(),
            },
        },
    );
    let list = destinations(&registry, &network, &Enrolled::default(), "");
    assert_eq!(
        list.iter()
            .map(|d| (d.name.as_str(), d.role, d.issue.is_some()))
            .collect::<Vec<_>>(),
        [
            ("NFS at /mnt/nas", Role::Working, false),
            ("CIFS at /mnt/old", Role::Other, true),
            ("Offsite", Role::Other, false),
        ]
    );
    assert_eq!(list[0].free_bytes, Some(5));
    registry.primary = Some("0123456789abcdef".into());
    let list = destinations(&registry, &network, &Enrolled::default(), "");
    assert_eq!(list[0].name, "Offsite");
    assert_eq!(list[0].role, Role::Working);
    assert!(list.iter().all(|d| d.id != "abc"));
    // Each backup is on the share before it is in the cloud, and needs both.
    assert_eq!(list[0].first.as_deref(), Some("NFS at /mnt/nas"));
    assert_eq!(list[0].issue, None);
    let mut off = network.clone();
    off["targets"][0]["available"] = json!(false);
    let list = destinations(&registry, &off, &Enrolled::default(), "");
    let issue = list[0].issue.as_deref().unwrap();
    assert!(issue.contains("NFS at /mnt/nas first") && issue.contains("switched on"));
    let mut facts = facts(vec![]);
    facts.destinations = destinations(&registry, &network, &Enrolled::default(), "");
    let timers = BTreeMap::new();
    let made = compose(&facts, &facts.systems[0], "0123456789abcdef", "", &timers).unwrap();
    assert_eq!(made.view["copies"], json!(["NFS at /mnt/nas", "Offsite"]));
    assert!(made.ready);
    // The working copy Airgap makes on this server's own disk is no network share.
    let own = json!({"current":"abc","targets":[{"id":"abc","kind":"disk",
        "label":"This server's own disk at /","path":"/var/lib/x","available":true}]});
    let registry = cloud::Registry::default();
    let list = destinations(&registry, &own, &Enrolled::default(), "");
    assert_eq!((list[0].kind, list[0].role), (Kind::Disk, Role::Working));
}

#[test]
fn nothing_is_started_on_a_computer_that_backs_itself_up() {
    let mut facts = facts(vec![]);
    facts.systems[0].plan.often_off = true;
    facts.systems[0].plan.offers.push(Offer {
        source: PC.into(),
        object: "server".into(),
        method: "program".into(),
        way: Way::Computer,
        state: State::Installed,
    });
    let mut request = request(&facts);
    request.method = format!("{PC}|server|program");
    assert!(
        accept(&request, &facts)
            .unwrap_err()
            .contains("its own backups")
    );
}

#[test]
fn what_a_person_connected_is_listed_once_under_its_own_name() {
    let mount = |name: &str, path: &str, from| Mount {
        name: name.into(),
        path: path.into(),
        from,
    };
    let cloud = |name: &str| crate::enrolled::Cloud {
        name: name.into(),
        binding: cloud::Connection::B2 {
            credential: "DST_0000000C".into(),
        },
    };
    let disk = MountSource::Disk {
        filesystem: "ext4".into(),
        uuid: "u".into(),
    };
    let nfs = MountSource::Nfs {
        address: "nas.example".into(),
        export: "/backups".into(),
    };
    let mut enrolled = Enrolled::default();
    enrolled.mounts.insert(
        "dst-0000000a".into(),
        mount("Backup disk", "/mnt/airgap/a", disk),
    );
    enrolled
        .mounts
        .insert("dst-0000000b".into(), mount("NAS", "/mnt/airgap/b", nfs));
    enrolled
        .clouds
        .insert("dst-0000000c".into(), cloud("Offsite"));
    enrolled
        .clouds
        .insert("dst-0000000d".into(), cloud("Second bucket"));
    let network = json!({"current":"abc","capacity":{"usable_bytes":5,"error":null},"targets":[
        {"id":"abc","kind":"network","label":"Selected","path":"/mnt/airgap/a/airgap-store","available":true}]});
    let mut registry = cloud::Registry::default();
    registry.profiles.insert(
        "0000000c0000000c".into(),
        cloud::Profile {
            connection: "dst-0000000c".into(),
            name: "Offsite, renamed since".into(),
            prefix: "x".into(),
            binding: cloud("Offsite").binding,
        },
    );
    let seen = |registry: &cloud::Registry, table: &str| {
        destinations(registry, &network, &enrolled, table)
            .into_iter()
            .map(|d| (d.id, d.kind, d.role == Role::Working, d.issue.is_some()))
            .collect::<Vec<_>>()
    };
    let there = "30 1 0:50 / /mnt/airgap/b rw - nfs4 nas.example:/backups rw";
    let row = |id: &str, kind, working, issue| (id.to_string(), kind, working, issue);
    assert_eq!(
        seen(&registry, there),
        [
            row("dst-0000000a", Kind::Disk, true, false),
            row("dst-0000000b", Kind::Share, false, false),
            row("dst-0000000c", Kind::Cloud, false, false),
            row("dst-0000000d", Kind::Cloud, false, false),
        ]
    );
    // A share that is not mounted is not usable, however well it was set up.
    assert!(seen(&registry, "")[1].3);
    // With the cloud chosen first, the disk only holds its working files.
    registry.primary = Some("0000000c0000000c".into());
    let first = seen(&registry, there);
    assert_eq!(first[0], row("dst-0000000c", Kind::Cloud, true, false));
    assert!(first.iter().all(|d| d.0 != "dst-0000000a"));
}

#[test]
fn two_places_on_one_machine_are_said_to_be_lost_together() {
    let share = |address: &str, path: &str| Mount {
        name: format!("Share {path}"),
        path: format!("/mnt/airgap/{path}").into(),
        from: MountSource::Nfs {
            address: address.into(),
            export: format!("/{path}"),
        },
    };
    let disk = |path: &str| Mount {
        from: MountSource::Disk {
            filesystem: "ext4".into(),
            uuid: "u".into(),
        },
        ..share("", path)
    };
    let beside = |first: Mount, second: Mount, table: &str| {
        let path = first.path.join("airgap-store");
        let network = json!({"current":"abc","targets":[
            {"id":"abc","kind":"network","path":path,"available":true}]});
        let mut enrolled = Enrolled::default();
        enrolled.mounts.insert("dst-0000000a".into(), first);
        enrolled.mounts.insert("dst-0000000b".into(), second);
        let all = destinations(&cloud::Registry::default(), &network, &enrolled, table);
        assert_eq!(all[0].beside, None, "the first place is beside nothing");
        all[1].beside.clone()
    };
    let first = Some("Share a".to_string());
    assert_eq!(
        beside(share("NAS.example", "a"), share("nas.example", "b"), ""),
        first
    );
    assert_eq!(
        beside(share("nas.example", "a"), share("other", "b"), ""),
        None
    );
    assert_eq!(beside(disk("a"), disk("b"), ""), first);
    assert_eq!(beside(disk("a"), share("nas.example", "b"), ""), None);
    // One NAS, added by its name and by its number.
    let table = "30 1 0:50 / /mnt/airgap/a rw - nfs4 nas.example:/a rw,addr=192.0.2.7\n\
        31 1 0:51 / /mnt/airgap/b rw - cifs //192.0.2.7/b rw,username=x,addr=192.0.2.7";
    assert_eq!(
        beside(share("nas.example", "a"), share("192.0.2.7", "b"), table),
        first
    );
    // A share an administrator mounted by hand has no name here but the one in the table.
    let network = json!({"current":"abc","targets":[
        {"id":"abc","kind":"nfs4","label":"NFS","path":"/mnt/old/airgap-store","available":true}]});
    let mut enrolled = Enrolled::default();
    enrolled
        .mounts
        .insert("dst-0000000b".into(), share("nas.example", "b"));
    let table = "9 1 0:50 / /mnt/old rw - nfs4 nas.example:/old rw";
    let all = destinations(&cloud::Registry::default(), &network, &enrolled, table);
    assert_eq!(all[1].beside.as_deref(), Some("NFS"));
}

#[test]
fn a_cloud_alone_gets_a_working_copy_on_the_disk_the_plan_names() {
    let mut site = facts(vec![]);
    let cloud = Destination {
        id: "dst-0000000c".into(),
        name: "Offsite".into(),
        kind: Kind::Cloud,
        role: Role::Other,
        ..nas()
    };
    site.destinations = vec![cloud.clone()];
    let disk = |mount: &str, free| Local {
        mount: mount.into(),
        system: mount == "/",
        total: 4_000_000_000_000,
        free,
    };
    site.disks = vec![
        disk("/", 3_000_000_000_000),
        disk("/data", 2_000_000_000_000),
    ];
    let seen = |site: &Facts| {
        let made = compose(site, &site.systems[0], &cloud.id, "", &BTreeMap::new()).unwrap();
        (made.ready, made.view["copies"].clone(), made.revision)
    };
    // An archive that takes no single job's copies is refused, and nothing is made for it.
    assert!(!seen(&site).0);
    assert!(first_store(&site, Some(&cloud), false).is_none());

    site.copies = BTreeSet::from([cloud.id.clone()]);
    let (ready, copies, on_data) = seen(&site);
    assert!(ready);
    assert_eq!(
        copies,
        json!(["A working copy on this server, in /data", "Offsite"])
    );
    assert!(first_store(&site, Some(&cloud), false).is_some());
    assert!(first_store(&site, Some(&cloud), true).is_none());
    // It would go to another disk now, so the plan has to be looked at again.
    site.disks.pop();
    assert_ne!(seen(&site).2, on_data);
    site.disks.clear();
    assert!(!seen(&site).0);

    site.destinations.push(nas());
    assert!(seen(&site).0);
    assert!(first_store(&site, Some(&cloud), false).is_none());
}

#[test]
fn b2_and_a_second_disk_or_share_take_the_copies_of_one_job() {
    let profile = |binding| cloud::Profile {
        connection: "c".into(),
        name: "Offsite".into(),
        prefix: "x".into(),
        binding,
    };
    let b2 = || cloud::Connection::B2 {
        credential: "B2".into(),
    };
    let mut registry = cloud::Registry::default();
    registry.profiles.insert("b2".into(), profile(b2()));
    registry.profiles.insert(
        "azure".into(),
        profile(cloud::Connection::Azure {
            credential: "A".into(),
            account: "a".into(),
            container: "c".into(),
        }),
    );
    let mut enrolled = Enrolled::default();
    enrolled.clouds.insert(
        "dst-0000000c".into(),
        crate::enrolled::Cloud {
            name: "Offsite".into(),
            binding: b2(),
        },
    );
    for (id, name) in [("dst-0000000a", "Disk"), ("dst-0000000b", "Office NAS")] {
        enrolled.mounts.insert(id.into(), share(name));
    }
    // Backups are written to this one first, so it gets every one of them anyway.
    let first = BTreeSet::from(["dst-0000000a".to_string()]);
    let ids: Vec<_> = takes_copies(&registry, &enrolled, &first)
        .into_iter()
        .collect();
    assert_eq!(ids, ["b2", "dst-0000000b", "dst-0000000c"]);
}

fn share(name: &str) -> Mount {
    Mount {
        name: name.into(),
        path: "/srv/airgap-destinations/x".into(),
        from: MountSource::Nfs {
            address: "nas.example".into(),
            export: "/backups".into(),
        },
    }
}

#[test]
fn a_second_share_gets_a_copy_and_can_replace_the_first_place() {
    let id = "dst-0000000b";
    let mut site = facts(vec![]);
    site.destinations.push(Destination {
        id: id.into(),
        name: "Office NAS".into(),
        role: Role::Other,
        ..nas()
    });
    site.enrolled.mounts.insert(id.into(), share("Office NAS"));
    site.copies.insert(id.into());
    let seen = |site: &Facts, to: &str| {
        let made = compose(site, &site.systems[0], to, "", &BTreeMap::new()).unwrap();
        let steps = serde_json::to_string(&made.view["steps"]).unwrap();
        (made.ready, made.view["copies"].clone(), steps)
    };
    let (ready, copies, steps) = seen(&site, id);
    assert!(ready, "{steps}");
    assert_eq!(copies, json!(["NAS", "Office NAS"]));
    assert!(steps.contains("Each backup is copied to Office NAS when it finishes."));
    assert!(!steps.contains("use-copy"), "{steps}");
    let place = &connected(&site)["places"][0];
    assert!(place["instead_of"].is_null() && place["open"].is_null());

    // The first place is gone.
    site.destinations[0].issue = Some(UNREACHABLE.into());
    let (ready, _, steps) = seen(&site, id);
    assert!(!ready);
    assert!(steps.contains("use-copy") && steps.contains("If NAS is gone for good"));
    assert!(seen(&site, "nas").2.contains("choose Office NAS"));
    let place = &connected(&site)["places"][0];
    assert_eq!(
        (&place["instead_of"], &place["uncopied"]),
        (&json!("NAS"), &json!(0))
    );
    // What setting up a first share says, before anyone agrees to the change.
    let open = flow::disclosure(crate::connect::storage::mount::Kind::Nfs).unwrap();
    assert_eq!(place["open"], open);

    // Not while the copy itself cannot be reached, nor from a place that got no copies.
    site.destinations[1].issue = Some(UNREACHABLE.into());
    assert!(instead_of(&site, id).is_none());
    site.destinations[1].issue = None;
    site.copies.clear();
    assert!(instead_of(&site, id).is_none());
}

#[test]
fn a_timer_is_read_in_the_servers_own_time() {
    assert_eq!(minute_of_day("Sat 2026-12-26 02:30:00 CST"), Some(150));
    assert_eq!(minute_of_day("n/a"), None);
    assert_eq!(minute_of_day(""), None);
}

#[test]
fn a_system_a_job_names_cannot_leave_the_list() {
    let vm = member(VC, "vm-1");
    let refuse = |j: Job, all: Res<Vec<Member>>| {
        refuse_named(
            &Jobs::from([("x".into(), j)]),
            VC,
            "vm-1",
            "build-02",
            |_| all.clone(),
        )
    };
    let error = refuse(job("Nightly", vec![vm.clone()]), Ok(vec![])).unwrap_err();
    assert!(error.contains("“Nightly”") && error.contains("build-02"));
    refuse(job("Nightly", vec![member(VC, "vm-2")]), Ok(vec![])).unwrap();
    // A job from the site file names VMs before Inventory finds them.
    let unresolved = Member {
        name: "build-02".into(),
        ..member("unresolved", "build-02")
    };
    assert!(refuse(job("Nightly", vec![unresolved]), Ok(vec![])).is_err());
    let ruled = |source: &str| Job {
        rules: vec![
            serde_json::from_value(json!({"source":source,"kind":"folder","id":"f",
            "label":"Dev","exclude":false}))
            .unwrap(),
        ],
        ..job("Folder", vec![])
    };
    assert!(refuse(ruled(VC), Ok(vec![vm])).is_err());
    assert!(refuse(ruled(VC), Err("Refresh first.".into())).is_err());
    refuse(ruled(PC), Err("Refresh first.".into())).unwrap();
}

fn single(object: &str, name: &str, kind: &'static str, offer: Offer) -> Known {
    let bindings = match offer.state {
        State::Ready => vec![Binding {
            method: offer.method.clone(),
            member: member(&offer.source, object),
            revision: String::new(),
            assigned: true,
            checked: false,
        }],
        _ => vec![],
    };
    Known {
        plan: System {
            source: offer.source.clone(),
            object: object.into(),
            name: name.into(),
            running: Some(true),
            often_off: false,
            bytes: None,
            offers: vec![offer],
        },
        kind,
        label: "Lab".into(),
        address: None,
        note: None,
        bindings,
        connections: vec!["lab-vcenter".into()],
        program: None,
        reached: vec![(VC.into(), object.into())],
    }
}

/// What the page's own test shows: real answers of this module for a small site, so the page
/// cannot be tested against a shape the server does not send. With `AIRGAP_START_UI` set they
/// are written there.
#[test]
fn ui_fixture_start() {
    let offer = |object: &str, method: &str, way, state| Offer {
        source: VC.into(),
        object: object.into(),
        method: method.into(),
        way,
        state,
    };
    let needs = State::Needs {
        missing: "Airgap has no login that may read this VM's disks.".into(),
        fix: "Choose Add a system and enter this server's address with a login.".into(),
    };
    let mut site = facts(vec![(
        ENGINE.into(),
        job("VM backups", vec![member(VC, "vm-3")]),
    )]);
    site.systems.extend([
        single(
            "vm-2",
            "files01",
            "VMware VM",
            offer("vm-2", "native", Way::WholeDisks, needs),
        ),
        single(
            "vm-3",
            "mail01",
            "VMware VM",
            offer("vm-3", "engine", Way::ChangedBlocks, State::Ready),
        ),
        single(
            "pc-1",
            "Office PC",
            "Computer",
            offer("pc-1", "workstation", Way::Computer, State::Ready),
        ),
        single(
            "pc-2",
            "edge01",
            "Server",
            offer("pc-2", "program", Way::Computer, State::Install),
        ),
        single(
            "pc-3",
            "laptop",
            "Server",
            offer("pc-3", "program", Way::Computer, State::Installed),
        ),
    ]);
    // Connected on the page: a server, one that is often off, and one with the program on it.
    for (name, id, more) in [
        ("web01", "sys-1a2b3c4d", json!({})),
        ("edge01", "sys-0000000e", json!({"often_off":true})),
        (
            "laptop",
            "sys-0000000f",
            json!({"often_off":true,"program":{"destination":"dst-0000000c"}}),
        ),
    ] {
        let mut profile = json!({"platform":"server","address":format!("{name}.example.test")});
        profile
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        site.enrolled.sources.insert(
            id.into(),
            crate::enrolled::System {
                name: name.into(),
                fingerprint: String::new(),
                profile,
            },
        );
        let known = (site.systems.iter_mut())
            .find(|k| k.plan.name == name)
            .unwrap();
        known.plan.often_off = more["often_off"] == true;
        known.program = more["program"]["destination"].as_str().map(Into::into);
        if name != "web01" {
            known.connections = vec![id.into()];
        }
    }
    site.enrolled.clouds.insert(
        "dst-0000000c".into(),
        crate::enrolled::Cloud {
            name: "Offsite".into(),
            binding: cloud::Connection::B2 {
                credential: "DST_0000000C".into(),
            },
        },
    );
    site.copies.insert("dst-0000000c".into());
    site.destinations[0].free_bytes = Some(812_000_000_000);
    site.destinations.push(Destination {
        id: "dst-0000000c".into(),
        name: "Offsite".into(),
        kind: Kind::Cloud,
        role: Role::Other,
        first: None,
        beside: None,
        issue: None,
        free_bytes: None,
    });
    let timers = timers(&site, "Sat 2026-12-26 02:00:00 CST");
    let mut plans = serde_json::Map::new();
    for known in &site.systems {
        let mut methods: Vec<_> = plan::rank(&known.plan)
            .iter()
            .map(|m| format!("{}|{}|{}", m.source, m.object, m.method))
            .collect();
        methods.push(String::new());
        for place in ["", "nas", "dst-0000000c"] {
            for method in &methods {
                let view = compose(&site, known, place, method, &timers).unwrap().view;
                let key = format!(
                    "{}|{}|{place}|{method}",
                    known.plan.source, known.plan.object
                );
                plans.insert(key, view);
            }
        }
    }
    let runs = site
        .jobs
        .keys()
        .map(|id| (id.clone(), (false, Value::Null)))
        .collect();
    let start = start_view(&site, &runs);
    let state = |name: &str| {
        let all = start["systems"].as_array().unwrap();
        all.iter().find(|s| s["name"] == name).unwrap().clone()
    };
    assert_eq!(start["revision"], "0".repeat(32));
    assert_eq!(state("web01")["connections"][1], "sys-1a2b3c4d");
    assert_eq!(state("web01")["ready"], true);
    assert_eq!(state("files01")["ready"], false);
    let offsite = &plans[&format!("{VC}|vm-1|dst-0000000c|")];
    assert_eq!(offsite["ready"], true);
    assert_eq!(offsite["copies"], json!(["NAS", "Offsite"]));
    assert_eq!(
        state("mail01")["in_jobs"],
        json!([{"name":"VM backups","state":null}])
    );
    // The program sends to a bucket, so any other place asks for one first.
    let install = |place: &str| plans[&format!("{VC}|pc-2|{place}|")].clone();
    assert_eq!(install("dst-0000000c")["steps"][0]["run"], "install");
    assert!(install("nas")["steps"][0]["run"].is_null());
    assert!(
        ["nas", "dst-0000000c"]
            .iter()
            .all(|p| install(p)["ready"] == false)
    );
    let laptop = &plans[&format!("{VC}|pc-3|nas|")];
    assert_eq!(laptop["method"]["by_itself"], true);
    assert_eq!(laptop["ready"], false);
    assert!(
        laptop["steps"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Offsite every day")
    );
    assert_eq!(start["connected"]["systems"].as_array().unwrap().len(), 3);
    assert_eq!(start["connected"]["places"][0]["name"], "Offsite");
    if let Ok(out) = std::env::var("AIRGAP_START_UI") {
        fs::write(out, json!({"start":start,"plans":plans}).to_string()).unwrap();
    }
}

/// The first disk is at the standard path. Without it that folder is empty, like on a server that
/// has no backups yet.
#[test]
fn a_lost_first_disk_stays_the_first_place_and_its_copy_is_offered() {
    let mut enrolled = Enrolled::default();
    let disk = Mount {
        name: "Backup disk".into(),
        path: repository::LOCAL_MOUNT.into(),
        from: MountSource::Disk {
            filesystem: "ext4".into(),
            uuid: "0a1b".into(),
        },
    };
    enrolled.mounts.insert("dst-0000000a".into(), disk);
    let nas = Mount {
        path: "/srv/airgap-destinations/dst-0000000b".into(),
        ..share("Office NAS")
    };
    enrolled.mounts.insert("dst-0000000b".into(), nas);
    let table =
        "30 1 0:50 / /srv/airgap-destinations/dst-0000000b rw - nfs4 nas.example:/backups rw";
    let network = |selected: bool| {
        json!({"current":"local","selected":selected,"targets":[{"id":"local","kind":"local",
            "label":"Local backup disk","path":repository::DEFAULT_ROOT,"available":false}]})
    };
    let registry = cloud::Registry::default();
    let list = |selected, enrolled: &Enrolled| {
        destinations(&registry, &network(selected), enrolled, table)
    };
    // The test server has no store of its own there.
    assert!(list(false, &Enrolled::default()).is_empty());
    // Nor is it a place once Airgap works from another one.
    let mut moved = network(true);
    moved["current"] = json!("abc");
    assert!(destinations(&registry, &moved, &Enrolled::default(), "").is_empty());

    let there = list(true, &enrolled);
    let seen: Vec<_> = (there.iter())
        .map(|d| (d.id.as_str(), d.role, d.issue.is_some()))
        .collect();
    assert_eq!(
        seen,
        [
            ("dst-0000000a", Role::Working, true),
            ("dst-0000000b", Role::Other, false)
        ]
    );
    let mut site = facts(vec![]);
    site.destinations = there;
    site.copies.insert("dst-0000000b".into());
    site.enrolled = enrolled;
    assert_eq!(instead_of(&site, "dst-0000000b"), Some("Backup disk"));
    let made = compose(
        &site,
        &site.systems[0],
        "dst-0000000b",
        "",
        &BTreeMap::new(),
    )
    .unwrap();
    let steps = serde_json::to_string(&made.view["steps"]).unwrap();
    assert!(!made.ready && steps.contains("use-copy"), "{steps}");
}
