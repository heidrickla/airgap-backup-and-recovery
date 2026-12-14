use super::*;
use crate::testdir::TempDir;
use std::os::unix::fs::PermissionsExt;

const ID: &str = "20261214T023000-0123ab";
const OTHER: &str = "20261214T023001-0123ac";
const BASE: &str = "20261214-013000-0123abcd";
const NEWER: &str = "20261214-023000-0123abce";

fn task() -> Task {
    Task::Full {
        after: BASE.into(),
        confirmation: BASE.into(),
    }
}

#[test]
fn typed_full_acknowledgement_needs_the_exact_request_and_baseline() {
    let encode = |receipt| serde_json::to_vec(&receipt).unwrap();
    let request = |task| {
        serde_json::to_vec(&Request {
            id: ID.into(),
            task,
        })
        .unwrap()
    };
    assert_eq!(Request::decode(&request(task())).unwrap().task, task());
    assert!(
        Request::decode(&request(Task::Full {
            after: BASE.into(),
            confirmation: NEWER.into()
        }))
        .is_err()
    );
    assert!(matches!(
        interpret(ID, &task(), Some(1), &encode(Receipt::Refused { reason: Refusal::Invalid })),
        Err(DispatchError::NotQueued(message)) if message.contains("not support")
    ));
    for receipt in [
        Receipt::Queued { id: ID.into() },
        Receipt::FullQueued {
            id: OTHER.into(),
            after: BASE.into(),
        },
        Receipt::FullQueued {
            id: ID.into(),
            after: NEWER.into(),
        },
    ] {
        assert_eq!(
            interpret(ID, &task(), Some(0), &encode(receipt)),
            Err(DispatchError::Unknown)
        );
    }
    let receipt = encode(Receipt::FullQueued {
        id: ID.into(),
        after: BASE.into(),
    });
    assert!(
        interpret(ID, &task(), Some(0), &receipt)
            .unwrap()
            .contains("Completion is pending")
    );
    assert_eq!(
        interpret(ID, &Task::Backup {}, Some(0), &receipt),
        Err(DispatchError::Unknown)
    );
}

#[test]
fn only_one_request_can_reserve_and_launch_after_a_baseline() {
    let dir = TempDir::new("independent-request");
    let root: &Path = &dir;
    let ready = std::sync::Barrier::new(2);
    let reserve = |id| {
        ready.wait();
        reserve_in(root, id, BASE)
    };
    let (first, second) = std::thread::scope(|scope| {
        let first = scope.spawn(|| reserve(ID));
        let second = reserve(OTHER);
        (first.join().unwrap(), second)
    });
    let (winner, loser) = match (first, second) {
        (Ok(()), Err(Refusal::BaselineReserved)) => (ID, OTHER),
        (Err(Refusal::BaselineReserved), Ok(())) => (OTHER, ID),
        outcome => panic!("expected one reservation: {outcome:?}"),
    };
    let owner = fs::metadata(root).unwrap().uid();
    assert_eq!(consume(root, owner, loser, BASE), Err(Refusal::Invalid));
    assert_eq!(consume(root, owner, winner, BASE), Ok(()));
    assert_eq!(consume(root, owner, winner, BASE), Err(Refusal::Duplicate));
    assert_eq!(reserve_in(root, winner, NEWER), Err(Refusal::Duplicate));
    assert_eq!(reserve_in(root, "20261214T023002-0123ad", NEWER), Ok(()));
    assert!(reserve_in(root, OTHER, "bad/point").is_err());
    assert!(!root.join("bad").exists());
}

#[test]
fn provisioned_writer_and_flags_run_as_exact_arguments_and_an_old_writer_is_refused() {
    let dir = TempDir::new("independent-writer");
    let program = dir.join("writer platform");
    fs::write(
        &program,
        r#"#!/bin/sh
if [ "$1" = "--help" ]; then
    printf '%s\n' 'airgap-engine tree-backup [--full-after LAST_RUN] [--backend cpu|gpu]'
else
    printf '%s\n' "$@" "$AIRGAP_REUSE_INDEX" "$AIRGAP_WORKSTATION_RECEIPTS"
fi
"#,
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    let path = program.to_str().unwrap();
    let config = [
        path,
        "--jobs",
        "12",
        "--upload-jobs",
        "auto",
        "--backend",
        "cpu",
        "--adapter",
        "GPU & graphics",
    ]
    .map(str::to_owned);
    let output = writer(&config, BASE)
        .unwrap()
        .env("AIRGAP_REUSE_INDEX", "1")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        [
            "tree-backup",
            "--jobs",
            "12",
            "--upload-jobs",
            "auto",
            "--backend",
            "cpu",
            "--adapter",
            "GPU & graphics",
            "--full-after",
            BASE,
            "1",
            "1",
        ]
    );
    assert!(supports_full(path));
    fs::write(
        &program,
        "#!/bin/sh\nprintf '%s\\n' 'airgap-engine tree-backup'\n",
    )
    .unwrap();
    assert!(!supports_full(path));
    for args in [
        [path, "--full-after", BASE],
        [path, "--backend", "cpu; printf invalid"],
        [path, "tree-restore", BASE],
        ["relative-command", "--backend", "cpu"],
    ] {
        assert!(writer(&args.map(str::to_owned), BASE).is_err());
    }
}

#[test]
fn unit_instance_and_active_check_keep_the_request_and_point_attached() {
    let name = unit(ID, BASE);
    assert_eq!(backup_request_id(&name), Some(ID));
    assert!(workstation_unit(&name));
    assert!(!workstation_unit(
        "airgap-workstation-full@observer.service"
    ));
    assert!(!workstation_unit(&format!("{PREFIX}{ID}.old.service")));
    assert!(instance(&format!("{ID}.{BASE}.extra")).is_none());
}
