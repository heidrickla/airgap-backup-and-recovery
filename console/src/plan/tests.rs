use super::*;

const SERVER: Way = Way::Files { snapshot: None };
const SNAPSHOT: Way = Way::Files {
    snapshot: Some(true),
};

fn offer(way: Way, ready: bool) -> Offer {
    Offer {
        source: format!("{way:?}"),
        object: "it".into(),
        method: format!("{way:?}"),
        way,
        state: if ready {
            State::Ready
        } else {
            State::Needs {
                missing: "Airgap has no login.".into(),
                fix: "Add one.".into(),
            }
        },
    }
}

fn system(offers: Vec<Offer>) -> System {
    System {
        source: "s".into(),
        object: "o".into(),
        name: "web01".into(),
        running: Some(true),
        often_off: false,
        bytes: Some(40_000_000_000),
        offers,
    }
}

/// Every case is offered in reverse of the expected order, so a rank that kept the order
/// it was given would fail all of them.
#[test]
fn methods_are_ranked_best_first() {
    let ready = |way| (way, true);
    let setup = |way| (way, false);
    for (case, expected) in [
        (
            "a VM reached two ways: changed blocks first, files as the alternative",
            vec![ready(Way::ChangedBlocks), ready(SERVER)],
        ),
        (
            "a method that works now comes before a better one that needs setup",
            vec![ready(SERVER), setup(Way::ChangedBlocks)],
        ),
        (
            "among methods that need setup the better one is still first",
            vec![
                setup(Way::ChangedBlocks),
                setup(Way::WholeDisks),
                setup(SERVER),
            ],
        ),
        (
            "reading only changes beats reading every disk again",
            vec![ready(Way::ChangedBlocks), ready(Way::WholeDisks)],
        ),
        (
            "a whole machine beats files, even when every backup reads all of it",
            vec![ready(Way::Proxmox), ready(SNAPSHOT)],
        ),
        (
            "all disks at one moment beats Proxmox's own backup",
            vec![ready(Way::ProxmoxTogether), ready(Way::Proxmox)],
        ),
        (
            "a snapshot beats files that change while they are read",
            vec![ready(SNAPSHOT), ready(SERVER)],
        ),
        (
            "a copy where the person chose beats one that ends up elsewhere",
            vec![ready(SERVER), ready(Way::Service)],
        ),
        (
            "nothing to install beats a program that already runs there",
            vec![
                setup(Way::ChangedBlocks),
                setup(SERVER),
                ready(Way::Computer),
            ],
        ),
        (
            "a cloud snapshot is the last resort for a cloud VM with a login",
            vec![ready(SERVER), ready(Way::Provider)],
        ),
        (
            "what works now beats where it lands",
            vec![ready(Way::Service), setup(SERVER)],
        ),
        (
            "an export with its data beats a configuration without it",
            vec![ready(Way::Configuration), ready(Way::Export)],
        ),
    ] {
        let offers: Vec<_> = expected.iter().map(|&(w, r)| offer(w, r)).rev().collect();
        let ranked: Vec<_> = rank(&system(offers))
            .into_iter()
            .map(|m| (m.method, m.ready))
            .collect();
        let expected: Vec<_> = expected
            .into_iter()
            .map(|(w, r)| (format!("{w:?}"), r))
            .collect();
        assert_eq!(ranked, expected, "{case}");
    }
}

/// Nothing is installed on a system unless no other way can back it up. No fact about an
/// agentless method may put one that needs a program on the server above it.
#[test]
fn a_method_with_a_program_on_the_server_never_outranks_one_without() {
    let states = [State::Ready, State::Install, offer(SERVER, false).state];
    for running in [None, Some(true), Some(false)] {
        for agentless in ALL.into_iter().filter(|w| !w.installs()) {
            for (agent_state, state) in states
                .iter()
                .flat_map(|a| states.iter().map(move |s| (a, s)))
            {
                let mut s = system(vec![
                    Offer {
                        state: agent_state.clone(),
                        ..offer(Way::Computer, true)
                    },
                    Offer {
                        state: state.clone(),
                        ..offer(agentless, true)
                    },
                ]);
                s.running = running;
                let ranked = rank(&s);
                assert_eq!(ranked[1].method, "Computer", "{agentless:?} {state:?}");
            }
        }
    }
    assert!(Way::Computer.installs());
}

#[test]
fn a_plan_says_what_is_left_on_the_server() {
    let text = |way| rank(&system(vec![offer(way, true)])).remove(0).footprint;
    for way in [Way::ChangedBlocks, Way::WholeDisks, Way::Hyperv] {
        assert_eq!(text(way), Some("Nothing is installed on this server."));
    }
    let proxmox = text(Way::Proxmox).unwrap();
    assert!(
        proxmox.starts_with("Nothing is installed on this server.")
            && proxmox.contains("helper on the Proxmox server"),
        "{proxmox}"
    );
    // The login Airgap adds for itself is something, so it does not say nothing.
    assert!(
        text(SERVER)
            .unwrap()
            .contains("adds a limited login of its own")
    );
    assert_eq!(text(Way::Service), None);
}

#[test]
fn only_a_computer_that_is_often_off_gets_a_program_first() {
    let files = offer(Way::Files { snapshot: None }, true);
    for (state, installed) in [(State::Install, false), (State::Installed, true)] {
        let program = Offer {
            state,
            ..offer(Way::Computer, true)
        };
        let mut s = system(vec![files.clone(), program]);
        assert!(!rank(&s)[0].install && !rank(&s)[0].by_itself);
        s.often_off = true;
        let ranked = rank(&s);
        assert_eq!(
            (ranked[0].install, ranked[0].by_itself),
            (!installed, installed)
        );
        // The other way stays on offer, and nothing is ready that starts by itself.
        assert!(ranked[1].ready && !ranked[0].ready);
    }
}

#[test]
fn airgap_installs_its_program_itself() {
    let mut s = system(vec![offer(Way::Computer, true)]);
    s.offers[0].state = State::Install;
    let m = rank(&s).remove(0);
    assert!(m.install && !m.ready && m.fix.is_none());
    let step = install_step("web01");
    assert_eq!((step.state, step.run), (Progress::Needed, Some("install")));
    assert!(
        step.text
            .starts_with("Airgap installs its backup program on web01")
    );
}

const ALL: [Way; 15] = [
    Way::ChangedBlocks,
    Way::ProxmoxTogether,
    Way::Proxmox,
    Way::WholeDisks,
    Way::Hyperv,
    Way::Container,
    Way::Volume,
    Way::Folder,
    Way::Computer,
    SERVER,
    SNAPSHOT,
    Way::Export,
    Way::Configuration,
    Way::Service,
    Way::Provider,
];

#[test]
fn the_same_facts_always_give_the_same_order() {
    let mut offers: Vec<_> = ALL.iter().map(|&w| offer(w, true)).collect();
    offers.extend(ALL.iter().map(|&w| offer(w, false)));
    let expected = rank(&system(offers.clone()));
    for turn in 1..offers.len() {
        offers.rotate_left(turn);
        assert_eq!(rank(&system(offers.clone())), expected);
    }
}

/// The page promises plain words. The exact terms live in `term`, shown under details.
#[test]
fn plans_use_no_word_a_newcomer_has_to_know() {
    const NOT_IN_THIS_FLOW: [&str; 9] = [
        "cbt",
        "rpo",
        "prefix",
        "connection id",
        "primary",
        "profile",
        "forced command",
        "engine",
        "store ",
    ];
    for running in [None, Some(true), Some(false)] {
        let mut s = system(ALL.iter().map(|&w| offer(w, true)).collect());
        s.running = running;
        for m in rank(&s) {
            let mut text = vec![m.name, m.why, m.consistency_text];
            text.extend(m.footprint);
            text.extend(m.lands_elsewhere);
            text.extend(m.not_covered);
            for sentence in text {
                let lower = sentence.to_lowercase();
                for word in NOT_IN_THIS_FLOW {
                    assert!(!lower.contains(word), "{word:?} in {sentence:?}");
                }
            }
            assert!(!m.not_covered.is_empty(), "{} leaves something out", m.name);
        }
    }
}

#[test]
fn a_plan_says_when_files_are_read_while_they_change() {
    let one = |way, running| {
        let mut s = system(vec![offer(way, true)]);
        s.running = running;
        rank(&s).remove(0)
    };
    for way in [
        SERVER,
        Way::Files {
            snapshot: Some(false),
        },
    ] {
        let m = one(way, Some(true));
        assert_eq!(m.consistency, Consistency::Running);
        assert!(m.consistency_text.starts_with("Read while running."));
    }
    assert_eq!(one(SNAPSHOT, Some(true)).consistency, Consistency::Moment);
    assert_eq!(
        one(Way::ChangedBlocks, Some(false)).consistency,
        Consistency::Off
    );
    // An unknown state is never taken for a machine that is switched off.
    assert_eq!(
        one(Way::ChangedBlocks, None).consistency,
        Consistency::Paused
    );
    assert_eq!(
        one(Way::Service, Some(false)).consistency,
        Consistency::Unknown
    );
}

fn place(id: &str, kind: Kind, role: Role) -> Destination {
    Destination {
        id: id.into(),
        name: id.into(),
        kind,
        role,
        first: None,
        beside: None,
        issue: None,
        free_bytes: None,
    }
}

const GB: u64 = 1_000_000_000;

fn disk(mount: &str, total: u64, free: u64) -> Local {
    Local {
        mount: mount.into(),
        system: mount == "/",
        total: total * GB,
        free: free * GB,
    }
}

#[test]
fn the_working_copy_goes_to_the_roomiest_disk_that_keeps_its_reserve() {
    let pick = |disks: &[Local], gb: Option<u64>| {
        working_copy(disks, gb.map(|n| n * GB)).map(|d| d.mount.clone())
    };
    let data = disk("/data", 1000, 500);
    let small = disk("/small", 1000, 200);
    let root = disk("/", 1000, 900);
    let all = [small.clone(), root.clone(), data.clone()];
    assert_eq!(pick(&all, Some(100)).as_deref(), Some("/data"));
    // The system disk only when nothing else has the room.
    assert_eq!(pick(&all, Some(600)).as_deref(), Some("/"));
    assert_eq!(pick(&all, Some(850)), None);
    // Ten percent of a large disk, fifteen gigabytes of a small one.
    assert_eq!(
        pick(std::slice::from_ref(&data), Some(400)).as_deref(),
        Some("/data")
    );
    assert_eq!(pick(std::slice::from_ref(&data), Some(401)), None);
    let tiny = disk("/tiny", 50, 40);
    assert_eq!(
        pick(std::slice::from_ref(&tiny), Some(25)).as_deref(),
        Some("/tiny")
    );
    assert_eq!(pick(std::slice::from_ref(&tiny), Some(26)), None);
    // Without a size the reserve still has to be free.
    assert_eq!(
        pick(std::slice::from_ref(&root), None).as_deref(),
        Some("/")
    );
    assert_eq!(pick(&[disk("/", 1000, 100)], None), None);
    assert_eq!(pick(&all, None).as_deref(), Some("/data"));
}

#[test]
fn the_program_says_before_it_is_installed_that_it_reads_only_zfs() {
    let computer = rank(&system(vec![offer(Way::Computer, true)])).remove(0);
    assert!(computer.not_covered[0].contains("not on one of the computer's ZFS file systems"));
    assert!(install_step("laptop").text.contains("only ZFS"));
}

#[test]
fn the_page_always_says_which_copies_exist() {
    let web = system(vec![]);
    let nas = place("NAS", Kind::Share, Role::Working);
    let b2 = place("B2", Kind::Cloud, Role::Other);
    let disks = [disk("/data", 1000, 500)];
    let server = |working, copies| Server {
        working,
        disks: &disks,
        copies,
    };
    let needed = |steps: &[Step]| steps.iter().any(|s| s.state == Progress::Needed);

    let (places, steps) = storage(&server(Some(&nas), true), &nas, &web);
    assert_eq!(places, ["NAS"]);
    assert!(!needed(&steps));

    let (places, steps) = storage(&server(Some(&nas), true), &b2, &web);
    assert_eq!(places, ["NAS", "B2"]);
    assert!(!needed(&steps));

    let (places, steps) = storage(&server(None, true), &b2, &web);
    assert_eq!(places, ["A working copy on this server, in /data", "B2"]);
    assert!(!needed(&steps));

    let first = Destination {
        first: Some("NAS".into()),
        role: Role::Working,
        ..b2.clone()
    };
    let (places, _) = storage(&server(Some(&first), true), &first, &web);
    assert_eq!(places, ["NAS", "B2"]);
    let second = place("Second", Kind::Cloud, Role::Other);
    let (places, _) = storage(&server(Some(&first), true), &second, &web);
    assert_eq!(places, ["NAS", "B2", "Second"]);

    // Until this version can copy a job's backups, it does not claim it will.
    let (_, steps) = storage(&server(Some(&nas), false), &b2, &web);
    assert!(needed(&steps));
    let (places, steps) = storage(&server(None, false), &b2, &web);
    assert_eq!(places, ["B2"]);
    assert!(needed(&steps) && steps.iter().all(|s| s.state != Progress::Next));
    let (_, steps) = storage(
        &Server {
            working: None,
            disks: &[],
            copies: true,
        },
        &b2,
        &web,
    );
    assert!(needed(&steps));

    let broken = Destination {
        issue: Some("Switch it on.".into()),
        ..nas.clone()
    };
    for chosen in [&broken, &b2] {
        let (_, steps) = storage(&server(Some(&broken), true), chosen, &web);
        assert!(needed(&steps));
    }
    let full = Destination {
        free_bytes: Some(10 * GB),
        ..nas.clone()
    };
    let (_, steps) = storage(&server(Some(&full), true), &full, &web);
    assert!(
        steps
            .iter()
            .any(|s| s.state == Progress::Note && s.text.contains("10 GB free"))
    );
    assert!(!needed(&steps));
}

#[test]
fn the_nightly_time_avoids_the_other_jobs() {
    let at = |hour: u16, minute: u16, minutes| Busy {
        start: hour * 60 + minute,
        minutes,
    };
    for (case, busy, expected) in [
        ("nothing else runs", vec![], "02:00"),
        (
            "a job at 01:00 needs its hour and half an hour more",
            vec![at(1, 0, 60)],
            "02:30",
        ),
        ("a job at 02:00", vec![at(2, 0, 60)], "03:30"),
        ("a job soon after", vec![at(3, 15, 60)], "02:00"),
        (
            "a daytime job does not matter",
            vec![at(14, 0, 120)],
            "02:00",
        ),
        (
            "a full night leaves the time that overlaps least",
            vec![at(22, 0, 360), at(5, 15, 60)],
            "04:30",
        ),
    ] {
        let schedule = quiet(&busy, 30);
        crate::timers::validate(&schedule).unwrap();
        assert_eq!(schedule.days.len(), 7);
        assert_eq!(schedule.time, expected, "{case}");
    }
}

#[test]
fn keeping_is_said_in_words() {
    assert!(
        KEEPS
            .text()
            .starts_with("One copy for each of the last 7 days, 4 weeks, 6 months and 1 year.")
    );
    let none = Keeps {
        daily: 0,
        weekly: 0,
        monthly: 0,
        annual: 0,
    };
    assert_eq!(none.text(), "Copies are kept until you remove them.");
}

/// The engine is another program, so its policy is compared at its source.
#[test]
fn the_policy_shown_before_the_first_backup_is_the_engines() {
    let source = include_str!("../../../engine/src/store/retention.rs");
    let policy = source
        .split_once("pub const POLICY: Policy = Policy {")
        .unwrap()
        .1;
    let policy = policy.split_once("};").unwrap().0;
    let of = |key: &str| -> u64 {
        policy
            .lines()
            .find_map(|l| l.trim().strip_prefix(key)?.strip_prefix(": "))
            .unwrap()
            .trim_end_matches(',')
            .parse()
            .unwrap()
    };
    assert_eq!(
        KEEPS,
        Keeps {
            daily: of("daily"),
            weekly: of("weekly"),
            monthly: of("monthly"),
            annual: of("annual"),
        }
    );
}

#[test]
fn sizes_and_estimates_are_round() {
    assert_eq!(size(1_500_000_000_000), "1.5 TB");
    assert_eq!(size(42_950_000_000), "43 GB");
    assert_eq!(size(999), "less than 1 MB");
    assert_eq!(estimate(None), None);
    assert_eq!(estimate(Some(0)), None);
    assert_eq!(estimate(Some(1)).unwrap().seconds, 60);
    assert_eq!(estimate(Some(8_000_000_000)).unwrap().seconds, 100);
}
