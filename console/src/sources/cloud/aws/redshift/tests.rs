use super::*;
use crate::testdir::TempDir;
use serde_json::json;
use std::cell::{Cell, RefCell};

const ACCOUNT: &str = "111122223333";
const SOURCE: &str = "sales-west";
const NS: &str = "18d8953e-1111-4260-947b-de30ce111111";
const SNAP: &str = "39122a63-2222-4550-9acf-ba389a222222";
const CAPTURED: &str = "2026-12-15T08:00:00.808000+00:00";
const CREATED: &str = "2025-03-01T10:00:00.333000+00:00";

fn identity(serverless: bool) -> String {
    if serverless {
        format!("arn:aws:redshift-serverless:us-east-1:{ACCOUNT}:namespace/{NS}")
    } else {
        format!("arn:aws:redshift:us-east-1:{ACCOUNT}:namespace:{NS}")
    }
}

fn spec(serverless: bool) -> Value {
    let kind = if serverless {
        "redshift_serverless"
    } else {
        "redshift"
    };
    json!({"provider":"aws","account":ACCOUNT,"region":"us-east-1","auth_home":"/home/cloud-test","profile":"sales",
        "targets":[{"kind":kind,"name":SOURCE,"identity":identity(serverless),"retention_days":30}]})
}

struct Fixture {
    dir: TempDir,
    serverless: bool,
    row: RefCell<Option<Value>>,
    tags: RefCell<Vec<Value>>,
    submits: Cell<u32>,
    current: Cell<i64>,
    replaced: Cell<bool>,
    hidden: Cell<bool>,
    lose_reply: Cell<bool>,
    duplicate: Cell<bool>,
    lookup_failed: Cell<bool>,
}

impl Fixture {
    fn new(serverless: bool) -> Self {
        Self {
            dir: TempDir::new("redshift"),
            serverless,
            row: RefCell::default(),
            tags: RefCell::default(),
            submits: Cell::new(0),
            current: Cell::new(crate::timefmt::provider_time(CAPTURED).unwrap() + 30),
            replaced: Cell::new(false),
            hidden: Cell::new(false),
            lose_reply: Cell::new(false),
            duplicate: Cell::new(false),
            lookup_failed: Cell::new(false),
        }
    }

    fn source(&self) -> (Config, Object) {
        let config: Config = serde_json::from_value(spec(self.serverless)).unwrap();
        let object = config.scan_with(self).unwrap().objects.remove(0);
        assert_eq!(object.kind, "database");
        assert!(config.restore_label(&object).is_none());
        (config, object)
    }

    fn snapshot(&self, name: &str) -> Value {
        if self.serverless {
            json!({"namespaceArn":identity(true),"namespaceName":SOURCE, "ownerAccount":ACCOUNT,
                 "snapshotArn":format!("arn:aws:redshift-serverless:us-east-1:{ACCOUNT}:snapshot/{SNAP}"),
                 "snapshotName":name,"snapshotCreateTime":CAPTURED,"snapshotRetentionPeriod":30,"status":"AVAILABLE"})
        } else {
            json!({"ClusterIdentifier":SOURCE,"ClusterCreateTime":CREATED,"OwnerAccount":ACCOUNT,
                  "SnapshotArn":format!("arn:aws:redshift:us-east-1:{ACCOUNT}:snapshot:{SOURCE}/{name}"),
                  "SnapshotIdentifier":name,"SnapshotType":"manual", "Status":"available",
                  "SnapshotCreateTime":CAPTURED,"ManualSnapshotRetentionPeriod":30,"Encrypted":true,
                  "Tags":[{"Key":POINT_TAG,"Value":name},{"Key":"AirgapNamespace","Value":NS}]})
        }
    }
}

impl Runner for Fixture {
    fn state_dir(&self) -> &Path {
        &self.dir
    }
    fn now(&self) -> i64 {
        self.current.get()
    }
    fn pause(&self) {}
    fn run(&self, program: &'static str, home: &str, args: &[&str]) -> Res<Value> {
        assert_eq!((program, home), ("aws", "/home/cloud-test"));
        assert_eq!(&args[..4], ["--profile", "sales", "--region", "us-east-1"]);
        let cmd = &args[11..];
        let source = if self.replaced.get() {
            identity(self.serverless).replace(NS, SNAP)
        } else {
            identity(self.serverless)
        };
        match cmd {
            ["sts", "get-caller-identity"] => {
                Ok(json!({"Account":ACCOUNT,"Arn":format!("arn:aws:iam::{ACCOUNT}:role/client")}))
            }
            [
                "redshift",
                "describe-clusters",
                "--cluster-identifier",
                SOURCE,
            ] if !self.serverless => Ok(json!({"Clusters":[{
                "ClusterIdentifier":SOURCE,"ClusterNamespaceArn":source,"ClusterCreateTime":CREATED,
                "Encrypted":true,"ClusterStatus":"available"}]})),
            [
                "redshift-serverless",
                "get-namespace",
                "--namespace-name",
                SOURCE,
            ] if self.serverless => Ok(json!({"namespace":{
                "namespaceArn":source,"namespaceId":NS,"namespaceName":SOURCE,"status":"AVAILABLE"}})),
            ["redshift-serverless", "list-snapshots", "--query", filter]
            | [
                "redshift",
                "describe-cluster-snapshots",
                "--snapshot-type",
                "manual",
                "--query",
                filter,
            ] => {
                if self.lookup_failed.get() {
                    return Err("read denied".into());
                }
                let Some(row) = self.row.borrow().clone().filter(|_| !self.hidden.get()) else {
                    return Ok(json!([]));
                };
                let field = if self.serverless {
                    "snapshotName"
                } else {
                    "SnapshotIdentifier"
                };
                let list = if self.serverless {
                    "snapshots"
                } else {
                    "Snapshots"
                };
                assert_eq!(
                    **filter,
                    format!("{list}[?{field}=='{}']", row[field].as_str().unwrap())
                );
                Ok(if self.duplicate.get() {
                    json!([row, row])
                } else {
                    json!([row])
                })
            }
            [
                "redshift-serverless",
                "list-tags-for-resource",
                "--resource-arn",
                arn,
            ] if self.serverless => {
                assert_eq!(self.row.borrow().as_ref().unwrap()["snapshotArn"], *arn);
                Ok(json!({"tags":self.tags.borrow().clone()}))
            }
            [
                "redshift-serverless",
                "create-snapshot",
                "--namespace-name",
                SOURCE,
                "--snapshot-name",
                name,
                "--retention-period",
                "30",
                "--tags",
                point,
                namespace,
            ]
            | [
                "redshift",
                "create-cluster-snapshot",
                "--cluster-identifier",
                SOURCE,
                "--snapshot-identifier",
                name,
                "--manual-snapshot-retention-period",
                "30",
                "--tags",
                point,
                namespace,
            ] => {
                let (k, v) = if self.serverless {
                    ("key", "value")
                } else {
                    ("Key", "Value")
                };
                assert_eq!(*point, format!("{k}=AirgapPoint,{v}={name}"));
                assert_eq!(*namespace, format!("{k}=AirgapNamespace,{v}={NS}"));
                self.submits.set(self.submits.get() + 1);
                *self.tags.borrow_mut() = vec![
                    json!({"key":POINT_TAG,"value":name}),
                    json!({"key":"AirgapNamespace","value":NS}),
                ];
                *self.row.borrow_mut() = Some(self.snapshot(name));
                if self.lose_reply.get() {
                    return Err("timeout".into());
                }
                Ok(json!({}))
            }
            _ => panic!("unexpected fixture request {cmd:?}"),
        }
    }
}

#[test]
fn snapshots_reconcile_one_submission_and_give_safe_restore_details() {
    for serverless in [false, true] {
        let cli = Fixture::new(serverless);
        let (config, object) = cli.source();
        cli.lose_reply.set(true);
        cli.hidden.set(true);
        for _ in 0..2 {
            assert!(config.backup_with(&cli, &object, "request-1").is_err());
        }
        cli.hidden.set(false);
        let receipt = config.backup_with(&cli, &object, "request-1").unwrap();
        assert_eq!(cli.submits.get(), 1);
        assert_eq!(receipt["points"][0]["captured_at"], CAPTURED);
        let hint = crate::sources::cloud::recovery_hint(&receipt).unwrap();
        assert!(
            matches!(hint,RecoveryHint::Redshift{serverless:s,snapshot,region} if s==serverless && snapshot==receipt["name"] && region=="us-east-1")
        );
        assert!(
            config
                .restore_with(&cli, &object, &receipt, "do-not-overwrite")
                .is_err()
        );
        cli.replaced.set(true);
        config.verify_with(&cli, &object, &receipt).unwrap();
        assert!(config.backup_with(&cli, &object, "request-2").is_err());
        assert_eq!(cli.submits.get(), 1);
        cli.current.set(cli.now() + 30 * 86400);
        assert!(config.verify_with(&cli, &object, &receipt).is_err());
    }
}

#[test]
fn foreign_or_ambiguous_snapshots_and_changed_metadata_do_not_verify() {
    for serverless in [false, true] {
        let cli = Fixture::new(serverless);
        let (config, object) = cli.source();
        let receipt = config.backup_with(&cli, &object, "run-1").unwrap();
        cli.duplicate.set(true);
        assert!(config.verify_with(&cli, &object, &receipt).is_err());
        cli.duplicate.set(false);
        let valid = cli.row.borrow().clone().unwrap();
        let mutations = if serverless {
            vec![
                ("status", json!("FAILED")),
                ("ownerAccount", json!("000000000000")),
                ("namespaceArn", json!(identity(false))),
                ("snapshotArn", json!("bad")),
                ("snapshotRetentionPeriod", json!(1)),
            ]
        } else {
            vec![
                ("Status", json!("creating")),
                ("OwnerAccount", json!("000000000000")),
                ("Encrypted", json!(false)),
                ("ClusterCreateTime", json!(CAPTURED)),
                ("Tags", json!([])),
                ("ManualSnapshotRetentionPeriod", json!(31)),
            ]
        };
        for (key, value) in mutations {
            let mut invalid = valid.clone();
            invalid[key] = value;
            cli.row.replace(Some(invalid));
            assert!(
                config.verify_with(&cli, &object, &receipt).is_err(),
                "{key}"
            );
        }
        cli.row.replace(Some(valid.clone()));
        if serverless {
            cli.tags.borrow_mut().clear();
            assert!(config.verify_with(&cli, &object, &receipt).is_err());
        }
        let other = Fixture::new(serverless);
        other.row.replace(Some(valid));
        assert!(config.backup_with(&other, &object, "run-1").is_err());
        assert_eq!(other.submits.get(), 0);
    }
}

#[test]
fn redshift_requires_read_access_pinned_namespace_and_explicit_retention() {
    for serverless in [false, true] {
        let cli = Fixture::new(serverless);
        let (config, object) = cli.source();
        cli.lookup_failed.set(true);
        assert!(config.backup_with(&cli, &object, "run-1").is_err());
        assert_eq!(cli.submits.get(), 0);
        for (key, value) in [
            (
                "identity",
                json!(identity(serverless).replace(ACCOUNT, "111111111111")),
            ),
            ("retention_days", json!(0)),
            ("retention_days", json!(3654)),
            ("retention_days", Value::Null),
            ("name", json!("--option")),
        ] {
            let mut spec = spec(serverless);
            spec["targets"][0][key] = value;
            assert!(
                serde_json::from_value::<Config>(spec)
                    .unwrap()
                    .check()
                    .is_err()
            );
        }
    }
}
