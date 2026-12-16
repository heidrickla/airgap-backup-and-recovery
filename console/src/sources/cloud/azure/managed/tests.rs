use super::*;
use crate::testdir::TempDir;
use std::cell::{Cell, RefCell};

const SUB: &str = "00000000-0000-4000-8000-000000000001";
const TENANT: &str = "00000000-0000-4000-8000-000000000002";
const DATABASE: &str = "00000000-0000-4000-8000-000000000003";
const INSTANCE: &str = "00000000-0000-4000-8000-000000000004";
const REGIONAL: &str = "00000000-0000-4000-8000-000000000005";
const REPLACED: &str = "00000000-0000-4000-8000-000000000006";
const EVENT: &str = "00000000-0000-4000-8000-000000000007";
const CONTAINER_RID: &str = "PD5DALigDgw=";
const DATABASE_RID: &str = "CqN+AA==";
const BACKUP: &str = "55555555-6666-7777-8888-999999999999;131637960820000000;Hot";
const OLDER_BACKUP: &str = "55555555-6666-7777-8888-999999999999;131627960820000000";
const UNAPPROVED: &str = "55555555-6666-7777-8888-111111111111;131657960820000000;Hot";
const NOW: &str = "2026-12-16T02:00:00Z";
const ORIGINAL: &str = "2026-12-16T00:00:00.051Z";
const NEWER: &str = "2026-12-16T01:58:00.012Z";
const OLD: &str = "2026-12-01T23:00:00Z";
const FUTURE: &str = "2026-12-16T03:00:00Z";

struct Fake<F> {
    state: TempDir,
    respond: F,
}

impl<F: Fn(&[&str]) -> Res<Value>> Runner for Fake<F> {
    fn now(&self) -> i64 {
        point_time(NOW).unwrap().0
    }

    fn state_dir(&self) -> &Path {
        &self.state
    }

    fn run(&self, program: &'static str, home: &str, args: &[&str]) -> Res<Value> {
        assert_eq!(program, "az");
        assert_eq!(home, "/var/lib/airgap/cloud/azure");
        assert_eq!(
            &args[args.len() - 5..],
            [
                "--subscription",
                SUB,
                "--only-show-errors",
                "--output",
                "json"
            ]
        );
        let command = &args[..args.len() - 5];
        if command == ["account", "show"] {
            return Ok(
                json!({"id":SUB,"tenantId":TENANT,"state":"Enabled","environmentName":"AzureCloud"}),
            );
        }
        (self.respond)(command)
    }
}

fn config(t: Value) -> Config {
    let config: Config = serde_json::from_value(json!({
        "provider": "azure", "auth_home": "/var/lib/airgap/cloud/azure", "tenant": TENANT,
        "subscription": SUB, "region": "eastus", "targets": [t]
    }))
    .unwrap();
    config.check().unwrap();
    config
}

fn sql() -> Config {
    config(json!({
        "kind":"sql_database","resource_group":"prod","name":"orders","identity":DATABASE,
        "sql_server":{"name":"prod-sql","backup_names":[BACKUP,OLDER_BACKUP],"max_point_age_hours":24}
    }))
}

fn cosmos() -> Config {
    config(json!({
        "kind":"cosmos_container","resource_group":"prod","name":"Orders","identity":CONTAINER_RID,
        "cosmos_account":{"name":"orders-docs","instance_id":INSTANCE,
            "database":"Inventory","database_rid":DATABASE_RID,"max_point_age_hours":4}
    }))
}

fn source_id(resource: &str, name: &str) -> String {
    format!("/subscriptions/{SUB}/resourceGroups/prod/providers/{resource}/{name}")
}

fn sql_row(list: &str, name: &str, captured: &str) -> Value {
    json!({
        "id": format!("{list}/{name}"), "name":name, "type":SQL_BACKUP,
        "properties":{"backupStorageAccessTier":"Hot", "backupStorageRedundancy":"Geo",
            "backupTime":captured, "databaseDeletionTime":null, "databaseName":"orders",
            "serverName":"prod-sql", "serverCreateTime":"2023-12-10T08:00:00Z"}
    })
}

#[test]
fn sql_receipt_pins_native_ltr_backup_across_replay_and_reads_exact_id() {
    let cfg = sql();
    let source = source_id(SQL_SERVER, "prod-sql/databases/orders");
    let list = source_id(
        "Microsoft.Sql/locations",
        "eastus/longTermRetentionServers/prod-sql/longTermRetentionDatabases/orders/longTermRetentionBackups",
    );
    let expected = format!("{list}/{BACKUP}");
    let continuation = format!("{ARM_ORIGIN}{list}?api-version={SQL_API}&%24skiptoken=page2");
    let list_calls = Cell::new(0);
    let read_ids = RefCell::new(Vec::new());
    let issue = Cell::new("");
    let cli = Fake {
        state: TempDir::new("cloud-azure-sql-ltr"),
        respond: |args: &[&str]| {
            let ["rest", "--method", "get", "--url", url] = args else {
                panic!("Unexpected Azure command {args:?}");
            };
            let (path, query) = url
                .strip_prefix(ARM_ORIGIN)
                .unwrap()
                .split_once('?')
                .unwrap();
            assert!(query.starts_with(&format!("api-version={SQL_API}")));
            if path == source {
                return Ok(
                    json!({"id":source,"location":"East US","type":SQL_DATABASE, "name":"orders",
                "sku":{"tier": if issue.get() == "warehouse" {"DataWarehouse"} else {"GeneralPurpose"}},
                "properties":{"status":"Online", "creationDate":"2026-12-10T00:00:00Z",
                    "databaseId":if issue.get() == "replacement" {REPLACED} else {DATABASE}}}),
                );
            }
            if path == list {
                list_calls.set(list_calls.get() + 1);
                return Ok(if *url == continuation {
                    let row = sql_row(
                        &list,
                        BACKUP,
                        if issue.get() == "stale" {
                            "2026-12-14T00:00:00Z"
                        } else {
                            ORIGINAL
                        },
                    );
                    if issue.get() == "duplicate" {
                        json!({"value":[row,row]})
                    } else {
                        json!({"value":[row]})
                    }
                } else {
                    json!({"value":[sql_row(&list, OLDER_BACKUP, OLD),sql_row(&list, UNAPPROVED, NEWER)],
                        "nextLink": if issue.get() == "foreign-page" {
                            continuation.replace(ARM_ORIGIN, "https://example.invalid")
                        } else {continuation.clone()}
                    })
                });
            }
            if path == expected {
                read_ids.borrow_mut().push(path.to_string());
                if issue.get() == "missing" {
                    return Err("not found".into());
                }
                let mut row = sql_row(
                    &list,
                    BACKUP,
                    match issue.get() {
                        "changed-time" => NEWER,
                        "stale" => "2026-12-14T00:00:00Z",
                        "future" => FUTURE,
                        _ => ORIGINAL,
                    },
                );
                if issue.get() == "expired" {
                    row["properties"]["backupExpirationTime"] = json!(NOW);
                }
                if issue.get() == "deleted" {
                    row["properties"]["databaseDeletionTime"] = json!(NOW);
                }
                if issue.get() == "foreign-id" {
                    row["id"] = json!(path.replace("prod-sql", "other-server"));
                }
                return Ok(row);
            }
            panic!("Unexpected SQL backup lookup {path}");
        },
    };
    let scanned = cfg.scan_with(&cli).unwrap().objects;
    let obj = &scanned[0];
    assert_eq!(obj.name, "prod-sql/orders");
    assert!(cfg.records_existing(obj));
    assert!(cfg.restore_label(obj).is_none());
    let receipt = cfg.backup_with(&cli, obj, "same-run").unwrap();
    assert_eq!(receipt["points"][0]["captured_at"], ORIGINAL);
    assert_eq!(receipt["points"][0]["locator"], expected);
    assert_eq!(list_calls.get(), 2);
    issue.set("foreign-page");
    assert_eq!(sql().backup_with(&cli, obj, "same-run").unwrap(), receipt);
    assert_eq!(list_calls.get(), 2);
    assert!(sql().backup_with(&cli, obj, "new-run").is_err());
    for reason in [
        "warehouse",
        "replacement",
        "missing",
        "changed-time",
        "future",
        "expired",
        "deleted",
        "foreign-id",
    ] {
        issue.set(reason);
        assert!(cfg.verify_with(&cli, obj, &receipt).is_err(), "{reason}");
    }
    for reason in ["duplicate", "stale"] {
        issue.set(reason);
        assert!(
            cfg.backup_with(&cli, obj, "invalid-run").is_err(),
            "{reason}"
        );
    }
    issue.set("");
    let mut forged = receipt.clone();
    forged["points"][0]["locator"] = json!(expected.replace("orders/", "other/"));
    assert!(cfg.verify_with(&cli, obj, &forged).is_err());
    forged["points"][0]["locator"] = json!(format!("{list}/{UNAPPROVED}"));
    assert!(cfg.verify_with(&cli, obj, &forged).is_err());
    cfg.verify_with(&cli, obj, &receipt).unwrap();
    assert!(read_ids.borrow().iter().all(|id| id == &expected));
    assert!(matches!(
        super::super::recovery_hint(&cfg.scope(), &expected, ORIGINAL),
        Some(RecoveryHint::AzureSql { backup_name, .. }) if backup_name == BACKUP
    ));
}

#[test]
fn cosmos_rechecks_the_saved_time_window_and_exact_container_generation() {
    let cfg = cosmos();
    let source = source_id(COSMOS_ACCOUNT, "orders-docs");
    let database = format!("{source}/sqlDatabases/Inventory");
    let container = format!("{database}/containers/Orders");
    let account_list = format!(
        "/subscriptions/{SUB}/providers/Microsoft.DocumentDB/locations/eastus/restorableDatabaseAccounts"
    );
    let origin = format!("{account_list}/{INSTANCE}");
    let watermark = Cell::new(ORIGINAL);
    let resource_times = RefCell::new(Vec::new());
    let issue = Cell::new("");
    let cli = Fake {
        state: TempDir::new("cloud-cosmos"),
        respond: |args: &[&str]| {
            if args.starts_with(&["cosmosdb", "sql"]) {
                assert_eq!(
                    args,
                    [
                        "cosmosdb",
                        "sql",
                        "retrieve-latest-backup-time",
                        "--resource-group",
                        "prod",
                        "--account-name",
                        "orders-docs",
                        "--database-name",
                        "Inventory",
                        "--container-name",
                        "Orders",
                        "--location",
                        "eastus"
                    ]
                );
                return Ok(if issue.get() == "only-policy" {
                    Value::Null
                } else {
                    json!({"continuousBackupInformation":{"latestRestorableTimestamp":watermark.get()}})
                });
            }
            let ["rest", "--method", "get", "--url", url] = args else {
                panic!("Unexpected Azure command {args:?}");
            };
            let (path, query) = url
                .strip_prefix(ARM_ORIGIN)
                .unwrap()
                .split_once('?')
                .unwrap();
            assert!(query.starts_with(&format!("api-version={COSMOS_API}")));
            if path == source {
                return Ok(
                    json!({"id":source,"name":"orders-docs","type":COSMOS_ACCOUNT,
                "kind":"GlobalDocumentDB","location":"East US",
                "properties":{"instanceId":if issue.get() == "account-replaced" {REPLACED} else {INSTANCE},
                    "provisioningState":"Succeeded",
                    "backupPolicy":{"type": if issue.get() == "periodic" {"Periodic"} else {"Continuous"},
                    "continuousModeProperties":{"tier":"Continuous7Days"}}}}),
                );
            }
            if path == database {
                return Ok(
                    json!({"id":database,"name":"Inventory","type":COSMOS_DATABASE,
                "properties":{"resource":{"id":"Inventory","_rid":DATABASE_RID}}}),
                );
            }
            if path == container {
                return Ok(
                    json!({"id":container,"name":"Orders","type":COSMOS_CONTAINER,
                    "properties":{"resource":{"id":"Orders","_rid":
                        if issue.get() == "container-replaced" {"DD5DALigDgw="} else {CONTAINER_RID}
                    }}}),
                );
            }
            if path == account_list {
                let row = json!({"id":origin.replace("eastus/", "East US/"),"name":INSTANCE,"location":"East US",
                "type":RESTORABLE_COSMOS,"properties":{"accountName":"orders-docs",
                    "apiType":if issue.get() == "unsupported-api" {"MongoDB"} else {"Sql"},
                    "deletionTime":null,"creationTime":"2026-11-30T00:00:00Z",
                    "oldestRestorableTime":if issue.get() == "window-moved" {Some(NEWER)}
                        else if issue.get() == "no-oldest" {None} else {Some(OLD)},
                    "restorableLocations":[{"locationName":"East US","regionalDatabaseAccountInstanceId":
                        if issue.get() == "region-replaced" {REPLACED} else {REGIONAL},
                        "creationTime":"2026-11-30T12:00:00Z",
                        "deletionTime":if issue.get() == "region-deleted" {Some(NEWER)} else {None}}]}});
                return Ok(if issue.get() == "duplicate-account" {
                    json!({"value":[row,row]})
                } else {
                    json!({"value":[row]})
                });
            }
            if path == format!("{origin}/restorableSqlContainers") {
                assert!(query.ends_with("restorableSqlDatabaseRid=CqN%2BAA%3D%3D"));
                let mut row = json!({"id":format!("{path}/{EVENT}"),"name":EVENT,
                "type":format!("{RESTORABLE_COSMOS}/restorableSqlContainers"),
                "properties":{"resource":{"ownerId":"Orders","ownerResourceId":CONTAINER_RID,
                    "operationType":"Create","eventTimestamp":"2026-12-01T01:00:00.011Z"}}});
                if issue.get() == "historical-replacement" {
                    row["properties"]["resource"]["ownerResourceId"] = json!("DD5DALigDgw=");
                }
                if issue.get() == "historical-deletion" {
                    row["properties"]["resource"]["operationType"] = json!("Delete");
                }
                return Ok(json!({"value":[row]}));
            }
            if path == format!("{origin}/restorableSqlResources") {
                let prefix = format!(
                    "api-version={COSMOS_API}&restoreLocation=eastus&restoreTimestampInUtc="
                );
                resource_times
                    .borrow_mut()
                    .push(query.strip_prefix(&prefix).unwrap().to_string());
                return Ok(
                    json!({"value":[{"id":format!("{path}/Inventory"),"databaseName":"Inventory",
                "type":format!("{RESTORABLE_COSMOS}/restorableSqlResources"),
                "collectionNames":if issue.get() == "container-missing" {vec!["Other"]} else {vec!["Orders"]}}]}),
                );
            }
            panic!("Unexpected Cosmos DB call {args:?}");
        },
    };
    let scanned = cfg.scan_with(&cli).unwrap().objects;
    let object = &scanned[0];
    assert_eq!(object.name, "orders-docs/Inventory/Orders");
    assert!(cfg.records_existing(object));
    assert!(cfg.restore_label(object).is_none());
    let receipt = cfg.backup_with(&cli, object, "daily").unwrap();
    assert_eq!(receipt["points"][0]["captured_at"], ORIGINAL);
    assert_eq!(receipt["points"][0]["locator"], origin);
    assert!(
        matches!(super::super::recovery_hint(&cfg.scope(), &origin, ORIGINAL),
        Some(RecoveryHint::Cosmos { instance_id, restore_time, .. })
            if instance_id == INSTANCE && restore_time == ORIGINAL)
    );
    watermark.set(NEWER);
    assert_eq!(
        cosmos().backup_with(&cli, object, "daily").unwrap(),
        receipt
    );
    cfg.verify_with(&cli, object, &receipt).unwrap();
    assert!(
        resource_times
            .borrow()
            .iter()
            .all(|t| t == &query_value(ORIGINAL))
    );
    let next = cfg.backup_with(&cli, object, "next-run").unwrap();
    assert_eq!(next["points"][0]["captured_at"], NEWER);
    let mut changed = receipt.clone();
    changed["points"][0]["captured_at"] = json!(NEWER);
    assert!(cfg.verify_with(&cli, object, &changed).is_err());
    for reason in [
        "periodic",
        "account-replaced",
        "container-replaced",
        "duplicate-account",
        "region-deleted",
        "region-replaced",
        "window-moved",
        "no-oldest",
        "unsupported-api",
        "historical-deletion",
        "historical-replacement",
        "container-missing",
        "only-policy",
    ] {
        issue.set(reason);
        assert!(cfg.verify_with(&cli, object, &receipt).is_err(), "{reason}");
    }
    issue.set("");
    for invalid in [OLD, FUTURE, "2026-12-16T00:00:00.050Z"] {
        watermark.set(invalid);
        assert!(
            cfg.verify_with(&cli, object, &receipt).is_err(),
            "{invalid}"
        );
    }
    watermark.set("12/15/2026 9:00:00 PM");
    assert!(cfg.backup_with(&cli, object, "stale-run").is_err());
    watermark.set("12/16/2026 12:50:00 AM");
    let normalized = cfg.backup_with(&cli, object, "us-utc").unwrap();
    assert_eq!(
        normalized["points"][0]["captured_at"],
        "2026-12-16T00:50:00Z"
    );
}

#[test]
fn managed_locators_reject_wrong_scope_and_unexpected_segments() {
    let cfg = cosmos();
    let locator = format!(
        "/subscriptions/{SUB}/providers/Microsoft.DocumentDB/locations/eastus/restorableDatabaseAccounts/{INSTANCE}"
    );
    let scope = cfg.scope();
    let hint = super::super::recovery_hint;
    assert!(hint(&scope, &locator, ORIGINAL).is_some());
    assert!(hint(&scope, &locator.replace(SUB, TENANT), ORIGINAL).is_none());
    assert!(hint(&scope, &locator.replace("eastus", "westus"), ORIGINAL).is_none());
    assert!(hint(&scope, &format!("{locator}?access=value"), ORIGINAL).is_none());
    assert!(hint(&scope, &locator, "2026-12-16T00:00:00").is_none());
    assert!(sql::backup_name(BACKUP));
    assert!(sql::backup_name(OLDER_BACKUP));
    assert!(!sql::backup_name(&BACKUP.replace(";Hot", ";Archive")));
}
