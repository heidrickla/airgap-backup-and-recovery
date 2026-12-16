use super::*;
use crate::testdir::{TempDir, stub};
use serde_json::json;
use std::{
    cell::{Cell, RefCell},
    fs::File,
    os::fd::AsRawFd,
};

const CREATED: &str = "2026-01-01T15:00:00.001Z";
const START: &str = "2026-01-02T12:30:00.123Z";
const END: &str = "2026-01-02T12:31:00.124Z";
const INSTANCE: &str =
    "https://sqladmin.googleapis.com/sql/v1beta4/projects/example-lab/instances/shop";

struct Fixture {
    home: TempDir,
    directory: File,
    instance: RefCell<Value>,
    backups: RefCell<Vec<Value>>,
    submissions: Cell<usize>,
    hide: Cell<bool>,
    wait: Cell<usize>,
}

impl Fixture {
    fn new(version: &str) -> Self {
        let home = TempDir::new("cloud-sql");
        stub(
            &home.join("gcloud"),
            r#"#!/bin/sh
set -eu
test "$CLOUDSDK_CONFIG" = "$HOME/.config/gcloud"
test "$CLOUDSDK_CORE_DISABLE_PROMPTS" = 1
test "$1" = --configuration && test "$2" = enrolled
test "$3" = --account && test "$4" = operator@example.test
test "$5" = --project && test "$6" = example-lab
test "$7" = --quiet && test "$8" = --format=json
cat "$HOME/response"
exit "$(cat "$HOME/status")"
"#,
        );
        Self {
            directory: File::open(&home).unwrap(),
            home,
            instance: RefCell::new(
                json!({"kind":"sql#instance","name":"shop","project":"example-lab",
                "state":"RUNNABLE","instanceType":"CLOUD_SQL_INSTANCE","databaseVersion":version,
                "settings":{"backupConfiguration":{"backupTier":"STANDARD"}},
                "createTime":CREATED, "region":"us-east1","selfLink":INSTANCE}),
            ),
            backups: RefCell::default(),
            submissions: Cell::new(0),
            hide: Cell::new(false),
            wait: Cell::new(0),
        }
    }

    // Keep the enrolled path valid even when the test harness puts TMPDIR below a dot-directory.
    fn auth_home(&self) -> String {
        format!(
            "/proc/{}/fd/{}",
            std::process::id(),
            self.directory.as_raw_fd()
        )
    }

    fn config(&self) -> Config {
        serde_json::from_value(json!({
            "provider":"gcp","configuration":"enrolled","auth_home":self.auth_home(),
            "account":"operator@example.test","project":"example-lab","project_number":"123456",
            "targets":[{"kind":"cloud_sql","name":"shop","identity":CREATED,"region":"us-east1",
                "backup_location":"us-west1","database_version":self.instance.borrow()["databaseVersion"]}],
            "restore":{"prefix":"recover","zone":"us-west1-b","subnet":"projects/example-lab/regions/us-west1/subnetworks/isolated"}
        })).unwrap()
    }
}

impl Runner for Fixture {
    fn state_dir(&self) -> &Path {
        &self.home
    }
    fn run(&self, program: &'static str, home: &str, args: &[&str]) -> Res<Value> {
        assert_eq!(program, "gcloud");
        assert_eq!(home, self.auth_home());
        let (row, status) = match &args[8..] {
            ["projects", "describe", "example-lab"] => (
                json!({"projectId":"example-lab","projectNumber":"123456","lifecycleState":"ACTIVE"}),
                0,
            ),
            ["sql", "instances", "describe", "shop"] => (self.instance.borrow().clone(), 0),
            [
                "sql",
                "backups",
                "list",
                "--instance",
                "shop",
                "--filter",
                filter,
                "--limit",
                "2",
            ] => {
                assert!(filter.starts_with("description=airgap-"));
                if self.hide.get() {
                    (json!([]), 0)
                } else {
                    (json!(&*self.backups.borrow()), 0)
                }
            }
            ["sql", "backups", "describe", id, "--instance", "shop"] => {
                assert_eq!(*id, "1700000000123");
                (self.backups.borrow()[0].clone(), 0)
            }
            [
                "sql",
                "backups",
                "create",
                "--instance",
                "shop",
                "--location",
                "us-west1",
                "--description",
                marker,
                "--async",
            ] => {
                self.submissions.set(self.submissions.get() + 1);
                self.backups.borrow_mut().push(json!({"kind":"sql#backupRun","id":"1700000000123","instance":"shop",
                    "databaseVersion":self.instance.borrow()["databaseVersion"],"type":"ON_DEMAND","description":marker,
                    "location":"us-west1","selfLink":format!("{INSTANCE}/backupRuns/1700000000123"),
                    "status":"ENQUEUED","startTime":START,"endTime":END}));
                // Simulate loss of the response after the provider accepted the request.
                (Value::Null, 1)
            }
            _ => panic!("Unexpected command: {:?}", &args[8..]),
        };
        std::fs::write(self.home.join("response"), row.to_string()).unwrap();
        std::fs::write(self.home.join("status"), status.to_string()).unwrap();
        Process::invoke(
            self.home.join("gcloud").to_str().unwrap(),
            self.home.to_str().unwrap(),
            args,
        )
    }

    fn pause(&self) {
        self.wait.set(self.wait.get() + 1);
        self.backups.borrow_mut()[0]["status"] = json!("SUCCESSFUL");
    }
}

#[test]
fn cloud_sql_standard_engines_capture_read_back_and_resume_without_restoring() {
    for version in ["MYSQL_8_0", "POSTGRES_17", "SQLSERVER_2022_STANDARD"] {
        let fixture = Fixture::new(version);
        let cfg = fixture.config();
        let obj = cfg.scan_with(&fixture).unwrap().objects.remove(0);
        assert_eq!(obj.kind, "database");
        assert_eq!(obj.state.as_deref(), Some("RUNNABLE"));
        assert_eq!(cfg.restore_label(&obj), None);
        let receipt = cfg.backup_with(&fixture, &obj, "job1").unwrap();
        assert_eq!(fixture.wait.get(), 1);
        assert_eq!(receipt["source_identity"], CREATED);
        assert_eq!(receipt["points"][0]["captured_at"], START);
        assert_eq!(
            recovery_hint(&receipt),
            Some(RecoveryHint::CloudSql {
                backup_id: "1700000000123".into(),
                description: receipt["name"].as_str().unwrap().into()
            })
        );
        let mut altered = receipt.clone();
        altered["points"][0]["locator"] =
            json!("https://sqladmin.googleapis.com/v1/a/backupRuns/1?private=do-not-show");
        assert!(recovery_hint(&altered).is_none());
        assert_eq!(
            receipt["points"][0]["locator"],
            "https://sqladmin.googleapis.com/v1/projects/example-lab/instances/shop/backupRuns/1700000000123"
        );
        cfg.verify_with(&fixture, &obj, &receipt).unwrap();
        assert_eq!(cfg.backup_with(&fixture, &obj, "job1").unwrap(), receipt);
        assert!(
            cfg.restore_with(&fixture, &obj, &receipt, "recover-shop")
                .unwrap_err()
                .contains("manual recovery")
        );
        assert_eq!(fixture.submissions.get(), 1);
    }
}

#[test]
fn cloud_sql_hidden_submission_survives_retry_and_is_adopted_when_visible() {
    let fixture = Fixture::new("POSTGRES_17");
    let cfg = fixture.config();
    let obj = cfg.scan_with(&fixture).unwrap().objects.remove(0);
    fixture.hide.set(true);
    assert!(cfg.backup_with(&fixture, &obj, "job1").is_err());
    // Use a freshly deserialized connection as after a worker restart.
    let cfg = fixture.config();
    assert!(
        cfg.backup_with(&fixture, &obj, "job1")
            .unwrap_err()
            .contains("already reserved")
    );
    fixture.hide.set(false);
    let receipt = cfg.backup_with(&fixture, &obj, "job1").unwrap();
    cfg.verify_with(&fixture, &obj, &receipt).unwrap();
    assert_eq!(fixture.submissions.get(), 1);
}

#[test]
fn cloud_sql_rejects_wrong_sources_before_any_write() {
    let fixture = Fixture::new("MYSQL_8_0");
    let cfg = fixture.config();
    let obj = cfg.scan_with(&fixture).unwrap().objects.remove(0);
    for (ptr, value) in [
        ("/project", "other-project"),
        ("/region", "us-west1"),
        ("/name", "other"),
        (
            "/selfLink",
            "https://example.test/projects/example-lab/instances/shop",
        ),
        ("/createTime", "2026-01-01T15:00:00.002Z"),
        ("/databaseVersion", "POSTGRES_17"),
        ("/settings/backupConfiguration/backupTier", "ENHANCED"),
        ("/instanceType", "READ_REPLICA_INSTANCE"),
        ("/state", "SUSPENDED"),
    ] {
        let prior = fixture.instance.borrow().clone();
        *fixture.instance.borrow_mut().pointer_mut(ptr).unwrap() = json!(value);
        assert!(cfg.backup_with(&fixture, &obj, "job1").is_err(), "{ptr}");
        *fixture.instance.borrow_mut() = prior;
    }
    assert_eq!(fixture.submissions.get(), 0);
}

#[test]
fn cloud_sql_receipt_requires_one_matching_successful_backup_and_source_incarnation() {
    let fixture = Fixture::new("POSTGRES_17");
    let cfg = fixture.config();
    let obj = cfg.scan_with(&fixture).unwrap().objects.remove(0);
    let receipt = cfg.backup_with(&fixture, &obj, "job1").unwrap();
    let backup = fixture.backups.borrow()[0].clone();
    for (field, value) in [
        ("description", json!("airgap-other")),
        ("kind", json!("sql#instance")),
        ("type", json!("AUTOMATED")),
        ("instance", json!("elsewhere")),
        ("id", json!("-1")),
        ("selfLink", json!(format!("{INSTANCE}/backupRuns/9"))),
        ("location", json!("us-east1")),
        ("databaseVersion", json!("MYSQL_8_0")),
        ("status", json!("FAILED")),
        ("error", json!({"code":"FAILED"})),
        ("startTime", json!(CREATED)),
        ("endTime", json!(START)),
    ] {
        fixture.backups.borrow_mut()[0][field] = value;
        assert!(
            cfg.verify_with(&fixture, &obj, &receipt).is_err(),
            "{field}"
        );
        fixture.backups.borrow_mut()[0] = backup.clone();
    }
    fixture.instance.borrow_mut()["createTime"] = json!(START);
    assert!(cfg.verify_with(&fixture, &obj, &receipt).is_err());
    fixture.instance.borrow_mut()["createTime"] = json!(CREATED);
    fixture.backups.borrow_mut().push(backup);
    assert!(cfg.verify_with(&fixture, &obj, &receipt).is_err());
    assert!(cfg.backup_with(&fixture, &obj, "job1").is_err());
    fixture.backups.borrow_mut().clear();
    assert!(cfg.verify_with(&fixture, &obj, &receipt).is_err());
    assert_eq!(fixture.submissions.get(), 1);
}

#[test]
fn cloud_sql_policy_change_keeps_existing_receipts_verifiable() {
    let fixture = Fixture::new("POSTGRES_16");
    let cfg = fixture.config();
    let obj = cfg.scan_with(&fixture).unwrap().objects.remove(0);
    let receipt = cfg.backup_with(&fixture, &obj, "job1").unwrap();
    fixture.instance.borrow_mut()["databaseVersion"] = json!("POSTGRES_17");
    let mut settings = serde_json::to_value(fixture.config()).unwrap();
    settings["targets"][0]["backup_location"] = json!("us-east1");
    let updated: Config = serde_json::from_value(settings).unwrap();
    updated.verify_with(&fixture, &obj, &receipt).unwrap();
    assert!(updated.backup_with(&fixture, &obj, "job1").is_err());
    assert_eq!(fixture.submissions.get(), 1);
}

#[test]
fn cloud_sql_checks_backup_times_with_subsecond_precision() {
    let f = Fixture::new("POSTGRES_17");
    let cfg = f.config();
    let obj = cfg.scan_with(&f).unwrap().objects.remove(0);
    cfg.backup_with(&f, &obj, "job1").unwrap();
    for (start, end) in [
        ("2026-01-01T15:00:00.000Z", END),
        (START, "2026-01-02T12:30:00.1229Z"),
        (START, "invalid"),
    ] {
        f.backups.borrow_mut()[0]["startTime"] = json!(start);
        f.backups.borrow_mut()[0]["endTime"] = json!(end);
        assert!(cfg.backup_with(&f, &obj, "job1").is_err());
    }
    assert_eq!(f.submissions.get(), 1);
}
