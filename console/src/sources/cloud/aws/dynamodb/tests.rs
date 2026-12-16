use super::*;
use crate::testdir::TempDir;
use std::cell::{Cell, RefCell};

const ACCOUNT: &str = "111122223333";
const REGION: &str = "us-east-1";
const SOURCE: &str = "Orders_Prod.v2";
const SOURCE_ID: &str = "12345678-1234-1234-1234-123456789abc";
const RECOVERED_ID: &str = "87654321-4321-4321-4321-cba987654321";
const CAPTURE: &str = "2026-12-15T20:20:20.123000+00:00";
const DEST: &str = "ddb-recovery-orders";

fn config() -> Config {
    let config: Config = serde_json::from_value(json!({
        "provider": "aws", "account": ACCOUNT, "region": REGION,
        "auth_home": "/home/ddb-test", "profile": "airgap",
        "targets": [{"kind": "dynamodb", "name": SOURCE, "identity": SOURCE_ID}],
        "dynamodb_restore": {"prefix": "ddb-recovery"}
    }))
    .unwrap();
    config.check().unwrap();
    config
}

fn table_arn(name: &str) -> String {
    format!("arn:aws:dynamodb:{REGION}:{ACCOUNT}:table/{name}")
}

fn backup_arn() -> String {
    format!("{}/backup/01763234420123-ab12cd34", table_arn(SOURCE))
}

#[derive(Default)]
struct Fixture {
    state: std::path::PathBuf,
    backup: RefCell<Option<String>>,
    tables: RefCell<BTreeSet<String>>,
    creates: Cell<usize>,
    restores: Cell<usize>,
    pauses: Cell<usize>,
    backup_wait: Cell<usize>,
    backup_completion: Cell<usize>,
    restore_completion: Cell<usize>,
    source_replaced: Cell<bool>,
    backup_source_replaced: Cell<bool>,
    duplicate: Cell<bool>,
    bad_cursor: Cell<bool>,
    failed_lookup: Cell<bool>,
    lose_backup_reply: Cell<bool>,
    lose_restore_reply: Cell<bool>,
    backup_invisible: Cell<bool>,
    restore_invisible: Cell<bool>,
    restore_wrong_backup: Cell<bool>,
    restore_wrong_scope: Cell<bool>,
    restore_replaced: Cell<bool>,
    restore_replicated: Cell<bool>,
}

fn still_pending(counter: &Cell<usize>) -> bool {
    let n = counter.get();
    counter.set(n.saturating_sub(1));
    n > 0
}

impl Fixture {
    fn details(name: &str, pending: bool) -> Value {
        json!({
            "BackupName": name, "BackupType": "USER", "BackupArn": backup_arn(),
            "BackupStatus": if pending { "CREATING" } else { "AVAILABLE" },
            "BackupCreationDateTime": CAPTURE
        })
    }

    fn source_fields(id: &str) -> Value {
        json!({"TableName": SOURCE, "TableId": id, "TableArn": table_arn(SOURCE)})
    }

    fn backup_page(&self, input: &str) -> Res<Value> {
        if self.failed_lookup.get() {
            return Err("synthetic permissions error".into());
        }
        let input: Value = serde_json::from_str(input).unwrap();
        assert_eq!(input["TableName"], table_arn(SOURCE));
        assert_eq!(input["BackupType"], "USER");
        assert_eq!(input["Limit"], 100);
        let name = self.backup.borrow();
        if name.is_none() && !self.bad_cursor.get() {
            return Ok(json!({}));
        }
        let visible =
            !self.backup_invisible.get() && !still_pending(&self.backup_wait) && name.is_some();
        let mut summaries = Vec::new();
        let first = input["ExclusiveStartBackupArn"].is_null();
        if visible && (!first || self.duplicate.get()) {
            summaries
                .push(json!({"BackupName": name.as_deref().unwrap(), "BackupArn": backup_arn()}));
        }
        if first || self.bad_cursor.get() {
            let cursor = format!("{}/backup/previous", table_arn(SOURCE));
            return Ok(json!({"BackupSummaries": summaries, "LastEvaluatedBackupArn": cursor}));
        }
        Ok(json!({"BackupSummaries": summaries}))
    }

    fn table_page(&self, input: &str) -> Value {
        let input: Value = serde_json::from_str(input).unwrap();
        assert_eq!(input["Limit"], 100);
        if input["ExclusiveStartTableName"].is_null() {
            return json!({"TableNames": [SOURCE], "LastEvaluatedTableName": SOURCE});
        }
        assert_eq!(input["ExclusiveStartTableName"], SOURCE);
        let names = self.tables.borrow();
        json!({"TableNames": if self.restore_invisible.get() { vec![] } else { names.iter().collect::<Vec<_>>() }})
    }

    fn restored_table(&self, name: &str, pending: bool) -> Value {
        json!({
            "TableName": name,
            "TableArn": if self.restore_wrong_scope.get() { table_arn("unrelated") } else { table_arn(name) },
            "TableId": if self.restore_replaced.get() { "11111111-1111-1111-1111-111111111111" } else { RECOVERED_ID },
            "TableStatus": if pending { "CREATING" } else { "ACTIVE" },
            "RestoreSummary": {
                "SourceBackupArn": if self.restore_wrong_backup.get() { format!("{}/backup/unrelated", table_arn(SOURCE)) } else { backup_arn() },
                "SourceTableArn": table_arn(SOURCE),
                "RestoreInProgress": pending, "RestoreDateTime": CAPTURE
            },
            "Replicas": if self.restore_replicated.get() { json!([{"RegionName":"us-west-2"}]) } else { json!([]) }
        })
    }
}

impl Runner for Fixture {
    fn state_dir(&self) -> &Path {
        &self.state
    }
    fn run(&self, program: &'static str, home: &str, args: &[&str]) -> Res<Value> {
        assert_eq!(program, "aws");
        assert_eq!(home, "/home/ddb-test");
        let (global, service) = args.split_at(11);
        assert_eq!(
            global,
            [
                "--profile",
                "airgap",
                "--region",
                REGION,
                "--output",
                "json",
                "--no-cli-pager",
                "--cli-connect-timeout",
                "10",
                "--cli-read-timeout",
                "90"
            ]
        );
        match service {
            ["sts", "get-caller-identity"] => Ok(
                json!({"Account": ACCOUNT, "Arn": format!("arn:aws:iam::{ACCOUNT}:role/Airgap")}),
            ),
            ["dynamodb", "describe-table", "--table-name", arn] if *arn == table_arn(SOURCE) => {
                let id = if self.source_replaced.get() {
                    RECOVERED_ID
                } else {
                    SOURCE_ID
                };
                let mut table = Self::source_fields(id);
                table["TableStatus"] = json!("ACTIVE");
                Ok(json!({"Table": table}))
            }
            [
                "dynamodb",
                "list-backups",
                "--no-paginate",
                "--cli-input-json",
                input,
            ] => self.backup_page(input),
            [
                "dynamodb",
                "list-tables",
                "--no-paginate",
                "--cli-input-json",
                input,
            ] => Ok(self.table_page(input)),
            [
                "dynamodb",
                "create-backup",
                "--table-name",
                arn,
                "--backup-name",
                name,
            ] => {
                assert_eq!(*arn, table_arn(SOURCE));
                self.creates.set(self.creates.get() + 1);
                *self.backup.borrow_mut() = Some((*name).into());
                if self.lose_backup_reply.get() {
                    return Err("synthetic lost backup response".into());
                }
                Ok(json!({"BackupDetails": Self::details(name, true)}))
            }
            ["dynamodb", "describe-backup", "--backup-arn", arn] => {
                assert_eq!(*arn, backup_arn());
                let id = if self.backup_source_replaced.get() {
                    RECOVERED_ID
                } else {
                    SOURCE_ID
                };
                let binding = self.backup.borrow();
                let name = binding.as_ref().unwrap();
                let details = Self::details(name, still_pending(&self.backup_completion));
                Ok(json!({"BackupDescription": {
                    "BackupDetails": details, "SourceTableDetails": {"TableName": SOURCE, "TableId": id}
                }}))
            }
            [
                "dynamodb",
                "restore-table-from-backup",
                "--target-table-name",
                name,
                "--backup-arn",
                arn,
            ] => {
                assert_eq!(*arn, backup_arn());
                assert!(name.starts_with("ddb-recovery-"));
                assert!(self.tables.borrow_mut().insert((*name).into()));
                self.restores.set(self.restores.get() + 1);
                if self.lose_restore_reply.get() {
                    return Err("synthetic lost restore response".into());
                }
                Ok(json!({"TableDescription": self.restored_table(name, true)}))
            }
            ["dynamodb", "describe-table", "--table-name", arn] => {
                let name = arn.rsplit_once('/').unwrap().1;
                assert_eq!(*arn, table_arn(name));
                assert!(self.tables.borrow().contains(name));
                Ok(
                    json!({"Table": self.restored_table(name, still_pending(&self.restore_completion))}),
                )
            }
            other => panic!("unexpected AWS CLI arguments {other:?}"),
        }
    }

    fn pause(&self) {
        self.pauses.set(self.pauses.get() + 1);
    }
}

#[test]
fn dynamodb_reconciles_lost_responses_and_verifies_historic_table_lineage() {
    let state = TempDir::new("dynamodb");
    let config = config();
    let cli = Fixture {
        state: state.to_path_buf(),
        ..Default::default()
    };
    cli.lose_backup_reply.set(true);
    cli.lose_restore_reply.set(true);
    cli.backup_wait.set(4);
    cli.backup_completion.set(2);
    cli.restore_completion.set(2);
    let scan = config.scan_with(&cli).unwrap();
    assert_eq!(scan.instance.as_deref(), Some("aws:111122223333:us-east-1"));
    let object = &scan.objects[0];
    assert_eq!(object.identity.as_deref(), Some(SOURCE_ID));
    assert_eq!(object.state.as_deref(), Some("ACTIVE"));
    assert!(
        config
            .restore_label(object)
            .unwrap()
            .contains("ddb-recovery-")
    );
    let receipt = config.backup_with(&cli, object, "run-123").unwrap();
    assert_eq!(receipt["storage"], "provider_hosted");
    assert_eq!(
        receipt["points"],
        json!([{"locator": backup_arn(), "identity": SOURCE_ID, "captured_at": CAPTURE}])
    );
    assert_eq!(
        config.backup_with(&cli, object, "run-123").unwrap(),
        receipt
    );
    assert_eq!(cli.creates.get(), 1);

    cli.source_replaced.set(true);
    assert!(
        config
            .backup_with(&cli, object, "new-run")
            .unwrap_err()
            .contains("identity changed")
    );
    config.verify_with(&cli, object, &receipt).unwrap();
    assert_eq!(
        config.restore_with(&cli, object, &receipt, DEST).unwrap(),
        table_arn(DEST)
    );
    assert_eq!(
        config.restore_with(&cli, object, &receipt, DEST).unwrap(),
        table_arn(DEST)
    );
    assert_eq!(cli.restores.get(), 1);
    assert!(cli.pauses.get() >= 4);

    cli.restore_replaced.set(true);
    assert!(
        config
            .restore_with(&cli, object, &receipt, DEST)
            .unwrap_err()
            .contains("another operation or identity")
    );
    assert_eq!(cli.restores.get(), 1);
}

#[test]
fn dynamodb_unresolved_attempts_remain_read_only_on_replay() {
    let state = TempDir::new("dynamodb-intent");
    let cli = Fixture {
        state: state.to_path_buf(),
        ..Default::default()
    };
    let original = config();
    let object = &original.scan_with(&cli).unwrap().objects[0];
    cli.lose_backup_reply.set(true);
    cli.backup_invisible.set(true);
    assert!(
        original
            .backup_with(&cli, object, "run-123")
            .unwrap_err()
            .contains("did not confirm")
    );
    let reopened = config();
    assert!(
        reopened
            .backup_with(&cli, object, "run-123")
            .unwrap_err()
            .contains("did not confirm")
    );
    assert_eq!(cli.creates.get(), 1);

    cli.backup_invisible.set(false);
    let receipt = reopened.backup_with(&cli, object, "run-123").unwrap();
    cli.lose_restore_reply.set(true);
    cli.restore_invisible.set(true);
    assert!(
        reopened
            .restore_with(&cli, object, &receipt, DEST)
            .unwrap_err()
            .contains("did not confirm")
    );
    assert!(
        original
            .restore_with(&cli, object, &receipt, DEST)
            .unwrap_err()
            .contains("did not confirm")
    );
    assert_eq!(cli.restores.get(), 1);
    cli.restore_invisible.set(false);
    assert_eq!(
        original.restore_with(&cli, object, &receipt, DEST).unwrap(),
        table_arn(DEST)
    );
    assert_eq!(cli.restores.get(), 1);
}

#[test]
fn dynamodb_invalid_lookup_backup_identity_and_receipt_stop_before_any_restore() {
    let state = TempDir::new("dynamodb-refusal");
    let config = config();
    let cli = Fixture {
        state: state.to_path_buf(),
        ..Default::default()
    };
    let object = &config.scan_with(&cli).unwrap().objects[0];
    cli.bad_cursor.set(true);
    assert!(
        config
            .backup_with(&cli, object, "run-123")
            .unwrap_err()
            .contains("inventory cursor")
    );
    cli.bad_cursor.set(false);
    cli.failed_lookup.set(true);
    assert!(
        config
            .backup_with(&cli, object, "run-123")
            .unwrap_err()
            .contains("permissions")
    );
    cli.failed_lookup.set(false);
    assert_eq!(cli.creates.get(), 0);

    let receipt = config.backup_with(&cli, object, "run-123").unwrap();
    cli.duplicate.set(true);
    assert!(
        config
            .backup_with(&cli, object, "run-123")
            .unwrap_err()
            .contains("Multiple DynamoDB backups")
    );
    cli.duplicate.set(false);
    assert_eq!(cli.creates.get(), 1);

    cli.backup_source_replaced.set(true);
    assert!(
        config
            .restore_with(&cli, object, &receipt, DEST)
            .unwrap_err()
            .contains("lineage")
    );
    cli.backup_source_replaced.set(false);
    let mut changed = receipt.clone();
    changed["points"][0]["captured_at"] = json!("2026-12-15T20:20:30+00:00");
    assert!(
        config
            .restore_with(&cli, object, &changed, DEST)
            .unwrap_err()
            .contains("saved receipt")
    );
    assert_eq!(cli.restores.get(), 0);
}

#[test]
fn dynamodb_restores_only_into_fresh_configured_tables_with_verified_metadata() {
    let state = TempDir::new("dynamodb-destinations");
    let config = config();
    let cli = Fixture {
        state: state.to_path_buf(),
        ..Default::default()
    };
    let object = &config.scan_with(&cli).unwrap().objects[0];
    let receipt = config.backup_with(&cli, object, "run-123").unwrap();
    assert!(
        config
            .restore_with(&cli, object, &receipt, "unexpected")
            .unwrap_err()
            .contains("configured prefix")
    );
    cli.tables.borrow_mut().insert(DEST.into());
    assert!(
        config
            .restore_with(&cli, object, &receipt, DEST)
            .unwrap_err()
            .contains("already exists")
    );
    assert_eq!(cli.restores.get(), 0);

    cli.restore_wrong_backup.set(true);
    assert!(
        config
            .restore_with(&cli, object, &receipt, "ddb-recovery-wrong")
            .unwrap_err()
            .contains("requested destination or backup")
    );
    cli.restore_wrong_backup.set(false);
    cli.restore_wrong_scope.set(true);
    assert!(
        config
            .restore_with(&cli, object, &receipt, "ddb-recovery-scope")
            .unwrap_err()
            .contains("requested destination or backup")
    );
    cli.restore_wrong_scope.set(false);
    cli.restore_replicated.set(true);
    assert!(
        config
            .restore_with(&cli, object, &receipt, "ddb-recovery-replicated")
            .unwrap_err()
            .contains("replication or streams")
    );
    assert_eq!(cli.restores.get(), 3);
}

#[test]
fn dynamodb_cli_disables_implicit_retries_only_for_backup_writes() {
    let dir = TempDir::new("dynamodb-cli");
    let program = dir.join("aws");
    crate::testdir::stub(
        &program,
        "#!/bin/sh\nprintf '\"%s\"\\n' \"${AWS_MAX_ATTEMPTS-unset}\"\n",
    );
    let run = |args: &[&str]| {
        Process::invoke(program.to_str().unwrap(), dir.to_str().unwrap(), args).unwrap()
    };
    assert_eq!(run(&["--region", REGION, "dynamodb", "create-backup"]), "1");
    assert_eq!(run(&["dynamodb", "describe-backup"]), "unset");
    assert_eq!(run(&["rds", "create-db-snapshot"]), "unset");
}
