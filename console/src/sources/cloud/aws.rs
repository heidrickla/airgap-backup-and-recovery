use super::*;
use std::collections::{BTreeMap, BTreeSet};

mod dynamodb;
mod files;
mod redshift;

pub(super) use files::recovery_hint;
pub(super) use redshift::redshift_hint;

const POINT_TAG: &str = "AirgapPoint";
const RESTORE_TAG: &str = "AirgapRestore";
const VPC_TAG: &str = "AirgapSourceVpc";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Aws {
    auth_home: String,
    profile: String,
    account: String,
    region: String,
    targets: Vec<Target>,
    sql_copy: Option<Copy>,
    #[serde(default)]
    rds_restore: BTreeMap<String, RdsRestore>,
    ec2_restore: Option<Ec2Restore>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dynamodb_restore: Option<dynamodb::RestoreBinding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files_backup: Option<files::BackupBinding>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    kind: Kind,
    name: String,
    identity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    retention_days: Option<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    RdsSqlServer,
    #[serde(rename = "rds_oracle_19c")]
    RdsOracle19c,
    RdsPostgres,
    Ec2,
    #[serde(rename = "dynamodb")]
    DynamoDb,
    Redshift,
    RedshiftServerless,
    Efs,
    FsxWindows,
    FsxLustre,
    #[serde(rename = "fsx_openzfs")]
    FsxOpenZfs,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Copy {
    region: String,
    kms_key_arn: String,
    option_group: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RdsRestore {
    subnet_group: String,
    security_group: String,
    prefix: String,
    option_group: Option<String>,
    parameter_group: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ec2Restore {
    subnet: String,
    security_group: String,
    instance_type: String,
    prefix: String,
}

fn region(value: &str) -> bool {
    let parts: Vec<_> = value.split('-').collect();
    label(value, 24)
        && parts.len() == 3
        && parts[0].len() == 2
        && parts[0] != "cn"
        && digits(parts[2], 1)
}

fn ec2_id(value: &str, prefix: &str) -> bool {
    value
        .strip_prefix(prefix)
        .is_some_and(|id| hex(id, 8) || hex(id, 17))
}

fn engine_major(version: &str) -> &str {
    version.split('.').next().unwrap_or("")
}

fn rds_id(value: &str) -> bool {
    label(value, 63) && !value.contains("--")
}

fn db_identity(value: &str) -> bool {
    value
        .strip_prefix("db-")
        .is_some_and(|s| token(s, 64, b"") && s.len() >= 16)
}

impl Kind {
    fn engine(self, engine: &str, version: &str) -> bool {
        let major = engine_major(version);
        match self {
            Self::RdsSqlServer => matches!(
                engine,
                "sqlserver-ee" | "sqlserver-se" | "sqlserver-ex" | "sqlserver-web" | "sqlserver-de"
            ),
            Self::RdsOracle19c => {
                matches!(
                    engine,
                    "oracle-ee" | "oracle-se2" | "oracle-ee-cdb" | "oracle-se2-cdb"
                ) && major == "19"
            }
            Self::RdsPostgres => {
                engine == "postgres" && major.parse::<u8>().is_ok_and(|n| (12..=18).contains(&n))
            }
            _ => false,
        }
    }

    fn file_system(self) -> Option<files::FileSystem> {
        use files::FileSystem;
        match self {
            Self::Efs => Some(FileSystem::Efs),
            Self::FsxWindows => Some(FileSystem::Windows),
            Self::FsxLustre => Some(FileSystem::Lustre),
            Self::FsxOpenZfs => Some(FileSystem::OpenZfs),
            _ => None,
        }
    }
}

impl Target {
    fn object(&self, scope: &str) -> Object {
        if self.kind.redshift() {
            return object(
                scope,
                &self.identity,
                "database",
                &self.name,
                &self.identity,
            );
        }
        if let Some(file_system) = self.kind.file_system() {
            let key = file_system.inventory_key(&self.name);
            return object(scope, &key, "share", &self.name, &self.identity);
        }
        let kind = if self.kind == Kind::Ec2 {
            "vm"
        } else {
            "database"
        };
        object(scope, &self.name, kind, &self.name, &self.identity)
    }
}

impl Cloud for Aws {
    fn check(&self) -> Res<()> {
        if !home(&self.auth_home)
            || !token(&self.profile, 64, b"_.-")
            || !digits(&self.account, 12)
            || !region(&self.region)
            || self.targets.is_empty()
            || self.targets.len() > 256
        {
            return Err("Invalid AWS connection scope or profile".into());
        }
        let mut enrolled = BTreeSet::new();
        for target in &self.targets {
            if target.retention_days.is_some() && !target.kind.redshift() {
                return Err(
                    "AWS target retention_days is only valid for Redshift snapshots".into(),
                );
            }
            let (valid, key) = if target.kind.redshift() {
                (self.redshift_valid(target), &target.identity)
            } else if let Some(file_system) = target.kind.file_system() {
                (file_system.matches_target(self, target), &target.identity)
            } else {
                let valid = match target.kind {
                    Kind::Ec2 => target.name == target.identity && ec2_id(&target.name, "i-"),
                    Kind::DynamoDb => dynamodb::table_name(&target.name) && uuid(&target.identity),
                    _ => rds_id(&target.name) && db_identity(&target.identity),
                };
                (valid, &target.name)
            };
            if !valid || !enrolled.insert(key) {
                return Err("Invalid or duplicate AWS target".into());
            }
        }
        if let Some(copy) = &self.sql_copy {
            let prefix = format!("arn:aws:kms:{}:{}:key/", copy.region, self.account);
            if !region(&copy.region)
                || copy.region == self.region
                || !copy.kms_key_arn.strip_prefix(&prefix).is_some_and(|id| {
                    uuid(id) || id.strip_prefix("mrk-").is_some_and(|id| hex(id, 32))
                })
                || copy
                    .option_group
                    .as_ref()
                    .is_some_and(|s| !token(s, 255, b"_.-"))
            {
                return Err(
                    "AWS SQL Server copies require a separate region and its KMS key ARN".into(),
                );
            }
        } else if self.targets.iter().any(|t| t.kind == Kind::RdsSqlServer) {
            return Err("AWS SQL Server copy configuration is required".into());
        }
        if self.rds_restore.iter().any(|(region_name, target)| {
            !region(region_name)
                || !token(&target.subnet_group, 63, b"_.-")
                || !ec2_id(&target.security_group, "sg-")
                || !rds_id(&target.prefix)
                || [&target.option_group, &target.parameter_group]
                    .into_iter()
                    .flatten()
                    .any(|name| !token(name, 255, b"_.-"))
        }) || self.ec2_restore.as_ref().is_some_and(|target| {
            !ec2_id(&target.subnet, "subnet-")
                || !ec2_id(&target.security_group, "sg-")
                || !token(&target.instance_type, 40, b".-")
                || !label(&target.prefix, 32)
        }) {
            return Err("Invalid AWS restore network binding".into());
        }
        self.dynamodb_check_restore()?;
        self.check_files_binding()
    }

    fn scope(&self) -> String {
        format!("aws:{}:{}", self.account, self.region)
    }

    fn restore_label(&self, object: &Object) -> Option<String> {
        let target = self.target(object).ok()?;
        if target.kind.redshift() || target.kind.file_system().is_some() {
            return None;
        }
        if target.kind == Kind::DynamoDb {
            return self.dynamodb_restore_label();
        }
        if target.kind == Kind::Ec2 {
            self.ec2_restore.as_ref().map(|_| {
                format!(
                    "AWS account {}, {}, private subnet",
                    self.account, self.region
                )
            })
        } else {
            let (region, _) = self.rds_location(target).ok()?;
            self.rds_restore
                .get(region)
                .map(|_| format!("AWS account {}, {region}, private DB subnet", self.account))
        }
    }

    fn authenticate(&self, cli: &dyn Runner) -> Res<()> {
        let row = self.run(cli, &self.region, &["sts", "get-caller-identity"])?;
        if row["Account"] != self.account || !required(&row, "Arn")?.starts_with("arn:aws:") {
            return Err("AWS CLI account does not match the connection".into());
        }
        Ok(())
    }

    fn objects(&self, cli: &dyn Runner) -> Res<Vec<Object>> {
        super::inventory(
            &self.targets,
            |target| target.object(&self.scope()),
            |target| self.live(cli, target).map(|(object, _)| object),
        )
    }

    fn confirm(&self, cli: &dyn Runner, object: &Object) -> Res<()> {
        let target = self.target(object)?;
        if target.kind.redshift() {
            return self.redshift_source(cli, target).map(|_| ());
        }
        if let Some(file_system) = target.kind.file_system() {
            return file_system.confirm(self, cli, target);
        }
        if target.kind == Kind::DynamoDb {
            return self.dynamodb_confirm(cli, target);
        }
        let (_, row) = self.live(cli, target)?;
        if target.kind == Kind::Ec2 {
            let bootable = row["RootDeviceType"] == "ebs"
                && row["BlockDeviceMappings"].as_array().is_some_and(|items| {
                    !items.is_empty()
                        && items.iter().all(|item| {
                            item["Ebs"]["VolumeId"]
                                .as_str()
                                .is_some_and(|id| ec2_id(id, "vol-"))
                        })
                });
            if !bootable || !matches!(row["State"]["Name"].as_str(), Some("running" | "stopped")) {
                return Err("EC2 backup requires a running or stopped EBS-backed instance".into());
            }
            if row["InstanceLifecycle"] == "spot" && row["State"]["Name"] != "running" {
                return Err("Stopped Spot instance is unavailable for this backup".into());
            }
        } else if !matches!(
            row["DBInstanceStatus"].as_str(),
            Some("available" | "storage-optimization")
        ) {
            return Err("RDS instance is not ready for a manual snapshot".into());
        }
        Ok(())
    }

    fn capture(&self, cli: &dyn Runner, object: &Object, name: &str) -> Res<Vec<Point>> {
        let target = self.target(object)?;
        if target.kind.redshift() {
            return self.redshift_capture(cli, target, name);
        }
        if let Some(file_system) = target.kind.file_system() {
            return file_system
                .capture(self, cli, target, name)
                .map(|point| vec![point]);
        }
        if target.kind == Kind::DynamoDb {
            return self
                .dynamodb_capture(cli, target, name)
                .map(|point| vec![point]);
        }
        if target.kind == Kind::Ec2 {
            let (_, live) = self.live(cli, target)?;
            let vpc = required(&live, "VpcId")?;
            if !ec2_id(vpc, "vpc-") {
                return Err("EC2 instance VPC identity is unavailable".into());
            }
            let tagging = format!(
                "ResourceType=image,Tags=[{{Key={POINT_TAG},Value={name}}},{{Key={VPC_TAG},Value={vpc}}}]"
            );
            let read = || self.image(cli, name);
            ensure(
                cli,
                read,
                || {
                    self.run(
                        cli,
                        &self.region,
                        &[
                            "ec2",
                            "create-image",
                            "--instance-id",
                            &target.name,
                            "--name",
                            name,
                            "--no-reboot",
                            "--tag-specifications",
                            &tagging,
                        ],
                    )
                },
                |row| self.image_ready(target, row, name),
            )?;
        } else {
            let tag = format!("Key={POINT_TAG},Value={name}");
            if target.kind == Kind::RdsSqlServer {
                let copy = self
                    .sql_copy
                    .as_ref()
                    .ok_or("AWS SQL Server copy scope is missing")?;
                let source = self.rds_arn(&self.region, "snapshot", name);
                self.copy_key(cli, copy)?;
                ensure(
                    cli,
                    || self.snapshot(cli, &copy.region, name),
                    || {
                        let original = self.create_snapshot(cli, target, name, &tag)?;
                        if copy.option_group.is_none()
                            && !required(&original, "OptionGroupName")?.starts_with("default:")
                        {
                            return Err("RDS SQL Server cross-Region copy requires a destination option group for this source snapshot".into());
                        }
                        let mut args = vec![
                            "rds",
                            "copy-db-snapshot",
                            "--source-db-snapshot-identifier",
                            &source,
                            "--target-db-snapshot-identifier",
                            name,
                            "--source-region",
                            &self.region,
                            "--kms-key-id",
                            &copy.kms_key_arn,
                            "--tags",
                            &tag,
                        ];
                        if let Some(group) = &copy.option_group {
                            args.extend(["--option-group-name", group]);
                        }
                        self.run(cli, &copy.region, &args)
                    },
                    |row| self.snapshot_ready(target, row, &copy.region, name, Some(copy)),
                )?;
            } else {
                self.create_snapshot(cli, target, name, &tag)?;
            }
        }
        self.points(cli, object, name)
    }

    fn points(&self, cli: &dyn Runner, object: &Object, name: &str) -> Res<Vec<Point>> {
        let target = self.target(object)?;
        if target.kind.redshift() {
            return self.redshift_points(cli, target, name);
        }
        if target.kind.file_system().is_some() {
            return Err("An AWS file recovery point requires its saved receipt".into());
        }
        if target.kind == Kind::DynamoDb {
            return self
                .dynamodb_point(cli, target, name)
                .map(|point| vec![point]);
        }
        if target.kind == Kind::Ec2 {
            let row = self
                .image(cli, name)?
                .ok_or("EC2 recovery image is missing")?;
            if !self.image_ready(target, &row, name)? {
                return Err("EC2 recovery image is not available".into());
            }
            let id = required(&row, "ImageId")?;
            let mut points = vec![Point {
                locator: format!("arn:aws:ec2:{}::image/{id}", self.region),
                identity: format!("{id}:{}", self.image_vpc(&row)?),
                captured_at: timestamp(required(&row, "CreationDate")?)?.into(),
            }];
            let mut disk_ids = BTreeSet::new();
            for mapping in row["BlockDeviceMappings"]
                .as_array()
                .ok_or("EC2 image disk inventory is missing")?
            {
                let id = required(&mapping["Ebs"], "SnapshotId")?;
                if !ec2_id(id, "snap-") || !disk_ids.insert(id) {
                    return Err("EC2 image has an invalid snapshot mapping".into());
                }
            }
            if disk_ids.is_empty() {
                return Err("EC2 image has no EBS snapshots".into());
            }
            for id in disk_ids {
                let output = self.run(
                    cli,
                    &self.region,
                    &[
                        "ec2",
                        "describe-snapshots",
                        "--owner-ids",
                        "self",
                        "--snapshot-ids",
                        id,
                    ],
                )?;
                let disk = one(&output["Snapshots"])?.ok_or("EC2 disk snapshot is missing")?;
                if disk["SnapshotId"] != id
                    || disk["OwnerId"] != self.account
                    || disk["State"] != "completed"
                {
                    return Err("EC2 image contains an unavailable or foreign snapshot".into());
                }
                points.push(Point {
                    locator: format!("arn:aws:ec2:{}::snapshot/{id}", self.region),
                    identity: id.into(),
                    captured_at: timestamp(required(&disk, "StartTime")?)?.into(),
                });
            }
            return Ok(points);
        }
        let (region, copy) = self.rds_location(target)?;
        let row = self
            .snapshot(cli, region, name)?
            .ok_or("RDS recovery snapshot is missing")?;
        if let Some(copy) = copy {
            self.copy_key(cli, copy)?;
        }
        Ok(vec![self.rds_point(cli, target, &row, region, name, copy)?])
    }

    fn readback(&self, cli: &dyn Runner, object: &Object, receipt: &Receipt) -> Res<Vec<Point>> {
        let target = self.target(object)?;
        if let Some(file_system) = target.kind.file_system() {
            return file_system
                .readback(self, cli, target, receipt)
                .map(|point| vec![point]);
        }
        self.points(cli, object, &receipt.name)
    }

    fn recover(
        &self,
        cli: &dyn Runner,
        object: &Object,
        receipt: &Receipt,
        dest: &str,
        marker: &str,
    ) -> Res<String> {
        let source = self.target(object)?;
        if source.kind.redshift() {
            return Err("Restore the Redshift snapshot in AWS to an isolated new target".into());
        }
        if source.kind.file_system().is_some() {
            return Err("Open the verified file recovery point in the AWS Backup console.".into());
        }
        if source.kind == Kind::DynamoDb {
            return self.dynamodb_recover(cli, source, receipt, dest, marker);
        }
        if source.kind == Kind::Ec2 {
            return self.restore_ec2(cli, source, receipt, dest, marker);
        }
        let (region, copy) = self.rds_location(source)?;
        let network = self
            .rds_restore
            .get(region)
            .ok_or("RDS restore network is not configured in the snapshot region")?;
        destination(dest, &source.name, &network.prefix)?;
        if !rds_id(dest) {
            return Err("Invalid RDS restore identifier".into());
        }
        let group = self.run(
            cli,
            region,
            &[
                "rds",
                "describe-db-subnet-groups",
                "--db-subnet-group-name",
                &network.subnet_group,
            ],
        )?;
        let group = one(&group["DBSubnetGroups"])?.ok_or("RDS recovery subnet group is missing")?;
        let vpc = required(&group, "VpcId")?;
        if group["DBSubnetGroupName"] != network.subnet_group
            || group["SubnetGroupStatus"] != "Complete"
            || !ec2_id(vpc, "vpc-")
        {
            return Err("RDS recovery subnet group is invalid".into());
        }
        self.security_group(cli, region, &network.security_group, vpc)?;
        let snapshot = self
            .snapshot(cli, region, &receipt.name)?
            .ok_or("RDS recovery snapshot is missing")?;
        let point = self.rds_point(cli, source, &snapshot, region, &receipt.name, copy)?;
        if receipt.points.as_slice() != [point] {
            return Err("RDS snapshot changed before restore".into());
        }
        let engine = required(&snapshot, "Engine")?;
        let major = engine_major(required(&snapshot, "EngineVersion")?);
        if region == self.region {
            let source_vpc = required(&snapshot, "VpcId")?;
            if !ec2_id(source_vpc, "vpc-") || vpc == source_vpc {
                return Err("RDS restore requires a distinct recovery VPC".into());
            }
        }
        let tag = format!("Key={RESTORE_TAG},Value={marker}");
        let arn = self.rds_arn(region, "db", dest);
        let mut args = vec![
            "rds",
            "restore-db-instance-from-db-snapshot",
            "--db-instance-identifier",
            dest,
            "--db-snapshot-identifier",
            &receipt.points[0].locator,
            "--db-subnet-group-name",
            &network.subnet_group,
            "--vpc-security-group-ids",
            &network.security_group,
            "--no-publicly-accessible",
            "--tags",
            &tag,
        ];
        if let Some(group) = &network.option_group {
            args.extend(["--option-group-name", group]);
        }
        if let Some(group) = &network.parameter_group {
            args.extend(["--db-parameter-group-name", group]);
        }
        ensure(
            cli,
            || self.db(cli, region, dest),
            || self.run(cli, region, &args),
            |row| {
                if row["DBInstanceArn"] != arn || !has_tag(&row["TagList"], RESTORE_TAG, marker) {
                    return Err("RDS restore name belongs to another resource".into());
                }
                let done = state(
                    required(row, "DBInstanceStatus")?,
                    "available",
                    &[
                        "creating",
                        "backing-up",
                        "modifying",
                        "starting",
                        "configuring-enhanced-monitoring",
                    ],
                )?;
                if done
                    && (row["Engine"] != engine
                        || engine_major(required(row, "EngineVersion")?) != major)
                {
                    return Err(
                        "Restored RDS instance differs from the snapshot engine or major version"
                            .into(),
                    );
                }
                if done
                    && (row["PubliclyAccessible"] != false
                        || row["DBSubnetGroup"]["VpcId"] != vpc
                        || row["DBSubnetGroup"]["DBSubnetGroupName"] != network.subnet_group
                        || one(&row["VpcSecurityGroups"])?.is_none_or(|group| {
                            group["VpcSecurityGroupId"] != network.security_group
                        }))
                {
                    return Err(
                        "Restored RDS instance differs from the configured private network".into(),
                    );
                }
                Ok(done)
            },
        )?;
        Ok(arn)
    }
}

impl Aws {
    fn run(&self, cli: &dyn Runner, region: &str, command: &[&str]) -> Res<Value> {
        let mut args = vec![
            "--profile",
            &self.profile,
            "--region",
            region,
            "--output",
            "json",
            "--no-cli-pager",
            "--cli-connect-timeout",
            "10",
            "--cli-read-timeout",
            "90",
        ];
        args.extend_from_slice(command);
        cli.run("aws", &self.auth_home, &args)
    }

    fn target(&self, object: &Object) -> Res<&Target> {
        let scope = self.scope();
        self.targets
            .iter()
            .find(|t| matches_object(&t.object(&scope), object))
            .ok_or_else(|| "AWS object is outside the configured target list".into())
    }

    fn rds_arn(&self, region: &str, kind: &str, name: &str) -> String {
        format!("arn:aws:rds:{region}:{}:{kind}:{name}", self.account)
    }

    fn rds_location<'a>(&'a self, target: &Target) -> Res<(&'a str, Option<&'a Copy>)> {
        if target.kind == Kind::RdsSqlServer {
            let copy = self
                .sql_copy
                .as_ref()
                .ok_or("AWS SQL Server copy scope is missing")?;
            Ok((&copy.region, Some(copy)))
        } else {
            Ok((&self.region, None))
        }
    }

    fn db(&self, cli: &dyn Runner, region: &str, name: &str) -> Res<Option<Value>> {
        let filter = format!("Name=db-instance-id,Values={name}");
        one(&self.run(
            cli,
            region,
            &["rds", "describe-db-instances", "--filters", &filter],
        )?["DBInstances"])
    }

    fn ec2(&self, cli: &dyn Runner, filter: &str) -> Res<Option<Value>> {
        let value = self.run(
            cli,
            &self.region,
            &[
                "ec2",
                "describe-instances",
                "--filters",
                filter,
                "Name=instance-state-name,Values=pending,running,stopping,stopped",
            ],
        )?;
        let reservations = value["Reservations"]
            .as_array()
            .ok_or("Invalid EC2 reservation list")?;
        let mut found = None;
        for reservation in reservations {
            if reservation["OwnerId"] != self.account {
                return Err("EC2 instance belongs to an unexpected account".into());
            }
            if let Some(row) = one(&reservation["Instances"])? {
                if found.is_some() {
                    return Err("EC2 lookup returned multiple instances".into());
                }
                found = Some(row);
            }
        }
        Ok(found)
    }

    fn live(&self, cli: &dyn Runner, target: &Target) -> Res<(Object, Value)> {
        let mut object = target.object(&self.scope());
        if target.kind.redshift() {
            let row = self.redshift_source(cli, target)?;
            object.state = Some("available".into());
            return Ok((object, row));
        }
        if let Some(file_system) = target.kind.file_system() {
            let row = file_system.source(self, cli, target)?;
            object.state = Some(file_system.lifecycle(&row)?.into());
            return Ok((object, row));
        }
        if target.kind == Kind::DynamoDb {
            let row = self.dynamodb_source(cli, target)?;
            object.state = Some(required(&row, "TableStatus")?.into());
            return Ok((object, row));
        }
        if target.kind == Kind::Ec2 {
            let row = self
                .ec2(cli, &format!("Name=instance-id,Values={}", target.name))?
                .ok_or("Configured EC2 instance is missing")?;
            if row["InstanceId"] != target.identity {
                return Err("EC2 instance identity changed".into());
            }
            object.state = Some(required(&row["State"], "Name")?.into());
            return Ok((object, row));
        }
        let row = self
            .db(cli, &self.region, &target.name)?
            .ok_or("Configured RDS instance is missing")?;
        if row["DBInstanceArn"] != self.rds_arn(&self.region, "db", &target.name)
            || row["DbiResourceId"] != target.identity
            || !target
                .kind
                .engine(required(&row, "Engine")?, required(&row, "EngineVersion")?)
        {
            return Err("RDS instance identity or engine differs from the connection".into());
        }
        object.state = Some(required(&row, "DBInstanceStatus")?.into());
        Ok((object, row))
    }

    fn snapshot(&self, cli: &dyn Runner, region: &str, name: &str) -> Res<Option<Value>> {
        let filter = format!("Name=db-snapshot-id,Values={name}");
        one(&self.run(
            cli,
            region,
            &[
                "rds",
                "describe-db-snapshots",
                "--snapshot-type",
                "manual",
                "--filters",
                &filter,
            ],
        )?["DBSnapshots"])
    }

    fn create_snapshot(
        &self,
        cli: &dyn Runner,
        target: &Target,
        name: &str,
        tag: &str,
    ) -> Res<Value> {
        ensure(
            cli,
            || self.snapshot(cli, &self.region, name),
            || {
                self.run(
                    cli,
                    &self.region,
                    &[
                        "rds",
                        "create-db-snapshot",
                        "--db-instance-identifier",
                        &target.name,
                        "--db-snapshot-identifier",
                        name,
                        "--tags",
                        tag,
                    ],
                )
            },
            |row| self.snapshot_ready(target, row, &self.region, name, None),
        )
    }

    fn security_group(&self, cli: &dyn Runner, region: &str, id: &str, vpc: &str) -> Res<()> {
        let groups = self.run(
            cli,
            region,
            &["ec2", "describe-security-groups", "--group-ids", id],
        )?;
        if one(&groups["SecurityGroups"])?.is_none_or(|row| {
            row["GroupId"] != id || row["OwnerId"] != self.account || row["VpcId"] != vpc
        }) {
            return Err(
                "AWS recovery security group is outside the configured account or VPC".into(),
            );
        }
        Ok(())
    }

    fn copy_key(&self, cli: &dyn Runner, copy: &Copy) -> Res<()> {
        let key = self.run(
            cli,
            &copy.region,
            &["kms", "describe-key", "--key-id", &copy.kms_key_arn],
        )?;
        let key = &key["KeyMetadata"];
        if key["Arn"] != copy.kms_key_arn
            || key["KeyManager"] != "CUSTOMER"
            || key["Enabled"] != true
            || key["KeyState"] != "Enabled"
            || key["KeySpec"] != "SYMMETRIC_DEFAULT"
            || key["KeyUsage"] != "ENCRYPT_DECRYPT"
        {
            return Err(
                "AWS SQL Server copy requires an enabled customer-managed symmetric encryption key"
                    .into(),
            );
        }
        Ok(())
    }

    fn rds_point(
        &self,
        cli: &dyn Runner,
        target: &Target,
        row: &Value,
        region: &str,
        name: &str,
        copy: Option<&Copy>,
    ) -> Res<Point> {
        if !self.snapshot_ready(target, row, region, name, copy)? {
            return Err("RDS recovery snapshot is not available".into());
        }
        let created = timestamp(required(row, "SnapshotCreateTime")?)?;
        let captured = if copy.is_some() {
            let original = timestamp(required(row, "OriginalSnapshotCreateTime")?)?;
            if row["DbiResourceId"].is_null() {
                // Some copy descriptions omit the source DB resource ID. Establish
                // it from the original snapshot and match the provider's copy timestamp.
                let source = self
                    .snapshot(cli, &self.region, name)?
                    .ok_or("RDS copy lacks an immutable source DB identity")?;
                if !self.snapshot_ready(target, &source, &self.region, name, None)?
                    || required(&source, "SnapshotCreateTime")? != original
                    || source["Engine"] != row["Engine"]
                    || source["EngineVersion"] != row["EngineVersion"]
                {
                    return Err("RDS copy does not match the original snapshot identity".into());
                }
            }
            original
        } else {
            created
        };
        Ok(Point {
            locator: self.rds_arn(region, "snapshot", name),
            identity: created.into(),
            captured_at: captured.into(),
        })
    }

    fn snapshot_ready(
        &self,
        target: &Target,
        row: &Value,
        region: &str,
        name: &str,
        copy: Option<&Copy>,
    ) -> Res<bool> {
        if row["DBSnapshotArn"] != self.rds_arn(region, "snapshot", name)
            || !has_tag(&row["TagList"], POINT_TAG, name)
        {
            return Err("RDS snapshot name belongs to another recovery point".into());
        }
        let ready = state(
            required(row, "Status")?,
            "available",
            &["creating", "copying", "pending"],
        )?;
        if ready
            && (!target
                .kind
                .engine(required(row, "Engine")?, required(row, "EngineVersion")?)
                || match copy {
                    Some(copy) => {
                        row["SourceDBSnapshotIdentifier"]
                            != self.rds_arn(&self.region, "snapshot", name)
                            || (!row["DbiResourceId"].is_null()
                                && row["DbiResourceId"] != target.identity)
                            || (!row["SourceRegion"].is_null()
                                && row["SourceRegion"] != self.region)
                            || row["KmsKeyId"] != copy.kms_key_arn
                            || row["Encrypted"] != true
                            || copy
                                .option_group
                                .as_ref()
                                .is_some_and(|group| row["OptionGroupName"] != *group)
                    }
                    None => {
                        row["DbiResourceId"] != target.identity
                            || row["DBInstanceIdentifier"] != target.name
                    }
                })
        {
            return Err("RDS snapshot lineage, engine, or copy encryption differs".into());
        }
        Ok(ready)
    }

    fn image(&self, cli: &dyn Runner, name: &str) -> Res<Option<Value>> {
        let filter = format!("Name=name,Values={name}");
        one(&self.run(
            cli,
            &self.region,
            &[
                "ec2",
                "describe-images",
                "--owners",
                "self",
                "--filters",
                &filter,
            ],
        )?["Images"])
    }

    fn image_ready(&self, target: &Target, row: &Value, name: &str) -> Res<bool> {
        if row["OwnerId"] != self.account
            || row["Name"] != name
            || row["Public"] != false
            || row["SourceInstanceId"] != target.identity
            || !has_tag(&row["Tags"], POINT_TAG, name)
            || !ec2_id(required(row, "ImageId")?, "ami-")
        {
            return Err("EC2 image identity or source differs".into());
        }
        self.image_vpc(row)?;
        state(required(row, "State")?, "available", &["pending"])
    }

    fn image_vpc<'a>(&self, row: &'a Value) -> Res<&'a str> {
        let tags = row["Tags"]
            .as_array()
            .ok_or("EC2 recovery image tags are missing")?;
        let tag = tags
            .iter()
            .find(|t| t["Key"] == VPC_TAG)
            .ok_or("EC2 recovery image source VPC is missing")?;
        let id = required(tag, "Value")?;
        if !ec2_id(id, "vpc-") {
            return Err("EC2 recovery image source VPC is invalid".into());
        }
        Ok(id)
    }

    fn restore_ec2(
        &self,
        cli: &dyn Runner,
        source: &Target,
        receipt: &Receipt,
        name: &str,
        marker: &str,
    ) -> Res<String> {
        let placement = self
            .ec2_restore
            .as_ref()
            .ok_or("EC2 restore network is not configured")?;
        destination(name, &source.name, &placement.prefix)?;
        let nic = format!(
            "DeviceIndex=0,SubnetId={},Groups={},AssociatePublicIpAddress=false",
            placement.subnet, placement.security_group
        );
        let tags = format!(
            "ResourceType=instance,Tags=[{{Key=Name,Value={name}}},{{Key={RESTORE_TAG},Value={marker}}}]"
        );
        let lookup = format!("Name=tag:{RESTORE_TAG},Values={marker}");
        let (image, source_vpc) = receipt.points[0]
            .identity
            .split_once(':')
            .ok_or("EC2 recovery image VPC is missing from the receipt")?;
        let subnets = self.run(
            cli,
            &self.region,
            &["ec2", "describe-subnets", "--subnet-ids", &placement.subnet],
        )?;
        let subnet = one(&subnets["Subnets"])?.ok_or("EC2 recovery subnet is missing")?;
        let vpc = required(&subnet, "VpcId")?;
        if subnet["SubnetId"] != placement.subnet
            || subnet["OwnerId"] != self.account
            || subnet["MapPublicIpOnLaunch"] != false
            || !ec2_id(vpc, "vpc-")
            || vpc == source_vpc
        {
            return Err("EC2 restore requires a distinct private recovery VPC".into());
        }
        self.security_group(cli, &self.region, &placement.security_group, vpc)?;
        let row = ensure(
            cli,
            || self.ec2(cli, &lookup),
            || {
                self.run(
                    cli,
                    &self.region,
                    &[
                        "ec2",
                        "run-instances",
                        "--count",
                        "1",
                        "--image-id",
                        image,
                        "--instance-type",
                        &placement.instance_type,
                        "--client-token",
                        marker,
                        "--network-interfaces",
                        &nic,
                        "--tag-specifications",
                        &tags,
                    ],
                )
            },
            |row| {
                if row["ImageId"] != image
                    || row["SubnetId"] != placement.subnet
                    || !has_tag(&row["Tags"], "Name", name)
                    || !has_tag(&row["Tags"], RESTORE_TAG, marker)
                    || !ec2_id(required(row, "InstanceId")?, "i-")
                {
                    return Err(
                        "EC2 restore target differs from the requested image or subnet".into(),
                    );
                }
                let done = state(required(&row["State"], "Name")?, "running", &["pending"])?;
                if done
                    && (row.get("PublicIpAddress").is_some()
                        || one(&row["SecurityGroups"])?
                            .is_none_or(|group| group["GroupId"] != placement.security_group)
                        || one(&row["NetworkInterfaces"])?
                            .is_none_or(|nic| !nic["Association"]["PublicIp"].is_null()))
                {
                    return Err(
                        "Restored EC2 instance differs from the configured private network".into(),
                    );
                }
                Ok(done)
            },
        )?;
        Ok(format!(
            "arn:aws:ec2:{}:{}:instance/{}",
            self.region,
            self.account,
            required(&row, "InstanceId")?
        ))
    }
}

fn has_tag(value: &Value, key: &str, wanted: &str) -> bool {
    value.as_array().is_some_and(|tags| {
        tags.iter()
            .any(|tag| tag["Key"] == key && tag["Value"] == wanted)
    })
}
