use super::*;
use crate::testdir::TempDir;
use std::cell::{Cell, RefCell};

const ACCOUNT: &str = "111122223333";
const REGION: &str = "us-east-1";
const VAULT: &str = "Airgap-Files";
const VAULT_ARN: &str = "arn:aws:backup:us-east-1:111122223333:backup-vault:Airgap-Files";
const ROLE: &str = "arn:aws:iam::111122223333:role/service-role/AirgapBackup";
const EFS_ID: &str = "fs-c7a0456e";
const FSX_ID: &str = "fs-abcdef01234567890";
const EFS_SOURCE: &str = "arn:aws:elasticfilesystem:us-east-1:111122223333:file-system/fs-c7a0456e";
const FSX_SOURCE: &str = "arn:aws:fsx:us-east-1:111122223333:file-system/fs-abcdef01234567890";
const EFS_POINT: &str =
    "arn:aws:backup:us-east-1:111122223333:recovery-point:A1B2C3D4-5678-90AB-CDEF-111111111111";
const FSX_POINT: &str = "arn:aws:fsx:us-east-1:111122223333:backup/backup-1a20e49137e31d9e0";
const JOB_ID: &str = "a1b2c3d4-5678-90ab-cdef-222222222222";
const AT: &str = "2026-12-15T21:37:09.243000+00:00";

struct Fixture<'a> {
    dir: &'a Path,
    kind: FileSystem,
    account: Cell<&'static str>,
    source: RefCell<Value>,
    vault: RefCell<Value>,
    associations: RefCell<Value>,
    job: RefCell<Value>,
    point: RefCell<Value>,
    submitted: RefCell<Vec<Value>>,
    request_name: RefCell<String>,
    hidden_submission: Cell<bool>,
    pending_jobs: Cell<u32>,
    point_creating: Cell<bool>,
    forbid_job: Cell<bool>,
    pause_count: Cell<u32>,
}

impl<'a> Fixture<'a> {
    fn new(dir: &'a Path, kind: FileSystem) -> Self {
        let mut source = if let Some(fsx_type) = kind.fsx_type() {
            json!({
                "FileSystemId": FSX_ID,
                "OwnerId": ACCOUNT,
                "ResourceARN": FSX_SOURCE,
                "FileSystemType": fsx_type,
                "Lifecycle": "AVAILABLE"
            })
        } else {
            json!({
                "FileSystemId": EFS_ID,
                "OwnerId": ACCOUNT,
                "FileSystemArn": EFS_SOURCE,
                "LifeCycleState": "available"
            })
        };
        if kind == FileSystem::Lustre {
            source["LustreConfiguration"] = json!({"DeploymentType": "PERSISTENT_2"});
        }
        let (resource_arn, point_arn) = match kind {
            FileSystem::Efs => (EFS_SOURCE, EFS_POINT),
            _ => (FSX_SOURCE, FSX_POINT),
        };
        let mut point = json!({
            "RecoveryPointArn": point_arn,
            "ResourceArn": resource_arn,
            "ResourceType": kind.backup_type(),
            "BackupVaultName": VAULT,
            "BackupVaultArn": VAULT_ARN,
            "CreationDate": AT,
            "Status": "COMPLETED",
            "IsEncrypted": true
        });
        if kind == FileSystem::Efs {
            point["Status"] = "AVAILABLE".into();
        }
        Self {
            dir,
            kind,
            account: Cell::new(ACCOUNT),
            source: RefCell::new(source),
            vault: RefCell::new(json!({
                "BackupVaultName": VAULT,
                "BackupVaultArn": VAULT_ARN,
                "VaultType": "BACKUP_VAULT",
                "VaultState": "AVAILABLE"
            })),
            associations: RefCell::new(json!({"Associations": []})),
            job: RefCell::new(json!({
                "AccountId": ACCOUNT,
                "BackupJobId": JOB_ID,
                "ResourceArn": resource_arn,
                "ResourceType": kind.backup_type(),
                "BackupVaultName": VAULT,
                "BackupVaultArn": VAULT_ARN,
                "IamRoleArn": ROLE,
                "State": "COMPLETED",
                "MessageCategory": "SUCCESS",
                "RecoveryPointArn": point_arn
            })),
            point: RefCell::new(point),
            submitted: RefCell::new(Vec::new()),
            request_name: RefCell::new(String::new()),
            hidden_submission: Cell::new(false),
            pending_jobs: Cell::new(0),
            point_creating: Cell::new(false),
            forbid_job: Cell::new(false),
            pause_count: Cell::new(0),
        }
    }

    fn config_value(&self) -> Value {
        let (kind, name, identity) = match self.kind {
            FileSystem::Efs => ("efs", EFS_ID, EFS_SOURCE),
            FileSystem::Windows => ("fsx_windows", FSX_ID, FSX_SOURCE),
            FileSystem::Lustre => ("fsx_lustre", FSX_ID, FSX_SOURCE),
            FileSystem::OpenZfs => ("fsx_openzfs", FSX_ID, FSX_SOURCE),
        };
        json!({
            "provider": "aws",
            "auth_home": "/var/lib/airgap/cloud/aws",
            "profile": "airgap-files",
            "account": ACCOUNT,
            "region": REGION,
            "targets": [{"kind": kind, "name": name, "identity": identity}],
            "files_backup": {"vault": VAULT, "iam_role_arn": ROLE}
        })
    }

    fn config(&self) -> Config {
        serde_json::from_value(self.config_value()).unwrap()
    }

    fn object(&self, config: &Config) -> Object {
        config.scan_with(self).unwrap().objects.pop().unwrap()
    }
}

impl Runner for Fixture<'_> {
    fn state_dir(&self) -> &Path {
        self.dir
    }

    fn pause(&self) {
        self.pause_count.set(self.pause_count.get() + 1);
    }

    fn run(&self, program: &'static str, home: &str, args: &[&str]) -> Res<Value> {
        assert_eq!(program, "aws");
        assert_eq!(home, "/var/lib/airgap/cloud/aws");
        let [
            "--profile",
            "airgap-files",
            "--region",
            REGION,
            "--output",
            "json",
            "--no-cli-pager",
            "--cli-connect-timeout",
            "10",
            "--cli-read-timeout",
            "90",
            command @ ..,
        ] = args
        else {
            panic!("Unexpected AWS connection flags: {args:?}");
        };
        match command {
            ["sts", "get-caller-identity"] => Ok(json!({
                "Account": self.account.get(),
                "Arn": format!("arn:aws:sts::{}:assumed-role/Airgap/fixture", self.account.get())
            })),
            [
                "efs",
                "describe-file-systems",
                "--file-system-id",
                EFS_ID,
                "--no-paginate",
            ]
            | [
                "fsx",
                "describe-file-systems",
                "--file-system-ids",
                FSX_ID,
                "--no-paginate",
            ] => Ok(json!({"FileSystems": [self.source.borrow().clone()]})),
            [
                "fsx",
                "describe-data-repository-associations",
                "--filters",
                "Name=file-system-id,Values=fs-abcdef01234567890",
                "--no-paginate",
            ] => {
                assert!(self.kind == FileSystem::Lustre);
                Ok(self.associations.borrow().clone())
            }
            [
                "backup",
                "describe-backup-vault",
                "--backup-vault-name=Airgap-Files",
            ] => Ok(self.vault.borrow().clone()),
            ["backup", "start-backup-job", "--cli-input-json", input] => {
                let input: Value = serde_json::from_str(input).unwrap();
                assert_eq!(input["BackupVaultName"], VAULT);
                assert_eq!(input["ResourceArn"], self.job.borrow()["ResourceArn"]);
                assert_eq!(input["IamRoleArn"], ROLE);
                let name = input["IdempotencyToken"].as_str().unwrap();
                assert!(hex(name.strip_prefix("airgap-").unwrap(), 32));
                assert_eq!(input["RecoveryPointTags"][POINT_TAG], name);
                *self.request_name.borrow_mut() = name.into();
                let mut submissions = self.submitted.borrow_mut();
                if let Some(first) = submissions.first() {
                    assert_eq!(&input, first);
                }
                submissions.push(input);
                if self.hidden_submission.replace(false) {
                    return Err("AWS CLI lost the job response".into());
                }
                if self.kind == FileSystem::Efs {
                    Ok(json!({"BackupJobId": JOB_ID, "RecoveryPointArn": EFS_POINT}))
                } else {
                    // For FSx the start response omits RecoveryPointArn.
                    Ok(json!({"BackupJobId": JOB_ID}))
                }
            }
            ["backup", "describe-backup-job", "--backup-job-id", JOB_ID] => {
                assert!(!self.forbid_job.get());
                let mut job = self.job.borrow().clone();
                let polls = self.pending_jobs.get();
                if polls > 0 {
                    self.pending_jobs.set(polls - 1);
                    job["State"] = "RUNNING".into();
                    job.as_object_mut().unwrap().remove("RecoveryPointArn");
                }
                Ok(job)
            }
            [
                "backup",
                "describe-recovery-point",
                "--backup-vault-name=Airgap-Files",
                "--recovery-point-arn",
                EFS_POINT | FSX_POINT,
            ] => {
                let mut point = self.point.borrow().clone();
                if self.point_creating.replace(false) {
                    point["Status"] = "CREATING".into();
                }
                Ok(point)
            }
            ["backup", "list-tags", "--resource-arn", EFS_POINT] => {
                Ok(json!({"Tags": {(POINT_TAG): self.request_name.borrow().as_str()}}))
            }
            [
                "fsx",
                "list-tags-for-resource",
                "--resource-arn",
                FSX_POINT,
                "--max-items",
                "50",
            ] => Ok(
                json!({"Tags": [{"Key": POINT_TAG, "Value": self.request_name.borrow().as_str()}]}),
            ),
            _ => panic!("Unexpected AWS call {command:?}"),
        }
    }
}

#[test]
fn each_supported_file_system_captures_and_checks_its_exact_point() {
    for kind in [
        FileSystem::Efs,
        FileSystem::Windows,
        FileSystem::Lustre,
        FileSystem::OpenZfs,
    ] {
        let dir = TempDir::new("aws-files");
        let cli = Fixture::new(&dir, kind);
        let config = cli.config();
        let source = cli.object(&config);
        assert_eq!(source.kind, "share");
        assert!(matches!(
            source.state.as_deref(),
            Some("available" | "AVAILABLE")
        ));
        assert!(cli.submitted.borrow().is_empty());
        assert_eq!(config.restore_label(&source), None);
        cli.pending_jobs.set(1);
        cli.point_creating.set(true);
        let receipt = config.backup_with(&cli, &source, "file-backup").unwrap();
        let arn = cli.point.borrow()["RecoveryPointArn"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            receipt["points"],
            json!([{"locator": arn, "identity": VAULT_ARN, "captured_at": AT}])
        );
        assert_eq!(cli.pause_count.get(), 2);
        assert_eq!(cli.submitted.borrow().len(), 1);
        let fresh = TempDir::new("aws-files-reader");
        let reader = Fixture::new(&fresh, kind);
        reader.forbid_job.set(true);
        *reader.request_name.borrow_mut() = receipt["name"].as_str().unwrap().into();
        reader.source.borrow_mut()["FileSystemId"] = Value::Null;
        config.verify_with(&reader, &source, &receipt).unwrap();
        assert!(reader.submitted.borrow().is_empty());
        assert!(
            config
                .restore_with(&reader, &source, &receipt, "aws-private-restore")
                .unwrap_err()
                .contains("AWS Backup console")
        );
        assert_eq!(
            crate::sources::cloud::aws::recovery_hint(
                &format!("aws:{ACCOUNT}:{REGION}"),
                &arn,
                VAULT_ARN
            ),
            Some(RecoveryHint::AwsBackup {
                account: ACCOUNT.into(),
                region: REGION.into(),
                vault: VAULT.into(),
                recovery_point_arn: arn
            })
        );
    }
}

#[test]
fn replay_reconciles_a_lost_submission_and_reuses_a_saved_job_id() {
    let dir = TempDir::new("aws-files-replay");
    let first = Fixture::new(&dir, FileSystem::OpenZfs);
    let config = first.config();
    let source = first.object(&config);
    first.hidden_submission.set(true);
    assert!(config.backup_with(&first, &source, "file-backup").is_err());
    assert_eq!(first.submitted.borrow().len(), 1);

    let second = Fixture::new(&dir, FileSystem::OpenZfs);
    let mut changed = second.config_value();
    changed["files_backup"]["iam_role_arn"] =
        "arn:aws:iam::111122223333:role/service-role/Other".into();
    let changed: Config = serde_json::from_value(changed).unwrap();
    assert!(
        changed
            .backup_with(&second, &source, "file-backup")
            .is_err()
    );
    assert!(second.submitted.borrow().is_empty());
    let repeated = second.config();
    second.pending_jobs.set(60);
    assert!(
        repeated
            .backup_with(&second, &source, "file-backup")
            .is_err()
    );
    assert_eq!(*second.submitted.borrow(), *first.submitted.borrow());

    let third = Fixture::new(&dir, FileSystem::OpenZfs);
    *third.request_name.borrow_mut() = first.request_name.borrow().clone();
    assert!(
        third
            .config()
            .backup_with(&third, &source, "file-backup")
            .is_ok()
    );
    assert!(third.submitted.borrow().is_empty());
}

#[test]
fn discovery_and_capture_refuse_changed_scope_and_unsupported_lustre() {
    let dir = TempDir::new("aws-files-scope");
    let cli = Fixture::new(&dir, FileSystem::Lustre);
    let config = cli.config();
    let source = cli.object(&config);
    for (field, value) in [
        ("FileSystemType", json!("ONTAP")),
        ("OwnerId", json!("999988887777")),
        ("ResourceARN", json!(EFS_SOURCE)),
        ("Lifecycle", json!("MISCONFIGURED")),
        (
            "LustreConfiguration",
            json!({"DeploymentType": "SCRATCH_2"}),
        ),
        (
            "LustreConfiguration",
            json!({
                "DeploymentType": "PERSISTENT_1",
                "DataRepositoryConfiguration": {"ImportPath": "s3://fixture-bucket"}
            }),
        ),
    ] {
        let original = std::mem::replace(&mut cli.source.borrow_mut()[field], value);
        assert!(
            config.backup_with(&cli, &source, "file-backup").is_err(),
            "{field}"
        );
        cli.source.borrow_mut()[field] = original;
    }
    for associations in [
        json!({"Associations": [{"AssociationId": "dra-12345678", "Lifecycle": "CREATING"}]}),
        json!({"Associations": [], "NextToken": "dGVzdA=="}),
        json!({"Associations": null}),
    ] {
        *cli.associations.borrow_mut() = associations;
        assert!(config.scan_with(&cli).is_err());
        assert!(config.backup_with(&cli, &source, "file-backup").is_err());
    }
    *cli.associations.borrow_mut() = json!({"Associations": []});
    cli.account.set("999988887777");
    assert!(config.backup_with(&cli, &source, "file-backup").is_err());
    cli.account.set(ACCOUNT);
    cli.vault.borrow_mut()["VaultType"] = "LOGICALLY_AIR_GAPPED_BACKUP_VAULT".into();
    assert!(config.backup_with(&cli, &source, "file-backup").is_err());
    assert!(cli.submitted.borrow().is_empty());
}

#[test]
fn a_completed_job_and_available_point_need_matching_lineage_and_clean_status() {
    let dir = TempDir::new("aws-files-lineage");
    let cli = Fixture::new(&dir, FileSystem::Efs);
    let config = cli.config();
    let source = cli.object(&config);
    for (field, value) in [
        ("BackupJobId", json!("11111111-1111-1111-1111-111111111111")),
        ("ResourceArn", json!(FSX_SOURCE)),
        ("ResourceType", json!("FSx")),
        ("BackupVaultName", json!("DifferentVault")),
        ("RecoveryPointArn", json!(FSX_POINT)),
        ("State", json!("PARTIAL")),
        ("MessageCategory", json!("AccessDenied")),
        ("StatusMessage", json!("At least one file was skipped")),
    ] {
        let previous = cli.job.borrow().get(field).cloned().unwrap_or(Value::Null);
        cli.job.borrow_mut()[field] = value;
        assert!(
            config.backup_with(&cli, &source, "file-backup").is_err(),
            "{field}"
        );
        cli.job.borrow_mut()[field] = previous;
    }
    let receipt = config.backup_with(&cli, &source, "file-backup").unwrap();
    assert_eq!(cli.submitted.borrow().len(), 1);
    for (field, value) in [
        ("RecoveryPointArn", json!(FSX_POINT)),
        ("ResourceArn", json!(FSX_SOURCE)),
        (
            "BackupVaultArn",
            json!("arn:aws:backup:us-east-1:111122223333:backup-vault:Alternate"),
        ),
        ("Status", json!("EXPIRED")),
        ("StatusMessage", json!("Partial backup")),
        ("CreationDate", json!("2026-12-15T21:37:09.244000+00:00")),
    ] {
        let previous = cli
            .point
            .borrow()
            .get(field)
            .cloned()
            .unwrap_or(Value::Null);
        cli.point.borrow_mut()[field] = value;
        assert!(
            config.verify_with(&cli, &source, &receipt).is_err(),
            "{field}"
        );
        cli.point.borrow_mut()[field] = previous;
    }
    config.verify_with(&cli, &source, &receipt).unwrap();
    *cli.request_name.borrow_mut() = "unrelated-backup".into();
    assert!(config.verify_with(&cli, &source, &receipt).is_err());
}

#[test]
fn binding_and_hints_require_exact_aws_identities() {
    let dir = TempDir::new("aws-files-bindings");
    let cli = Fixture::new(&dir, FileSystem::OpenZfs);
    let valid = cli.config_value();
    for (path, value) in [
        ("/files_backup", Value::Null),
        ("/files_backup/vault", json!("vault/injected")),
        (
            "/files_backup/iam_role_arn",
            json!("arn:aws:iam::999988887777:role/AirgapBackup"),
        ),
        ("/targets/0/identity", json!(EFS_SOURCE)),
        ("/targets/0/name", json!("fs-abcd/copy")),
    ] {
        let mut edited = valid.clone();
        *edited.pointer_mut(path).unwrap() = value;
        assert!(
            serde_json::from_value::<Config>(edited)
                .unwrap()
                .check()
                .is_err(),
            "{path}"
        );
    }
    let source = cli.object(&cli.config());
    let mut changed = valid;
    changed["targets"][0]["kind"] = "fsx_windows".into();
    let changed = serde_json::from_value::<Config>(changed).unwrap();
    assert!(changed.backup_with(&cli, &source, "file-backup").is_err());
    assert!(cli.submitted.borrow().is_empty());

    let scope = format!("aws:{ACCOUNT}:{REGION}");
    for (point, vault) in [
        (
            FSX_POINT.replace("us-east-1", "us-east-2"),
            VAULT_ARN.into(),
        ),
        (EFS_POINT.replace(ACCOUNT, "999988887777"), VAULT_ARN.into()),
        (format!("{EFS_POINT}/ignored"), VAULT_ARN.into()),
        (FSX_POINT.into(), VAULT_ARN.replace(ACCOUNT, "999988887777")),
        (FSX_POINT.into(), format!("{VAULT_ARN}#fragment")),
    ] {
        assert!(recovery_hint(&scope, &point, &vault).is_none());
    }
}
