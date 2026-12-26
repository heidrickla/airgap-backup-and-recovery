use super::{
    secret::tests::{ID, MARKER, answer, place, send},
    *,
};
use crate::testdir::TempDir;
use serde_json::json;
use std::{cell::RefCell, path::Path};

/// Every file under `dir`, with its contents.
fn files(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut all = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            all.extend(files(&entry.path()));
        } else if kind.is_file() {
            all.push((
                entry.path().display().to_string(),
                std::fs::read(entry.path()).unwrap(),
            ));
        }
    }
    all
}

/// Runs `operation` as `run` does, with `typed` sent once the question is published. Returns
/// the outcome and everything under the action's folder: results as saved, and the log.
pub(super) fn act(
    tag: &str,
    typed: &str,
    operation: impl FnOnce(&mut Context) -> Res<Outcome>,
) -> (Res<String>, ActResult, Vec<ActResult>, TempDir) {
    act_with(tag, json!({"fields": {"password": typed}}), operation)
}

/// `act` with any answer. It gets the id of the question it answers, and only its fields.
pub(super) fn act_with(
    tag: &str,
    answer: serde_json::Value,
    operation: impl FnOnce(&mut Context) -> Res<Outcome>,
) -> (Res<String>, ActResult, Vec<ActResult>, TempDir) {
    let (base, place) = place(tag);
    let results = base.join("results");
    std::fs::create_dir(&results).unwrap();
    let saved = RefCell::new(Vec::new());
    let sender = RefCell::new(None);
    let intake = Place::at(base.join("run/secret"));
    let save = |r: &ActResult| {
        let n = saved.borrow().len();
        let path = results.join(format!("{ID}-{n}.json"));
        std::fs::write(path, serde_json::to_vec_pretty(r).unwrap()).unwrap();
        if let Some(ask) = &r.awaiting_secret {
            let mut answer = answer.clone();
            answer["question"] = ask.id.as_str().into();
            if let Some(fields) = answer.get_mut("fields").and_then(|f| f.as_object_mut()) {
                fields.retain(|name, _| ask.fields.iter().any(|f| f.name == *name));
            }
            *sender.borrow_mut() = Some(send(&intake, serde_json::to_vec(&answer).unwrap()));
        }
        saved.borrow_mut().push(r.clone());
    };
    let mut log = Log::to(&results.join(format!("{ID}.log")));
    let mut result = ActResult {
        id: ID.into(),
        state: "running".into(),
        ..Default::default()
    };
    let outcome = finish(
        Context {
            id: ID,
            log: &mut log,
            result: &mut result,
            place,
            save: &save,
            typed: Zeroizing::default(),
            unused: None,
        },
        operation,
    );
    // As `act::main` finishes.
    match &outcome {
        Ok(m) | Err(m) => {
            result.message.clone_from(m);
            log.line(&format!("done: {m}"));
        }
    }
    save(&result);
    if let Some(sender) = sender.take() {
        sender.join().unwrap().unwrap();
    }
    (outcome, result, saved.into_inner(), base)
}

/// Runs something that needs a context and asks no question.
pub(super) fn with_context<T>(work: impl FnOnce(&mut Context) -> Res<T>) -> Res<T> {
    let mut done = None;
    let (outcome, ..) = act("connect-context", "x", |ctx| {
        done = Some(work(ctx)?);
        Ok(Outcome::new("", json!({})))
    });
    outcome.map(|_| done.unwrap())
}

/// The forms of the marker that must be nowhere: as typed, and as JSON and a URL carry it.
fn assert_clean(base: &TempDir) {
    let all = files(base);
    assert!(all.len() >= 3, "{all:?}");
    for (path, bytes) in all {
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains("MARKER"), "{path}: {text}");
    }
}

/// An operation that leaks its login in every way it can still leaves none of it behind.
#[test]
fn a_typed_login_is_in_no_file_the_flow_wrote() {
    let (outcome, result, saved, base) = act("connect-marker", MARKER, |ctx| {
        ctx.say("before the question");
        let login = ctx.ask(Ask::password("lab"))?;
        let password = login.get("password")?.expose();
        ctx.say(&format!("signing in with {password}"));
        ctx.stream(sys::cmd("printf")?.args(["%s\\n", password]))?;
        let url = "https://lab.example/?p=MARKER-7f3a%22%5C%20%C3%A9";
        ctx.say(url);
        Ok(Outcome::new(
            format!("signed in with {password}"),
            json!({"name": "lab", "nested": [{"password": password}, url]}),
        ))
    });
    assert_eq!(outcome.unwrap(), "signed in with [redacted]");
    assert_eq!(
        result.connect.unwrap(),
        json!({"name": "lab", "nested": [
            {"password": "[redacted]"},
            "https://lab.example/?p=[redacted]"
        ]})
    );
    // The question was published while the action ran, and withdrawn once it was answered.
    let asked: Vec<_> = saved.iter().map(|r| r.awaiting_secret.is_some()).collect();
    assert_eq!(asked, [true, false, false]);
    assert!(saved.iter().all(|r| r.state == "running"));
    assert_eq!(
        saved[0].awaiting_secret.as_ref().unwrap().fields[0].name,
        "password"
    );
    let log = std::fs::read_to_string(base.join(format!("results/{ID}.log"))).unwrap();
    assert_eq!(
        log,
        "before the question\nsigning in with [redacted]\n[redacted]\n\
         https://lab.example/?p=[redacted]\ndone: signed in with [redacted]\n"
    );
    assert_clean(&base);
}

/// A login can be part of an id or of the name of a share. The page sends those back, so they
/// stay as they are, and only what a person reads is searched for the login.
#[test]
fn a_login_that_is_part_of_an_id_or_a_share_name_changes_neither() {
    let shares = [("backup-2026", "for backup only"), ("photos", "")]
        .map(|(name, comment)| json!({"name": name, "comment": comment}));
    let (outcome, result, ..) = act("connect-exact", "backup", |ctx| {
        ctx.ask(Ask::password("lab"))?;
        Ok(Outcome::new(
            "backup was accepted",
            json!({"id": "dst-backup01", "path": "/srv/backup", "kind": "smb",
                "bucket": "backup-of-lab", "shares": shares,
                "warnings": ["lab said: backup is wrong"], "said": {"name": ["backup"]}}),
        ))
    });
    assert_eq!(outcome.unwrap(), "[redacted] was accepted");
    assert_eq!(
        result.connect.unwrap(),
        json!({"id": "dst-backup01", "path": "/srv/backup", "kind": "smb",
            "bucket": "backup-of-lab",
            "shares": [
                {"name": "backup-2026", "comment": "for [redacted] only"},
                {"name": "photos", "comment": ""}
            ],
            "warnings": ["lab said: [redacted] is wrong"], "said": {"name": ["[redacted]"]}})
    );
}

#[test]
fn a_typed_login_is_not_in_the_error_either() {
    let (outcome, result, _, base) = act("connect-error", MARKER, |ctx| {
        let login = ctx.ask(Ask::password("lab"))?;
        let password = login.get("password")?.expose();
        Err(format!(
            "lab refused {password}: {}",
            json!({"password": password})
        ))
    });
    let e = outcome.unwrap_err();
    assert_eq!(e, r#"lab refused [redacted]: {"password":"[redacted]"}"#);
    assert!(result.connect.is_none() && result.awaiting_secret.is_none());
    assert_clean(&base);
}

/// A stop ends the operation with its own sentence and withdraws the question.
#[test]
fn a_stop_ends_the_operation() {
    let (outcome, result, saved, _base) =
        act_with("connect-stop", json!({"cancel": true}), |ctx| {
            ctx.ask(Ask::password("lab"))?;
            Ok(Outcome::new("went on", json!({})))
        });
    assert!(outcome.unwrap_err().starts_with("You stopped this."));
    assert!(result.awaiting_secret.is_none() && saved[1].awaiting_secret.is_none());
}

/// A login an operation made itself is kept out the same way once it says so.
#[test]
fn a_login_made_by_the_operation_can_be_remembered() {
    let (outcome, ..) = act("connect-remember", "x", |ctx| {
        ctx.remember("made-1");
        ctx.remember("");
        Err("made-1 was refused".into())
    });
    assert_eq!(outcome.unwrap_err(), "[redacted] was refused");
}

/// Runs this test binary as a child that panics with a login in hand.
#[test]
fn a_panic_does_not_show_a_login() {
    let out = sys::cmd(std::env::current_exe().unwrap().to_str().unwrap())
        .unwrap()
        .args(["--exact", "connect::tests::child_panic", "--nocapture"])
        .env("AIRGAP_TEST_PANIC", "1")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success() && text.contains("panicked"), "{text}");
    assert!(
        text.contains("[secret]") && !text.contains("MARKER"),
        "{text}"
    );
}

/// The child half of `a_panic_does_not_show_a_login`.
#[test]
fn child_panic() {
    if std::env::var_os("AIRGAP_TEST_PANIC").is_none() {
        return;
    }
    let (_base, place) = place("connect-panic");
    let mut sender = None;
    let answer = secret::receive(&place, ID, Ask::password("lab"), |ask| {
        sender = Some(send(&place, answer(&ask.id, MARKER)));
    });
    sender.unwrap().join().unwrap().unwrap();
    answer.expect_err("a login in hand");
}

fn task(value: serde_json::Value) -> Result<Task, String> {
    serde_json::from_value(value).map_err(|e| e.to_string())
}

const HOST_KEY: &str = "SHA256:abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNO12";

fn examples() -> Vec<serde_json::Value> {
    let certificate = "0a".repeat(32);
    let revision = "0b".repeat(16);
    vec![
        json!({"op":"look","address":"lab.example"}),
        json!({"op":"add-system","address":"192.0.2.1:22","kind":"linux","username":"root",
            "fingerprint":HOST_KEY,"name":"Lab","revision":""}),
        json!({"op":"add-system","address":"vc.example","kind":"vcenter","username":"backup@lab",
            "fingerprint":certificate,"name":"Lab","revision":revision}),
        json!({"op":"remove-system","id":"sys-1a2b3c4d","revision":revision,"confirm":"Lab"}),
        json!({"op":"list-disks"}),
        json!({"op":"use-disk","disk":"sdb","identity":"WD 123","format":true,
            "confirm":"sdb","name":"Disk","revision":""}),
        json!({"op":"list-shares","address":"nas.example","protocol":"smb","username":"me"}),
        json!({"op":"use-share","address":"nas.example","protocol":"nfs","share":"/export/b",
            "username":"","name":"NAS","revision":""}),
        json!({"op":"add-b2","name":"Cloud","bucket":"backup-lab","revision":""}),
        json!({"op":"remove-destination","id":"dst-1a2b3c4d","revision":revision,"confirm":"NAS"}),
        json!({"op":"mark-system","id":"sys-1a2b3c4d","often_off":true,"revision":""}),
        json!({"op":"install-program","id":"sys-1a2b3c4d","destination":"dst-1a2b3c4d","revision":""}),
        json!({"op":"update-program","id":"sys-1a2b3c4d","revision":""}),
        json!({"op":"remove-program","id":"sys-1a2b3c4d","revision":"","confirm":"Lab"}),
        json!({"op":"use-copy","id":"dst-1a2b3c4d","revision":revision,"confirm":"NAS"}),
        json!({"op":"remove-system","id":"sys-1a2b3c4d","revision":revision,"confirm":"Lab","job":"airgap-job@0123456789abcdef"}),
    ]
}

#[test]
fn every_operation_has_the_agreed_form_and_nothing_more() {
    for value in examples() {
        let parsed = task(value.clone()).unwrap();
        parsed.validate().unwrap_or_else(|e| panic!("{value}: {e}"));
        assert_eq!(serde_json::to_value(&parsed).unwrap(), value);
        // A login sent with the request is an unknown field, not something to carry along.
        let mut with_password = value.clone();
        with_password["password"] = json!("MARKER");
        let e = task(with_password).unwrap_err();
        assert!(!e.contains("MARKER"), "{e}");
    }
}

#[test]
fn values_that_could_mislead_a_tool_are_refused() {
    let all = examples();
    for (example, field, bad) in [
        (0, "address", json!("https://lab.example")),
        (0, "address", json!("-oProxyCommand=x")),
        (0, "address", json!("lab.example/x")),
        (1, "username", json!("-l root")),
        (1, "username", json!("")),
        (1, "fingerprint", json!("0a".repeat(32))),
        (1, "fingerprint", json!("")),
        (1, "name", json!("a\nb")),
        (1, "revision", json!("1")),
        (2, "fingerprint", json!(HOST_KEY)),
        (3, "id", json!("dst-1a2b3c4d")),
        (3, "id", json!("primary")),
        (5, "disk", json!("../sda")),
        (5, "disk", json!("")),
        (5, "identity", json!("")),
        (5, "confirm", json!("")),
        (5, "format", json!(false)),
        (6, "username", json!("")),
        (7, "share", json!("/export/../etc")),
        (7, "share", json!("export")),
        (7, "username", json!("me")),
        (7, "protocol", json!("smb")),
        (8, "bucket", json!("no_underscore")),
        (8, "bucket", json!("b2-reserved")),
        (9, "id", json!("sys-1a2b3c4d")),
        (9, "confirm", json!("")),
        (10, "id", json!("dst-1a2b3c4d")),
        (11, "id", json!("primary")),
        (11, "destination", json!("sys-1a2b3c4d")),
        (12, "revision", json!("1")),
        (13, "confirm", json!("")),
        (14, "id", json!("sys-1a2b3c4d")),
        (14, "confirm", json!("")),
        (9, "job", json!("airgap-job@0123456789abcdef")),
        (15, "job", json!("airgap-engine-backup")),
    ] {
        let mut value = all[example].clone();
        value[field] = bad;
        assert!(task(value.clone()).unwrap().validate().is_err(), "{value}");
    }
}

#[test]
fn unfinished_operations_say_so() {
    for (op, example) in examples().into_iter().enumerate() {
        // The first two go to the network. Disks, shares and B2 are finished, and a test must not
        // look at this computer's.
        if matches!(op, 0 | 1 | 4..=8) {
            continue;
        }
        // Removal looks its entry up first, and nothing is connected here.
        let expected = match op {
            // Looking is finished, and finding nothing is an answer.
            0 => continue,
            2 => "changed meanwhile",
            14 => "Choose a disk or share",
            3 | 9.. => "no longer in the list",
            _ => "is not available yet.",
        };
        let (outcome, ..) = act("connect-stub", "x", |ctx| {
            task(example.clone()).unwrap().execute(ctx)
        });
        let e = outcome.unwrap_err();
        assert!(e.contains(expected), "{example}: {e}");
    }
}

/// Minutes can pass before a login is typed. What was free to go then may be in use now.
#[test]
fn an_answer_does_not_remove_what_a_job_started_to_use() {
    let question = || Ask::password("root on 192.0.2.7");
    for used in [false, true] {
        let (outcome, ..) = act("connect-in-use", MARKER, |ctx| {
            ctx.unused = Some(Box::new(move || match used {
                true => Err("The job Nightly still backs this up.".into()),
                false => Ok(()),
            }));
            ctx.ask(question())?;
            Ok(Outcome::new("Removed.", json!({})))
        });
        assert_eq!(outcome.is_err(), used);
        if let Err(error) = outcome {
            assert!(error.contains("Nightly"), "{error}");
        }
    }
    // The list on the page is not the one that is saved.
    let gone = Remove {
        revision: "1".repeat(32),
        id: "sys-1a2b3c4d".into(),
        confirm: "Lab".into(),
        job: None,
    };
    let error = unused(&gone).unwrap_err();
    assert!(error.contains("changed meanwhile"), "{error}");
}
