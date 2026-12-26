use super::*;
use crate::cloud_b2::mock::{Fail, MASTER_ID, MASTER_KEY, Mock};

fn attempt(mock: &Mock, id: &str, key: &str, bucket: Option<&str>) -> Res<Ready> {
    let input = json!({"key_id":id,"application_key":key,"bucket":bucket});
    Setup::at(&mock.url, Duration::from_millis(1))
        .run(serde_json::from_value(input).map_err(|e| e.to_string())?)
}

fn master(mock: &Mock, bucket: Option<&str>) -> Res<Ready> {
    attempt(mock, MASTER_ID, MASTER_KEY, bucket)
}

/// The error of a setup that must fail, with no key or key id in it.
fn failure(result: Res<Ready>) -> String {
    let error = result.err().expect("the setup must fail");
    assert!(
        !error.contains(MASTER_KEY) && !error.contains(MASTER_ID),
        "{error}"
    );
    error
}

fn nothing_left(mock: &Mock, buckets: usize) {
    let state = mock.state();
    assert_eq!(state.keys.keys().collect::<Vec<_>>(), [MASTER_ID]);
    assert_eq!(state.buckets.len(), buckets);
}

#[test]
fn a_master_key_makes_a_locked_bucket_and_a_key_that_can_only_add_there() {
    let mock = Mock::start();
    // Pasted text with a stray space and line end is still the same key.
    let ready = attempt(
        &mock,
        &format!(" {MASTER_ID}"),
        &format!("{MASTER_KEY}\n"),
        None,
    )
    .unwrap();
    assert_eq!((ready.outcome, ready.bucket_created), ("created", true));
    assert!(valid_bucket(&ready.bucket) && usable_prefix(&ready.prefix));
    let state = mock.state();
    let bucket = &state.buckets[&ready.bucket];
    assert_eq!(bucket["bucketType"], "allPrivate");
    assert_eq!(lock_enabled(bucket), Some(true));
    let stored = |key: &Key| {
        let found = state.keys[&key.key_id].clone();
        assert_eq!(found.secret, *key.application_key);
        assert_eq!(Some(&found.name), key.key_name.as_ref());
        assert_eq!(found.bucket.as_deref(), Some(ready.bucket.as_str()));
        found
    };
    let writer = stored(&ready.writer);
    assert_eq!(writer.caps, LIMITED);
    assert_eq!(writer.prefix.as_deref(), Some(ready.prefix.as_str()));
    let reader = stored(ready.reader.as_ref().unwrap());
    assert_eq!(reader.caps, READER);
    assert_eq!(reader.prefix, None);
    assert!(
        state.objects.is_empty(),
        "a test must not leave a locked file"
    );
    let reply = serde_json::to_string(&ready).unwrap();
    assert!(!reply.contains(MASTER_KEY) && !reply.contains(MASTER_ID));
}

#[test]
fn two_setups_never_share_a_bucket_name_or_folder() {
    let mock = Mock::start();
    let (a, b) = (master(&mock, None).unwrap(), master(&mock, None).unwrap());
    assert_ne!(a.bucket, b.bucket);
    assert_ne!(a.prefix, b.prefix);
}

#[test]
fn a_limited_key_is_used_as_it_is() {
    let mock = Mock::start();
    mock.add_bucket("mine-locked", true);
    mock.add_key("limited", &LIMITED, Some("mine-locked"), Some("home/"));
    let ready = attempt(&mock, "limited", "Klimitedsecret", Some("mine-locked")).unwrap();
    assert_eq!(
        (ready.outcome, ready.writer.key_id.as_str()),
        ("as-is", "limited")
    );
    assert!(ready.reader.is_none());
    assert_eq!(
        (ready.bucket.as_str(), ready.prefix.as_str()),
        ("mine-locked", "home/")
    );
    assert!(
        !mock
            .state()
            .calls
            .iter()
            .any(|c| c.starts_with("b2_create"))
    );
}

#[test]
fn a_key_that_can_do_neither_names_the_key_to_make() {
    let mock = Mock::start();
    mock.add_bucket("mine-locked", true);
    mock.add_key("folderless", &LIMITED, Some("mine-locked"), None);
    mock.add_key(
        "reads",
        &["listFiles", "readFiles"],
        Some("mine-locked"),
        Some("home/"),
    );
    mock.add_key("wide", &LIMITED, None, Some("home/"));
    // It could make keys and a bucket, but not take them back after a failure.
    let maker = [
        "writeKeys",
        "listKeys",
        "listBuckets",
        "writeBuckets",
        "writeBucketRetentions",
    ];
    mock.add_key(
        "leaves",
        &[&maker[..], &LIMITED, &READER].concat(),
        None,
        None,
    );
    let most = [&maker[..], &LIMITED, &READER, &["deleteKeys"]].concat();
    mock.add_key("keeps", &most, None, None);
    for (id, bucket) in [
        ("folderless", "mine-locked"),
        ("reads", "mine-locked"),
        ("wide", "mine-locked"),
        ("leaves", "mine-locked"),
        ("keeps", "airgap-new-one"),
    ] {
        let error = failure(attempt(&mock, id, &format!("K{id}secret"), Some(bucket)));
        assert_eq!(error, WHICH_KEY, "{id}");
    }
    assert!(
        !mock
            .state()
            .calls
            .iter()
            .any(|c| c.starts_with("b2_create"))
    );
    let error = failure(attempt(&mock, MASTER_ID, "Kwrong", None));
    assert!(error.contains("did not accept this key"), "{error}");
}

/// A pasted key that is already limited goes through the checks of a key Airgap makes.
#[test]
fn a_limited_key_is_only_used_for_the_chosen_bucket_and_with_no_other_right() {
    let mock = Mock::start();
    for bucket in ["mine-locked", "mine-public", "mine-hiding"] {
        mock.add_bucket(bucket, true);
        mock.add_key(bucket, &LIMITED, Some(bucket), Some("home/"));
    }
    mock.add_bucket("mine-unlocked", false);
    mock.add_key(
        "mine-unlocked",
        &LIMITED,
        Some("mine-unlocked"),
        Some("home/"),
    );
    {
        let mut state = mock.state();
        state.buckets.get_mut("mine-public").unwrap()["bucketType"] = json!("allPublic");
        state.buckets.get_mut("mine-hiding").unwrap()["lifecycleRules"] = json!([
            {"fileNamePrefix":"","daysFromUploadingToHiding":30,"daysFromHidingToDeleting":1}]);
    }
    let run = |id: &str, bucket: Option<&str>| attempt(&mock, id, &format!("K{id}secret"), bucket);
    for (name, why) in [
        ("mine-public", "is not private"),
        ("mine-hiding", "lifecycle rule"),
        ("mine-unlocked", "does not have Object Lock"),
    ] {
        let error = failure(run(name, Some(name)));
        assert!(error.contains(why), "{name}: {error}");
    }
    for other in [Some("mine-public"), Some("airgap-0123"), None] {
        let error = failure(run("mine-locked", other));
        assert!(
            error.contains("only reaches the bucket mine-locked"),
            "{error}"
        );
    }
    run("mine-locked", Some("mine-locked")).unwrap();
    for extra in ["writeFileLegalHolds", "deleteFiles", "bypassGovernance"] {
        let caps = [&LIMITED[..], &[extra]].concat();
        mock.add_key("more", &caps, Some("mine-locked"), Some("home/"));
        let error = failure(run("more", Some("mine-locked")));
        assert!(error.contains(&format!("({extra})")), "{error}");
        assert!(error.contains("backblaze.com"), "{error}");
    }
}

#[test]
fn a_failed_test_removes_the_new_key_and_the_new_bucket() {
    let mock = Mock::start();
    mock.state().fail.insert(
        "GET object-lock",
        (Fail::Refuse(403, "AccessDenied"), usize::MAX),
    );
    let error = failure(master(&mock, None));
    assert!(error.contains("Try again in a few minutes"), "{error}");
    nothing_left(&mock, 0);
}

#[test]
fn a_failure_never_deletes_a_bucket_that_was_already_there() {
    let mock = Mock::start();
    mock.add_bucket("mine-locked", true);
    mock.state().fail.insert(
        "GET object-lock",
        (Fail::Refuse(403, "AccessDenied"), usize::MAX),
    );
    failure(master(&mock, Some("mine-locked")));
    nothing_left(&mock, 1);
    assert!(!mock.state().calls.iter().any(|c| c == "b2_delete_bucket"));
}

#[test]
fn a_slow_start_at_backblaze_is_waited_for() {
    let mock = Mock::start();
    mock.state()
        .fail
        .insert("GET object-lock", (Fail::Refuse(403, "AccessDenied"), 2));
    assert_eq!(master(&mock, None).unwrap().outcome, "created");
}

#[test]
fn a_lost_reply_leaves_no_unknown_key_or_bucket() {
    let mock = Mock::start();
    mock.state()
        .fail
        .insert("b2_create_key", (Fail::LoseReply, 1));
    let error = failure(master(&mock, None));
    assert!(error.contains("did not answer"), "{error}");
    nothing_left(&mock, 0);
    // The bucket did get made, and its marker shows by which attempt.
    mock.state()
        .fail
        .insert("b2_create_bucket", (Fail::LoseReply, 1));
    assert!(master(&mock, None).unwrap().bucket_created);
}

#[test]
fn what_could_not_be_removed_is_named() {
    let mock = Mock::start();
    for op in ["b2_delete_key", "b2_delete_bucket"] {
        mock.state()
            .fail
            .insert(op, (Fail::Refuse(401, "unauthorized"), usize::MAX));
    }
    mock.state().fail.insert(
        "GET object-lock",
        (Fail::Refuse(403, "AccessDenied"), usize::MAX),
    );
    let error = failure(master(&mock, Some("airgap-fixture")));
    assert!(
        error.contains("application key airgap-backup-")
            && error.contains("empty bucket airgap-fixture")
            && error.contains("backblaze.com"),
        "{error}"
    );
}

#[test]
fn an_existing_bucket_must_be_private_locked_and_keep_its_files() {
    let mock = Mock::start();
    mock.add_bucket("mine-locked", true);
    mock.add_bucket("mine-unlocked", false);
    mock.add_bucket("mine-public", true);
    mock.add_bucket("mine-hiding", true);
    {
        let mut state = mock.state();
        state.buckets.get_mut("mine-public").unwrap()["bucketType"] = json!("allPublic");
        state.buckets.get_mut("mine-hiding").unwrap()["lifecycleRules"] = json!([
            {"fileNamePrefix":"","daysFromUploadingToHiding":30,"daysFromHidingToDeleting":1}]);
        // A rule for another folder, or one that only clears hidden files, is harmless.
        state.buckets.get_mut("mine-locked").unwrap()["lifecycleRules"] = json!([
            {"fileNamePrefix":"logs/","daysFromUploadingToHiding":3,"daysFromHidingToDeleting":1},
            {"fileNamePrefix":"","daysFromUploadingToHiding":null,"daysFromHidingToDeleting":1}]);
    }
    for (name, why) in [
        ("mine-unlocked", "does not have Object Lock"),
        ("mine-public", "is not private"),
        ("mine-hiding", "lifecycle rule"),
    ] {
        let error = failure(master(&mock, Some(name)));
        assert!(error.contains(why), "{error}");
    }
    nothing_left(&mock, 4);
    assert!(!mock.state().calls.iter().any(|c| c == "b2_create_key"));
    let ready = master(&mock, Some("mine-locked")).unwrap();
    assert!(!ready.bucket_created);
}

#[test]
fn the_write_key_cannot_delete_and_the_viewing_key_sees_locks_and_holds() {
    for cap in ["deleteFiles", "bypassGovernance", "writeBucketRetentions"] {
        assert!(!LIMITED.contains(&cap) && !READER.contains(&cap), "{cap}");
    }
    for cap in ["readFileRetentions", "readFileLegalHolds"] {
        assert!(READER.contains(&cap), "{cap}");
    }
    assert!(
        !READER
            .iter()
            .any(|cap| cap.starts_with("write") || *cap == "readFiles")
    );
}

#[test]
fn a_viewing_key_that_does_not_work_undoes_both_keys() {
    let mock = Mock::start();
    mock.state().fail.insert(
        "b2_list_file_versions",
        (Fail::Refuse(401, "unauthorized"), usize::MAX),
    );
    failure(master(&mock, None));
    nothing_left(&mock, 0);
}

#[test]
fn a_taken_or_invalid_name_asks_for_another() {
    let mock = Mock::start();
    mock.state().taken.push("someone-elses".into());
    let error = failure(master(&mock, Some("someone-elses")));
    assert!(error.contains("Choose another name"), "{error}");
    for name in [
        "short",
        "b2-reserved",
        "Upper-case",
        "-hyphen",
        "with space",
    ] {
        let error = failure(master(&mock, Some(name)));
        assert!(error.contains("6 to 63"), "{name}: {error}");
    }
    nothing_left(&mock, 0);
}

#[test]
fn a_token_is_only_sent_to_backblaze() {
    let setup = Setup::at("http://127.0.0.1:1", Duration::ZERO);
    assert!(setup.trusted("https://api004.backblazeb2.com"));
    for url in [
        "http://api004.backblazeb2.com",
        "https://api004.backblazeb2.com.example.com",
        "https://example.com/.backblazeb2.com",
        "https://.backblazeb2.com",
    ] {
        assert!(!setup.trusted(url), "{url}");
    }
}

fn remove(mock: &Mock, label: &str, input: Value) -> Res<usize> {
    Setup::at(&mock.url, Duration::from_millis(1))
        .labelled(Some(label))?
        .remove(serde_json::from_value(input).map_err(|e| e.to_string())?)
        .map(|removed| removed.working)
}

fn labelled(mock: &Mock, label: &str, bucket: &str) -> Ready {
    let input = json!({"key_id":MASTER_ID,"application_key":MASTER_KEY,"bucket":bucket});
    Setup::at(&mock.url, Duration::from_millis(1))
        .labelled(Some(label))
        .unwrap()
        .run(serde_json::from_value(input).unwrap())
        .unwrap()
}

/// The request that gives up `ready`, with the keys as the console stored them.
fn removal(ready: &Ready, with: Option<(&str, &str)>) -> Value {
    let login = |id: &str, key: &str| json!({"key_id":id,"application_key":key});
    let keys: Vec<_> = [Some(&ready.writer), ready.reader.as_ref()]
        .into_iter()
        .flatten()
        .map(|key| login(&key.key_id, &key.application_key))
        .collect();
    json!({"keys":keys,"with":with.map(|(id, key)| login(id, key))})
}

#[test]
fn the_label_names_the_keys_and_the_keys_can_be_taken_back() {
    let mock = Mock::start();
    let ready = labelled(&mock, "dst-1a2b3c4d", "airgap-fixture");
    let names = [&ready.writer, ready.reader.as_ref().unwrap()].map(|k| k.key_name.clone());
    assert_eq!(
        names.map(Option::unwrap),
        ["airgap-backup-dst-1a2b3c4d", "airgap-view-dst-1a2b3c4d"]
    );
    let removal = |with| remove(&mock, "dst-1a2b3c4d", removal(&ready, with));
    assert_eq!(removal(None), Ok(2), "looking deletes nothing");
    assert_eq!(mock.state().keys.len(), 3);
    assert_eq!(removal(Some((MASTER_ID, MASTER_KEY))), Ok(0));
    nothing_left(&mock, 1);
    // Repeated after an interruption, or after a person deleted the keys.
    assert_eq!(removal(None), Ok(0));
    assert_eq!(removal(Some((MASTER_ID, MASTER_KEY))), Ok(0));
    for label in ["", "Upper", "a b", &"x".repeat(41)] {
        assert!(remove(&mock, label, json!({"keys":[]})).is_err(), "{label}");
    }
}

fn cleaners(mock: &Mock, id: &str, key: &str, buckets: &[&str]) -> Res<Cleaners> {
    let buckets: Vec<_> = buckets
        .iter()
        .map(|name| json!({"name":name,"seconds":172_800}))
        .collect();
    let input =
        json!({"key":{"key_id":id,"application_key":key},"buckets":buckets,"label":"run-1"});
    let input: Cleaning = serde_json::from_value(input).unwrap();
    Setup::at(&mock.url, Duration::from_millis(1))
        .labelled(Some(&input.label))
        .unwrap()
        .cleaners(&input)
}

#[test]
fn an_account_key_makes_one_ending_delete_key_for_each_bucket() {
    let mock = Mock::start();
    for bucket in ["archive-1", "images-1", "private-1"] {
        mock.add_bucket(bucket, true);
    }
    let before = util::unix_now();
    let made = cleaners(&mock, MASTER_ID, MASTER_KEY, &["archive-1", "images-1"]).unwrap();
    assert!(made.reaches.is_empty());
    let state = mock.state();
    assert_eq!((made.made.len(), state.keys.len()), (2, 3));
    for (n, (cleaner, bucket)) in made.made.iter().zip(["archive-1", "images-1"]).enumerate() {
        let key = &state.keys[&cleaner.key.key_id];
        assert_eq!((key.bucket.as_deref(), &key.prefix), (Some(bucket), &None));
        assert_eq!(cleaner.bucket, bucket);
        assert_eq!(key.caps, CLEANER);
        assert_eq!(key.name, format!("airgap-cleanup-{}-run-1", n + 1));
        assert_eq!(key.seconds, Some(172_800));
        assert!((before + 172_800..=util::unix_now() + 172_800).contains(&cleaner.expires));
    }
    let reply = serde_json::to_string(&made).unwrap();
    assert!(!reply.contains(MASTER_KEY) && !reply.contains(MASTER_ID));
}

#[test]
fn delete_keys_are_made_for_all_buckets_or_none() {
    let mock = Mock::start();
    mock.add_bucket("archive-1", true);
    let error = cleaners(&mock, MASTER_ID, MASTER_KEY, &["archive-1", "gone-1"])
        .err()
        .unwrap();
    assert!(error.contains("no bucket gone-1"), "{error}");
    nothing_left(&mock, 1);
    mock.add_bucket("images-1", true);
    // The first key works; the second cannot be tested.
    mock.state().fail.insert(
        "b2_list_file_versions",
        (Fail::Refuse(400, "bad_request"), 99),
    );
    assert!(cleaners(&mock, MASTER_ID, MASTER_KEY, &["archive-1", "images-1"]).is_err());
    nothing_left(&mock, 2);
}

#[test]
fn a_hand_made_delete_key_is_used_for_the_buckets_it_reaches() {
    let mock = Mock::start();
    for bucket in ["archive-1", "images-1"] {
        mock.add_bucket(bucket, true);
    }
    mock.add_key("mine", &CLEANER, Some("images-1"), None);
    mock.add_key("wide", &CLEANER, None, None);
    mock.add_key("folder", &CLEANER, Some("images-1"), Some("a/"));
    mock.add_key("adds", &LIMITED, Some("images-1"), None);
    let both = ["archive-1", "images-1"];
    let run = |id: &str, buckets: &[&str]| {
        cleaners(&mock, id, &format!("K{id}secret"), buckets).map(|c| {
            assert!(c.made.is_empty());
            c.reaches
        })
    };
    assert_eq!(run("mine", &both).unwrap(), ["images-1"]);
    assert_eq!(run("wide", &both).unwrap(), both);
    for (id, buckets) in [("mine", &both[..1]), ("folder", &both[..])] {
        let error = run(id, buckets).unwrap_err();
        assert!(error.contains("does not reach the whole bucket"), "{error}");
    }
    assert_eq!(run("adds", &both).unwrap_err(), WHICH_CLEANER);
    assert_eq!(mock.state().keys.len(), 5, "nothing was made");
}

#[test]
fn a_key_is_only_called_gone_when_backblaze_says_so() {
    let mock = Mock::start();
    let ready = labelled(&mock, "dst-1a2b3c4d", "airgap-fixture");
    mock.state()
        .fail
        .insert("b2_authorize_account", (Fail::Refuse(503, "busy"), 3));
    let error = remove(&mock, "dst-1a2b3c4d", removal(&ready, None)).unwrap_err();
    assert!(error.contains("did not answer"), "{error}");
}

#[test]
fn keys_are_only_deleted_with_a_key_of_the_same_account_that_may() {
    let mock = Mock::start();
    let ready = labelled(&mock, "dst-1a2b3c4d", "airgap-fixture");
    mock.add_key("weak", &LIMITED, None, None);
    let with = |id: &str, key: &str| {
        remove(&mock, "dst-1a2b3c4d", removal(&ready, Some((id, key)))).unwrap_err()
    };
    assert!(with("weak", "Kweaksecret").contains("may not delete keys"));
    assert!(with(MASTER_ID, "Kwrong").contains("did not accept this key"));
    mock.state().other_account.push(MASTER_ID.into());
    assert!(with(MASTER_ID, MASTER_KEY).contains("another Backblaze account"));
    assert_eq!(mock.state().keys.len(), 4);
}

/// The process can be stopped after any call, so nothing it knew then helps later.
#[test]
fn what_a_cut_off_setup_made_is_found_by_its_label() {
    let mock = Mock::start();
    mock.add_bucket("mine-locked", true);
    let mine = |mock: &Mock| {
        let state = mock.state();
        (state.keys.len(), state.buckets.len())
    };
    let ready = labelled(&mock, "dst-1a2b3c4d", "airgap-fixture");
    let other = labelled(&mock, "dst-00000000", "airgap-another");
    // A lost reply and a second try can leave two keys with one name.
    let twin = mock.state().keys[&ready.writer.key_id].clone();
    mock.state().keys.insert("twin".into(), twin);
    let everything = json!({"keys":[],"everything":true,
        "with":{"key_id":MASTER_ID,"application_key":MASTER_KEY}});
    let mut only_keys = everything.clone();
    only_keys["everything"] = json!(false);
    assert_eq!(remove(&mock, "dst-1a2b3c4d", only_keys), Ok(0));
    assert_eq!(mine(&mock), (6, 3), "only when asked");
    assert_eq!(remove(&mock, "dst-1a2b3c4d", everything.clone()), Ok(0));
    assert_eq!(mine(&mock), (3, 2));
    assert!(mock.state().keys.contains_key(&other.writer.key_id));
    assert!(mock.state().buckets.contains_key("airgap-another"));
    assert_eq!(remove(&mock, "dst-1a2b3c4d", everything.clone()), Ok(0));

    // A bucket that is in use stays, and that is no reason to keep the keys.
    mock.state().objects.insert(
        "airgap-another/file".into(),
        crate::cloud_b2::mock::Object {
            body: vec![1],
            until: String::new(),
            version: "v".into(),
        },
    );
    assert_eq!(remove(&mock, "dst-00000000", everything), Ok(0));
    assert_eq!(mine(&mock), (1, 2));
}

#[test]
fn the_account_is_known_before_anything_is_made() {
    let mock = Mock::start();
    mock.add_bucket("mine-locked", true);
    mock.add_key("limited", &LIMITED, Some("mine-locked"), Some("home/"));
    mock.add_key("leaves", &["writeKeys", "listBuckets"], None, None);
    let owner = |id: &str, key: &str| {
        let input = json!({"key_id":id,"application_key":key});
        Setup::at(&mock.url, Duration::ZERO)
            .owner(&serde_json::from_value(input).unwrap())
            .map(|owner| (owner.account, owner.makes))
    };
    let account = "0000account".to_string();
    assert_eq!(owner(MASTER_ID, MASTER_KEY), Ok((account.clone(), true)));
    assert_eq!(owner("limited", "Klimitedsecret"), Ok((account, false)));
    assert_eq!(owner("leaves", "Kleavessecret"), Err(WHICH_KEY.into()));
    assert!(
        !mock
            .state()
            .calls
            .iter()
            .any(|c| c.starts_with("b2_create"))
    );
}
