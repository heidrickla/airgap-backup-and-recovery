# Airgap operator guides

Start with [installation and sign-in](SETUP.md). Open [Inventory](INVENTORY.md), check a system's backup access and add it to a job. Run one backup, find the point in Restore and recover a file to an isolated destination. Check [Reports](REPORTS.md) for systems that still lack a usable point.

![Airgap overview with an active backup, estimated completion, recent activity and protection status](images/console-overview.png)

## Set up a server

- [Debian and Ubuntu, source builds and upgrades](SETUP.md) and [Arch Linux](ARCH.md)
- [Service hardening](HARDENING.md), [signed updates for servers and workers](UPDATES.md) and [portable configuration](PORTABLE.md)
- [Prepare a repository and require approvals](REPOSITORY-SETUP.md), [add space](REPOSITORY-CAPACITY.md) and [choose primary storage and archive copies](INVENTORY.md#primary-storage-and-archive-copies)

## Run and monitor backups

- [Choose a protection method](WORKLOAD-CATALOG.md) and [compare supported workflows](COMPARISON.md)
- [Schedule and edit jobs](INVENTORY.md#schedule-and-run-a-backup-job), [follow inventory membership](MEMBERSHIP.md) and [monitor protection gaps](WORKLOAD-PROTECTION.md)
- [Read and schedule reports](REPORTS.md), [inspect offsite copies](INVENTORY.md#review-old-backups-in-b2) and [check recent operations](INVENTORY.md#monitor-and-test)
- [Roll up a synthetic full](SYNTHETIC-FULLS.md) or [start an independent workstation generation](WORKSTATION-INDEPENDENT-BACKUP.md)

## Protect systems and applications

| Source | Guide |
|---|---|
| Linux servers | [Connect, back up and rebuild a Linux server](LINUX-SERVER.md) |
| Virtual machines and containers | [Native capture](NATIVE.md), [VMware tenant context](TENANT-BACKUPS.md), [Hyper-V](HYPERV.md), [Proxmox storage](PROXMOX-STORAGE.md) and [oVirt appliances](OVIRT.md) |
| Amazon Web Services | [RDS and EC2](CLOUD.md#aws), [DynamoDB](DYNAMODB.md), [Redshift and Redshift Serverless](REDSHIFT.md), [EFS and FSx](AWS-FILES.md) |
| Microsoft Azure | [VMs and PostgreSQL Flexible Server](CLOUD.md#azure), [SQL Database and Cosmos DB](AZURE-MANAGED.md), [Azure Files](AZURE-FILES.md) |
| Google Cloud | [Compute Engine](CLOUD.md), [Cloud SQL](CLOUD-SQL.md), [Spanner](SPANNER.md) |
| Provider volumes and cloud services | [OpenStack and Virtuozzo](OPENSTACK.md) and [AWS, Azure and Google Cloud](CLOUD.md) |
| Files and applications | [SMB and NFS shares](FILE-SHARES.md), [export setup](EXPORTS.md), [legacy recovery formats](LEGACY-EXPORTS.md), [PostgreSQL](POSTGRESQL.md), [SQL Server](SQL-SERVER-EXPORT.md) and [Kubernetes and OpenShift configuration](KUBERNETES.md) |

## Rehearse recovery

- [Choose a point](INVENTORY.md#find-a-system-and-recover-a-point), [recover from an archive](INVENTORY.md#recover-from-an-archive) or [extract selected SQLite records](APPLICATION-RECOVERY.md)
- [Return a replica to production](REPLICATION.md), [restore to Oracle Cloud Infrastructure](OCI.md) or [run an isolated cleanroom plan](CLEANROOM.md)
- [Recover Active Directory and verify replication](DIRECTORY-RECOVERY.md)

For implementation details, see [the Console design](DESIGN.md), [the storage engine](ENGINE.md) and [the contributor checks](SETUP.md#contributing). Screenshots show sample systems and data.
