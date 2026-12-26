use super::*;
use crate::testdir::TempDir;
use serde_json::{Value, json};

const MASTER: &str = "MARKER-master";
const MADE: &str = r#"{"made":[{"bucket":"archive","key_id":"a","key_name":"airgap-cleanup-1-x","application_key":"MARKER-a","expires":100},{"bucket":"images","key_id":"i","key_name":"airgap-cleanup-2-x","application_key":"MARKER-i","expires":86500}],"reaches":[]}"#;

/// A stand-in for the engine: `script` answers, and every request is kept.
struct Engine(TempDir, String);

impl Engine {
    fn new(tag: &str, script: &str) -> Self {
        let dir = TempDir::new(tag);
        let path = dir.join("engine");
        let seen = dir.join("seen");
        let text = format!(
            "#!/bin/sh\nread -r request || :\nprintf '%s %s\\n' \"$1\" \"$request\" >> {}\n{script}\n",
            seen.display()
        );
        crate::testdir::stub(&path, &text);
        let path = path.to_str().unwrap().to_owned();
        Self(dir, path)
    }

    fn requests(&self) -> Vec<(String, Value)> {
        std::fs::read_to_string(self.0.join("seen"))
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let (command, request) = line.split_once(' ').unwrap();
                (command.into(), serde_json::from_str(request).unwrap())
            })
            .collect()
    }
}

fn needs(buckets: &[&str]) -> BTreeMap<String, i64> {
    buckets.iter().map(|b| ((*b).into(), 10)).collect()
}

fn typed(id: &str, key: &str) -> Secrets {
    Secrets::of(&[("key_id", id), ("key", key)])
}

#[test]
fn one_pasted_account_key_gives_a_key_for_each_bucket_and_they_are_deleted_after_the_run() {
    let engine = Engine::new(
        "clean-keys",
        &format!("case $1 in b2-delete-keys) echo '{MADE}';; *) echo '{{\"working\":0}}';; esac"),
    );
    let mut asked = Vec::new();
    let held = collect(
        &engine.1,
        "20261225T120000-ab12cd",
        needs(&["archive", "images"]),
        Keep::ThisRun,
        |ask| {
            asked.push(ask);
            Ok(typed(" m", &format!("{MASTER}\n")))
        },
    )
    .unwrap();
    assert_eq!(asked.len(), 1);
    let names: Vec<_> = asked[0].fields.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["key_id", "key"]);
    assert!(asked[0].prompt.contains("archive and images"));
    let keys: Vec<_> = held
        .keys
        .iter()
        .map(|k| (k.id.as_str(), k.key.as_str(), k.expires))
        .collect();
    assert_eq!(
        keys,
        [
            ("a", "MARKER-a", Some(100)),
            ("i", "MARKER-i", Some(86_500))
        ],
        "the pasted key is not one the clean-up gets"
    );
    // This server keeps the first; the second has an older key's date.
    let kept = BTreeMap::from([("archive".into(), 100), ("images".into(), 99)]);
    assert_eq!(held.give_back(&engine.1, &kept), None);
    let sent = engine.requests();
    let label = "20261225t120000-ab12cd";
    assert_eq!(
        sent[0],
        (
            "b2-delete-keys".into(),
            json!({"key":{"key_id":"m","application_key":MASTER},"label":label,
                "buckets":[{"name":"archive","seconds":10},{"name":"images","seconds":10}]})
        )
    );
    assert_eq!(
        sent[1],
        (
            "b2-remove-keys".into(),
            json!({"keys":[{"key_id":"i","application_key":"MARKER-i"}],"label":label,
                "with":{"key_id":"m","application_key":MASTER}})
        )
    );
}

#[test]
fn made_keys_that_cannot_be_deleted_are_named_with_their_end() {
    let engine = Engine::new(
        "clean-left",
        &format!(
            "case $1 in b2-delete-keys) echo '{MADE}';; *) echo '{{\"error\":\"no\"}}'; exit 1;; esac"
        ),
    );
    let paste = |_| Ok(typed("m", MASTER));
    let held = collect(&engine.1, "x", needs(&["archive"]), Keep::ThisRun, paste).unwrap();
    let said = held.give_back(&engine.1, &BTreeMap::new()).unwrap();
    assert!(said.contains("airgap-cleanup-1-x and airgap-cleanup-2-x"));
    assert!(
        said.contains("on 1970-01-02.") && !said.contains("MARKER"),
        "{said}"
    );
}

#[test]
fn a_key_for_one_bucket_is_used_as_it_is_and_the_other_bucket_asked_for() {
    let engine = Engine::new(
        "clean-own",
        "case $request in *own-a*) echo '{\"made\":[],\"reaches\":[\"archive\"]}';; *own-i*) echo '{\"made\":[],\"reaches\":[\"images\"]}';; *) echo '{\"made\":[],\"reaches\":[]}';; esac",
    );
    let mut answers = vec![typed("own-i", "MARKER-2"), typed("own-a", "MARKER-1")];
    let mut prompts = Vec::new();
    let held = collect(
        &engine.1,
        "x",
        needs(&["archive", "images"]),
        Keep::UntilGone,
        |ask| {
            prompts.push(ask.prompt);
            Ok(answers.pop().unwrap())
        },
    )
    .unwrap();
    assert!(prompts[1].contains("does not reach images"), "{prompts:?}");
    let keys: Vec<_> = held
        .keys
        .iter()
        .map(|k| (k.id.as_str(), k.expires))
        .collect();
    assert_eq!(keys, [("own-a", None), ("own-i", None)]);
    // Airgap did not make these, so it deletes none of them.
    assert_eq!(held.give_back(&engine.1, &BTreeMap::new()), None);
    assert!(engine.requests().iter().all(|r| r.0 == "b2-delete-keys"));

    let mut asked = false;
    let none = collect(&engine.1, "x", needs(&["archive"]), Keep::ThisRun, |_| {
        // Fails here instead of asking for ever.
        assert!(!asked, "asked again after a key that reaches nothing");
        asked = true;
        Ok(typed("own-none", "MARKER-3"))
    });
    assert!(none.is_err());
}

#[test]
fn a_kept_key_outlasts_the_last_lock_and_no_key_lasts_for_ever() {
    let now = 1_800_000_000;
    assert_eq!(seconds(Keep::ThisRun, now + 50 * DAY, now), 2 * DAY);
    assert_eq!(seconds(Keep::UntilGone, now + 50 * DAY, now), 64 * DAY);
    assert_eq!(seconds(Keep::UntilGone, 0, now), 14 * DAY);
    assert_eq!(seconds(Keep::UntilGone, now + 5000 * DAY, now), 999 * DAY);
    assert_eq!(seconds(Keep::ForRule, now, now), 999 * DAY);
}
