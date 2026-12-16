# Protect a workload

Start in Inventory. Select the connection, check its identity and import the workloads you want to protect. Check backup access before adding a workload to a job. Use Restore to inspect a point and its destination. In a multi-system job, check the status of each member and the remaining catch-up window. A successful member does not cover a missing one.

## Choose a recovery method

| Data source | Capture | Recovery and limits |
|---|---|---|
| vCenter and standalone ESXi | The primary [VMware engine](ENGINE.md#the-daily-backup-vadp) can use CBT. Additional vCenter and standalone ESXi use [native snapshot exports](NATIVE.md). | Recover to a separate VM using the selected path. [OCI recovery](OCI.md) accepts eligible single-disk Linux engine points. |
| VMware Cloud Director, HPE Morpheus Enterprise on vSphere and VMware Cloud Foundation Automation | [Tenant-checked vSphere capture](TENANT-BACKUPS.md) binds the tenant's workload to an exact vSphere guest. | Recover to a configured isolated vSphere location. Review registration with the control plane separately. |
| Proxmox VE | [QEMU and LXC bundles](NATIVE.md#proxmox-ve) or [coordinated VM and disk capture](PROXMOX-STORAGE.md) on supported storage. | Restore to a new VMID on a configured node. |
| Hyper-V | [Host-side VM export](HYPERV.md) through the Windows receiver. | Verify the export and import a new stopped VM with disconnected network adapters. |
| Docker | [Native capture](NATIVE.md) of a stopped container, its image, configuration and supported local volumes. | Restore to a new container name and volumes. |
| oVirt, Red Hat Virtualization and Oracle Linux Virtualization Manager | Import a powered-off VM's [native OVA](OVIRT.md) after the Manager completes the export. Airgap checks VM and disk UUIDs. | Stage a byte-verified OVA for isolated import through the target Manager. |
| Ceph RBD, CephFS, LVM and ZFS | [Storage sources](INVENTORY.md) | Select a configured storage source. Check snapshot and data-read support for the backend. |
| Red Hat OpenStack Services on OpenShift 18 | [Cinder snapshots with Ceph RBD differences](OPENSTACK.md#red-hat-openstack-on-openshift-18). Read the full snapshot when the exact baseline or diff is unavailable. | Restore a new detached volume through Glance and Cinder and verify its bytes by readback. |
| Virtuozzo Infrastructure 7.3 and later | [Managed Cinder backup](OPENSTACK.md#virtuozzo-infrastructure-73-and-later) or [native Nova export CBT](OPENSTACK.md#native-virtuozzo-changed-block-tracking) for an active VM with one Cinder volume and the export extension. | Restore a new detached volume. Managed backups keep their data at the provider. Native points keep encrypted disk data in Airgap and verify restored bytes. |
| Amazon DynamoDB | [Full table backup](DYNAMODB.md) in AWS, pinned to the table ID and backup ARN. | Restore as a new table in the same account and Region. Review access and dependent services separately. |
| Amazon EFS and FSx | [AWS Backup vault point](AWS-FILES.md) for EFS, FSx for Windows, OpenZFS and supported persistent Lustre. | Restore a new file system in AWS. FSx for ONTAP volume backups require a separate workflow. |
| Amazon Redshift and Redshift Serverless | [Manual cluster or namespace snapshot](REDSHIFT.md). | Use AWS for recovery. A Serverless restore overwrites the destination, so create a new empty namespace first. |
| Azure SQL Database and Cosmos DB for NoSQL | [Record a provider-managed point](AZURE-MANAGED.md) using approved SQL backup names or the container restore window. | Use Azure to recover to a new database or private account. Keep the backing data and keys available. |
| Google Cloud Spanner | [On-demand backup](SPANNER.md) of an enrolled database. | Use Spanner to restore a new database on a compatible instance. |
| Google Cloud SQL for MySQL, PostgreSQL and SQL Server | [Standard on-demand backup](CLOUD-SQL.md) for the enrolled primary. | Check the exact backup ID and description in Airgap. Use Cloud SQL to restore to a new private instance. |
| Azure Files | [Azure Resource Manager snapshot](AZURE-FILES.md) of the enrolled share. | Check the exact snapshot time in Airgap. Copy files from the snapshot using a private Azure Files client. |
| Amazon EC2, Azure VMs and Google Compute Engine | [Provider-managed images or disk snapshots](CLOUD.md). | Recover into a configured private network. Airgap retains the receipt. The provider retains the data. |
| RDS SQL Server | [Manual snapshot copied to another AWS Region](CLOUD.md#aws) in the same account with an enabled destination customer-managed key. | Restore a new private instance in the copy Region. Retain the destination key and copy and keep the source snapshot when it is required to establish lineage. |
| RDS Oracle 19c and RDS PostgreSQL 12–18 | [Manual DB instance snapshots](CLOUD.md#aws). | Restore a new private instance in the source Region, subject to the provider's supported engine versions. |
| Azure Database for PostgreSQL Flexible Server | [Named full backup in Azure](CLOUD.md#azure). Verify its exact completion timestamp. | Restore a new Flexible Server at the recorded time into a distinct private virtual network in the same Region and subscription. |
| PostgreSQL 12–18, including RDS PostgreSQL and Azure PostgreSQL Flexible Server | [Logical backup](POSTGRESQL.md) of one database's schema and data in an encrypted Airgap archive. | Apply the staged archive to an isolated database using `pg_restore`. Retain separate evidence for roles, tablespaces and point-in-time recovery. |
| Native SQL Server full backup file | [SQL Server export import](SQL-SERVER-EXPORT.md) | Airgap keeps the complete operator-produced backup file. Use SQL Server's media checks and rehearse a restore on an isolated instance. |
| Kubernetes and OpenShift Deployments and StatefulSets | [Configuration and CSI snapshot evidence](KUBERNETES.md) scoped to a pinned namespace and workload. | Stage configuration and checked snapshot references. Recover persistent volume data through the CSI provider while the snapshots remain available. |
| Microsoft Active Directory | [Forest discovery and point-age and retention assessment](WORKLOAD-PROTECTION.md#discover-an-active-directory-forest). Exact VMware mappings support eligible controller backups and scoped automatic enrollment. | [Signed directory recovery](DIRECTORY-RECOVERY.md) checks a scoped clean promotion or first-controller recovery plan in isolation. The review verifies directory evidence separately from backup coverage. |
| Read-only SMB and NFS mounts | [File tree capture](FILE-SHARES.md) | Restore a POSIX archive to staging. Use a server-side snapshot to capture a fixed point in time. |
| Citrix XenServer and XCP-ng, AIX and Solaris | [Register a native export](LEGACY-EXPORTS.md) | Stage a VM appliance, system image, volume group or full filesystem stream for the platform's importer. Preserve the installation media, encryption keys and hardware requirements separately. |
| Legacy systems, business applications, SaaS, unsupported VM types and other databases | [Import an export](EXPORTS.md) from a trusted producer | Protect complete export files and recover a verified copy for the platform's own importer. The producer owns consistency, application log handling and export completeness. |
| SQLite in supported recovery points | [Select records](APPLICATION-RECOVERY.md) | Produce a separate SQLite database for review. |

## Assess coverage

Use [Workload protection](WORKLOAD-PROTECTION.md) to check age, history, missed jobs and verification evidence. For a provider receipt, verify the remote point still exists. An old, signed export remains old when it is imported today. A passing hash check proves that the captured bytes survived. [Reports](REPORTS.md) tracks observed protection outcomes, history and unknowns. Use an isolated application exercise to assess service recovery.

## Recovery evidence

For registered exports, recovery checks the enrolled provider, saved format and source before offering a staged file. A changed enrollment can still leave the historical point visible for verification. Restore the original enrollment to stage that point. The filename extension helps the operator choose the importer. Only a recovery rehearsal on the target platform can establish whether it boots or the application opens.

In an isolated Windows Server 2025 domain, the [directory exercises](DIRECTORY-RECOVERY.md#rehearsal-scope) covered a clean promotion and a first-controller restore from Windows Server Backup to a blank UEFI VM. The recovered controller and a fresh peer replicated both ways across all five partitions. A signed retirement accounted for the missing original controller. The console showed verified domain recovery separately from unknown backup coverage. Separate exercises verified one child-domain repair and a partial repair across two of three domains. Physical hardware, a full multi-domain rebuild and production cutover still need separate exercises.

The local [PostgreSQL release matrix](POSTGRESQL.md#run-the-local-release-matrix) exercised stock servers from 12 through 18 and verified data after logical restore. The [oVirt appliance workflow](OVIRT.md#verify-and-restore) was exercised in isolated recovery. The [comparison](COMPARISON.md#recovery-exercises) lists the boundaries of those exercises and of local cloud and tenant adapter fixtures.

## Export source labels

Choose the closest source label below for inventory and lineage. Complete-file imports share the same registration contract. For Kubernetes and OpenShift, enroll a [pinned projection](KUBERNETES.md) before capture. A generic bundle cannot replace that projection. Native oVirt appliances add a VM and disk identity check. The PostgreSQL and read-only share adapters use their own capture settings.

| Family | Accepted source labels |
|---|---|
| Virtualization | `vsphere`, `vcloud-director`, `vcf-automation`, `morpheus-enterprise`, `morpheus-vme`, `hyper-v`, `azure-local`, `nutanix-ahv`, `ovirt`, `rhv`, `oracle-linux-virtualization`, `platform9-pcd`, `proxmox`, `openshift-virtualization`, `openstack`, `sangfor-asv`, `scale-hypercore`, `vergeos`, `virtuozzo`, `xcp-ng`, `xenserver` |
| Cloud and disks | `ec2`, `azure-vm`, `gce`, `oci-vm`, `ebs`, `azure-disk`, `persistent-disk`, `block-device` |
| Servers and containers | `aix`, `linux`, `macos`, `windows`, `solaris`, `bsd`, `docker` |
| Cluster workload projections | `kubernetes`, `openshift` |
| Files and objects | `smb`, `nfs`, `nas`, `s3`, `azure-blob`, `file-server`, `object-storage` |
| Databases | `oracle-rman`, `sap-hana`, `sap-oracle`, `sap-maxdb`, `sql-server`, `db2`, `mongodb`, `postgresql`, `mysql`, `rds`, `azure-postgresql`, `azure-sql`, `cloud-sql` |
| Applications and identity | `epic`, `exchange`, `sharepoint`, `active-directory`, `entra-id`, `microsoft-365`, `dynamics-365`, `salesforce` |
