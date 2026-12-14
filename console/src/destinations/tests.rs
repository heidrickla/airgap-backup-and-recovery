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
fn capacity_validates_both_revisions_volume_roles_reserve_and_health() {
    let mut state = state();
    let capacity_revision = "a".repeat(64);
    let candidate = "b".repeat(64);
    let active = "c".repeat(64);
    let paused = "d".repeat(64);
    let pack = 256 << 20;
    let free = (15_u64 << 30) + pack;
    state.registry.primary = Some(B2.into());
    state.network["capacity"] = json!({
        "revision":capacity_revision,"pack_bytes":pack,"error":null,"volumes":[
            {"id":"local","role":"primary","available":true},
            {"id":active,"role":"active","available":true,"free_bytes":0},
            {"id":paused,"role":"paused","available":true,"free_bytes":0},
            {"id":candidate,"role":"candidate","available":true,"free_bytes":free}
        ]
    });
    let task = |op, id: &str, reserve| Task::Capacity {
        revision: "current".into(),
        capacity_revision: capacity_revision.clone(),
        id: id.into(),
        operation: op,
        reserve_gib: reserve,
        confirm: id.into(),
    };
    let add = task(CapacityOperation::Add, &candidate, 15);
    assert!(add.changes_settings());
    assert!(add.check(&state).is_ok());
    assert!(
        task(CapacityOperation::Pause, &active, 0)
            .check(&state)
            .is_ok()
    );
    assert!(
        task(CapacityOperation::Resume, &paused, 0)
            .check(&state)
            .is_ok()
    );
    assert!(
        task(CapacityOperation::Consolidate, "local", 0)
            .check(&state)
            .is_ok()
    );

    for invalid in [
        task(CapacityOperation::Add, &candidate, 14),
        task(CapacityOperation::Add, &candidate, 16),
        task(CapacityOperation::Add, &candidate, 65_537),
        task(CapacityOperation::Add, &active, 15),
        task(CapacityOperation::Pause, &active, 15),
        task(CapacityOperation::Pause, &paused, 0),
        task(CapacityOperation::Resume, &active, 0),
        task(CapacityOperation::Consolidate, &active, 0),
        task(CapacityOperation::Consolidate, B2, 0),
        task(CapacityOperation::Consolidate, "local/elsewhere", 0),
    ] {
        assert!(invalid.check(&state).is_err(), "{invalid:?}");
    }

    let mut action = serde_json::to_value(task(CapacityOperation::Add, &candidate, 15)).unwrap();
    for (key, value) in [
        ("confirm", json!("different")),
        ("capacity_revision", json!("f".repeat(64))),
        ("revision", json!("stale")),
    ] {
        let mut changed = action.clone();
        changed[key] = value;
        assert!(
            serde_json::from_value::<Task>(changed)
                .unwrap()
                .check(&state)
                .is_err()
        );
    }
    action["reserve_gib"] = json!(15.5);
    assert!(serde_json::from_value::<Task>(action).is_err());

    for size in [json!(0), Value::Null] {
        state.network["capacity"]["pack_bytes"] = size;
        assert!(add.check(&state).is_err());
    }
    state.network["capacity"]["pack_bytes"] = json!(pack);
    state.network["capacity"]["volumes"][3]["free_bytes"] = json!(free - 1);
    assert!(
        task(CapacityOperation::Add, &candidate, 15)
            .check(&state)
            .is_err()
    );
    state.network["capacity"]["volumes"][3]["free_bytes"] = Value::Null;
    assert!(
        task(CapacityOperation::Add, &candidate, 15)
            .check(&state)
            .is_err()
    );
    let switch = Task::Primary {
        revision: "current".into(),
        id: "nas".into(),
        confirm: "nas".into(),
    };
    assert!(switch.check(&state).is_ok());
    state.network["capacity"]["volumes"][2]["available"] = json!(false);
    assert!(switch.check(&state).is_err());
    assert!(
        task(CapacityOperation::Pause, &active, 0)
            .check(&state)
            .is_err()
    );
    assert!(
        task(CapacityOperation::Consolidate, "local", 0)
            .check(&state)
            .is_err()
    );
    state.network["capacity"]["volumes"]
        .as_array_mut()
        .unwrap()
        .truncate(1);
    assert!(switch.check(&state).is_ok());
    assert!(
        task(CapacityOperation::Consolidate, "local", 0)
            .check(&state)
            .is_err()
    );
    state.network["capacity"] = Value::Null;
    assert!(
        task(CapacityOperation::Consolidate, "local", 0)
            .check(&state)
            .is_err()
    );
    assert!(
        Task::Primary {
            revision: "current".into(),
            id: "nas".into(),
            confirm: "nas".into()
        }
        .check(&state)
        .is_ok()
    );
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
    assert!(!task.changes_settings());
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
