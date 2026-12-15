use super::*;
use serde_json::json;
use std::cell::{Cell, RefCell};

struct Fake<F>(F);

impl<F: Fn(&str, &[&str]) -> Res<Value>> Runner for Fake<F> {
    fn run(&self, program: &'static str, home: &str, args: &[&str]) -> Res<Value> {
        assert_eq!(home, "/home/cloud-test");
        (self.0)(program, args)
    }

    fn pause(&self) {}
}

// Give the exact provider arguments and fixture response to a real executable
// through the same timeout, scrubbing, exit status and JSON path as production.
struct CliFixture<F> {
    home: crate::testdir::TempDir,
    respond: F,
}

impl<F> CliFixture<F> {
    fn new(program: &str, respond: F) -> Self {
        let home = crate::testdir::TempDir::new("cloud-cli");
        crate::testdir::stub(
            &home.join(program),
            r#"#!/bin/sh
set -eu
test "${0%/*}" = "$HOME"
test "$AZURE_CONFIG_DIR" = "$HOME/.azure"
test "$AWS_IGNORE_CONFIGURED_ENDPOINT_URLS" = true
case "${0##*/}" in
    aws) test "$1" = --profile; test "$2" = airgap ;;
    az) test "$AZURE_CORE_COLLECT_TELEMETRY" = no ;;
    *) exit 30 ;;
esac
cat "$HOME/reply"
exit "$(cat "$HOME/status")"
"#,
        );
        Self { home, respond }
    }
}

impl<F: Fn(&str, &[&str]) -> Res<Value>> Runner for CliFixture<F> {
    fn run(&self, program: &'static str, home: &str, args: &[&str]) -> Res<Value> {
        assert_eq!(home, "/home/cloud-test");
        let (reply, status) = match (self.respond)(program, args) {
            Ok(value) => (value.to_string(), "0"),
            Err(_) => (String::new(), "1"),
        };
        std::fs::write(self.home.join("reply"), reply).unwrap();
        std::fs::write(self.home.join("status"), status).unwrap();
        Process::invoke(
            self.home.join(program).to_str().unwrap(),
            self.home.to_str().unwrap(),
            args,
        )
    }

    fn pause(&self) {}
}

fn argument<'a>(args: &[&'a str], key: &str) -> &'a str {
    args.windows(2).find(|pair| pair[0] == key).unwrap()[1]
}

fn config(value: Value) -> Config {
    let config: Config = serde_json::from_value(value.clone()).unwrap();
    config.check().unwrap();
    let round_trip: Config =
        serde_json::from_value(serde_json::to_value(&config).unwrap()).unwrap();
    assert_eq!(config.scope(), round_trip.scope());
    config
}

const NOW: &str = "2026-12-15T19:20:21.123Z";
const DB_ID: &str = "db-ABCDEFGHIJKLMNOPQRSTUVWXYZ";
const ACCOUNT: &str = "111122223333";
const KMS: &str = "arn:aws:kms:us-west-2:111122223333:key/00000000-0000-0000-0000-000000000001";

fn aws_config(kind: &str) -> Config {
    config(json!({
        "provider": "aws", "auth_home": "/home/cloud-test", "profile": "airgap",
        "account": ACCOUNT, "region": "us-east-1",
        "targets": [{"kind": kind, "name": "prod-db", "identity": DB_ID}],
        "sql_copy": { "region": "us-west-2", "kms_key_arn": KMS },
        "rds_restore": {
            "us-east-1": {"subnet_group": "recovery-east", "security_group": "sg-abcdef12", "prefix": "test"},
            "us-west-2": {"subnet_group": "recovery-west", "security_group": "sg-abcdef13", "prefix": "test"}
        }
    }))
}

#[test]
fn rds_sql_copy_oracle_19c_and_each_postgres_major_have_verified_receipts() {
    let cases = [
        ("rds_sql_server", "sqlserver-ee", "15.00"),
        ("rds_oracle_19c", "oracle-se2", "19.0.0.0.ru-2026-01"),
        ("rds_oracle_19c", "oracle-ee-cdb", "19.0.0.0.ru-2026-07"),
    ];
    for (kind, engine, version) in cases {
        exercise_rds(kind, engine, version);
    }
    for major in 12..=18 {
        exercise_rds("rds_postgres", "postgres", &format!("{major}.2"));
    }
}

fn exercise_rds(kind: &str, engine: &str, version: &str) {
    let sql = kind == "rds_sql_server";
    let cfg = if sql {
        let mut input = serde_json::to_value(aws_config(kind)).unwrap();
        input["sql_copy"]["option_group"] = json!("recovery-sql-tde");
        config(input)
    } else {
        aws_config(kind)
    };
    let snapshots = RefCell::new(std::collections::BTreeMap::<(String, String), Value>::new());
    let starts = RefCell::new(Vec::<String>::new());
    let restored = RefCell::new(None::<Value>);
    let deleted = Cell::new(false);
    let key_enabled = Cell::new(true);
    let fake = CliFixture::new("aws", |program: &str, args: &[&str]| {
        assert_eq!(program, "aws");
        assert_eq!(argument(args, "--profile"), "airgap");
        assert!(args.contains(&"--no-cli-pager"));
        let region = argument(args, "--region");
        let command = &args[11..13];
        let arn = |ty: &str, name: &str| format!("arn:aws:rds:{region}:{ACCOUNT}:{ty}:{name}");
        match command {
            ["sts", "get-caller-identity"] => Ok(
                json!({"Account": ACCOUNT, "Arn": format!("arn:aws:iam::{ACCOUNT}:role/Airgap")}),
            ),
            ["kms", "describe-key"] => {
                assert_eq!(region, "us-west-2");
                assert_eq!(argument(args, "--key-id"), KMS);
                Ok(json!({"KeyMetadata": {
                    "Arn": KMS, "Enabled":key_enabled.get(), "KeyManager":"CUSTOMER",
                    "KeySpec":"SYMMETRIC_DEFAULT", "KeyUsage":"ENCRYPT_DECRYPT",
                    "KeyState":if key_enabled.get() {"Enabled"} else {"Disabled"}
                }}))
            }
            ["rds", "describe-db-instances"] => {
                let id = argument(args, "--filters").split_once("Values=").unwrap().1;
                let rows = if id == "prod-db" && !deleted.get() {
                    vec![
                        json!({"DBInstanceArn": arn("db",id), "DbiResourceId": DB_ID,
                        "Engine": engine, "EngineVersion": version, "DBInstanceStatus": "available",
                        "DBSubnetGroup": {"VpcId":"vpc-1234abc1"}}),
                    ]
                } else if id == "test-db" {
                    restored.borrow().iter().cloned().collect()
                } else {
                    Vec::new()
                };
                Ok(json!({"DBInstances": rows}))
            }
            ["rds", "describe-db-snapshots"] => {
                let name = argument(args, "--filters").split_once("Values=").unwrap().1;
                let mut points = snapshots.borrow_mut();
                let rows = points
                    .get_mut(&(region.into(), name.into()))
                    .map(|old| {
                        let prior = old.clone();
                        old["Status"] = json!("available");
                        prior
                    })
                    .into_iter()
                    .collect::<Vec<_>>();
                Ok(json!({"DBSnapshots":rows}))
            }
            ["rds", "create-db-snapshot"] | ["rds", "copy-db-snapshot"] => {
                let copy = command[1] == "copy-db-snapshot";
                starts.borrow_mut().push(command[1].into());
                let flag = if copy {
                    "--target-db-snapshot-identifier"
                } else {
                    "--db-snapshot-identifier"
                };
                let name = argument(args, flag);
                if copy {
                    assert_eq!(region, "us-west-2");
                    assert_eq!(argument(args, "--source-region"), "us-east-1");
                    assert_eq!(argument(args, "--kms-key-id"), KMS);
                    assert_eq!(argument(args, "--option-group-name"), "recovery-sql-tde");
                    assert_eq!(
                        argument(args, "--source-db-snapshot-identifier"),
                        format!("arn:aws:rds:us-east-1:{ACCOUNT}:snapshot:{name}")
                    );
                } else {
                    assert_eq!(argument(args, "--db-instance-identifier"), "prod-db");
                }
                let row = json!({"DBSnapshotArn": arn("snapshot",name), "Engine":engine, "EngineVersion":version,
                    "DbiResourceId":DB_ID, "DBInstanceIdentifier":"prod-db", "Status":"creating",
                    "SnapshotCreateTime":NOW,"OriginalSnapshotCreateTime":NOW,
                    "SourceDBSnapshotIdentifier":format!("arn:aws:rds:us-east-1:{ACCOUNT}:snapshot:{name}"),
                    "KmsKeyId":KMS,"Encrypted":true,"VpcId":"vpc-1234abc1",
                    "OptionGroupName":if copy {"recovery-sql-tde"} else {"source-tde"},
                    "TagList":[{"Key":"AirgapPoint","Value":name}]});
                assert!(
                    snapshots
                        .borrow_mut()
                        .insert((region.into(), name.into()), row)
                        .is_none()
                );
                Err("Fixture lost the snapshot submission response".into())
            }
            ["rds", "describe-db-subnet-groups"] => Ok(json!({"DBSubnetGroups": [{
                "DBSubnetGroupName":argument(args,"--db-subnet-group-name"), "VpcId":"vpc-1234abc2",
                "SubnetGroupStatus":"Complete"}]})),
            ["ec2", "describe-security-groups"] => Ok(json!({"SecurityGroups": [{
                "GroupId":argument(args,"--group-ids"), "OwnerId":ACCOUNT, "VpcId":"vpc-1234abc2"}]})),
            ["rds", "restore-db-instance-from-db-snapshot"] => {
                assert_eq!(region, if sql { "us-west-2" } else { "us-east-1" });
                assert!(args.contains(&"--no-publicly-accessible"));
                assert_eq!(argument(args, "--db-instance-identifier"), "test-db");
                let group = argument(args, "--db-subnet-group-name");
                let security_group = argument(args, "--vpc-security-group-ids");
                let marker = argument(args, "--tags").split_once("Value=").unwrap().1;
                restored.replace(Some(
                    json!({"DBInstanceArn":arn("db","test-db"),"DBInstanceStatus":"available",
                    "Engine":engine,"EngineVersion":version,"PubliclyAccessible":false,
                    "DBSubnetGroup":{"DBSubnetGroupName":group,"VpcId":"vpc-1234abc2"},
                    "VpcSecurityGroups":[{"VpcSecurityGroupId":security_group}],
                    "TagList":[{"Key":"AirgapRestore","Value":marker}]}),
                ));
                starts.borrow_mut().push("restore".into());
                Err("Fixture lost the restore submission response".into())
            }
            _ => panic!("Unexpected fake AWS command: {args:?}"),
        }
    });
    let scan = cfg.scan_with(&fake).unwrap();
    assert_eq!(scan.instance.as_deref(), Some(cfg.scope().as_str()));
    let obj = &scan.objects[0];
    assert_eq!(obj.kind, "database");
    assert!(cfg.restore_label(obj).is_some());
    if sql {
        let error = aws_config(kind)
            .backup_with(&fake, obj, "run-1")
            .unwrap_err();
        assert!(error.contains("destination option group"));
        assert_eq!(starts.borrow().as_slice(), ["create-db-snapshot"]);
    }
    let receipt = cfg.backup_with(&fake, obj, "run-1").unwrap();
    assert_eq!(receipt["storage"], "provider_hosted");
    assert_eq!(receipt["scope"], cfg.scope());
    assert_eq!(receipt["source_identity"], DB_ID);
    assert_eq!(receipt, cfg.backup_with(&fake, obj, "run-1").unwrap());
    assert_eq!(starts.borrow().len(), if sql { 2 } else { 1 });
    assert!(
        cfg.backup_with(
            &fake,
            obj,
            "--
unsafe"
        )
        .is_err()
    );
    let mut forged = receipt.clone();
    forged["points"][0]["captured_at"] = json!("2026-01-01T00:00:00Z");
    assert!(cfg.verify_with(&fake, obj, &forged).is_err());
    deleted.set(true);
    cfg.verify_with(&fake, obj, &receipt).unwrap();
    let name = receipt["name"].as_str().unwrap().to_owned();
    if sql {
        let original = ("us-east-1".into(), name.clone());
        let copied = ("us-west-2".into(), name);
        key_enabled.set(false);
        assert!(cfg.verify_with(&fake, obj, &receipt).is_err());
        assert!(cfg.restore_with(&fake, obj, &receipt, "test-db").is_err());
        key_enabled.set(true);
        snapshots.borrow_mut().get_mut(&copied).unwrap()["DbiResourceId"] =
            json!("db-BCDEFGHIJKLMNOPQRSTUVWXYZA");
        assert!(cfg.verify_with(&fake, obj, &receipt).is_err());
        snapshots.borrow_mut().get_mut(&copied).unwrap()["DbiResourceId"] = Value::Null;
        cfg.verify_with(&fake, obj, &receipt).unwrap();
        snapshots.borrow_mut().remove(&original).unwrap();
        assert!(cfg.verify_with(&fake, obj, &receipt).is_err());
        snapshots.borrow_mut().get_mut(&copied).unwrap()["DbiResourceId"] = json!(DB_ID);
        cfg.verify_with(&fake, obj, &receipt).unwrap();
    }
    assert!(cfg.restore_with(&fake, obj, &receipt, "prod-db").is_err());
    let restored_id = cfg.restore_with(&fake, obj, &receipt, "test-db").unwrap();
    assert!(restored_id.ends_with(":db:test-db"));
    assert_eq!(
        restored_id,
        cfg.restore_with(&fake, obj, &receipt, "test-db").unwrap()
    );
    let mut restored = restored.borrow_mut();
    let row = restored.as_mut().unwrap();
    row["EngineVersion"] = json!("99.0");
    drop(restored);
    assert!(cfg.restore_with(&fake, obj, &receipt, "test-db").is_err());
    assert_eq!(
        starts.borrow().iter().filter(|op| *op == "restore").count(),
        1
    );
}

#[test]
fn unavailable_or_replaced_member_does_not_block_healthy_cloud_workloads() {
    let mut input = serde_json::to_value(aws_config("rds_postgres")).unwrap();
    let other = "db-BCDEFGHIJKLMNOPQRSTUVWXYZA";
    input["targets"]
        .as_array_mut()
        .unwrap()
        .push(json!({"kind":"rds_postgres", "name":"missing", "identity":other}));
    let cfg = config(input);
    let online = Cell::new(true);
    let fake = Fake(|_: &str, args: &[&str]| -> Res<Value> {
        match &args[11..13] {
            ["sts", "get-caller-identity"] => {
                Ok(json!({"Account":ACCOUNT,"Arn":format!("arn:aws:iam::{ACCOUNT}:role/Airgap")}))
            }
            ["rds", "describe-db-instances"] => {
                let id = argument(args, "--filters").split_once("Values=").unwrap().1;
                if !online.get() {
                    return Err("provider offline".into());
                }
                Ok(json!({"DBInstances":[{
                    "DBInstanceArn":format!("arn:aws:rds:us-east-1:{ACCOUNT}:db:{id}"),
                    "DbiResourceId":DB_ID,"Engine":"postgres","EngineVersion":"18.1",
                    "DBInstanceStatus":"available"
                }]}))
            }
            _ => panic!("unexpected provider mutation"),
        }
    });
    let scan = cfg.scan_with(&fake).unwrap();
    assert_eq!(scan.objects.len(), 2);
    let [ok, missing] = scan.objects.as_slice() else {
        unreachable!()
    };
    assert_eq!(ok.state.as_deref(), Some("available"));
    assert_eq!(missing.state.as_deref(), Some("unavailable"));
    assert_eq!(missing.identity.as_deref(), Some(other));
    assert!(cfg.backup_with(&fake, missing, "job-2").is_err());
    online.set(false);
    assert!(cfg.scan_with(&fake).is_err());
}

#[test]
fn account_mismatch_and_untrusted_configuration_fail_closed() {
    let cfg = aws_config("rds_postgres");
    let fake = Fake(|_: &str, args: &[&str]| -> Res<Value> {
        assert_eq!(&args[11..13], &["sts", "get-caller-identity"]);
        Ok(json!({"Account": "333333333333", "Arn":"arn:aws:iam::333333333333:user/other"}))
    });
    assert!(cfg.scan_with(&fake).is_err());
    let mut bad = serde_json::to_value(&cfg).unwrap();
    bad["args"] = json!(["--endpoint-url", "https://untrusted"]);
    assert!(serde_json::from_value::<Config>(bad).is_err());
    let mut bad = serde_json::to_value(&cfg).unwrap();
    bad["auth_home"] = json!("/home/../root");
    assert!(
        serde_json::from_value::<Config>(bad)
            .unwrap()
            .check()
            .is_err()
    );
    let mut bad = serde_json::to_value(&cfg).unwrap();
    bad["sql_copy"]["region"] = json!("us-east-1");
    assert!(
        serde_json::from_value::<Config>(bad)
            .unwrap()
            .check()
            .is_err()
    );
}

#[test]
fn a_provider_lookup_error_never_falls_through_to_create() {
    let fake = Fake(|_: &str, _: &[&str]| -> Res<Value> { unreachable!() });
    let create = || -> Res<Value> { panic!("Unexpected cloud mutation") };
    assert!(ensure(&fake, || Err("Denied".into()), create, |_| Ok(true)).is_err());
    assert!(
        ensure(
            &fake,
            || Ok(Some(json!({}))),
            create,
            |_| Err("Foreign".into())
        )
        .is_err()
    );
    let called = Cell::new(false);
    let read = || Ok(called.get().then(|| json!({"status":"ready"})));
    let create = || {
        called.set(true);
        Err("Connection ended after submission".into())
    };
    assert_eq!(
        ensure(&fake, read, create, |value| Ok(value["status"] == "ready")).unwrap(),
        json!({"status":"ready"})
    );
}

const SUB: &str = "00000000-0000-0000-0000-000000000012";
const TENANT: &str = "00000000-0000-0000-0000-000000000013";
const VM_ID: &str = "00000000-0000-0000-0000-000000000014";

fn arm(group: &str, resource: &str, name: &str) -> String {
    format!("/subscriptions/{SUB}/resourceGroups/{group}/providers/{resource}/{name}")
}

fn azure_account() -> Value {
    json!({"id":SUB,"tenantId":TENANT,"state":"Enabled","environmentName":"AzureCloud"})
}

#[test]
fn azure_postgres_uses_a_named_backup_completion_time_and_private_subnet() {
    let subnet = arm(
        "isolated",
        "Microsoft.Network/virtualNetworks",
        "recovery/subnets/db",
    );
    let dns = arm(
        "isolated",
        "Microsoft.Network/privateDnsZones",
        "recovery.postgres.database.azure.com",
    );
    let source_subnet = arm(
        "prod",
        "Microsoft.Network/virtualNetworks",
        "production/subnets/db",
    );
    let cfg = config(json!({
        "provider":"azure","auth_home":"/home/cloud-test","tenant":TENANT,"subscription":SUB,
        "region":"eastus",
        "targets":[{"kind":"postgres","resource_group":"prod","name":"prod-db","identity":NOW}],
        "postgres_restore":{"resource_group":"isolated","subnet_id":subnet,"private_dns_zone_id":dns,"prefix":"test"}
    }));
    let kind = "Microsoft.DBforPostgreSQL/flexibleServers";
    let source = arm("prod", kind, "prod-db");
    let recovery = arm("isolated", kind, "test-db");
    let points = RefCell::new(Vec::<Value>::new());
    let restored = RefCell::new(None::<Value>);
    let writes = Cell::new(0);
    let same_vnet = Cell::new(false);
    let delegated = Cell::new(true);
    let source_replaced = Cell::new(false);
    let paging = Cell::new("valid");
    let backup_list = format!("{source}/backups");
    let next = format!(
        "https://management.azure.com{backup_list}?api-version=2025-08-01&%24skiptoken=page%2B2"
    );
    let vnet = subnet.rsplitn(3, '/').nth(2).unwrap();
    let fake = CliFixture::new("az", |program: &str, args: &[&str]| {
        assert_eq!(program, "az");
        assert_eq!(argument(args, "--subscription"), SUB);
        match &args[..2] {
            ["account", "show"] => Ok(azure_account()),
            ["resource", "list"] => {
                assert_eq!(argument(args, "--name"), "test-db");
                Ok(if restored.borrow().is_some() {
                    json!([{"id":recovery}])
                } else {
                    json!([])
                })
            }
            ["rest", "--method"] => {
                let method = args[2];
                let url = argument(args, "--url");
                let id = url
                    .strip_prefix("https://management.azure.com")
                    .unwrap()
                    .split_once('?')
                    .unwrap()
                    .0;
                if method == "get" && id == source {
                    return Ok(
                        json!({"id":source,"location":"eastus","systemData":{"createdAt":
                              if source_replaced.get() {"2026-12-13T00:00:00Z"} else {NOW}},
                        "properties":{"state":"Ready","network":{"publicNetworkAccess":"Disabled",
                            "delegatedSubnetResourceId":if same_vnet.get() {&subnet} else {&source_subnet}}}}),
                    );
                }
                if method == "get" && id == backup_list {
                    let mut rows = points.borrow_mut();
                    if url != next {
                        let continuation = match paging.get() {
                            "wrong_host" => next.replace(
                                "management.azure.com",
                                "management.azure.com.example.invalid",
                            ),
                            "wrong_source" => next.replace("/prod-db/", "/other-db/"),
                            _ => next.clone(),
                        };
                        return Ok(json!({"value": if paging.get() == "duplicate" {
                            rows.clone()
                        } else { Vec::new() }, "nextLink": continuation}));
                    }
                    let mut previous = json!({"value": *rows});
                    if paging.get() == "cycle" {
                        previous["nextLink"] = json!(next);
                    }
                    for row in rows.iter_mut() {
                        row["properties"]["completedTime"] = json!(NOW);
                    }
                    return Ok(previous);
                }
                if method == "get" && id == vnet {
                    return Ok(json!({"id":vnet,"location":"eastus"}));
                }
                if method == "get" && id == subnet {
                    return Ok(json!({"id":subnet,"properties":{
                        "provisioningState":"Succeeded",
                        "delegations":if delegated.get() {
                            vec![json!({"properties":{"serviceName":kind}})]
                        } else { Vec::new() }}}));
                }
                if method == "get" && id == recovery {
                    return Ok(restored.borrow().clone().unwrap());
                }
                assert_eq!(method, "put");
                assert_eq!(argument(args, "--headers"), "If-None-Match=*");
                writes.set(writes.get() + 1);
                if let Some(name) = id.strip_prefix(&format!("{source}/backups/")) {
                    assert!(name.starts_with("airgap-"));
                    assert!(!args.contains(&"--body"));
                    assert!(points.borrow().is_empty());
                    points.borrow_mut().push(json!({"name":name,"id":id,"properties":{
                        "backupType":"Customer On-Demand","source":"Customer Initiated","completedTime":null}}));
                } else {
                    assert_eq!(id, recovery);
                    let mut body: Value = serde_json::from_str(argument(args, "--body")).unwrap();
                    assert_eq!(body["properties"]["createMode"], "PointInTimeRestore");
                    assert_eq!(body["properties"]["pointInTimeUTC"], NOW);
                    assert_eq!(body["properties"]["sourceServerResourceId"], source);
                    assert_eq!(
                        body["properties"]["network"]["publicNetworkAccess"],
                        "Disabled"
                    );
                    assert_eq!(
                        body["properties"]["network"]["delegatedSubnetResourceId"],
                        subnet
                    );
                    assert!(body["tags"]["airgap-restore"].as_str().is_some());
                    body["id"] = json!(recovery);
                    body["properties"]["state"] = json!("Ready");
                    restored.replace(Some(body));
                }
                Err("Fixture lost the ARM submission response".into())
            }
            _ => panic!("Unexpected fake Azure command: {args:?}"),
        }
    });
    let object = &cfg.scan_with(&fake).unwrap().objects[0];
    assert_eq!(object.kind, "database");
    let receipt = cfg.backup_with(&fake, object, "run-azure-pg").unwrap();
    assert_eq!(receipt["points"][0]["captured_at"], NOW);
    assert_eq!(
        receipt,
        cfg.backup_with(&fake, object, "run-azure-pg").unwrap()
    );
    for invalid in ["wrong_host", "wrong_source", "duplicate", "cycle"] {
        paging.set(invalid);
        assert!(
            cfg.verify_with(&fake, object, &receipt).is_err(),
            "{invalid}"
        );
    }
    paging.set("valid");
    source_replaced.set(true);
    assert!(cfg.verify_with(&fake, object, &receipt).is_err());
    source_replaced.set(false);
    delegated.set(false);
    assert!(
        cfg.restore_with(&fake, object, &receipt, "test-db")
            .is_err()
    );
    assert_eq!(writes.get(), 1);
    delegated.set(true);
    same_vnet.set(true);
    assert!(
        cfg.restore_with(&fake, object, &receipt, "test-db")
            .is_err()
    );
    same_vnet.set(false);
    assert_eq!(
        cfg.restore_with(&fake, object, &receipt, "test-db")
            .unwrap(),
        recovery
    );
    assert_eq!(
        cfg.restore_with(&fake, object, &receipt, "test-db")
            .unwrap(),
        recovery
    );
    restored.borrow_mut().as_mut().unwrap()["tags"]["airgap-restore"] = json!("unrelated");
    assert!(
        cfg.restore_with(&fake, object, &receipt, "test-db")
            .is_err()
    );
    assert_eq!(writes.get(), 2);
    points.borrow_mut().clear();
    assert!(cfg.verify_with(&fake, object, &receipt).is_err());
}

#[test]
fn gcp_machine_image_verifies_disks_and_restores_without_public_access_or_service_identity() {
    let cfg = config(json!({
        "provider":"gcp","auth_home":"/home/cloud-test","configuration":"airgap","account":"operator@example.test",
        "project":"demo-project","project_number":"1122334455",
        "targets":[{"zone":"us-central1-a","name":"prod-vm","identity":"123456789"}],
        "restore":{"zone":"us-central1-b","subnet":"projects/demo-project/regions/us-central1/subnetworks/recovery","prefix":"test"}
    }));
    let link =
        |path: &str| format!("https://www.googleapis.com/compute/v1/projects/demo-project/{path}");
    let source = link("zones/us-central1-a/instances/prod-vm");
    let boot = link("zones/us-central1-a/disks/boot");
    let data = link("zones/us-central1-a/disks/data");
    let restored = RefCell::new(None::<Value>);
    let image = RefCell::new(None::<Value>);
    let removed = Cell::new(false);
    let writes = Cell::new(0);
    let wrong_network = Cell::new(false);
    let fake = Fake(|program: &str, args: &[&str]| {
        assert_eq!(program, "gcloud");
        assert_eq!(argument(args, "--project"), "demo-project");
        assert_eq!(argument(args, "--account"), "operator@example.test");
        match &args[8..] {
            ["projects", "describe", "demo-project"] => Ok(
                json!({"projectId":"demo-project","projectNumber":"1122334455","lifecycleState":"ACTIVE"}),
            ),
            ["compute", "instances", "describe", "prod-vm", ..] => {
                assert!(!removed.get());
                Ok(
                    json!({"selfLink":source,"name":"prod-vm","id":"123456789","status":"RUNNING",
                    "networkInterfaces":[{"network":link("global/networks/production")}],
                    "disks":[{"boot":true,"type":"PERSISTENT","source":boot},{"boot":false,"type":"PERSISTENT","source":data}]}),
                )
            }
            ["compute", "machine-images", "list", ..] => {
                Ok(json!(image.borrow().iter().cloned().collect::<Vec<_>>()))
            }
            ["compute", "machine-images", "describe", _, ..] => {
                let mut image = image.borrow_mut();
                let row = image.as_mut().unwrap();
                let current = row.clone();
                row["status"] = json!("READY");
                Ok(current)
            }
            ["compute", "machine-images", "create", name, ..] => {
                assert_eq!(argument(args, "--source-instance-zone"), "us-central1-a");
                writes.set(writes.get() + 1);
                image.replace(Some(json!({"selfLink":link(&format!("global/machineImages/{name}")),
                    "sourceInstance":source,"name":name,"id":"987654321","status":"CREATING",
                    "description":argument(args,"--description"),"creationTimestamp":"2026-12-15T11:12:13.000-08:00",
                    "savedDisks":[{"sourceDisk":boot},{"sourceDisk":data}]})));
                Ok(Value::Null)
            }
            ["compute", "networks", "subnets", "describe", "recovery", ..] => Ok(json!({
                "selfLink":link("regions/us-central1/subnetworks/recovery"),
                "network":link(if wrong_network.get() {"global/networks/production"} else {"global/networks/recovery"})
            })),
            ["compute", "instances", "list", ..] => {
                Ok(json!(restored.borrow().iter().cloned().collect::<Vec<_>>()))
            }
            ["compute", "instances", "describe", "test-vm", ..] => {
                Ok(restored.borrow().clone().unwrap())
            }
            ["compute", "instances", "create", "test-vm", ..] => {
                assert!(args.contains(&"--no-address"));
                assert!(args.contains(&"--no-service-account"));
                assert!(args.contains(&"--no-scopes"));
                assert_eq!(argument(args, "--zone"), "us-central1-b");
                writes.set(writes.get() + 1);
                restored.replace(Some(json!({
                    "selfLink":link("zones/us-central1-b/instances/test-vm"),"status":"RUNNING",
                    "labels":{"airgap_restore":argument(args,"--labels").strip_prefix("airgap_restore=").unwrap()},
                    "sourceMachineImage":argument(args,"--source-machine-image"),
                    "description":argument(args,"--description"),
                    "networkInterfaces":[{"subnetwork":argument(args,"--subnet")}]
                })));
                Ok(Value::Null)
            }
            _ => panic!("Unexpected fake gcloud command: {args:?}"),
        }
    });
    let obj = &cfg.scan_with(&fake).unwrap().objects[0];
    let receipt = cfg.backup_with(&fake, obj, "run-gcp").unwrap();
    assert_eq!(receipt, cfg.backup_with(&fake, obj, "run-gcp").unwrap());
    removed.set(true);
    cfg.verify_with(&fake, obj, &receipt).unwrap();
    wrong_network.set(true);
    assert!(cfg.restore_with(&fake, obj, &receipt, "test-vm").is_err());
    wrong_network.set(false);
    let restored = cfg.restore_with(&fake, obj, &receipt, "test-vm").unwrap();
    assert_eq!(restored, link("zones/us-central1-b/instances/test-vm"));
    assert_eq!(
        cfg.restore_with(&fake, obj, &receipt, "test-vm").unwrap(),
        restored
    );
    assert_eq!(writes.get(), 2);
    image.borrow_mut().as_mut().unwrap()["savedDisks"] = json!([{"sourceDisk":boot}]);
    assert!(cfg.verify_with(&fake, obj, &receipt).is_err());
}

#[test]
fn ec2_ami_restore_checks_snapshot_ownership_and_skips_public_ip() {
    const SOURCE: &str = "i-12345678";
    const IMAGE: &str = "ami-12345678";
    const SNAPSHOT: &str = "snap-12345678";
    const SUBNET: &str = "subnet-11223344";
    const GROUP: &str = "sg-12345678";
    let cfg = config(json!({
        "provider":"aws","auth_home":"/home/cloud-test","profile":"airgap","account":ACCOUNT,"region":"us-east-1",
        "targets":[{"kind":"ec2","name":SOURCE,"identity":SOURCE}],
        "ec2_restore":{"subnet":SUBNET,"security_group":GROUP,"instance_type":"t3.medium","prefix":"test"}
    }));
    let image = RefCell::new(None::<Value>);
    let restored = RefCell::new(None::<Value>);
    let own_disk = Cell::new(true);
    let writes = Cell::new(0);
    let fake = Fake(|_: &str, args: &[&str]| match &args[11..13] {
        ["sts", "get-caller-identity"] => {
            Ok(json!({"Account":ACCOUNT,"Arn":format!("arn:aws:iam::{ACCOUNT}:role/Airgap")}))
        }
        ["ec2", "describe-instances"] => {
            let filter = argument(args, "--filters");
            let results = if filter.starts_with("Name=instance-id") {
                vec![
                    json!({"InstanceId":SOURCE,"State":{"Name":"running"},"RootDeviceType":"ebs","VpcId":"vpc-12345678",
                        "BlockDeviceMappings":[{"Ebs":{"VolumeId":"vol-12345678"}}]}),
                ]
            } else {
                restored.borrow().iter().cloned().collect()
            };
            Ok(json!({"Reservations":[{"OwnerId":ACCOUNT,"Instances":results}]}))
        }
        ["ec2", "describe-images"] => {
            Ok(json!({"Images":image.borrow().iter().cloned().collect::<Vec<_>>()}))
        }
        ["ec2", "create-image"] => {
            let name = argument(args, "--name");
            assert_eq!(argument(args, "--instance-id"), SOURCE);
            assert!(
                argument(args, "--tag-specifications")
                    .contains("AirgapSourceVpc,Value=vpc-12345678")
            );
            assert!(args.contains(&"--no-reboot"));
            writes.set(writes.get() + 1);
            image.replace(Some(json!({"OwnerId":ACCOUNT,"Name":name,"Public":false,"State":"available",
                    "SourceInstanceId":SOURCE,"ImageId":IMAGE,"CreationDate":NOW,
                    "Tags":[{"Key":"AirgapPoint","Value":name},{"Key":"AirgapSourceVpc","Value":"vpc-12345678"}],
                    "BlockDeviceMappings":[{"Ebs":{"SnapshotId":SNAPSHOT}}]})));
            Ok(Value::Null)
        }
        ["ec2", "describe-snapshots"] => {
            assert_eq!(argument(args, "--snapshot-ids"), SNAPSHOT);
            Ok(
                json!({"Snapshots":[{"SnapshotId":SNAPSHOT,"OwnerId":if own_disk.get() {ACCOUNT} else {"999988887777"},
                    "State":"completed","StartTime":NOW}]}),
            )
        }
        ["ec2", "describe-subnets"] => Ok(json!({"Subnets":[{"SubnetId":SUBNET,"OwnerId":ACCOUNT,
                "VpcId":"vpc-87654321","MapPublicIpOnLaunch":false}]})),
        ["ec2", "describe-security-groups"] => {
            Ok(json!({"SecurityGroups":[{"GroupId":GROUP,"OwnerId":ACCOUNT,
                "VpcId":"vpc-87654321"}]}))
        }
        ["ec2", "run-instances"] => {
            let token = argument(args, "--client-token");
            assert_eq!(argument(args, "--image-id"), IMAGE);
            assert!(
                argument(args, "--network-interfaces").ends_with("AssociatePublicIpAddress=false")
            );
            writes.set(writes.get() + 1);
            restored.replace(Some(json!({"ImageId":IMAGE,"State":{"Name":"running"},"SubnetId":SUBNET,
                    "InstanceId":"i-87654321","SecurityGroups":[{"GroupId":GROUP}],"NetworkInterfaces":[{}],
                    "Tags":[{"Key":"Name","Value":"test-vm"},{"Key":"AirgapRestore","Value":token}]})));
            Ok(Value::Null)
        }
        _ => panic!("Unexpected fake EC2 command: {args:?}"),
    });
    let obj = &cfg.scan_with(&fake).unwrap().objects[0];
    let receipt = cfg.backup_with(&fake, obj, "run-ec2").unwrap();
    assert_eq!(receipt["points"].as_array().unwrap().len(), 2);
    own_disk.set(false);
    assert!(cfg.restore_with(&fake, obj, &receipt, "test-vm").is_err());
    assert_eq!(writes.get(), 1);
    own_disk.set(true);
    let restored = cfg.restore_with(&fake, obj, &receipt, "test-vm").unwrap();
    assert_eq!(
        restored,
        format!("arn:aws:ec2:us-east-1:{ACCOUNT}:instance/i-87654321")
    );
    assert_eq!(
        cfg.restore_with(&fake, obj, &receipt, "test-vm").unwrap(),
        restored
    );
    assert_eq!(writes.get(), 2);
}

#[test]
fn azure_vm_restores_managed_disks_at_the_original_lun() {
    let subnet = arm(
        "lab",
        "Microsoft.Network/virtualNetworks",
        "isolated/subnets/compute",
    );
    let sg = arm("lab", "Microsoft.Network/networkSecurityGroups", "isolated");
    let cfg = config(json!({
        "provider":"azure","auth_home":"/home/cloud-test","tenant":TENANT,"subscription":SUB,"region":"eastus",
        "targets":[{"kind":"vm","resource_group":"prod","name":"prod-vm","identity":VM_ID}],
        "vm_restore":{"resource_group":"lab","subnet_id":subnet,"security_group_id":sg,"prefix":"test"}
    }));
    let vm = arm("prod", "Microsoft.Compute/virtualMachines", "prod-vm");
    let snapshot_list = arm("prod", "Microsoft.Compute/snapshots", "")
        .trim_end_matches('/')
        .to_string();
    let boot = arm("prod", "Microsoft.Compute/disks", "boot");
    let data = arm("prod", "Microsoft.Compute/disks", "data");
    let source_nic = arm("prod", "Microsoft.Network/networkInterfaces", "prod-nic");
    let source_subnet = arm(
        "prod",
        "Microsoft.Network/virtualNetworks",
        "production/subnets/compute",
    );
    let states = RefCell::new(std::collections::BTreeMap::<String, Value>::new());
    let running = Cell::new(true);
    let removed = Cell::new(false);
    let writes = Cell::new(0);
    let fake = Fake(|_: &str, args: &[&str]| match &args[..2] {
        ["account", "show"] => Ok(azure_account()),
        ["resource", "list"] => {
            let id = arm(
                argument(args, "--resource-group"),
                argument(args, "--resource-type"),
                argument(args, "--name"),
            );
            Ok(if states.borrow().contains_key(&id) {
                json!([{"id":id}])
            } else {
                json!([])
            })
        }
        ["rest", "--method"] => {
            let url = argument(args, "--url");
            let id = url
                .strip_prefix("https://management.azure.com")
                .unwrap()
                .split_once('?')
                .unwrap()
                .0;
            if args[2] == "get" {
                if id == vm {
                    assert!(!removed.get());
                    return Ok(
                        json!({"id":vm,"location":"eastus","properties":{"vmId":VM_ID,"provisioningState":"Succeeded",
                            "hardwareProfile":{"vmSize":"Standard_B2s"},
                            "storageProfile":{"osDisk":{"osType":"Linux","managedDisk":{"id":boot}},
                                "dataDisks":[{"lun":3,"managedDisk":{"id":data}}]},
                            "networkProfile":{"networkInterfaces":[{"id":source_nic}]}}}),
                    );
                }
                if id == format!("{vm}/instanceView") {
                    return Ok(
                        json!({"statuses":[{"code":if running.get() {"PowerState/running"} else {"PowerState/deallocated"}}]}),
                    );
                }
                if id == source_nic {
                    return Ok(
                        json!({"properties":{"ipConfigurations":[{"properties":{"subnet":{"id":source_subnet}}}]}}),
                    );
                }
                if id == snapshot_list {
                    return Ok(
                        json!({"value":states.borrow().iter().filter(|(key,_)| key.starts_with(&format!("{snapshot_list}/")))
                            .map(|(_,value)| value.clone()).collect::<Vec<_>>()}),
                    );
                }
                return Ok(states.borrow().get(id).unwrap().clone());
            }
            assert_eq!(args[2], "put");
            assert_eq!(argument(args, "--headers"), "If-None-Match=*");
            let mut body: Value = serde_json::from_str(argument(args, "--body")).unwrap();
            body["id"] = json!(id);
            body["properties"]["provisioningState"] = json!("Succeeded");
            if id.starts_with(&format!("{snapshot_list}/")) {
                body["properties"]["uniqueId"] =
                    json!(format!("00000000-0000-0000-0000-{:012}", writes.get() + 1));
                body["properties"]["timeCreated"] = json!(NOW);
            } else if id.ends_with("virtualMachines/test-vm") {
                assert_eq!(
                    body["properties"]["storageProfile"]["dataDisks"][0]["lun"],
                    3
                );
                assert!(body["identity"].is_null());
            } else if id.ends_with("networkInterfaces/test-vm-nic") {
                assert_eq!(body["properties"]["networkSecurityGroup"]["id"], sg);
                let properties = &body["properties"]["ipConfigurations"][0]["properties"];
                assert_eq!(properties["subnet"]["id"], subnet);
                assert!(properties["publicIPAddress"].is_null());
            }
            assert!(states.borrow_mut().insert(id.into(), body).is_none());
            writes.set(writes.get() + 1);
            Ok(Value::Null)
        }
        _ => panic!("Unexpected fake Azure VM command: {args:?}"),
    });
    let obj = &cfg.scan_with(&fake).unwrap().objects[0];
    assert!(cfg.backup_with(&fake, obj, "run-azure-vm").is_err());
    assert_eq!(writes.get(), 0);
    running.set(false);
    let receipt = cfg.backup_with(&fake, obj, "run-azure-vm").unwrap();
    assert_eq!(receipt["points"].as_array().unwrap().len(), 2);
    assert_eq!(
        receipt,
        cfg.backup_with(&fake, obj, "run-azure-vm").unwrap()
    );
    removed.set(true);
    cfg.verify_with(&fake, obj, &receipt).unwrap();
    let restored = cfg.restore_with(&fake, obj, &receipt, "test-vm").unwrap();
    assert_eq!(
        restored,
        arm("lab", "Microsoft.Compute/virtualMachines", "test-vm")
    );
    assert_eq!(
        cfg.restore_with(&fake, obj, &receipt, "test-vm").unwrap(),
        restored
    );
    assert_eq!(writes.get(), 6);
    states
        .borrow_mut()
        .retain(|key, _| !key.contains("/snapshots/") || key.ends_with("-os"));
    assert!(cfg.verify_with(&fake, obj, &receipt).is_err());
}
