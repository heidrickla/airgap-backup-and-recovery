use super::*;

pub(crate) const NOW: i64 = 1_800_000_000;

fn version(id: &str, bytes: u64) -> Version {
    Version {
        id: id.into(),
        bytes,
        uploaded: NOW - 30 * DAY,
        hide: false,
        lock: Lock::Free,
        compliance_until_ms: None,
        hold: Some(false),
    }
}

fn file(key: &str, bytes: u64) -> File {
    File {
        bucket: "archive".into(),
        key: key.into(),
        versions: vec![version(&format!("id-{key}"), bytes)],
    }
}

fn who(n: u32) -> Option<VmwareIdentity> {
    VmwareIdentity::new(
        "11111111-1111-1111-1111-111111111111",
        &format!("vm-{n}"),
        &format!("22222222-2222-2222-2222-{n:012}"),
    )
}

fn point(system: &str, day: i64, packs: &[u32], local: bool) -> Unit {
    let name = format!("{day}_{system}");
    Unit {
        id: name.clone(),
        kind: Kind::Engine,
        name: name.clone(),
        system: system.into(),
        label: system.into(),
        identity: None,
        native: None,
        time: NOW - day * DAY,
        uploaded: NOW - day * DAY,
        good: true,
        unread: false,
        problem: None,
        lead: vec![file(&format!("snapshots/{name}"), 10)],
        rest: vec![],
        packs: packs.to_vec(),
        local: local.then(|| Local {
            bytes: 10,
            packs: packs.to_vec(),
            hold: None,
            map: format!("map-{name}"),
            mounted: false,
            uncopied: false,
        }),
    }
}

fn pack(n: u32, local: bool) -> Pack {
    Pack {
        name: format!("p{n}"),
        remote: Some(file(&format!("packs/p{n}"), 1000)),
        local: local.then_some(1000),
    }
}

/// `old` left the jobs: one point here and in B2, one only in B2. `web` is still backed up, with
/// an older point only in B2. Pack 0 is shared by both systems.
pub(crate) fn fixture() -> (Evidence, Facts) {
    let e = Evidence {
        at: NOW - 60,
        repos: vec![Repo {
            id: "store".into(),
            bucket: Some("archive".into()),
            blocked: None,
            units: vec![
                point("old", 20, &[0, 1], true),
                point("old", 40, &[0, 1, 2], false),
                point("web", 30, &[0, 3], false),
                point("web", 1, &[0, 4], true),
            ],
            packs: vec![
                pack(0, true),
                pack(1, true),
                pack(2, false),
                pack(3, false),
                pack(4, true),
            ],
        }],
        ..Evidence::default()
    };
    let f = Facts {
        members: vec![member("web", None, "Nightly")],
        ..Facts::default()
    };
    (e, f)
}

pub(crate) fn member(name: &str, identity: Option<VmwareIdentity>, job: &str) -> Member {
    Member {
        name: name.into(),
        today: None,
        identity,
        job: job.into(),
        vmware: true,
        native: Native::default(),
    }
}

pub(crate) fn ids(e: &Evidence, picks: &[usize]) -> BTreeSet<String> {
    picks
        .iter()
        .map(|i| e.repos[0].units[*i].id.clone())
        .collect()
}

fn keys(p: &Plan) -> Vec<&str> {
    p.steps.iter().map(|s| s.file.key.as_str()).collect()
}

struct Case {
    name: &'static str,
    change: fn(&mut Evidence, &mut Facts),
    pick: &'static [usize],
    /// Bytes freed here, in B2 now and in B2 later, or a part of the reason.
    want: Result<(u64, u64, u64), &'static str>,
}

pub(crate) fn first(e: &mut Evidence, unit: usize) -> &mut Version {
    &mut e.repos[0].units[unit].lead[0].versions[0]
}

fn pack_version(e: &mut Evidence, pack: usize) -> &mut Version {
    &mut e.repos[0].packs[pack].remote.as_mut().unwrap().versions[0]
}

#[test]
fn choices_lead_to_the_right_bytes_or_a_plain_reason() {
    let cases = [
        Case {
            name: "a retired system goes, the shared pack stays",
            change: |_, _| {},
            pick: &[0, 1],
            want: Ok((1010, 2020, 0)),
        },
        Case {
            name: "one of its points frees only what no other point needs",
            change: |_, _| {},
            pick: &[1],
            want: Ok((0, 1010, 0)),
        },
        Case {
            name: "an older point of a system still backed up",
            change: |_, _| {},
            pick: &[2],
            want: Ok((0, 1010, 0)),
        },
        Case {
            name: "the newest point of a system still backed up",
            change: |_, _| {},
            pick: &[3],
            want: Err("newest backup of a system Nightly still backs up"),
        },
        Case {
            name: "the newest point in B2 while the newer one here has no copy",
            change: |e, _| e.repos[0].units[3].lead.clear(),
            pick: &[2],
            want: Err("newest backup"),
        },
        Case {
            name: "the newest good point while the newer one is damaged",
            change: |e, _| {
                e.repos[0].units[3].good = false;
            },
            pick: &[2],
            want: Err("newest backup"),
        },
        Case {
            name: "a renamed system is recognised by identity",
            change: |e, f| {
                e.repos[0].units[0].identity = who(7);
                e.repos[0].units[3].identity = who(8);
                f.members[0].identity = who(7);
            },
            pick: &[0],
            want: Err("newest backup of a system Nightly"),
        },
        Case {
            name: "a name reused by another VM keeps its newest point",
            change: |_, f| f.members.push(member("OLD", who(9), "Weekly")),
            pick: &[0],
            want: Err("Weekly"),
        },
        Case {
            name: "a point of a server while a job's system cannot be placed",
            change: |e, f| {
                for u in &mut e.repos[0].units[..2] {
                    u.system = "native-0011".into();
                }
                let lost = Native {
                    unknown: true,
                    ..Native::default()
                };
                f.members.push(runs(lost, "Weekly"));
            },
            pick: &[0, 1],
            want: Err("cannot tell whether Weekly still backs this up"),
        },
        Case {
            name: "a list of servers that is out of date",
            change: |_, f| f.stale.push("vCenter".into()),
            pick: &[0],
            want: Err("vCenter is out of date"),
        },
        Case {
            name: "an out-of-date server list does not stop an older point",
            change: |_, f| f.stale.push("vCenter".into()),
            pick: &[2],
            want: Ok((0, 1010, 0)),
        },
        Case {
            name: "jobs that cannot be read",
            change: |_, f| f.problem = Some("the job file is damaged".into()),
            pick: &[2],
            want: Err("the job file is damaged"),
        },
        Case {
            name: "a list more than a day old",
            change: |e, _| e.at = NOW - DAY - 1,
            pick: &[0],
            want: Err("Check again"),
        },
        Case {
            name: "a list from the future",
            change: |e, _| e.at = NOW + DAY,
            pick: &[0],
            want: Err("Check again"),
        },
        Case {
            name: "something unreadable beside it",
            change: |e, _| e.repos[0].blocked = Some("A backup could not be read.".into()),
            pick: &[0],
            want: Err("could not be read"),
        },
        Case {
            name: "a legal hold on the backup",
            change: |e, _| first(e, 0).hold = Some(true),
            pick: &[0, 1],
            want: Err("legal hold"),
        },
        Case {
            name: "a lock date B2 did not give",
            change: |e, _| first(e, 0).lock = Lock::Unknown,
            pick: &[0, 1],
            want: Err("did not say how long"),
        },
        Case {
            name: "a legal hold on a pack leaves only that pack",
            change: |e, _| pack_version(e, 2).hold = Some(true),
            pick: &[0, 1],
            want: Ok((1010, 1020, 0)),
        },
        Case {
            name: "a locked backup holds back the packs only it needs",
            change: |e, _| first(e, 1).lock = Lock::Until(NOW + 5 * DAY),
            pick: &[0, 1],
            want: Ok((1010, 10, 2010)),
        },
        Case {
            name: "a locked pack goes later than its backup",
            change: |e, _| pack_version(e, 1).lock = Lock::Until(NOW + 9 * DAY),
            pick: &[0, 1],
            want: Ok((1010, 1020, 1000)),
        },
        Case {
            name: "a lock that has ended",
            change: |e, _| first(e, 1).lock = Lock::Until(NOW),
            pick: &[1],
            want: Ok((0, 1010, 0)),
        },
        Case {
            name: "one locked old version keeps the whole object",
            change: |e, _| {
                let mut old = version("older", 5);
                old.lock = Lock::Until(NOW + DAY);
                e.repos[0].units[1].lead[0].versions.insert(0, old);
            },
            pick: &[1],
            want: Ok((0, 0, 1015)),
        },
        Case {
            name: "a hold a person set on this server",
            change: |e, _| {
                e.repos[0].units[0].local.as_mut().unwrap().hold = Some(NOW + 3 * DAY);
            },
            pick: &[0, 1],
            want: Ok((0, 1010, 2020)),
        },
        Case {
            name: "a point open for browsing",
            change: |e, _| e.repos[0].units[0].local.as_mut().unwrap().mounted = true,
            pick: &[0],
            want: Err("open for browsing"),
        },
        Case {
            name: "a point a job still has to copy",
            change: |e, _| e.repos[0].units[0].local.as_mut().unwrap().uncopied = true,
            pick: &[0],
            want: Err("is not made yet"),
        },
        Case {
            name: "a pack this server still needs for a kept point",
            change: |e, _| {
                e.repos[0].units[3].local.as_mut().unwrap().packs.push(2);
            },
            pick: &[1],
            want: Ok((0, 10, 0)),
        },
        Case {
            name: "a finished test repository",
            change: |e, _| e.repos[0].units[1].kind = Kind::Test,
            pick: &[1],
            want: Ok((0, 1010, 0)),
        },
        Case {
            name: "a test repository written yesterday",
            change: |e, _| {
                e.repos[0].units[1].kind = Kind::Test;
                e.repos[0].units[1].uploaded = NOW - DAY;
            },
            pick: &[1],
            want: Err("may not be finished"),
        },
        Case {
            name: "the newest run of a workstation",
            change: |e, _| {
                for u in &mut e.repos[0].units[..2] {
                    u.kind = Kind::Workstation;
                    u.local = None;
                }
            },
            pick: &[0],
            want: Err("newest backup of this system"),
        },
        Case {
            name: "an older run of a workstation keeps the packs the newest reuses",
            change: |e, _| {
                for u in &mut e.repos[0].units[..2] {
                    u.kind = Kind::Workstation;
                    u.local = None;
                }
            },
            pick: &[1],
            want: Ok((0, 1010, 0)),
        },
    ];
    for case in cases {
        let (mut e, mut f) = fixture();
        (case.change)(&mut e, &mut f);
        let got = plan(&e, &f, NOW, &ids(&e, case.pick));
        match (case.want, got) {
            (Ok(want), Ok(p)) => {
                let later = p.sums.later.iter().map(|l| l.bytes).sum::<u64>();
                assert_eq!((p.sums.local, p.sums.now, later), want, "{}", case.name);
            }
            (Err(want), Err(why)) => assert!(why.contains(want), "{}: {why}", case.name),
            (want, got) => panic!("{}: expected {want:?}, got {got:?}", case.name),
        }
    }
}

#[test]
fn a_backup_stops_looking_usable_before_its_data_goes() {
    let (mut e, f) = fixture();
    e.repos[0].units[1].rest = vec![file("snapshots/extra", 1)];
    let p = plan(&e, &f, NOW, &ids(&e, &[0, 1])).unwrap();
    assert_eq!(
        keys(&p),
        [
            "snapshots/20_old",
            "snapshots/40_old",
            "snapshots/extra",
            "packs/p1",
            "packs/p2"
        ]
    );
    assert_eq!(
        p.sums.stays[0].bytes, 2000,
        "both copies of the shared pack"
    );
}

#[test]
fn the_digest_follows_everything_the_review_rested_on() {
    let (e, f) = fixture();
    let pick = ids(&e, &[0, 1]);
    let base = plan(&e, &f, NOW, &pick).unwrap().digest;
    assert_eq!(plan(&e, &f, NOW + 60, &pick).unwrap().digest, base);
    type Change = fn(&mut Evidence, &mut Facts);
    let changes: [(&str, Change); 8] = [
        ("version", |e, _| first(e, 0).id = "other".into()),
        ("another version", |e, _| {
            e.repos[0].units[0].lead[0].versions.push(version("new", 1));
        }),
        ("lock", |e, _| first(e, 0).lock = Lock::Until(NOW + DAY)),
        ("pack version", |e, _| {
            pack_version(e, 1).id = "other".into()
        }),
        ("pack lock", |e, _| {
            pack_version(e, 1).lock = Lock::Until(NOW + DAY)
        }),
        ("map here", |e, _| {
            e.repos[0].units[0].local.as_mut().unwrap().map = "other".into();
        }),
        ("identity", |e, _| e.repos[0].units[0].identity = who(3)),
        ("inventory", |_, f| {
            f.known.push(Known {
                name: "old".into(),
                identity: None,
            });
        }),
    ];
    for (name, change) in changes {
        let (mut e, mut f) = fixture();
        change(&mut e, &mut f);
        assert_ne!(plan(&e, &f, NOW, &pick).unwrap().digest, base, "{name}");
    }
    // Another system's nightly upload is not a reason to review again.
    let (mut e, _) = fixture();
    e.repos[0].packs.insert(0, pack(9, true));
    for u in &mut e.repos[0].units {
        for p in u
            .packs
            .iter_mut()
            .chain(u.local.iter_mut().flat_map(|l| &mut l.packs))
        {
            *p += 1;
        }
    }
    assert_eq!(plan(&e, &f, NOW, &pick).unwrap().digest, base);
}

#[test]
fn a_choice_that_is_gone_or_empty_is_refused() {
    let (e, f) = fixture();
    assert!(plan(&e, &f, NOW, &BTreeSet::new()).is_err());
    let missing = BTreeSet::from(["nothing".to_owned()]);
    assert!(
        plan(&e, &f, NOW, &missing)
            .unwrap_err()
            .contains("no longer there")
    );
}

#[test]
fn mixed_locks_are_told_by_every_date() {
    let (mut e, f) = fixture();
    first(&mut e, 0).lock = Lock::Until(NOW + 3 * DAY);
    first(&mut e, 1).lock = Lock::Until(NOW + 9 * DAY);
    let p = plan(&e, &f, NOW, &ids(&e, &[0, 1])).unwrap();
    let later: Vec<_> = p.sums.later.iter().map(|l| (l.at, l.bytes)).collect();
    assert_eq!(later, [(NOW + 3 * DAY, 10), (NOW + 9 * DAY, 2010)]);
}

#[test]
fn a_file_goes_when_its_last_lock_ends() {
    let (mut e, f) = fixture();
    let days = |n: i64| Lock::Until(NOW + n * DAY);
    // Two versions of one manifest, a second file and a pack, each with a lock of its own.
    let mut older = version("older", 10);
    older.lock = days(8);
    let unit = &mut e.repos[0].units[1];
    unit.lead[0].versions[0].lock = days(2);
    unit.lead[0].versions.push(older);
    unit.rest.push(file("extra", 5));
    unit.rest[0].versions[0].lock = days(11);
    pack_version(&mut e, 2).lock = days(14);
    let p = plan(&e, &f, NOW, &ids(&e, &[1])).unwrap();
    let at = |key: &str| p.steps.iter().find(|s| s.file.key == key).unwrap().at;
    assert_eq!(at("snapshots/40_old"), NOW + 8 * DAY);
    assert_eq!(at("extra"), NOW + 11 * DAY);
    assert_eq!(at("packs/p2"), NOW + 14 * DAY);
}

/// Two machines called Research: `who(1)` is still backed up, `who(2)` is not. The older export
/// carries only the name.
fn namesakes() -> (Evidence, Facts) {
    let (mut e, mut f) = fixture();
    let of = |n: u32, day: i64| {
        let mut u = point("Research", day, &[], false);
        u.identity = who(n);
        u
    };
    let mut export = point("Research", 50, &[], false);
    export.kind = Kind::Image;
    e.repos[0].units = vec![of(1, 5), of(1, 30), of(2, 4), of(2, 40), export];
    f.members = vec![member("Research", who(1), "Nightly")];
    (e, f)
}

#[test]
fn machines_with_one_name_are_two_systems() {
    let (e, f) = namesakes();
    let ctx = Ctx::new(&e, &f, NOW);
    let blocked = |i| ctx.blocked((0, i)).map(|b| b.why).unwrap_or_default();
    assert!(blocked(0).contains("newest backup of a system Nightly"));
    assert!(matches!(ctx.cover((0, 2)), Cover::Retired { .. }));
    assert_eq!((blocked(1), blocked(2), blocked(3)), Default::default());
    assert!(
        blocked(4).contains("newest backup of a system Nightly"),
        "nobody can tell which of the two it is"
    );
    let names: BTreeSet<_> = ctx.systems.values().map(|s| s.name.as_str()).collect();
    let want = [
        "Research (ID 000001)",
        "Research (ID 000002)",
        "Research (no ID)",
    ];
    assert!(names.into_iter().eq(want));
    let p = plan(&e, &f, NOW, &ids(&e, &[2, 3])).unwrap();
    assert_eq!(p.confirm, "Research (ID 000002)");
    assert!(p.choices.iter().all(|c| c.system == p.confirm));
}

#[test]
fn a_copy_with_only_a_name_follows_its_machine_through_a_rename() {
    let (mut e, mut f) = fixture();
    let units = &mut e.repos[0].units;
    // The export was made as `old`; the engine saw the same machine under both names.
    units[0].kind = Kind::Image;
    units[1].identity = who(1);
    units[3].identity = who(1);
    units[3].system = "new".into();
    units[3].label = "new".into();
    f.members = vec![member("new", who(1), "Nightly")];
    let ctx = Ctx::new(&e, &f, NOW);
    assert_eq!(ctx.key((0, 0)), ctx.key((0, 3)));
    assert!(matches!(ctx.cover((0, 0)), Cover::Covered { .. }));
    assert_eq!(ctx.system((0, 0)).name, "new");
}

#[test]
fn the_newest_copy_waits_while_a_system_in_a_job_may_be_the_same_one() {
    let why = |e: &Evidence, f: &Facts| {
        let b = Ctx::new(e, f, NOW).blocked((0, 0));
        b.map(|b| (b.why, b.passing)).unwrap_or_default()
    };
    // `old` may be what `new` was called before: nothing links them, and `new` has no backup.
    let (mut e, mut f) = fixture();
    f.members.push(member("new", who(5), "Weekly"));
    let (text, passing) = why(&e, &f);
    assert!(
        text.contains("older copy of new, which Weekly") && passing,
        "{text}"
    );
    assert_eq!(
        Ctx::new(&e, &f, NOW).blocked((0, 1)),
        None,
        "the older one may go"
    );
    // A backup of its own ends the doubt, a damaged one does not.
    let mut own = point("new", 2, &[], false);
    own.identity = who(5);
    own.good = false;
    e.repos[0].units.push(own);
    assert!(why(&e, &f).0.contains("older copy of new"));
    e.repos[0].units[4].good = true;
    assert_eq!(why(&e, &f), Default::default());
    // Backed up beside each other, they were never one system.
    e.repos[0].units[4].good = false;
    e.repos[0].units[4].time = NOW - 21 * DAY;
    assert_eq!(why(&e, &f), Default::default());
    // Added to vCenter again under another number, or a machine that reuses the name.
    let (mut e, mut f) = fixture();
    e.repos[0].units[0].identity = who(5);
    let mut again = who(5);
    again.as_mut().unwrap().object = "vm-77".into();
    f.members.push(member("renamed", again, "Weekly"));
    assert!(why(&e, &f).0.contains("older copy of renamed"));
    f.members[1] = member("old", who(6), "Weekly");
    assert!(why(&e, &f).0.contains("older copy of old"));
    f.known.push(Known {
        name: "old, hidden".into(),
        identity: who(5),
    });
    assert_eq!(why(&e, &f), Default::default(), "it still exists beside it");
    assert!(matches!(
        Ctx::new(&e, &f, NOW).cover((0, 0)),
        Cover::Retired { exists: true, now_called: Some(n), .. } if n == "old, hidden"
    ));
    // A system on another platform was never a VMware VM.
    let (e, mut f) = fixture();
    f.members.push(Member {
        vmware: false,
        ..member("pve", None, "Weekly")
    });
    assert_eq!(why(&e, &f), Default::default());
}

#[test]
fn an_unreadable_hold_is_counted_and_not_called_clear() {
    let (mut e, f) = fixture();
    first(&mut e, 1).hold = None;
    let p = plan(&e, &f, NOW, &ids(&e, &[1])).unwrap();
    assert_eq!(p.sums.hold_unknown, 10);
}

/// A Linux server as the inventory entry `source` has it.
pub(crate) fn server(source: &str, machine: &str, name: &str) -> Native {
    let lineage = Lineage {
        platform: "server".into(),
        source: source.into(),
        instance: Some(machine.into()),
        object: "server".into(),
        identity: machine.into(),
    };
    Native::of(&lineage, vec![name.into()])
}

pub(crate) fn of_server(n: &Native, day: i64) -> Unit {
    let slot = n.slots.first().unwrap();
    Unit {
        label: n.names[0].clone(),
        native: Some(n.clone()),
        ..point(slot, day, &[], true)
    }
}

pub(crate) fn runs(n: Native, job: &str) -> Member {
    Member {
        name: n.names.first().cloned().unwrap_or_default(),
        job: job.into(),
        native: n,
        ..Member::default()
    }
}

/// Two servers with two backups each: 0 and 1 of web01, 2 and 3 of nas, the newest first.
fn two_servers() -> (Evidence, Native, Native) {
    let (web, nas) = (
        server("sys-1", "m-web", "web01"),
        server("sys-2", "m-nas", "nas"),
    );
    let (mut e, _) = fixture();
    e.repos[0].units = vec![
        of_server(&web, 3),
        of_server(&web, 9),
        of_server(&nas, 1),
        of_server(&nas, 8),
    ];
    (e, web, nas)
}

/// What the page says of the system of a backup, and why that backup may not go.
fn told(e: &Evidence, f: &Facts, unit: usize) -> (Cover, String) {
    let ctx = Ctx::new(e, f, NOW);
    let why = ctx.blocked((0, unit)).map(|b| b.why).unwrap_or_default();
    (ctx.cover((0, unit)).clone(), why)
}

fn covered(jobs: &[&str]) -> Cover {
    Cover::Covered {
        jobs: jobs.iter().map(|j| (*j).into()).collect(),
        now_called: None,
    }
}

fn retired(exists: bool) -> Cover {
    Cover::Retired {
        exists,
        now_called: None,
        again: None,
    }
}

#[test]
fn a_server_no_job_reads_any_more_can_go_and_the_one_in_a_job_stays() {
    let (e, web, nas) = two_servers();
    let mut f = Facts {
        members: vec![runs(nas.clone(), "nas nightly")],
        connected: vec![nas],
        // The names of a VMware server have nothing to do with these.
        stale: vec!["vCenter".into()],
        ..Facts::default()
    };
    assert_eq!(told(&e, &f, 0), (retired(false), String::new()));
    let (cover, why) = told(&e, &f, 2);
    assert_eq!(cover, covered(&["nas nightly"]));
    assert!(why.contains("nas nightly still backs up"), "{why}");
    assert_eq!(told(&e, &f, 3).1, "", "an older one may go");
    let p = plan(&e, &f, NOW, &ids(&e, &[0, 1])).unwrap();
    assert_eq!(p.confirm, "web01");
    // Still connected, only without a job.
    f.connected.push(web);
    assert_eq!(told(&e, &f, 0), (retired(true), String::new()));
    // Jobs nobody could read cover everything.
    f.problem = Some("The jobs cannot be read.".into());
    assert!(told(&e, &f, 0).1.contains("cannot be read"));
}

#[test]
fn a_server_added_again_keeps_its_old_backups_until_it_has_new_ones() {
    let (mut e, web, nas) = two_servers();
    let new = server("sys-9", "m-web", "Web, new");
    let mut f = Facts {
        members: vec![runs(nas, "nas nightly"), runs(new.clone(), "web nightly")],
        connected: vec![new.clone()],
        ..Facts::default()
    };
    let (cover, why) = told(&e, &f, 0);
    let again = Some(Again {
        name: "Web, new".into(),
        job: "web nightly".into(),
    });
    assert!(matches!(cover, Cover::Retired { exists: true, again: a, .. } if a == again));
    assert!(
        why.contains("older copy of Web, new, which web nightly"),
        "{why}"
    );
    assert_eq!(told(&e, &f, 1).1, "", "only the newest waits");
    // Neither a damaged backup nor one from before ends that. The same machine may have been
    // connected twice, so an earlier backup of the other entry says nothing.
    for (day, good, waits) in [(2, false, true), (5, true, true), (2, true, false)] {
        e.repos[0].units.truncate(4);
        e.repos[0].units.push(Unit {
            good,
            ..of_server(&new, day)
        });
        assert_eq!(!told(&e, &f, 0).1.is_empty(), waits, "{day} {good}");
    }
    e.repos[0].units.truncate(4);
    // Installed anew: another machine under the known name.
    let anew = server("sys-9", "m-other", "WEB01");
    f.members[1] = runs(anew.clone(), "web nightly");
    f.connected = vec![anew];
    let (cover, why) = told(&e, &f, 0);
    assert_eq!(cover, retired(false));
    assert!(why.contains("older copy of WEB01"), "{why}");
    // With both in the inventory they are two servers that share a name.
    f.connected.push(web);
    assert_eq!(told(&e, &f, 0).1, "");
    // Another machine took its place in the same entry.
    f.connected.clear();
    f.members[1] = runs(server("sys-1", "m-other", "db"), "web nightly");
    assert!(told(&e, &f, 0).1.contains("older copy of db"));
}

#[test]
fn a_system_nobody_can_place_makes_only_its_own_backups_unsure() {
    let (mut e, web, nas) = two_servers();
    let gone = Native {
        source: "sys-1".into(),
        object: "server".into(),
        names: vec!["web01".into()],
        unknown: true,
        ..Native::default()
    };
    let mut f = Facts {
        members: vec![runs(gone, "web nightly"), runs(web.clone(), "Other")],
        ..Facts::default()
    };
    assert_eq!(
        told(&e, &f, 0).0,
        covered(&["Other"]),
        "one that is sure wins"
    );
    f.members.pop();
    let (cover, why) = told(&e, &f, 0);
    let unsure = Cover::Unsure {
        jobs: vec!["web nightly".into()],
    };
    assert_eq!(cover, unsure);
    assert!(
        why.contains("cannot tell whether web nightly still"),
        "{why}"
    );
    assert_eq!(told(&e, &f, 2).0, retired(false), "that one is elsewhere");
    // A backup that does not say where it is from may be of that job.
    e.repos[0].units[2].native = None;
    e.repos[0].units[3].native = None;
    assert_eq!(told(&e, &f, 2).0, unsure);
    f.members[0] = runs(nas, "nas nightly");
    assert_eq!(
        told(&e, &f, 2).0,
        covered(&["nas nightly"]),
        "its slot is enough"
    );
}

#[test]
fn a_volume_and_a_vm_called_like_one_are_told_apart() {
    let (mut e, _) = fixture();
    let units = &mut e.repos[0].units;
    units[0] = point("lvm-main", 20, &[], true);
    units[1] = point("zfs-box", 20, &[], true);
    units[1].identity = who(1);
    units[2] = point("rbd-pool", 20, &[], true);
    let slots = |s: &str| Native {
        slots: [s.into()].into(),
        ..Native::default()
    };
    let f = Facts {
        members: vec![
            runs(slots("lvm-main"), "the site file"),
            member("renamed", who(1), "Nightly"),
            member("RBD-pool", None, "Nightly"),
        ],
        ..Facts::default()
    };
    assert_eq!(told(&e, &f, 0).0, covered(&["the site file"]));
    assert!(
        matches!(told(&e, &f, 1).0, Cover::Covered { .. }),
        "a VM by its ID"
    );
    assert_eq!(
        told(&e, &f, 2).0,
        covered(&["Nightly"]),
        "it may be that VM"
    );
    let f = Facts::default();
    assert_eq!(told(&e, &f, 0), (retired(false), String::new()));
}

#[test]
fn servers_with_one_name_are_told_apart() {
    let (mut e, web, _) = two_servers();
    let twin = server("sys-3", "m-twin", "web01");
    e.repos[0].units.push(of_server(&twin, 4));
    let f = Facts {
        members: vec![runs(web, "Nightly")],
        ..Facts::default()
    };
    let ctx = Ctx::new(&e, &f, NOW);
    let slot = twin.slots.first().unwrap();
    let want = format!("web01 (ID {})", &slot[slot.len() - 6..]);
    assert_eq!(ctx.system((0, 4)).name, want);
}
