use super::*;

#[test]
fn storage_invocations_run_under_the_real_timeout_and_limit_output() {
    let json = r#"{"status":"available"}"#;
    assert_eq!(
        invoke("/usr/bin/printf", &["%s", json], "test").unwrap()["status"],
        "available"
    );
    assert!(engine_process("/usr/bin/false", &[], "failure").is_err());
    let overflow =
        engine_process("/usr/bin/head", &["-c", "3145728", "/dev/zero"], "list").unwrap_err();
    assert!(overflow.contains("2 MiB"));
}

const B2: &str = "0000000000000001";
const AZURE: &str = "0000000000000002";

fn state() -> State {
    let connections = BTreeMap::from([
        (
            "b2".into(),
            Connection::B2 {
                credential: "B2_AIRGAP".into(),
            },
        ),
        (
            "azure".into(),
            Connection::Azure {
                credential: "AZURE_ARCHIVE_SAS".into(),
                account: "airgaptestaccount".into(),
                container: "archive-container".into(),
            },
        ),
    ]);
    let profiles = [(B2, "b2", "B2 archive"), (AZURE, "azure", "Azure archive")]
        .into_iter()
        .map(|(id, connection, name)| {
            (
                id.into(),
                Profile {
                    connection: connection.into(),
                    name: name.into(),
                    prefix: format!("archive/{connection}/"),
                    binding: connections[connection].clone(),
                },
            )
        })
        .collect();
    State {
        registry: Registry {
            profiles,
            ..Default::default()
        },
        connections,
        revision: "current".into(),
        network: json!({
            "current":"local","targets":[
                {"id":"local","available":true},
                {"id":"nas","available":true},
                {"id":"lost-nas","available":false}
            ]
        }),
        timers: BTreeMap::from([
            (
                B2.into(),
                json!({"installed":false,"enabled":false,"active":false,"schedule":null}),
            ),
            (
                AZURE.into(),
                json!({"installed":true,"enabled":true,"active":true,"schedule":null}),
            ),
        ]),
    }
}

#[test]
fn selection_requires_fresh_revision_confirmation_and_supported_destination() {
    let mut state = state();
    let select = |id: &str, confirm: &str, revision: &str| Task::Primary {
        id: id.into(),
        confirm: confirm.into(),
        revision: revision.into(),
    };
    assert!(select(B2, B2, "current").check(&state).is_ok());
    assert!(select("nas", "nas", "current").check(&state).is_ok());
    for invalid in [
        select(B2, B2, "stale"),
        select(B2, "B2 archive", "current"),
        select(AZURE, AZURE, "current"),
        select("lost-nas", "lost-nas", "current"),
        select("local", "local", "current"),
    ] {
        assert!(invalid.check(&state).is_err());
    }
    state.connections.insert(
        "b2".into(),
        Connection::B2 {
            credential: "DIFFERENT_B2".into(),
        },
    );
    assert!(select(B2, B2, "current").check(&state).is_err());
}

#[test]
fn profile_enrollment_excludes_existing_store_and_overlapping_prefixes() {
    let state = state();
    assert!(new_profile(&state, "Separate", "azure", "archive/other/").is_ok());
    for prefix in [
        "archive/",
        "archive/b2/nested",
        "airgap-store",
        "airgap-store/archive",
        "../unsafe",
    ] {
        assert!(new_profile(&state, "New archive", "b2", prefix).is_err());
    }
    let public = public_connection(&state.connections["azure"]);
    assert_eq!(public["account"], "airgaptestaccount");
    assert!(!public.to_string().contains("AZURE_ARCHIVE_SAS"));
}

#[test]
fn active_archive_and_primary_roles_cannot_be_removed_or_scheduled_twice() {
    let mut state = state();
    let remove = |id: &str| Task::Remove {
        id: id.into(),
        confirm: id.into(),
        revision: "current".into(),
    };
    assert!(remove(AZURE).check(&state).is_err());
    assert!(remove(B2).check(&state).is_ok());
    state.registry.primary = Some(B2.into());
    assert!(remove(B2).check(&state).is_err());
    assert!(
        Task::Schedule {
            id: B2.into(),
            enabled: false,
            schedule: None,
            revision: "current".into()
        }
        .check(&state)
        .is_err()
    );
}

#[test]
fn parser_rejects_bad_results_and_canonical_task_shape_contains_no_extra_confirmation() {
    assert_eq!(
        parse_reply(b"engine progress\n{\"id\":\"archive-1\",\"status\":\"offline\"}\n").unwrap()["status"],
        "offline"
    );
    assert!(parse_reply(b"[\"not a receipt\"]").is_err());
    assert!(parse_reply(b"not JSON").is_err());
    let task: Task =
        serde_json::from_value(json!({"op":"stage","revision":"r","id":B2,"set":"archive-1"}))
            .unwrap();
    assert!(task.stages_restore());
    assert!(
        serde_json::from_value::<Task>(
            json!({"op":"stage","revision":"r","id":B2,"set":"archive-1","destination":"/anywhere"})
        )
        .is_err()
    );
}

#[test]
fn exact_lookup_is_read_only_and_provider_specific() {
    let state = state();
    let check = |id: &str, set: &str| {
        Task::Status {
            id: id.into(),
            set: set.into(),
            revision: "current".into(),
        }
        .check(&state)
    };
    assert!(check(B2, "old-set.1").is_ok());
    assert!(check(AZURE, "1700000000-fedadede111122223333444455556666").is_ok());
    assert!(check(AZURE, "old-set.1").is_err());
    for s in ["", "../outside", "nested/name", "-o", "**", "not a set"] {
        assert!(check(B2, s).is_err());
    }
}
#[test]
fn last_commit_must_match_the_active_profile() {
    let v = serde_json::to_vec(
        &json!({"profile":B2,"time":44,"committed":true,"ok":false,"message":"private"}),
    )
    .unwrap();
    assert_eq!(
        primary_receipt(B2, &v),
        Some(json!({"time":44,"ok":false,"committed":true}))
    );
    assert!(primary_receipt(AZURE, &v).is_none());
    assert!(primary_receipt(B2, b"{}").is_none());
}
