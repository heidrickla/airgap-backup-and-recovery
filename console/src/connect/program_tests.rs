use super::*;
use crate::connect::registry::Cloud;

const ID: &str = "sys-0000000a";
const PLACE: &str = "dst-0000000b";

fn all(marks: Value) -> Enrolled {
    let mut all = Enrolled::default();
    let system = |platform: &str, marks: Value| {
        let mut profile =
            json!({"platform":platform,"address":"laptop","ssh":ID,"native":{"ssh":ID}});
        let marks = marks.as_object().unwrap().clone();
        profile.as_object_mut().unwrap().extend(marks);
        System {
            name: "Laptop".into(),
            fingerprint: "SHA256:x".into(),
            profile,
        }
    };
    all.sources.insert(ID.into(), system("server", marks));
    all.sources
        .insert("sys-0000000c".into(), system("proxmox", json!({})));
    for (id, binding) in [
        (
            PLACE,
            Connection::B2 {
                credential: "DST_0000000B".into(),
            },
        ),
        (
            "dst-0000000d",
            Connection::Azure {
                credential: "DST_0000000D".into(),
                account: "a".into(),
                container: "c".into(),
            },
        ),
    ] {
        all.clouds.insert(
            id.into(),
            Cloud {
                name: id.into(),
                binding,
            },
        );
    }
    all
}

fn wants(id: &str, destination: &str) -> ProgramTask {
    ProgramTask {
        id: id.into(),
        destination: destination.into(),
        revision: String::new(),
    }
}

/// Every other server is read over its login, with nothing installed to run there.
#[test]
fn only_a_computer_marked_as_often_off_gets_the_program() {
    let marked = all(json!({"often_off":true}));
    let (system, credential) = may_install(&marked, &wants(ID, PLACE)).unwrap();
    assert_eq!(
        (system.name.as_str(), credential.as_str()),
        ("Laptop", "DST_0000000B")
    );
    for (state, id, place, why) in [
        (json!({}), ID, PLACE, "needs no program"),
        (json!({"often_off":false}), ID, PLACE, "needs no program"),
        (
            json!({"often_off":true,"program":{"destination":PLACE}}),
            ID,
            PLACE,
            "already has",
        ),
        (
            json!({"often_off":true}),
            ID,
            "dst-0000000d",
            "Backblaze B2",
        ),
        (
            json!({"often_off":true}),
            ID,
            "dst-0000000e",
            "Backblaze B2",
        ),
        (
            json!({"often_off":true}),
            "sys-0000000c",
            PLACE,
            "Only a Linux",
        ),
        (
            json!({"often_off":true}),
            "sys-0000000f",
            PLACE,
            "no longer in the list",
        ),
    ] {
        let e = may_install(&all(state), &wants(id, place)).err().unwrap();
        assert!(e.contains(why), "{e}");
    }
}

#[test]
fn a_mark_and_a_destination_stay_while_the_program_needs_them() {
    let mut all = all(json!({"often_off":true,"program":{"destination":PLACE}}));
    assert!(
        can_mark(&all.sources[ID], false)
            .unwrap_err()
            .contains("Remove the program first")
    );
    can_mark(&all.sources[ID], true).unwrap();
    assert!(
        destination_unused(&all, PLACE)
            .unwrap_err()
            .contains("Laptop")
    );
    destination_unused(&all, "dst-0000000d").unwrap();
    // Both marks are settings the inventory accepts, on a Linux computer only.
    crate::sources::check_connection(&all.sources[ID].profile).unwrap();
    all.sources.get_mut(ID).unwrap().profile["platform"] = "docker".into();
    crate::sources::check_connection(&all.sources[ID].profile).unwrap_err();
    let system = all.sources.get_mut(ID).unwrap();
    set(system, "program", None);
    set(system, "often_off", None);
    crate::sources::check_connection(&system.profile).unwrap();
    assert_eq!(
        system.profile,
        json!({"platform":"docker","address":"laptop","ssh":ID,"native":{"ssh":ID}})
    );
}

#[test]
fn the_program_gets_every_file_system_once() {
    let lines = |text: &str| text.lines().map(str::to_owned).collect::<Vec<_>>();
    let roots = disks(&lines(
        "@zfs\ttank\t/tank\n@zfs\ttank/my files\t/tank/my files\n@zfs\ttank/again\t/tank\n@ok",
    ))
    .unwrap();
    let names: Vec<_> = roots
        .iter()
        .map(|r| (r.name.as_str(), r.path.as_str()))
        .collect();
    assert_eq!(
        names,
        [("tank", "/tank"), ("tank+my files", "/tank/my files")]
    );
    assert!(disks(&lines("@ok")).unwrap_err().contains("no ZFS"));
    sys::output_with_stdin(sys::cmd("sh").unwrap().arg("-n"), DISKS.as_bytes()).unwrap();
}

#[test]
fn the_key_is_kept_before_the_first_backup_and_never_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("computers").join("sys-0000000a.json");
    let root = Root {
        name: "tank".into(),
        dataset: "tank".into(),
        path: "/tank".into(),
    };
    let first = keep(&file, "Laptop", ID, "bucket", vec![root.clone()]).unwrap();
    assert!(key_ok(&first.store_key));
    let saved: Kept = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(saved.store_key, first.store_key);
    assert_eq!(saved.config.prefix, "airgap-computers/sys-0000000a/");
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&file), mode(file.parent().unwrap())), (0o600, 0o700));
    // What is left at Backblaze is named as exactly as Airgap knows it.
    let left = keys_left(file.parent().unwrap(), ID);
    assert!(
        left.contains("delete airgap-backup-sys-0000000a."),
        "{left}"
    );
    let mut first = first;
    first.writer = Some("0051".into());
    save(&file, &first).unwrap();
    let left = keys_left(file.parent().unwrap(), ID);
    assert!(left.contains("airgap-backup-sys-0000000a (keyID 0051)."));
    assert!(!left.contains(&first.store_key));
    let again = keep(&file, "Laptop", ID, "bucket", vec![root]).unwrap();
    assert_eq!(again.store_key, first.store_key);
    fs::write(&file, "{").unwrap();
    assert!(
        keep(&file, "Laptop", ID, "bucket", vec![])
            .err()
            .unwrap()
            .contains("is damaged")
    );
    assert_eq!(
        fs::read(&file).unwrap(),
        b"{",
        "a damaged file is left for a person to repair"
    );
}

/// An engine that writes down what it was asked and answers `reply` to `b2-setup`.
fn engine(dir: &Path, reply: &Value) -> String {
    let file = dir.join("engine");
    let asked = dir.join("asked");
    let text = format!(
        "#!/bin/sh\necho \"$1\" >>{0}\ncat >>{0}\necho >>{0}\ncase $1 in b2-setup) cat <<'R'\n{reply}\nR\n;; *) echo '{{\"working\":0}}' ;; esac\n",
        asked.display()
    );
    crate::testdir::stub(&file, &text);
    file.display().to_string()
}

fn made(prefix: &str, outcome: &str) -> Value {
    json!({"outcome":outcome,"bucket":"bucket","bucket_created":false,"prefix":prefix,"expires":null,"sets":0,
        "writer":{"key_id":"w","key_name":"x","application_key":"writer-key"},
        "reader":{"key_id":"r","key_name":"y","application_key":"reader-key"}})
}

#[test]
fn a_computer_gets_a_key_for_its_own_folder_and_no_other() {
    let config = Config {
        repository: ID.into(),
        bucket: "bucket".into(),
        prefix: format!("airgap-computers/{ID}/"),
        roots: vec![],
        retention_days: 14,
    };
    let run = |reply: Value| {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path(), &reply);
        let done = crate::connect::tests::with_context(|ctx| {
            let pasted = Pasted {
                key_id: "m",
                application_key: "master-key",
            };
            folder(&engine, ctx, &pasted, &config, ID).map(|f| f.writer.key_id)
        });
        (done, fs::read_to_string(dir.path().join("asked")).unwrap())
    };
    let (done, asked) = run(made(&config.prefix, "created"));
    assert_eq!(done.unwrap(), "w");
    assert!(
        asked.contains(r#""prefix":"airgap-computers/sys-0000000a/""#),
        "{asked}"
    );
    // The key that shows the whole bucket goes at once, and only that one.
    assert_eq!(asked.matches("b2-remove-keys").count(), 1);
    assert!(
        asked.contains("reader-key") && !asked.contains("writer-key"),
        "{asked}"
    );
    let (done, asked) = run(made("airgap/other/", "created"));
    assert!(done.unwrap_err().contains("another folder"));
    assert!(
        asked.contains("writer-key"),
        "the wrong key is deleted: {asked}"
    );
    let (done, asked) = run(made(&config.prefix, "as-is"));
    assert!(done.unwrap_err().contains("cannot make another key"));
    assert!(
        !asked.contains("b2-remove-keys"),
        "a pasted key is not Airgap's to delete"
    );
}
