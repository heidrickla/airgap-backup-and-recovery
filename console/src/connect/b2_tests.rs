use super::super::tests::act_with;
use super::*;
use crate::testdir::{TempDir, stub};
use std::path::Path;

const SECRET: &str = "MARKER-pasted";

/// Says whose key was pasted. Written to `owner`, it is what the stand-in answers.
const OWNER: &str = r#"{"account":"acc","makes":true}"#;
const LIMITED: &str = r#"{"account":"acc","makes":false}"#;

/// Notes and logins in a folder of the test. No destination is in the list yet.
fn unfinished(dir: &TempDir) -> Unfinished {
    Unfinished {
        dir: dir.join("setups"),
        store: credentials::Store::at(dir.join("credentials.d")),
        finished: |_| Ok(false),
        unlist: |_| Ok(()),
    }
}

fn notes(dir: &TempDir) -> usize {
    std::fs::read_dir(dir.join("setups")).map_or(0, Iterator::count)
}

/// A stand-in for the engine that keeps every request it gets, one per line.
fn engine(dir: &TempDir, script: &str) -> String {
    let path = dir.join("engine");
    let seen = dir.join("seen");
    let owner = dir.join("owner");
    std::fs::write(&owner, OWNER).unwrap();
    stub(
        &path,
        &format!(
            "#!/bin/sh\nread -r request || :\nenv >> {0}.env\n[ $1 = b2-account ] && exec cat {1}\nprintf '%s %s\\n' \"$1\" \"$request\" >> {0}\n{script}\n",
            seen.display(),
            owner.display()
        ),
    );
    path.to_str().unwrap().into()
}

fn requests(dir: &Path) -> Vec<(String, serde_json::Value)> {
    std::fs::read_to_string(dir.join("seen"))
        .unwrap_or_default()
        .lines()
        .map(|line| {
            let (command, request) = line.split_once(' ').unwrap();
            // The engine reads the request to its end, which has no line break of its own.
            (command.into(), serde_json::from_str(request).unwrap())
        })
        .collect()
}

const MADE: &str = r#"{"outcome":"created","bucket":"airgap-1","bucket_created":true,"prefix":"airgap/1/","expires":null,"sets":0,"writer":{"key_id":"w","key_name":"n","application_key":"MARKER-writer"},"reader":{"key_id":"r","key_name":"n","application_key":"MARKER-reader"}}"#;
const AS_IS: &str = r#"{"outcome":"as-is","bucket":"mine-1","bucket_created":false,"prefix":"home/","expires":1800000000,"sets":2,"writer":{"key_id":"p","key_name":null,"application_key":"MARKER-pasted"},"reader":null}"#;

fn typed() -> serde_json::Value {
    json!({"fields":{"key_id":"master-id","application_key":SECRET}})
}

fn task() -> AddB2 {
    AddB2 {
        name: "Offsite".into(),
        bucket: "airgap-1".into(),
        revision: String::new(),
    }
}

/// No key is in what the action wrote or in the environment of the engine.
fn assert_clean(action: &TempDir, engine: &TempDir) {
    let results = action.join("results");
    let mut files: Vec<_> = std::fs::read_dir(results)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.push(engine.join("seen.env"));
    for path in files {
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(!text.contains("MARKER"), "{}: {text}", path.display());
    }
}

#[test]
fn a_pasted_key_becomes_limited_keys_and_is_not_kept() {
    let dir = TempDir::new("b2-add");
    let engine = engine(&dir, &format!("echo '{MADE}'"));
    let mut saved = None;
    let (outcome, result, asked, action) = act_with("b2-add-act", typed(), |ctx| {
        add_with(
            &engine,
            ctx,
            &task(),
            Some("/srv/x"),
            &unfinished(&dir),
            |_, id, ready| {
                let logins = logins(id, ready);
                saved = Some((
                    id.to_string(),
                    logins
                        .iter()
                        .map(|(name, value)| (name.clone(), value.to_string()))
                        .collect::<Vec<_>>(),
                ));
                Ok(())
            },
        )
    });
    let message = outcome.unwrap();
    assert!(message.contains("Offsite is ready") && message.contains("new bucket airgap-1"));
    let (id, logins) = saved.unwrap();
    let family = credentials::family(&id);
    let expected = [
        ("_KEY_ID", "w"),
        ("_APP_KEY", "MARKER-writer"),
        ("_BUCKET", "airgap-1"),
        ("_VIEW_KEY_ID", "r"),
        ("_VIEW_APP_KEY", "MARKER-reader"),
    ]
    .map(|(name, value)| (format!("{family}{name}"), value.to_string()));
    assert_eq!(logins, expected);
    let requests = requests(&dir.0);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, "b2-setup");
    assert_eq!(
        requests[0].1,
        json!({"key_id":"master-id","application_key":SECRET,"bucket":"airgap-1","label":id})
    );
    let shown = result.connect.unwrap();
    assert_eq!(
        (&shown["id"], &shown["working"]),
        (&json!(id), &json!("/srv/x"))
    );
    let prompt = &asked[0].awaiting_secret.as_ref().unwrap().prompt;
    assert!(prompt.contains(NOTICE), "{prompt}");
    assert!(prompt.contains("working copy") && prompt.contains("/srv/x"));
    assert_clean(&action, &dir);
    assert_eq!(notes(&dir), 0, "a finished setup needs no note");
}

#[test]
fn a_destination_that_cannot_be_saved_gives_back_what_was_made() {
    let dir = TempDir::new("b2-undo");
    let engine = engine(
        &dir,
        &format!("case $1 in b2-setup) echo '{MADE}';; *) echo '{{\"working\":0}}';; esac"),
    );
    let run = |dir: &TempDir, engine: &str| {
        act_with("b2-undo-act", typed(), |ctx| {
            add_with(engine, ctx, &task(), None, &unfinished(dir), |_, id, _| {
                // The login was saved before the step that failed.
                let login = [("DST_X_APP_KEY", "MARKER-writer")];
                unfinished(dir).store.write(id, &login).unwrap();
                Err("No room.".into())
            })
        })
    };
    let (outcome, _, _, action) = run(&dir, &engine);
    assert_eq!(outcome.unwrap_err(), "No room.");
    let logins = |dir: &TempDir| unfinished(dir).store.load().names().len();
    assert_eq!((notes(&dir), logins(&dir)), (0, 0));
    // Even an error that quotes a new key leaves without it.
    let quoted = act_with("b2-quoted-act", typed(), |ctx| {
        add_with(
            &engine,
            ctx,
            &task(),
            None,
            &unfinished(&dir),
            |_, _, ready| {
                let reader = ready.reader.as_ref().unwrap();
                Err(format!(
                    "{} {}",
                    *ready.writer.application_key, *reader.application_key
                ))
            },
        )
    });
    assert_eq!(quoted.0.unwrap_err(), "[redacted] [redacted]");
    assert_clean(&quoted.3, &dir);
    let (command, request) = requests(&dir.0).pop().unwrap();
    assert_eq!(command, "b2-remove-keys");
    assert_eq!(request["with"]["key_id"], "master-id");
    assert_eq!(request["everything"], true);
    let label = request["label"].as_str().unwrap();
    assert_eq!(label, requests(&dir.0)[2].1["label"]);
    assert_clean(&action, &dir);

    // What stays behind is named.
    let dir = TempDir::new("b2-undo-left");
    let engine = self::engine(
        &dir,
        &format!(
            "case $1 in b2-setup) echo '{MADE}';; *) echo '{{\"error\":\"No answer.\"}}'; exit 1;; esac"
        ),
    );
    let error = run(&dir, &engine).0.unwrap_err();
    assert!(
        error.contains("No room. No answer.")
            && error.contains("airgap-backup-dst-")
            && error.contains("bucket airgap-1"),
        "{error}"
    );
    assert_eq!(notes(&dir), 1, "and is written down for the next try");
}

/// The setup is stopped at any point: by a crash, a lost reply or a full disk.
#[test]
fn the_next_setup_clears_what_a_cut_off_one_left() {
    let dir = TempDir::new("b2-cut-off");
    let engine = engine(
        &dir,
        &format!("case $1 in b2-setup) echo '{MADE}';; *) echo '{{\"working\":0}}';; esac"),
    );
    let place = unfinished(&dir);
    let _ = place.lock().unwrap();
    let note = |id: &str, account: &str, keys: bool| {
        let made = Made {
            account: account.into(),
            bucket: "airgap-old".into(),
            keys,
        };
        place.note(id, &made).unwrap();
        place
            .store
            .write(
                id,
                &[(&format!("{}_APP_KEY", credentials::family(id)), "MARKER-x")],
            )
            .unwrap();
    };
    note("dst-00000001", "acc", true);
    note("dst-00000002", "acc", false);
    note("dst-00000003", "other", true);
    let add = |finished: fn(&str) -> Res<bool>, unlist: fn(&str) -> Res<()>| {
        act_with("b2-cut-off-act", typed(), |ctx| {
            let place = Unfinished {
                finished,
                unlist,
                ..unfinished(&dir)
            };
            add_with(&engine, ctx, &task(), None, &place, |_, id, _| {
                let own: Vec<_> = place.all()?.into_iter().map(|(id, _)| id).collect();
                assert!(
                    own.contains(&id.to_string()),
                    "the new one is noted before it is made"
                );
                Ok(())
            })
        })
    };
    // A limited key cannot take keys back, and says nothing about them.
    std::fs::write(dir.join("owner"), LIMITED).unwrap();
    add(|_| Ok(false), |_| Ok(())).0.unwrap();
    let left = || -> Vec<String> {
        let mut ids: Vec<_> = place.all().unwrap().into_iter().map(|(id, _)| id).collect();
        ids.sort();
        ids
    };
    assert_eq!(left(), ["dst-00000001", "dst-00000003"]);
    assert!(
        requests(&dir.0)
            .iter()
            .all(|(command, _)| command == "b2-setup")
    );
    std::fs::write(dir.join("owner"), OWNER).unwrap();
    // A job may name what is listed already. It stays whole then, for a later setup.
    let named = |id: &str| match id {
        "dst-00000001" => Err("A job uses it.".into()),
        _ => Ok(()),
    };
    add(|_| Ok(false), named).0.unwrap();
    assert_eq!(left().len(), 2);
    assert_eq!(place.store.load().names().len(), 2);
    std::fs::remove_file(dir.join("seen")).unwrap();
    let (outcome, _, _, action) = add(|_| Ok(false), |_| Ok(()));
    outcome.unwrap();
    let (command, request) = &requests(&dir.0)[0];
    assert_eq!(command, "b2-remove-keys");
    assert_eq!(
        (&request["label"], &request["everything"]),
        (&json!("dst-00000001"), &json!(true))
    );
    assert_eq!(
        left(),
        ["dst-00000003"],
        "another account's needs its own key"
    );
    assert_eq!(place.store.load().names().len(), 1);
    assert_clean(&action, &dir);

    // One whose connection and archive are saved is finished, and its keys are in use.
    note("dst-00000001", "acc", true);
    let before = requests(&dir.0).len();
    add(|id| Ok(id == "dst-00000001"), |_| panic!("it stays"))
        .0
        .unwrap();
    assert_eq!(requests(&dir.0).len(), before + 1, "only the new setup");
    assert_eq!(left(), ["dst-00000003"]);
    assert_eq!(place.store.load().names().len(), 2);

    // Its name is free for the next try before a key is asked for.
    note("dst-00000004", "acc", true);
    thread_local!(static UNLISTED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) });
    let place = Unfinished {
        finished: |id| Ok(id == "dst-00000003"),
        unlist: |id| {
            UNLISTED.with_borrow_mut(|ids| ids.push(id.into()));
            Err("A job uses it.".into())
        },
        ..place
    };
    place.unlist_all().unwrap();
    assert_eq!(UNLISTED.take(), ["dst-00000004"]);

    let _running = place.lock().unwrap();
    assert!(
        add(|_| Ok(false), |_| Ok(()))
            .0
            .unwrap_err()
            .contains("is running now")
    );
}

#[test]
fn a_limited_key_is_kept_as_pasted_and_never_deleted() {
    let dir = TempDir::new("b2-as-is");
    let engine = engine(&dir, &format!("echo '{AS_IS}'"));
    std::fs::write(dir.join("owner"), LIMITED).unwrap();
    let mine = AddB2 {
        bucket: "mine-1".into(),
        ..task()
    };
    let add = |saved: Res<()>| {
        act_with("b2-as-is-act", typed(), |ctx| {
            add_with(
                &engine,
                ctx,
                &mine,
                None,
                &unfinished(&dir),
                |_, id, ready| {
                    assert_eq!(logins(id, ready).len(), 3);
                    saved
                },
            )
        })
    };
    let (outcome, _, _, action) = add(Ok(()));
    let message = outcome.unwrap();
    assert!(
        message.contains("bucket mine-1") && message.contains("2027-01-15"),
        "{message}"
    );
    assert_clean(&action, &dir);
    assert_eq!(add(Err("No room.".into())).0.unwrap_err(), "No room.");
    assert!(requests(&dir.0).iter().all(|(c, _)| c == "b2-setup"));
    // Whatever the engine answers, only the chosen bucket is saved.
    let other = act_with("b2-other-act", typed(), |ctx| {
        add_with(&engine, ctx, &task(), None, &unfinished(&dir), |_, _, _| {
            panic!("nothing to save")
        })
    });
    assert!(other.0.unwrap_err().contains("another bucket"));
    assert_eq!(notes(&dir), 0);
}

#[test]
fn a_refusal_is_the_engines_sentence_and_a_crash_is_explained() {
    for (script, expected) in [
        (
            r#"echo '{"error":"Make another key."}'; exit 1"#,
            "Make another key.",
        ),
        ("exit 3", "Airgap could not finish"),
        // An answer without its success status is not a setup.
        (r#"echo '{"outcome":"created"}'"#, "Airgap could not finish"),
    ] {
        let dir = TempDir::new("b2-refused");
        let engine = engine(&dir, script);
        let (outcome, ..) = act_with("b2-refused-act", typed(), |ctx| {
            add_with(&engine, ctx, &task(), None, &unfinished(&dir), |_, _, _| {
                panic!("nothing to save")
            })
        });
        let error = outcome.unwrap_err();
        assert!(error.starts_with(expected), "{error}");
    }
}

fn keys(ids: &[&str]) -> Vec<Key> {
    ids.iter()
        .map(|id| Key {
            key_id: (*id).into(),
            application_key: Zeroizing::new("MARKER-stored".into()),
        })
        .collect()
}

fn take(script: &str, ids: &[&str]) -> (Res<String>, usize, TempDir) {
    let dir = TempDir::new("b2-remove");
    let engine = engine(&dir, script);
    let stored = keys(ids);
    let (outcome, _, asked, action) = act_with("b2-remove-act", typed(), |ctx| {
        take_back(&engine, ctx, "dst-1a2b3c4d", "Offsite", &stored)
            .map(|said| Outcome::new(said, json!({})))
    });
    assert_clean(&action, &dir);
    let questions = asked.iter().filter(|r| r.awaiting_secret.is_some()).count();
    (outcome, questions, dir)
}

#[test]
fn removing_a_destination_takes_its_keys_back() {
    // The engine finds the keys at work, and then has a key to delete them with.
    let script =
        r#"case "$request" in *'"with"'*) echo '{"working":0}';; *) echo '{"working":2}';; esac"#;
    let (said, questions, dir) = take(script, &["w", "r"]);
    assert!(said.unwrap().contains("no longer work"));
    assert_eq!(questions, 1);
    let requests = requests(&dir.0);
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].1["with"]["key_id"], "master-id");
    assert_eq!(requests[1].1["bucket"], json!(null), "the bucket stays");

    let (said, questions, _) = take(r#"echo '{"working":0}'"#, &["w", "r"]);
    assert!(said.unwrap().contains("no longer work"));
    assert_eq!(questions, 0, "keys that are gone need no question");
    let (said, questions, dir) = take("exit 1", &["p"]);
    assert!(said.unwrap().contains("still works"));
    assert_eq!((questions, self::requests(&dir.0).len()), (0, 0));
}

#[test]
fn keys_that_cannot_be_deleted_keep_the_destination_and_are_named() {
    let script = r#"case "$request" in *'"with"'*) echo '{"error":"Wrong account."}'; exit 1;; *) echo '{"working":1}';; esac"#;
    let (said, _, _) = take(script, &["w", "r"]);
    let error = said.unwrap_err();
    assert!(
        error.starts_with("Wrong account.")
            && error.contains("airgap-view-dst-1a2b3c4d")
            && error.contains("then remove Offsite again"),
        "{error}"
    );
}

#[test]
fn suggested_names_are_valid_and_differ() {
    let (a, b) = (suggested_bucket(), suggested_bucket());
    assert_ne!(a, b);
    let task = super::super::Task::AddB2(AddB2 {
        bucket: a,
        ..task()
    });
    task.validate().unwrap();
}

#[test]
fn the_notice_names_the_lock_and_the_bill() {
    let locked = format!("at least {} days", crate::copies::LOCK_DAYS);
    assert!(NOTICE.contains(&locked) && NOTICE.contains("bills"));
}
