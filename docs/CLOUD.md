# Cloud protection

Enroll cloud resources in the site configuration and scan them from Inventory. A backup creates a provider-hosted recovery point. Airgap keeps its verified receipt in the encrypted repository. The provider controls data retention, encryption keys, quotas, and charges. Keep the recovery point and any keys it requires for as long as you need to restore it.

| Connection | Recovery point | Recovery target |
|---|---|---|
| Amazon RDS for SQL Server | Manual DB snapshot copied to a separate AWS Region using a customer-managed KMS key | New private RDS instance in the copy Region |
| Amazon RDS for Oracle 19c and PostgreSQL 12–18 | Manual DB instance snapshot | New private RDS instance in the source Region |
| Amazon EC2 | Private AMI and its EBS snapshots | New EC2 instance in a separate recovery VPC and private subnet |
| Azure Database for PostgreSQL Flexible Server | On-demand full backup, verified by exact name and completion time | New server in a distinct private virtual network |
| Azure Virtual Machines | Incremental snapshots of a deallocated VM's managed disks | New VM with disks at their original LUNs in a dedicated private network |
| Google Compute Engine | Machine image with the boot and persistent data disks | New VM in a separate VPC with a private NIC and no service account |

## Managed credentials and inventory

Install the current AWS CLI v2, Azure CLI, or Google Cloud CLI in a system executable directory. Prepare each credential profile separately in the operator-controlled home directory Airgap uses for that connection. AWS reads `.aws` and the named profile. Azure reads `.azure`. Google Cloud reads `.config/gcloud` and the named configuration and account. Grant the account access to the enrolled sources, the read and write APIs for recovery points, and the designated isolated recovery network. Give the AWS SQL Server copy principal permission to use the destination key and to describe it. Use a separate restricted identity for each site where practical.

Every target has an exact name and an immutable provider identity. For RDS this is `DbiResourceId`, for EC2 it is the instance ID, for Azure it is the VM ID or PostgreSQL server `systemData.createdAt`, and for Google Cloud it is the numeric instance ID. Scope fields bind requests and receipts to the AWS account and Region, Azure tenant and subscription, or Google Cloud project ID and number. Azure configurations use the public Azure cloud. AWS configurations use the commercial partition.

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
    {"kind": "ec2", "name": "i-0123456789abcdef0", "identity": "i-0123456789abcdef0"}
  ],
  "sql_copy": {
    "region": "us-west-2",
    "kms_key_arn": "arn:aws:kms:us-west-2:111122223333:key/00000000-0000-0000-0000-000000000001"
  },
  "rds_restore": {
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

Use `rds_oracle_19c` or `rds_postgres` for other RDS targets. A named destination `sql_copy.option_group` is required for SQL Server TDE or a source using a nondefault option group. Use regional `rds_restore` bindings with optional `option_group` and `parameter_group` for the restore settings. Check engine version and instance availability in the recovery Region. SQL Server copy transfers data across Regions and uses snapshots in both Regions. EC2 captures an EBS-backed workload without rebooting it. The resulting point is crash-consistent and covers the EBS disk set.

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

A VM target uses `kind: "vm"`. Its `vm_restore` block takes `resource_group`, `subnet_id`, `security_group_id`, and `prefix`. Enroll standalone standard VMs with managed disks and one NIC. Keep the VM deallocated throughout the snapshot operation. Restore creates new disks, a private NIC, and a specialized VM in the same Region. Flexible Server restores require a private source server, a delegated recovery subnet and a private DNS zone. The source server's on-demand backup must remain visible in Azure's backup inventory for verification and restore.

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

A recovery receipt records provider scope, the enrolled source identity, the point locator and the provider capture timestamp. Verification rereads the provider state and checks lineage and completion against the receipt. Restore submits a separate, named recovery target and confirms the configured network and provider state. Run guest and application checks on the recovered system before allowing access to production.

If a backup or restore times out, use the same request and destination to reconcile the provider resource. Check provider status, quotas, and access when the CLI reports a failure. Review any partially provisioned restore resources using the cloud console before deciding which resources to retain or remove. Cloud snapshots, images, transfer, IP networking, disks, and restored workloads can incur charges.
