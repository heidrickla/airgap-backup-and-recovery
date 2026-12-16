use super::*;
use serde_json::json;

#[cfg(test)]
mod tests;

const BACKUP_WAIT: Duration = Duration::from_secs(600);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BackupBinding {
    vault: String,
    iam_role_arn: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FileSystem {
    Efs,
    Windows,
    Lustre,
    OpenZfs,
}

impl FileSystem {
    fn fsx_type(self) -> Option<&'static str> {
        match self {
            Self::Efs => None,
            Self::Windows => Some("WINDOWS"),
            Self::Lustre => Some("LUSTRE"),
            Self::OpenZfs => Some("OPENZFS"),
        }
    }

    pub(super) fn inventory_key(self, name: &str) -> String {
        format!("{}:{name}", self.fsx_type().unwrap_or("EFS"))
    }

    fn backup_type(self) -> &'static str {
        if self == Self::Efs { "EFS" } else { "FSx" }
    }

    pub(super) fn matches_target(self, aws: &Aws, target: &Target) -> bool {
        let service = if self == Self::Efs {
            "elasticfilesystem"
        } else {
            "fsx"
        };
        let max = if self == Self::Efs { 40 } else { 18 };
        aws_hex_id(&target.name, "fs-", max)
            && target.identity
                == format!(
                    "arn:aws:{service}:{}:{}:file-system/{}",
                    aws.region, aws.account, target.name
                )
    }

    pub(super) fn source(self, aws: &Aws, cli: &dyn Runner, target: &Target) -> Res<Value> {
        let (service, id_flag, arn_key) = if self == Self::Efs {
            ("efs", "--file-system-id", "FileSystemArn")
        } else {
            ("fsx", "--file-system-ids", "ResourceARN")
        };
        let resources = aws.run(
            cli,
            &aws.region,
            &[
                service,
                "describe-file-systems",
                id_flag,
                &target.name,
                "--no-paginate",
            ],
        )?;
        let row = one(&resources["FileSystems"])?.ok_or("Configured AWS file system is missing")?;
        if !empty_or_absent(&resources["NextToken"])
            || !empty_or_absent(&resources["NextMarker"])
            || row["FileSystemId"] != target.name
            || row[arn_key] != target.identity
            || row["OwnerId"] != aws.account
            || self
                .fsx_type()
                .is_some_and(|kind| row["FileSystemType"] != kind)
        {
            return Err("AWS file system identity or type differs from the enrollment".into());
        }
        if self == Self::Lustre {
            let lustre = &row["LustreConfiguration"];
            if !matches!(
                lustre["DeploymentType"].as_str(),
                Some("PERSISTENT_1" | "PERSISTENT_2")
            ) || !lustre["DataRepositoryConfiguration"].is_null()
            {
                return Err(
                    "AWS Backup requires persistent Lustre without a data repository".into(),
                );
            }
            let filter = format!("Name=file-system-id,Values={}", target.name);
            let associations = aws.run(
                cli,
                &aws.region,
                &[
                    "fsx",
                    "describe-data-repository-associations",
                    "--filters",
                    &filter,
                    "--no-paginate",
                ],
            )?;
            if !empty_or_absent(&associations["NextToken"])
                || !associations["Associations"]
                    .as_array()
                    .is_some_and(Vec::is_empty)
            {
                return Err(
                    "AWS Backup requires Lustre without data repository associations".into(),
                );
            }
        }
        Ok(row)
    }

    pub(super) fn lifecycle(self, row: &Value) -> Res<&str> {
        required(
            row,
            if self == Self::Efs {
                "LifeCycleState"
            } else {
                "Lifecycle"
            },
        )
    }

    pub(super) fn confirm(self, aws: &Aws, cli: &dyn Runner, target: &Target) -> Res<()> {
        let row = self.source(aws, cli, target)?;
        let available = if self == Self::Efs {
            "available"
        } else {
            "AVAILABLE"
        };
        if self.lifecycle(&row)? != available {
            return Err("AWS file system must be available for backup".into());
        }
        let binding = aws.file_backup_binding()?;
        let vault_arg = format!("--backup-vault-name={}", binding.vault);
        let vault = aws.run(
            cli,
            &aws.region,
            &["backup", "describe-backup-vault", &vault_arg],
        )?;
        if vault["BackupVaultName"] != binding.vault
            || vault["BackupVaultArn"] != vault_arn(&aws.region, &aws.account, &binding.vault)
            || (!vault["VaultType"].is_null() && vault["VaultType"] != "BACKUP_VAULT")
            || (!vault["VaultState"].is_null() && vault["VaultState"] != "AVAILABLE")
        {
            return Err(
                "AWS file backup requires the configured available standard backup vault".into(),
            );
        }
        Ok(())
    }

    pub(super) fn capture(
        self,
        aws: &Aws,
        cli: &dyn Runner,
        target: &Target,
        name: &str,
    ) -> Res<Point> {
        let binding = aws.file_backup_binding()?;
        let input = json!({
            "BackupVaultName": binding.vault,
            "IamRoleArn": binding.iam_role_arn,
            "ResourceArn": target.identity,
            "IdempotencyToken": name,
            "RecoveryPointTags": { (POINT_TAG): name }
        })
        .to_string();
        let request = hash(&[&self.inventory_key(&target.name), &input]);
        let attempt = cli.attempt("aws-files-backup", name);
        attempt.reserve(&request)?;
        let id = if let Some(id) = attempt.bound_identity()? {
            id
        } else {
            // StartBackupJob accepts idempotent retries with the exact saved request.
            let row = aws.run(
                cli,
                &aws.region,
                &["backup", "start-backup-job", "--cli-input-json", &input],
            )?;
            let id = required(&row, "BackupJobId")?;
            if !uuid(id) {
                return Err("AWS Backup returned an invalid job identifier".into());
            }
            attempt.bind(id)?;
            id.to_owned()
        };
        if !uuid(&id) {
            return Err("Invalid saved AWS Backup job identifier".into());
        }

        let start = Instant::now();
        for _ in 0..(BACKUP_WAIT.as_secs() / 10) {
            if let Some(arn) = self.completed_job(aws, cli, target, binding, &id)?
                && let Some(point) = self.point(aws, cli, target, name, &arn)?
            {
                return Ok(point);
            }
            if start.elapsed() >= BACKUP_WAIT {
                break;
            }
            cli.pause();
        }
        Err("AWS Backup has not confirmed this file system backup. Retry the same request.".into())
    }

    fn completed_job(
        self,
        aws: &Aws,
        cli: &dyn Runner,
        target: &Target,
        binding: &BackupBinding,
        id: &str,
    ) -> Res<Option<String>> {
        let row = aws.run(
            cli,
            &aws.region,
            &["backup", "describe-backup-job", "--backup-job-id", id],
        )?;
        if row["BackupJobId"] != id
            || row["AccountId"] != aws.account
            || row["ResourceArn"] != target.identity
            || row["ResourceType"] != self.backup_type()
            || row["BackupVaultArn"] != vault_arn(&aws.region, &aws.account, &binding.vault)
            || row["BackupVaultName"] != binding.vault
            || row["IamRoleArn"] != binding.iam_role_arn
            || !empty_or_absent(&row["ParentJobId"])
            || !false_or_absent(&row["IsParent"])
        {
            return Err("AWS Backup job identity or scope differs from the saved request".into());
        }
        if !state(
            required(&row, "State")?,
            "COMPLETED",
            &["CREATED", "PENDING", "RUNNING"],
        )? {
            return Ok(None);
        }
        if (!row["MessageCategory"].is_null() && row["MessageCategory"] != "SUCCESS")
            || !empty_or_absent(&row["StatusMessage"])
        {
            return Err("AWS Backup completed the file system job with issues".into());
        }
        Ok(Some(required(&row, "RecoveryPointArn")?.into()))
    }

    fn point(
        self,
        aws: &Aws,
        cli: &dyn Runner,
        target: &Target,
        name: &str,
        arn: &str,
    ) -> Res<Option<Point>> {
        let binding = aws.file_backup_binding()?;
        let vault = vault_arn(&aws.region, &aws.account, &binding.vault);
        let vault_arg = format!("--backup-vault-name={}", binding.vault);
        if recovery_type(&aws.region, &aws.account, arn) != Some(self.backup_type()) {
            return Err("AWS file recovery point ARN is outside the enrolled scope or type".into());
        }
        let row = aws.run(
            cli,
            &aws.region,
            &[
                "backup",
                "describe-recovery-point",
                &vault_arg,
                "--recovery-point-arn",
                arn,
            ],
        )?;
        if row["RecoveryPointArn"] != arn
            || row["ResourceArn"] != target.identity
            || row["ResourceType"] != self.backup_type()
            || row["BackupVaultName"] != binding.vault
            || row["BackupVaultArn"] != vault
            || !empty_or_absent(&row["ParentRecoveryPointArn"])
            || !false_or_absent(&row["IsParent"])
        {
            return Err(
                "AWS recovery point identity or lineage differs from the enrolled file system"
                    .into(),
            );
        }
        match required(&row, "Status")? {
            "CREATING" => return Ok(None),
            "AVAILABLE" | "COMPLETED" if empty_or_absent(&row["StatusMessage"]) => {}
            _ => return Err("AWS file recovery point is not healthy and ready".into()),
        }
        if !self.has_request_tag(aws, cli, arn, name)? {
            return Err("AWS file recovery point is missing the exact request tag".into());
        }
        Ok(Some(Point {
            locator: arn.into(),
            identity: vault,
            captured_at: timestamp(required(&row, "CreationDate")?)?.into(),
        }))
    }

    fn has_request_tag(self, aws: &Aws, cli: &dyn Runner, arn: &str, name: &str) -> Res<bool> {
        if self == Self::Efs {
            let tags = aws.run(
                cli,
                &aws.region,
                &["backup", "list-tags", "--resource-arn", arn],
            )?;
            return Ok(empty_or_absent(&tags["NextToken"]) && tags["Tags"][POINT_TAG] == name);
        }
        // FSx uses service-native recovery point ARNs and exposes their tags through FSx.
        let tags = aws.run(
            cli,
            &aws.region,
            &[
                "fsx",
                "list-tags-for-resource",
                "--resource-arn",
                arn,
                "--max-items",
                "50",
            ],
        )?;
        let Some(rows) = tags["Tags"].as_array() else {
            return Ok(false);
        };
        let mut request_tags = rows.iter().filter(|row| row["Key"] == POINT_TAG);
        Ok(empty_or_absent(&tags["NextToken"])
            && request_tags.next().is_some_and(|tag| tag["Value"] == name)
            && request_tags.next().is_none())
    }

    pub(super) fn readback(
        self,
        aws: &Aws,
        cli: &dyn Runner,
        target: &Target,
        receipt: &Receipt,
    ) -> Res<Point> {
        let [point] = receipt.points.as_slice() else {
            return Err("AWS file backup must contain one recovery point".into());
        };
        self.point(aws, cli, target, &receipt.name, &point.locator)?
            .ok_or_else(|| "AWS file recovery point is still being created".into())
    }
}

impl Aws {
    pub(super) fn check_files_binding(&self) -> Res<()> {
        if let Some(binding) = &self.files_backup {
            let prefix = format!("arn:aws:iam::{}:role/", self.account);
            let valid_role = binding
                .iam_role_arn
                .strip_prefix(&prefix)
                .is_some_and(role_resource);
            if !vault_name(&binding.vault) || !valid_role {
                return Err(
                    "AWS file backup requires a named vault and a same-account IAM role ARN".into(),
                );
            }
        } else if self
            .targets
            .iter()
            .any(|target| target.kind.file_system().is_some())
        {
            return Err("AWS file backup vault and IAM role configuration is required".into());
        }
        Ok(())
    }

    fn file_backup_binding(&self) -> Res<&BackupBinding> {
        self.files_backup
            .as_ref()
            .ok_or_else(|| "AWS file backup vault and IAM role configuration is required".into())
    }
}

fn role_resource(resource: &str) -> bool {
    let (path, name) = resource.rsplit_once('/').unwrap_or(("", resource));
    path.len() <= 510
        && path.bytes().all(|byte| byte.is_ascii_graphic())
        && (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_+=,.@-".contains(&byte))
}

fn aws_hex_id(value: &str, prefix: &str, max: usize) -> bool {
    value.strip_prefix(prefix).is_some_and(|id| {
        (8..=max).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn vault_name(value: &str) -> bool {
    (2..=50).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

fn vault_arn(region: &str, account: &str, vault: &str) -> String {
    format!("arn:aws:backup:{region}:{account}:backup-vault:{vault}")
}

fn recovery_type(region: &str, account: &str, arn: &str) -> Option<&'static str> {
    let mut parts = arn.splitn(6, ':');
    let [
        Some("arn"),
        Some("aws"),
        Some(service),
        Some(arn_region),
        Some(arn_account),
        Some(resource),
    ] = std::array::from_fn(|_| parts.next())
    else {
        return None;
    };
    if arn_region != region || arn_account != account {
        return None;
    }
    match service {
        "backup" if resource.strip_prefix("recovery-point:").is_some_and(uuid) => Some("EFS"),
        "fsx"
            if resource
                .strip_prefix("backup/")
                .is_some_and(|id| aws_hex_id(id, "backup-", 121)) =>
        {
            Some("FSx")
        }
        _ => None,
    }
}

fn empty_or_absent(value: &Value) -> bool {
    value.is_null() || value == ""
}

fn false_or_absent(value: &Value) -> bool {
    value.is_null() || value == false
}

pub(in crate::sources::cloud) fn recovery_hint(
    scope: &str,
    locator: &str,
    identity: &str,
) -> Option<RecoveryHint> {
    let (account, region_name) = scope.strip_prefix("aws:")?.split_once(':')?;
    if !digits(account, 12) || !region(region_name) {
        return None;
    }
    recovery_type(region_name, account, locator)?;
    let vault = identity.strip_prefix(&vault_arn(region_name, account, ""))?;
    if !vault_name(vault) {
        return None;
    }
    Some(RecoveryHint::AwsBackup {
        account: account.into(),
        region: region_name.into(),
        vault: vault.into(),
        recovery_point_arn: locator.into(),
    })
}
