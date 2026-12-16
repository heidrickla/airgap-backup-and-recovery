# Cloud protection

Enroll cloud resources in the site configuration and scan them from Inventory. Most jobs create a provider-hosted recovery point. Azure SQL Database and Cosmos DB jobs record an existing point. Their capture time stays tied to the provider's data. Airgap keeps its verified receipt in the encrypted repository. The provider controls data retention, encryption keys, quotas, and charges. Keep the recovery point and any keys it requires for as long as you need to restore it.

| Connection | Recovery point | Recovery target |
|---|---|---|
| [Amazon DynamoDB](DYNAMODB.md) | Full on-demand table backup | New table in the same account and Region |
| [Amazon Redshift](REDSHIFT.md) | Manual cluster snapshot or Serverless namespace snapshot | Use AWS to restore to a new private cluster or empty namespace |
| [Amazon EFS and FSx](AWS-FILES.md) | AWS Backup point for EFS, FSx for Windows, OpenZFS or eligible persistent Lustre | Use AWS Backup to restore to a new file system |
| [Azure SQL Database](AZURE-MANAGED.md) | Newest eligible Hot-tier long-term backup among approved names | Use Azure to restore a new database on a private logical server |
| [Azure Cosmos DB for NoSQL](AZURE-MANAGED.md) | Exact container restore time inside the regional continuous backup window | Use Azure to recover the selected container to a separate private account |
| [Google Cloud Spanner](SPANNER.md) | On-demand database backup with explicit retention | Use Spanner to restore as a new database |
| [Azure Files](AZURE-FILES.md) | Snapshot of one share | Copy the selected files manually from the checked snapshot |
| [Google Cloud SQL](CLOUD-SQL.md) | Standard on-demand backup of a primary | Restore manually to a new private instance with Cloud SQL |
| Amazon RDS for SQL Server | Manual DB snapshot copied to a separate AWS Region using a customer-managed KMS key | New private RDS instance in the copy Region |
| Amazon RDS for Oracle 19c and PostgreSQL 12–18 | Manual DB instance snapshot | New private RDS instance in the source Region |
| Amazon EC2 | Private AMI and its EBS snapshots | New EC2 instance in a separate recovery VPC and private subnet |
| Azure Database for PostgreSQL Flexible Server | On-demand full backup, verified by exact name and completion time | New server in a distinct private virtual network |
| Azure Virtual Machines | Incremental snapshots of a deallocated VM's managed disks | New VM with disks at their original LUNs in a dedicated private network |
| Google Compute Engine | Machine image with the boot and persistent data disks | New VM in a separate VPC with a private NIC and no service account |

## Managed credentials and inventory

Install the current AWS CLI v2, Azure CLI, or Google Cloud CLI in a system executable directory. Prepare each credential profile separately in the operator-controlled home directory Airgap uses for that connection. AWS reads `.aws` and the named profile. Azure reads `.azure`. Google Cloud reads `.config/gcloud` and the named configuration and account. Grant the account access to the enrolled sources, the read and write APIs for recovery points, and the designated isolated recovery network. Give the AWS SQL Server principal permission to use the destination key for copy and restore. Give the principal that verifies receipts permission to describe that key. Use a separate restricted identity for each site where practical.

Enroll the resource's exact name and identity. Use the DB resource ID for RDS, instance ID for EC2 and table ID for DynamoDB. On Azure, use the VM ID, the PostgreSQL server creation time or both creation times for the storage account and share. On Google Cloud, record the numeric Compute Engine instance ID or the creation time of the Cloud SQL instance. Each connection also identifies the AWS account and Region, Azure tenant and subscription or Google Cloud project ID and number. The adapters use commercial AWS and public Azure.

These examples show the `cloud` settings under the connection's `native` configuration. Add restore bindings for the workloads you want to recover. Use a separate recovery VPC or virtual network and restrict its connectivity to production. Destination names start with the configured prefix followed by a hyphen.

### AWS

```json
{
  "provider": "aws",
  "auth_home": "/var/lib/airgap/cloud/aws",
  "profile": "airgap-production",
  "account": "111122223333",
  "region": "us-east-1",
  "targets": [
    {"kind": "rds_sql_server", "name": "inventory-sql", "identity": "db-ABCDEFGHIJKLMNOPQRSTUVWXYZ"},
    {"kind": "rds_oracle_19c", "name": "inventory-oracle", "identity": "db-BCDEFGHIJKLMNOPQRSTUVWXYZA"},
    {"kind": "rds_postgres", "name": "inventory-pg", "identity": "db-CDEFGHIJKLMNOPQRSTUVWXYZAB"},
    {"kind": "ec2", "name": "i-0123456789abcdef0", "identity": "i-0123456789abcdef0"}
  ],
  "sql_copy": {
    "region": "us-west-2",
    "kms_key_arn": "arn:aws:kms:us-west-2:111122223333:key/00000000-0000-0000-0000-000000000001"
  },
  "rds_restore": {
    "us-east-1": {"subnet_group": "airgap-recovery", "security_group": "sg-1123456789abcdef0", "prefix": "recovery"},
    "us-west-2": {"subnet_group": "airgap-recovery", "security_group": "sg-0123456789abcdef0", "prefix": "recovery"}
  },
  "ec2_restore": {
    "subnet": "subnet-0123456789abcdef0",
    "security_group": "sg-0123456789abcdef0",
    "instance_type": "t3.medium",
    "prefix": "recovery"
  }
}
```

Use the source DB instance's `DbiResourceId`. Record the engine and version alongside the configuration so you can check that the snapshot's major version and instance class are available in the recovery Region.

```sh
aws rds describe-db-instances --profile airgap-production --region us-east-1 \
  --db-instance-identifier inventory-sql \
  --query 'DBInstances[0].{Identity:DbiResourceId,Engine:Engine,Version:EngineVersion,Class:DBInstanceClass}'
```

- SQL Server. Airgap creates a manual snapshot in the source Region and copies it to a different Region in the same AWS account. Supply the destination Region's enabled customer-managed symmetric encryption key. Set `sql_copy.option_group` to a compatible destination option group for TDE or a nondefault source option group. The copy has a separate creation time. Airgap records the original capture time and checks the source instance identity, source snapshot ARN, encryption, key status and configured option group. Keep the original snapshot when RDS omits the source instance ID from the copy description. Airgap needs the original snapshot to prove the copy's lineage in that case. [AWS snapshot copy](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/USER_CopySnapshot.html), [AWS snapshot metadata](https://docs.aws.amazon.com/AmazonRDS/latest/APIReference/API_DBSnapshot.html), [AWS KMS key metadata](https://docs.aws.amazon.com/kms/latest/APIReference/API_DescribeKey.html)
- Oracle and PostgreSQL. The Oracle binding covers standard Enterprise Edition and Standard Edition 2 instances on 19c, including the CDB engine identifiers. The PostgreSQL binding covers standard RDS PostgreSQL DB instances on majors 12 through 18 where AWS still offers the relevant version. Airgap creates one manual DB instance snapshot in the source Region. AWS determines version availability, Extended Support eligibility, storage encryption and retention for the configured source. Manual snapshots stay until removed. Snapshot creation can briefly suspend I/O in Single-AZ deployments and SQL Server Multi-AZ deployments. PostgreSQL snapshot restores may omit unlogged table data. Aurora and RDS Multi-AZ DB cluster snapshots use separate provider APIs. [AWS manual DB snapshots](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/USER_CreateSnapshot.html), [AWS PostgreSQL release calendar](https://docs.aws.amazon.com/AmazonRDS/latest/PostgreSQLReleaseNotes/postgresql-release-calendar.html)
- RDS restore. Precreate a separate recovery VPC with a complete DB subnet group and a security group dedicated to recovery. Configure `rds_restore` in the Region where the receipt's snapshot resides. Set optional `option_group` and `parameter_group` for settings the recovered database requires, including any persistent engine options. Airgap creates a new instance with public access disabled, then checks the available instance's VPC, subnet group, security group, engine and major version. The provider may select a supported minor version. [AWS RDS restore networking and engine options](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/USER_RestoreFromSnapshot.html)

EC2 captures an EBS-backed workload without rebooting it. The resulting point is crash-consistent and covers the EBS disk set.

### Azure

```json
{
  "provider": "azure",
  "auth_home": "/var/lib/airgap/cloud/azure",
  "tenant": "00000000-0000-0000-0000-000000000013",
  "subscription": "00000000-0000-0000-0000-000000000012",
  "region": "eastus",
  "targets": [
    {"kind": "postgres", "resource_group": "prod", "name": "inventory-db", "identity": "2026-12-15T19:20:21.123Z"}
  ],
  "postgres_restore": {
    "resource_group": "recovery",
    "subnet_id": "/subscriptions/00000000-0000-0000-0000-000000000012/resourceGroups/recovery/providers/Microsoft.Network/virtualNetworks/isolated/subnets/db",
    "private_dns_zone_id": "/subscriptions/00000000-0000-0000-0000-000000000012/resourceGroups/recovery/providers/Microsoft.Network/privateDnsZones/recovery.postgres.database.azure.com",
    "prefix": "recovery"
  }
}
```

Set `identity` to the exact `systemData.createdAt` value returned by Azure for the enrolled Flexible Server. A same-name replacement must be enrolled as a separate identity.

```sh
subscription=00000000-0000-0000-0000-000000000012
source_server_resource_id="/subscriptions/${subscription}/resourceGroups/prod/providers/Microsoft.DBforPostgreSQL/flexibleServers/inventory-db"
az rest --subscription "$subscription" --method get \
  --url "https://management.azure.com${source_server_resource_id}?api-version=2025-08-01" \
  --query systemData.createdAt --output tsv
```

Flexible Server backup creates a named on-demand full backup. Airgap verifies the backup type, resource ID and exact completion timestamp after the provider finishes it. Verification and restore require the original server identity and that backup to remain visible. The normal Flexible Server backup retention window is 7–35 days. The receipt does not extend it. [Azure on-demand backups](https://learn.microsoft.com/en-us/rest/api/postgresql/backups-automatic-and-on-demand/create?view=rest-postgresql-2025-08-01), [Azure backup inventory](https://learn.microsoft.com/en-us/rest/api/postgresql/backups-automatic-and-on-demand/list-by-server?view=rest-postgresql-2025-08-01), [Azure retention](https://learn.microsoft.com/en-us/azure/postgresql/backup-restore/concepts-backup-restore)

For restore, enroll a source server with private VNet integration and precreate a distinct recovery VNet in the same subscription and Region. Delegate the recovery subnet to `Microsoft.DBforPostgreSQL/flexibleServers` and link the configured private DNS zone to the recovery VNet. Give the Airgap principal read access to the VNet and subnet and permission to provision the Flexible Server with those network resources. Airgap submits an ARM point-in-time restore using the verified backup's completion time, then reads back the new server's state and network. Restore uses Azure's documented full-backup timestamp and depends on the provider's backup availability. [Azure restore from a full backup](https://learn.microsoft.com/en-us/azure/postgresql/backup-restore/how-to-restore-full-backup), [Azure private networking](https://learn.microsoft.com/en-us/azure/postgresql/network/concepts-networking-private)

A VM target uses `kind: "vm"`. Its `vm_restore` block takes `resource_group`, `subnet_id`, `security_group_id`, and `prefix`. Enroll standalone standard VMs with managed disks and one NIC. Keep the VM deallocated throughout the snapshot operation. Restore creates new disks, a private NIC, and a specialized VM in the same Region.

### Google Cloud

```json
{
  "provider": "gcp",
  "auth_home": "/var/lib/airgap/cloud/gcp",
  "configuration": "airgap-production",
  "account": "backup@example.test",
  "project": "example-production",
  "project_number": "1122334455",
  "targets": [
    {"zone": "us-central1-a", "name": "inventory-vm", "identity": "123456789"}
  ],
  "restore": {
    "zone": "us-central1-b",
    "subnet": "projects/example-production/regions/us-central1/subnetworks/isolated",
    "prefix": "recovery"
  }
}
```

Google Cloud backups require one VM NIC and persistent boot and data disks. Store recovery VM dependencies in the designated recovery network. The machine image captures the source guest configuration as well as disk data.

## Verification and retries

For Azure SQL Database and Cosmos DB, choose Record point in Inventory. The check leaves Azure's backup schedule and retention unchanged. For sources that create a backup, use Back up now. Add either kind of source to a job for repeated checks.

Each encrypted receipt identifies the account, source, provider recovery point and original capture time. In Inventory, open the point and choose Check provider snapshot. After a successful check, reopen the point and match the displayed provider identifiers. Cloud point details show UTC, including the date. Keep fractional seconds in exact restore timestamps. Follow the linked service guide for manual recovery. If Restore in cloud is available, choose a separate, unused target. Check the restored data, application and access controls before reconnecting clients.

If a scheduled backup times out, open the job and choose `Retry unsuccessful systems` for the same run. This preserves the request's provider snapshot name. For an aborted restore, open the same recovery point and use the same destination name. Airgap checks the existing provider resource before issuing a write. Check provider status, quotas, and access when the CLI reports a failure. Review any partially provisioned restore resources using the cloud console before deciding which resources to retain or remove. Cloud snapshots, images, transfer, IP networking, disks, and restored workloads can incur charges.

DynamoDB, Redshift, Spanner, Cloud SQL and Azure Files persist a small request record under `/var/lib/airgap-console` before sending a create request. Keep this directory across upgrades and restarts. Use one submitting console per job. If the reply is lost, retry the original run. Airgap looks for the same resource without submitting the request again. A missing resource may still be appearing in provider inventory. Review the provider's operation history before starting another run. A damaged or conflicting record stops that request. Preserve it for review.

## Local provider fixtures

Run this command from the source tree. Local tests use synthetic AWS, Azure and Google Cloud responses. They check request construction and reconciliation. They do not establish live access or prove that the restored application works.

```sh
cargo test --locked --manifest-path console/Cargo.toml sources::cloud
```

The fixtures check native create, verify and private restore requests. They simulate a lost CLI response after provider submission, repeat the same request, and check that each provider write happens once. The identity cases cover an unrelated snapshot, a disabled encryption key, a changed restore engine, a replaced Azure server and an out-of-scope backup continuation. Live recovery adds provider-specific permissions, version and network availability, and guest-level database validation.
