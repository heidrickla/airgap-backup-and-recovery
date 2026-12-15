# Protect a workload

Start in Inventory. Select the connection, check its identity and import the workloads you want to protect. Check backup access before adding a workload to a job. Use Restore to inspect a point and its destination. In a multi-system job, check the status of each member and the remaining catch-up window. A successful member does not cover a missing one.

## Choose a recovery method

| Data source | Capture | Recovery and limits |
|---|---|---|
| vCenter and standalone ESXi | [VMware image capture](NATIVE.md) or the configured engine job | VM placement and boot checks depend on the selected path. [OCI recovery](OCI.md) accepts eligible single-disk Linux images. |
| VMware Cloud Director, HPE Morpheus Enterprise on vSphere and VMware Cloud Foundation Automation | [Tenant-checked vSphere](TENANT-BACKUPS.md) | Keep ownership in the point. Recover to an isolated vSphere location and review registration with the control plane separately. |
| Proxmox VE, Hyper-V and Docker | [Native workload capture](NATIVE.md) | Provider-specific recovery to a new VM, container or volume. |
| oVirt, Red Hat Virtualization and Oracle Linux Virtualization Manager | [Native OVA export](OVIRT.md) | Confirm VM and disk UUIDs, store the closed appliance in Airgap, and stage a byte-verified OVA for isolated native import. |
| Ceph RBD, CephFS, LVM and ZFS | [Storage sources](INVENTORY.md) | Select a configured storage source. Check snapshot and data-read support for the backend. |
| Red Hat OpenStack Services on OpenShift and Virtuozzo Infrastructure | [Cinder volume protection](OPENSTACK.md) | Recover a detached volume. Change tracking depends on the driver and an intact baseline. |
| Amazon EC2, RDS SQL Server backup copy, RDS Oracle 19c, RDS PostgreSQL 12–18, Azure VMs, Azure PostgreSQL Flexible Server and Google Compute Engine | [Cloud resources](CLOUD.md) | The provider keeps the data. Airgap keeps a receipt. Recovery requires the provider point, account, keys and available service versions. |
| PostgreSQL 12–18, including RDS PostgreSQL and Azure PostgreSQL Flexible Server | [PostgreSQL logical backup](POSTGRESQL.md) | Airgap keeps an encrypted copy of one database's schema and data. Recover a verified archive and apply it to an isolated database using pg_restore. |
| Native SQL Server full backup file | [SQL Server export import](SQL-SERVER-EXPORT.md) | Airgap keeps the complete operator-produced backup file. Use SQL Server's media checks and rehearse a restore on an isolated instance. |
| Kubernetes and OpenShift Deployments and StatefulSets | [Configuration and CSI snapshot evidence](KUBERNETES.md) | Stage a workload draft and checked CSI references. Recovery of volume data depends on the original provider snapshots. |
| Read-only SMB and NFS mounts | [File tree capture](EXPORTS.md) | Restore a POSIX archive to staging. Use a server-side snapshot to capture a fixed point in time. |
| Legacy systems, business applications, SaaS, unsupported VM types and other databases | [Import an export](EXPORTS.md) from a trusted producer | Protect complete export files and recover a verified copy for the platform's own importer. The producer owns consistency, application log handling and export completeness. |
| SQLite in supported recovery points | [Select records](APPLICATION-RECOVERY.md) | Produce a separate SQLite database for review. |

## Assess coverage

Use [Workload protection](WORKLOAD-PROTECTION.md) to check age, history, missed jobs and verification evidence. For a provider receipt, verify the remote point still exists. An old, signed export remains old when it is imported today. A passing hash check proves that the captured bytes survived. Run an isolated application exercise before relying on the backup for service recovery.

## Export source labels

Choose the closest source label below for inventory and lineage. Complete-file imports share the same registration contract. Native oVirt appliances add a VM and disk identity check. The PostgreSQL and read-only share adapters use their own capture settings.

| Family | Accepted source labels |
|---|---|
| Virtualization | `vsphere`, `vcloud-director`, `vcf-automation`, `morpheus-enterprise`, `morpheus-vme`, `hyper-v`, `azure-local`, `nutanix-ahv`, `ovirt`, `rhv`, `oracle-linux-virtualization`, `platform9-pcd`, `proxmox`, `openshift-virtualization`, `openstack`, `sangfor-asv`, `scale-hypercore`, `vergeos`, `virtuozzo`, `xcp-ng`, `xenserver` |
| Cloud and disks | `ec2`, `azure-vm`, `gce`, `oci-vm`, `ebs`, `azure-disk`, `persistent-disk`, `block-device` |
| Servers and containers | `aix`, `linux`, `macos`, `windows`, `solaris`, `bsd`, `docker` |
| Files and objects | `smb`, `nfs`, `nas`, `s3`, `azure-blob`, `file-server`, `object-storage` |
| Databases | `oracle-rman`, `sap-hana`, `sap-oracle`, `sap-maxdb`, `sql-server`, `db2`, `mongodb`, `postgresql`, `mysql`, `rds`, `azure-postgresql`, `azure-sql`, `cloud-sql` |
| Applications and identity | `epic`, `exchange`, `sharepoint`, `active-directory`, `entra-id`, `microsoft-365`, `dynamics-365`, `salesforce` |
