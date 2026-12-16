use super::*;
use crate::testdir::TempDir;
use serde_json::json;
use std::cell::{Cell, RefCell};

const INSTANCE: &str = "projects/example-lab/instances/ledger-prod";
const DATABASE: &str = "projects/example-lab/instances/ledger-prod/databases/customer_ledger";
const SOURCE_CREATED: &str = "2026-01-01T12:30:00.123456Z";
const CREATED: &str = "2026-12-01T12:30:00.123456Z";
const EXPIRES: &str = "2026-12-08T12:29:59.987654Z";
const REQUEST: &str = "request-20261201";

struct Fixture {
    state: TempDir,
    clock: Cell<i64>,
    project: RefCell<Value>,
    source: RefCell<Value>,
    backups: RefCell<Vec<Value>>,
    describe_override: RefCell<Option<Value>>,
    submits: Cell<u32>,
    hidden: Cell<bool>,
}

impl Fixture {
    fn new() -> Self {
        Self {
            state: TempDir::new("spanner-attempt"),
            clock: Cell::new(instant("2026-12-01T13:00:00Z").unwrap().0),
            project: RefCell::new(json!({
                "projectId":"example-lab", "projectNumber":"123456", "lifecycleState":"ACTIVE"
            })),
            source: RefCell::new(json!({
                "name":DATABASE, "createTime":SOURCE_CREATED, "state":"READY",
                "databaseDialect":"GOOGLE_STANDARD_SQL"
            })),
            backups: RefCell::default(),
            describe_override: RefCell::default(),
            submits: Cell::new(0),
            hidden: Cell::new(false),
        }
    }

    fn settings() -> Value {
        json!({
            "provider":"gcp", "configuration":"enrolled", "auth_home":"/var/lib/airgap/gcp",
            "account":"backup@example.test", "project":"example-lab", "project_number":"123456",
            "targets":[{
                "kind":"spanner", "instance":"ledger-prod", "database":"customer_ledger",
                "identity":SOURCE_CREATED, "retention_days":7
            }]
        })
    }

    fn enrollment(&self) -> (Config, Object) {
        let config: Config = serde_json::from_value(Self::settings()).unwrap();
        let rows = config.scan_with(self).unwrap().objects;
        let [object] = rows.as_slice() else {
            panic!("expected exactly one enrolled database");
        };
        assert_eq!(object.kind, "database");
        assert_eq!(object.name, "ledger-prod/customer_ledger");
        assert_eq!(object.identity.as_deref(), Some(SOURCE_CREATED));
        assert_eq!(object.state.as_deref(), Some("READY"));
        (config, object.clone())
    }
}

fn backup(name: &str, state: &str) -> Value {
    json!({
        "name":name, "database":DATABASE, "createTime":CREATED, "versionTime":CREATED,
        "expireTime":EXPIRES, "state":state, "sizeBytes":"1048576",
        "databaseDialect":"GOOGLE_STANDARD_SQL"
    })
}

impl Runner for Fixture {
    fn now(&self) -> i64 {
        self.clock.get()
    }

    fn state_dir(&self) -> &Path {
        &self.state
    }

    fn run(&self, program: &'static str, home: &str, args: &[&str]) -> Res<Value> {
        assert_eq!(program, "gcloud");
        assert_eq!(home, "/var/lib/airgap/gcp");
        assert_eq!(
            &args[..8],
            &[
                "--configuration",
                "enrolled",
                "--account",
                "backup@example.test",
                "--project",
                "example-lab",
                "--quiet",
                "--format=json"
            ]
        );
        match &args[8..] {
            ["projects", "describe", "example-lab"] => Ok(self.project.borrow().clone()),
            ["spanner", "databases", "describe", DATABASE] => Ok(self.source.borrow().clone()),
            [
                "spanner",
                "backups",
                "list",
                "--instance",
                INSTANCE,
                "--filter",
                filter,
                "--limit",
                "2",
            ] => {
                assert!(filter.starts_with(&format!("name={INSTANCE}/backups/airgap-")));
                if self.hidden.get() {
                    return Ok(json!([]));
                }
                Ok(json!(*self.backups.borrow()))
            }
            ["spanner", "backups", "describe", path] => {
                if let Some(value) = self.describe_override.borrow().as_ref() {
                    return Ok(value.clone());
                }
                self.backups
                    .borrow()
                    .iter()
                    .find(|row| row["name"] == *path)
                    .cloned()
                    .ok_or("Spanner backup was not found".into())
            }
            [
                "spanner",
                "backups",
                "create",
                path,
                "--database",
                "customer_ledger",
                "--retention-period",
                "7d",
                "--encryption-type",
                "use-database-encryption",
                "--async",
            ] => {
                assert!(path.starts_with(&format!("{INSTANCE}/backups/airgap-")));
                self.submits.set(self.submits.get() + 1);
                self.backups.borrow_mut().push(backup(path, "CREATING"));
                if self.hidden.get() {
                    return Err("The operation response was lost".into());
                }
                Ok(json!({
                    "name":format!("{path}/operations/create-123"),
                    "metadata":{
                        "@type":"type.googleapis.com/google.spanner.admin.database.v1.CreateBackupMetadata",
                        "name":path, "database":DATABASE
                    }
                }))
            }
            _ => panic!("unexpected provider invocation {:?}", &args[8..]),
        }
    }

    fn pause(&self) {
        for row in self.backups.borrow_mut().iter_mut() {
            if row["state"] == "CREATING" {
                row["state"] = json!("READY");
            }
        }
    }
}

#[test]
fn ready_backup_round_trips_and_requires_manual_recovery() {
    let cli = Fixture::new();
    let (config, object) = cli.enrollment();
    let receipt = config.backup_with(&cli, &object, REQUEST).unwrap();
    assert_eq!(receipt["storage"], "provider_hosted");
    assert_eq!(receipt["points"][0]["captured_at"], CREATED);
    let name = receipt["name"].as_str().unwrap();
    let locator = format!("{SPANNER_API}{INSTANCE}/backups/{name}");
    assert_eq!(receipt["points"][0]["locator"], locator);
    assert_eq!(
        spanner_hint("gcp:example-lab:123456", &locator, name),
        Some(RecoveryHint::Spanner {
            project: "example-lab".into(),
            instance: "ledger-prod".into(),
            backup: name.into()
        })
    );
    for (scope, locator, name) in [
        ("gcp:wrong-project:123456", locator.clone(), name),
        ("gcp:example-lab:00", locator.clone(), name),
        ("gcp:example-lab:123456", format!("{locator}?foo=bar"), name),
        ("gcp:example-lab:123456", locator.clone(), "airgap-other"),
        (
            "gcp:example-lab:123456",
            locator.replace("ledger-prod", "bad_instance"),
            name,
        ),
    ] {
        assert!(spanner_hint(scope, &locator, name).is_none());
    }
    assert_eq!(receipt, config.backup_with(&cli, &object, REQUEST).unwrap());
    assert_eq!(cli.submits.get(), 1);

    assert!(config.restore_label(&object).is_none());
    cli.source.replace(Value::Null);
    config.verify_with(&cli, &object, &receipt).unwrap();
    let err = config
        .restore_with(&cli, &object, &receipt, "new-restore")
        .unwrap_err();
    assert!(err.to_string().contains("Spanner manual recovery"));
}

#[test]
fn restart_reconciles_lost_submission_without_recreating_an_expired_or_deleted_backup() {
    let cli = Fixture::new();
    let (config, object) = cli.enrollment();
    cli.hidden.set(true);
    assert!(config.backup_with(&cli, &object, REQUEST).is_err());
    let (reopened, _) = cli.enrollment();
    assert!(reopened.backup_with(&cli, &object, REQUEST).is_err());
    assert_eq!(cli.submits.get(), 1);

    cli.hidden.set(false);
    let receipt = reopened.backup_with(&cli, &object, REQUEST).unwrap();
    reopened.verify_with(&cli, &object, &receipt).unwrap();
    cli.clock.set(instant(EXPIRES).unwrap().0 + 1);
    assert!(reopened.verify_with(&cli, &object, &receipt).is_err());
    cli.clock.set(instant(CREATED).unwrap().0 + 1);
    cli.backups.borrow_mut().clear();
    assert!(reopened.verify_with(&cli, &object, &receipt).is_err());
    assert!(reopened.backup_with(&cli, &object, REQUEST).is_err());
    assert_eq!(cli.submits.get(), 1);
}

#[test]
fn foreign_or_ambiguous_inventory_cannot_authorize_a_submission() {
    let cli = Fixture::new();
    let (config, object) = cli.enrollment();
    let receipt = Receipt::new(config.scope(), &object, hash(&[REQUEST])).unwrap();
    let path = format!("{INSTANCE}/backups/{}", receipt.name);
    cli.backups.replace(vec![backup(&path, "READY")]);
    assert!(
        config
            .backup_with(&cli, &object, REQUEST)
            .unwrap_err()
            .to_string()
            .contains("already exists")
    );
    cli.backups.borrow_mut().push(backup(&path, "READY"));
    assert!(config.backup_with(&cli, &object, REQUEST).is_err());
    cli.backups.borrow_mut().clear();
    for (field, wrong) in [
        ("createTime", "2026-01-01T12:30:00.123457Z"),
        (
            "name",
            "projects/foreign-lab/instances/ledger-prod/databases/customer_ledger",
        ),
        (
            "name",
            "projects/example-lab/instances/another/databases/customer_ledger",
        ),
        (
            "name",
            "projects/example-lab/instances/ledger-prod/databases/another",
        ),
        ("state", "CREATING"),
    ] {
        let saved = cli.source.borrow()[field].clone();
        cli.source.borrow_mut()[field] = json!(wrong);
        assert!(
            config.backup_with(&cli, &object, REQUEST).is_err(),
            "{field}={wrong}"
        );
        cli.source.borrow_mut()[field] = saved;
    }
    cli.project.borrow_mut()["projectNumber"] = json!("654321");
    assert!(config.backup_with(&cli, &object, REQUEST).is_err());
    assert_eq!(cli.submits.get(), 0);
}

#[test]
fn ready_receipt_detects_wrong_identity_snapshot_or_expiration() {
    let cli = Fixture::new();
    let (config, object) = cli.enrollment();
    let receipt = config.backup_with(&cli, &object, REQUEST).unwrap();
    let original = cli.backups.borrow()[0].clone();
    for (field, wrong) in [
        ("name", json!(format!("{INSTANCE}/backups/foreign"))),
        ("database", json!(format!("{INSTANCE}/databases/foreign"))),
        ("state", json!("CREATING")),
        ("versionTime", json!("2026-12-01T12:30:00.123457Z")),
        ("versionTime", Value::Null),
        ("expireTime", json!("2026-12-07T12:29:59.987654Z")),
        ("sizeBytes", json!("bogus")),
    ] {
        let mut replacement = original.clone();
        replacement[field] = wrong;
        cli.describe_override.replace(Some(replacement));
        assert!(
            config.verify_with(&cli, &object, &receipt).is_err(),
            "{field}"
        );
    }
    let mut replacement = original.clone();
    replacement["createTime"] = json!("2026-12-01T12:30:00.123457Z");
    replacement["versionTime"] = replacement["createTime"].clone();
    cli.describe_override.replace(Some(replacement));
    assert!(config.backup_with(&cli, &object, REQUEST).is_err());

    let mut creation_default = original;
    creation_default
        .as_object_mut()
        .unwrap()
        .remove("versionTime");
    cli.describe_override.replace(Some(creation_default));
    config.verify_with(&cli, &object, &receipt).unwrap();
    assert_eq!(cli.submits.get(), 1);
}

#[test]
fn retention_is_required_and_changes_only_new_requests() {
    let cli = Fixture::new();
    let (config, object) = cli.enrollment();
    let mut settings = Fixture::settings();
    for invalid in [json!(0), json!(31), json!("7"), Value::Null] {
        settings["targets"][0]["retention_days"] = invalid;
        assert!(
            serde_json::from_value::<Config>(settings.clone()).is_err()
                || serde_json::from_value::<Config>(settings.clone())
                    .unwrap()
                    .check()
                    .is_err()
        );
    }
    settings["targets"][0]
        .as_object_mut()
        .unwrap()
        .remove("retention_days");
    assert!(serde_json::from_value::<Config>(settings.clone()).is_err());

    let receipt = config.backup_with(&cli, &object, REQUEST).unwrap();
    settings["targets"][0]["retention_days"] = json!(14);
    let changed: Config = serde_json::from_value(settings).unwrap();
    changed.verify_with(&cli, &object, &receipt).unwrap();
    assert!(changed.backup_with(&cli, &object, REQUEST).is_err());

    cli.backups.borrow_mut()[0]["expireTime"] = json!("2026-12-07T12:29:59.987654Z");
    assert!(
        config
            .backup_with(&cli, &object, REQUEST)
            .unwrap_err()
            .to_string()
            .contains("expiration")
    );
    assert_eq!(cli.submits.get(), 1);
}
