use super::*;
use crate::{
    connect::{
        fake::Server,
        pve,
        tests::{act, act_with},
        vsphere,
    },
    testdir::TempDir,
};
use std::path::Path;

fn found(server: &Server) -> Option<Value> {
    let mut found = None;
    let (outcome, ..) = act("look", "x", |ctx| {
        found = look(ctx, &server.address);
        Ok(Outcome::new("", json!({})))
    });
    outcome.unwrap();
    found
}

#[test]
fn looking_tells_the_kinds_apart_and_sends_no_login() {
    for (server, kind) in [
        (vsphere::tests::vmware(true, &[]), "vcenter"),
        (vsphere::tests::vmware(false, &[]), "esxi"),
        (pve::tests::proxmox(&[]), "proxmox"),
    ] {
        let seen = found(&server).unwrap();
        assert_eq!(seen["kind"], kind);
        assert_eq!(seen["fingerprint"], server.fingerprint());
        assert!(
            server
                .asked()
                .iter()
                .all(|a| !a.head.contains("Authorization") && !a.body.contains("password"))
        );
    }
    let web = Server::start(|_| ("200 OK", String::new(), "Proxmox Mail Gateway".into()));
    assert_eq!(found(&web), None);
}

#[test]
fn nothing_is_asked_or_made_on_vmware_while_govc_cannot_be_had() {
    for (vcenter, kind) in [(true, SystemKind::Vcenter), (false, SystemKind::Esxi)] {
        let server = vsphere::tests::vmware(vcenter, &[]);
        let base = TempDir::new("hypervisor-govc");
        let mut task = task();
        task.kind = kind;
        task.address = server.address.clone();
        task.fingerprint = server.fingerprint();
        let answer = json!({"fields":{"password":TYPED}});
        let (outcome, _, saved, _) = act_with("hypervisor-govc", answer, |ctx| {
            let http = client(&task)?;
            let content = vsphere::content(&http)?;
            let govc = govc::tests::unreachable(&base);
            add_new(ctx, &task, &Default::default(), http, Some(&content), &govc)
        });
        let why = outcome.unwrap_err();
        assert!(why.contains(crate::tools::GOVC_ADDRESS), "{why}");
        assert!(saved.iter().all(|r| r.awaiting_secret.is_none()));
        let only_looked = |a: &crate::connect::fake::Asked| {
            a.line.starts_with("GET ") || a.body.contains("RetrieveServiceContent")
        };
        assert!(server.asked().iter().all(only_looked));
    }
}

#[test]
fn a_backup_server_without_ssh_is_told_so_before_anything_is_made_on_proxmox() {
    let gone = || Err::<(), _>(ssh::NO_CLIENT.into());
    assert_eq!(ssh_of("root@pam", gone).unwrap_err(), ssh::NO_CLIENT);
    let silent = ssh_of("root@pam", || Err::<(), _>("No answer.".into()));
    assert!(silent.unwrap().unwrap_err().contains("Turn SSH on there"));
    // Without root its machines are listed, which takes no SSH.
    assert!(ssh_of("ops@pve", gone).unwrap().is_err());
    assert_eq!(ssh_of("root@pam", || Ok(1)), Ok(Ok(1)));
}

#[test]
fn govc_is_told_the_accepted_certificate_in_its_own_form() {
    let line = known_host("esx1.example", b"x").unwrap();
    let (host, print) = line.trim_end().split_once(' ').unwrap();
    assert_eq!(host, "esx1.example:443");
    assert_eq!(
        print,
        "2D:71:16:42:B7:26:B0:44:01:62:7C:A9:FB:AC:32:F5:C8:53:0F:B1:90:3C:C4:DB:02:25:87:17:92:1A:48:81"
    );
    assert!(
        known_host("[2001:db8::1]", b"x")
            .unwrap()
            .starts_with("[2001:db8::1]:443 ")
    );
    assert!(
        known_host("192.0.2.1:8443", b"x")
            .unwrap()
            .starts_with("192.0.2.1:8443 ")
    );
}

fn task() -> AddSystem {
    AddSystem {
        address: "vc.example".into(),
        kind: SystemKind::Vcenter,
        username: "admin@lab".into(),
        fingerprint: "0a".repeat(32),
        name: "Lab".into(),
        revision: String::new(),
    }
}

const ID: &str = "sys-1a2b3c4d";

fn folder(base: &TempDir, kind: SystemKind) -> Folder {
    let now = Made::new(kind, "vc.example", &"0a".repeat(32));
    Folder::make(base.join(ID), now).unwrap()
}

fn on_disk(base: &TempDir) -> Vec<String> {
    let all = std::fs::read_dir(base.join(ID)).into_iter().flatten();
    all.map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect()
}

/// What was asked, and how it went.
struct Went {
    access: Res<(String, String)>,
    asked: Option<String>,
}

fn went(answer: Value, work: impl FnOnce(&mut Context) -> Res<Access>) -> Went {
    let mut access = None;
    let (outcome, _, saved, _) = act_with("hypervisor-access", answer, |ctx| {
        access = Some(work(ctx)?);
        Ok(Outcome::new("", json!({})))
    });
    let mut asked = saved.into_iter().filter_map(|r| r.awaiting_secret);
    Went {
        access: outcome.map(|_| {
            let access = access.unwrap();
            (access.kind.into(), access.password.to_string())
        }),
        asked: asked.next().map(|a| a.identity.unwrap().fingerprint),
    }
}

const TYPED: &str = "MARKER<&>\"'1";

fn vmware(server: &Server, folder: &mut Folder, user: &str, answer: Value) -> Went {
    let http = server.client();
    let content = vsphere::content(&http).unwrap();
    let mut api = vsphere::Api::open(&http, &content, "admin@lab", TYPED)
        .ok()
        .unwrap();
    let mut task = task();
    task.username = user.into();
    went(answer, |ctx| {
        vmware_access(ctx, &task, ID, folder, &mut api, TYPED)
    })
}

fn proxmox(server: &Server, folder: &mut Folder, user: &str, answer: Value) -> Went {
    let admin = pve::Api::sign_in(server.client(), "root@pam", pve::tests::PASSWORD)
        .ok()
        .unwrap();
    went(answer, |ctx| {
        proxmox_access(ctx, &task(), ID, folder, &admin, user)
    })
}

fn sent(server: &Server, what: &str) -> bool {
    let all = server.asked();
    all.iter()
        .any(|a| a.line.contains(what) || a.body.contains(&format!("<{what} ")))
}

#[test]
fn an_entered_login_is_kept_only_after_a_yes_that_names_it() {
    let base = TempDir::new("hypervisor-vmware-keep");
    let server = vsphere::tests::vmware(true, &["CreateLocalPersonUser", "limited"]);
    let mut folder = folder(&base, SystemKind::Vcenter);
    let yes = json!({"accept": "backup@lab"});
    let kept = vmware(&server, &mut folder, "backup@lab", yes);
    assert_eq!(kept.asked.as_deref(), Some("backup@lab"));
    assert_eq!(kept.access.unwrap(), ("entered-login".into(), TYPED.into()));
    let no = json!({"cancel": true});
    let kept = vmware(&server, &mut folder, "backup@lab", no);
    assert!(kept.access.unwrap_err().contains("stopped"));
    assert!(folder.made.is_empty());
}

#[test]
fn a_token_on_an_entered_login_is_made_only_after_a_yes_that_names_it() {
    let base = TempDir::new("hypervisor-pve-keep");
    let token = "/token/airgap-1a2b3c4d";
    let server = pve::tests::proxmox(&["POST /access/roles", "limited"]);
    let mut folder = folder(&base, SystemKind::Proxmox);
    let kept = proxmox(&server, &mut folder, "ops@pve", json!({"cancel": true}));
    assert!(kept.access.is_err() && !sent(&server, token));
    assert!(folder.made.is_empty());
    let yes = json!({"accept": "ops@pve"});
    let kept = proxmox(&server, &mut folder, "ops@pve", yes);
    assert_eq!(kept.asked.as_deref(), Some("ops@pve"));
    assert_eq!(kept.access.unwrap().0, "own-token");
    assert_eq!(folder.made.tokens, ["ops@pve!airgap-1a2b3c4d"]);
    assert!(sent(&server, token) && !folder.made.account);
}

/// Tries to connect with a login that cannot make an account, on each platform in turn. `rights`
/// is what the fake servers know about it.
fn each(rights: &'static str, user: &str, check: impl Fn(&str, Went, &Server)) {
    // The fake servers take a list that lives as long as they do.
    let refused = |what: &'static str| -> &'static [&'static str] { vec![what, rights].leak() };
    let yes = || json!({"accept": user});
    for (name, kind) in [
        ("vcenter", SystemKind::Vcenter),
        ("esxi", SystemKind::Esxi),
        ("proxmox", SystemKind::Proxmox),
    ] {
        let base = TempDir::new("hypervisor-rights");
        let mut folder = folder(&base, kind);
        let (server, kept) = match kind {
            SystemKind::Proxmox => {
                let server = pve::tests::proxmox(refused("POST /access/roles"));
                let kept = proxmox(&server, &mut folder, user, yes());
                (server, kept)
            }
            _ => {
                let vcenter = kind == SystemKind::Vcenter;
                let first = ["CreateUser", "CreateLocalPersonUser"][usize::from(vcenter)];
                let server = vsphere::tests::vmware(vcenter, refused(first));
                let kept = vmware(&server, &mut folder, user, yes());
                (server, kept)
            }
        };
        check(name, kept, &server);
    }
}

#[test]
fn an_administrator_under_any_name_is_never_kept_and_not_asked_about() {
    each("administrator", "chief@lab", |name, kept, server| {
        assert_eq!(kept.asked, None, "{name}");
        let why = kept.access.unwrap_err();
        assert!(why.contains("chief@lab may change permissions"), "{why}");
        // It had the rights to make the account, so the reason matters most.
        assert!(why.contains("The login lacks the privilege"), "{why}");
        assert!(!sent(server, "/token/"), "{name}");
    });
}

#[test]
fn a_login_whose_rights_are_not_known_counts_as_an_administrator() {
    for unknown in ["HasPrivilegeOnEntities", "GET /access/permissions"] {
        each(unknown, "chief@lab", |name, kept, server| {
            assert!(kept.access.is_err(), "{name}");
            assert_eq!(kept.asked, None, "{name}");
            assert!(!sent(server, "/token/"), "{name}");
        });
    }
}

#[test]
fn a_limited_login_gets_the_question_whatever_its_name() {
    for rights in ["limited", "blind"] {
        each(rights, "administrator@lab", |name, kept, _| {
            assert_eq!(kept.asked.as_deref(), Some("administrator@lab"), "{name}");
            assert!(kept.access.is_ok(), "{name}");
        });
    }
}

#[test]
fn the_question_says_how_far_the_account_reaches() {
    let mut task = task();
    assert!(vmware_question(&task).contains("covers the whole vCenter"));
    task.kind = SystemKind::Esxi;
    assert!(vmware_question(&task).contains("covers the whole host"));
}

/// Only silence means that the removal goes on without a login.
#[test]
fn a_person_who_stops_the_question_stops_the_removal() {
    let (outcome, ..) = act_with("hypervisor-stop", json!({"cancel": true}), |ctx| {
        let typed = administrator(ctx, "vc.example", "its own account")?;
        Ok(Outcome::new(format!("{}", typed.is_some()), json!({})))
    });
    assert!(outcome.unwrap_err().contains("stopped"));
}

/// The account was made before the file could not be written.
#[test]
fn an_account_goes_again_when_its_end_date_cannot_be_saved() {
    let base = TempDir::new("hypervisor-expiry");
    let server = vsphere::tests::vmware(true, &[]);
    let mut folder = folder(&base, SystemKind::Vcenter);
    std::fs::create_dir(folder.path.join(connected::EXPIRES)).unwrap();
    let kept = vmware(&server, &mut folder, "admin@lab", json!({}));
    assert!(kept.access.is_err());
    assert!(sent(&server, "DeleteLocalPrincipal") && folder.made.is_empty());
}

#[test]
fn what_could_not_be_taken_back_is_taken_off_by_the_next_try() {
    let base = TempDir::new("hypervisor-again");
    let refused = &["SetEntityPermissions", "DeleteLocalPrincipal"];
    let server = vsphere::tests::vmware(true, refused);
    let mut first = folder(&base, SystemKind::Vcenter);
    let no = json!({"cancel": true});
    assert!(vmware(&server, &mut first, "admin@lab", no).access.is_err());
    drop(first);
    assert_eq!(on_disk(&base), ["made.json"]);
    let mut again = folder(&base, SystemKind::Vcenter);
    assert_eq!(
        still_there(ID, &again.made),
        [
            "the user airgap-1a2b3c4d",
            "the role \"Airgap backup 1a2b3c4d\""
        ]
    );
    let server = vsphere::tests::vmware(true, &[]);
    let kept = vmware(&server, &mut again, "admin@lab", json!({}));
    assert_eq!(kept.access.unwrap().0, "own-account");
    let at = |what: &str| {
        let what = format!("<{what} ");
        server.asked().iter().position(|a| a.body.contains(&what))
    };
    assert!(at("DeleteLocalPrincipal").unwrap() < at("CreateLocalPersonUser").unwrap());
    assert!(again.made.account);
}

/// The record says so before the request goes out, for an action that is killed right after.
#[test]
fn an_account_is_on_record_before_it_is_made() {
    let base = TempDir::new("hypervisor-ahead");
    let path = base.join(ID).join("made.json");
    let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
    let (file, noted) = (path.clone(), seen.clone());
    let server = Server::start(move |asked| {
        if asked.line == "POST /api2/json/access/ticket" {
            let ticket = json!({"data":{"ticket":"x","CSRFPreventionToken":"y"}});
            return ("200 OK", String::new(), ticket.to_string());
        }
        if asked.line == "POST /api2/json/access/roles" {
            *noted.lock().unwrap() = std::fs::read_to_string(&file).ok();
        }
        ("500 broken", String::new(), String::new())
    });
    let mut folder = folder(&base, SystemKind::Proxmox);
    assert!(
        proxmox(&server, &mut folder, "ops@pve", json!({}))
            .access
            .is_err()
    );
    let seen = seen.lock().unwrap().clone().unwrap();
    assert!(seen.contains("\"account\": true"), "{seen}");
    // Refused at the first step, so nothing is there.
    assert!(
        !std::fs::read_to_string(Path::new(&path))
            .unwrap()
            .contains("\"account\": true")
    );
}

#[test]
fn a_node_stays_on_record_whether_or_not_its_program_answers() {
    let names = ["pve1", "pve2", "pve3"].map(String::from);
    let alias = |n: usize| Some(format!("{ID}.{n}"));
    let installed = nodes::Installed {
        nodes: BTreeMap::from([("pve1".into(), alias(0).unwrap())]),
        missed: vec!["pve3".into()],
        left: vec!["pve2".into()],
    };
    let now = on_nodes(BTreeMap::new(), &names, &Ok(installed));
    assert_eq!(
        now,
        BTreeMap::from([("pve1".into(), alias(0)), ("pve2".into(), None)])
    );
    let failed = |left| {
        Err(nodes::Failed {
            why: String::new(),
            left,
        })
    };
    assert_eq!(on_nodes(BTreeMap::new(), &names, &failed(true)).len(), 3);
    assert!(on_nodes(BTreeMap::new(), &names, &failed(false)).is_empty());
    // Nothing that failed this time takes an earlier one off the record.
    let before = BTreeMap::from([("pve9".into(), None)]);
    assert_eq!(on_nodes(before.clone(), &names, &failed(false)), before);
    let mut made = Made::new(SystemKind::Proxmox, "x", "y");
    made.nodes = before;
    let left = still_there(ID, &made).join(", ");
    assert!(left.contains("pve9") && left.contains("airgap:sys-1a2b3c4d"));
}

fn machine(name: &str, blocked: Option<(&str, &str)>) -> connected::Machine {
    connected::Machine {
        source: "s".into(),
        object: name.into(),
        name: name.into(),
        methods: vec![connected::Method {
            method: "native",
            available: blocked.is_none(),
            reason: blocked.map_or("fine", |b| b.0).into(),
            fix: blocked.map(|b| b.1.into()),
        }],
    }
}

#[test]
fn the_result_counts_the_machines_and_names_the_commonest_obstacle_and_its_fix() {
    let access = Access {
        kind: "own-account",
        username: "u".into(),
        password: Zeroizing::new("MARKER".into()),
        native: Value::Null,
        notes: vec!["note".into()],
    };
    let uefi = Some(("It starts with UEFI.", "Add it by address."));
    let machines = [
        machine("a", None),
        machine("b", Some(("It is locked.", "Wait."))),
        machine("c", uefi),
        machine("d", uefi),
    ];
    let done = report(&task(), "sys-1a2b3c4d", &access, &machines);
    assert_eq!(
        done.message,
        "Connected Lab. 4 machines found. 1 can be backed up over this connection, 3 not yet. About c and d: It starts with UEFI. Add it by address."
    );
    assert_eq!(done.result["ready"], 1);
    assert_eq!(done.result["blocked"][0]["machines"], json!(["c", "d"]));
    assert!(!done.result.to_string().contains("MARKER"));
    let none = report(&task(), "sys-1a2b3c4d", &access, &[]);
    assert!(
        none.message
            .contains("0 machines found. If there should be some")
    );
}

/// Without an answer the rest of a removal goes on. With one it stops if a job was saved.
#[test]
fn a_login_for_a_removal_does_not_hide_that_the_system_is_used_again() {
    let typed = json!({"fields": {"username": "admin", "password": "x"}});
    let (outcome, ..) = act_with("remove-in-use", typed, |ctx| {
        ctx.unused = Some(Box::new(|| {
            Err("The job Nightly still backs this up.".into())
        }));
        administrator(ctx, "192.0.2.7", "its own account")
            .map(|login| Outcome::new(login.map_or("nobody", |_| "somebody"), json!({})))
    });
    assert!(outcome.unwrap_err().contains("Nightly"));
}
