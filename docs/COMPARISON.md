# Airgap, Veeam and NAKIVO

This guide compares administrator workflows in Airgap with [Veeam Backup & Replication 13](https://helpcenter.veeam.com/docs/vbr/userguide/workloads.html) and [NAKIVO Backup & Replication](https://helpcenter.nakivo.com/User-Guide/Content/Deployment/System-Requirements/Supported-Platforms.htm). The vendor links describe supported configurations. Availability varies with the platform, product version and license. Airgap runs independently of both products.

The source build includes changes newer than the published package. Verify your installed build and the prerequisites for each workflow.

## Day-to-day administration

| Task | Airgap today | Veeam | NAKIVO |
|---|---|---|---|
| Include machines in a job | Choose individual systems from Inventory. Add or remove members, edit schedules, clone or pause a job. | [Containers and tags can enroll new VMs](https://helpcenter.veeam.com/docs/vbr/userguide/backup_job_vms_vm.html) | [Policies match workload attributes](https://helpcenter.nakivo.com/User-Guide/Content/Overview/Policy-Based-Data-Protection.htm) |
| Back up changed VMware blocks | Use [CBT and a vSphere snapshot](ENGINE.md#the-daily-backup-vadp). The point records the guest state separately. | [vSphere CBT](https://helpcenter.veeam.com/docs/vbr/userguide/changed_block_tracking.html) | [Block-level incrementals](https://helpcenter.nakivo.com/User-Guide/Content/Overview/Virtual-Machine-Backup.htm) |
| Make a second copy | Test and schedule B2 or Azure Blob Archive copies separately from the backup job. | [Backup copy jobs](https://helpcenter.veeam.com/docs/vbr/userguide/about_backup_copy.html) | [Backup copy jobs](https://helpcenter.nakivo.com/User-Guide/Content/Overview/Backup-Copy.htm) |
| Verify a VM | Select an exact point, verify its data or boot it on an isolated network and check the guest heartbeat. | [SureBackup and manual verification](https://helpcenter.veeam.com/docs/vbr/userguide/recovery_verification_overview.html) | [VM verification](https://helpcenter.nakivo.com/User-Guide/Content/Overview/VM-Verification.htm) |
| Start from a backup | [Run a VM from its snapshot over NFS](ENGINE.md#instant-recovery). Move it to a datastore while running or tear it down. | [Instant Recovery to vSphere](https://helpcenter.veeam.com/docs/vbr/userguide/instant_recovery.html) | [Flash Boot](https://helpcenter.nakivo.com/User-Guide/Content/Overview/Instant-VM-Recovery-Flash-Boot.htm) |
| Restore selected data | [Download a guest file](INVENTORY.md#download-a-file-from-a-vm), stage archive members or recover selected workstation paths. | [Application items with Veeam Explorers](https://helpcenter.veeam.com/docs/vbr/userguide/restore_veeam_explorers.html) | [Exchange object recovery](https://helpcenter.nakivo.com/User-Guide/Content/Recovery/Granular-Recovery/Object-Recovery-for-Microsoft-Exchange/Object-Recovery-for-Microsoft-Exchange.htm) |

The [Jobs view](INVENTORY.md#schedule-and-run-a-backup-job) records a result for each member. When a machine is offline, the other members proceed. A missing member can retry automatically during the window. An administrator can retry eligible failures individually. If a submission’s outcome is unknown, review the receipt before attempting it again.

[Operations](INVENTORY.md#monitor-and-test) collects maintenance tasks, diagnostics, recovery tools and action history. The status API reports protection and copy state. [B2 archive](INVENTORY.md#review-old-backups-in-b2) groups versions by system, distinguishes shared packs from recovery points and exports a filtered review. A missing inventory name calls for checking renames and moves before deciding what to retire.

## Platforms and storage

Inventory can discover an object before Airgap has access to back it up. [Backup access](INVENTORY.md#access-and-discovery-checks) tests the service assigned to that object. Administrators sign in separately through OpenID Connect.

| Source | What Airgap can capture and recover today |
|---|---|
| Primary vCenter | Native VMware snapshots, CBT, proxies and network readers. Restore to a separate powered-off VM, recover guest files or check the latest snapshot for KVM migration. [Windows preparation](ENGINE.md#make-ready) covers VirtIO storage drivers and boot settings. [KVM export](ENGINE.md#restore-for-kvm) produces disks and libvirt XML. |
| Additional vCenter and standalone ESXi | [Snapshot export](NATIVE.md) and restore as a new isolated VM. These exports read a full point. The primary vCenter path supports CBT. |
| Proxmox VE | [Native bundles](NATIVE.md) for QEMU VMs and LXC containers. Recover to a new VMID on a configured node. A standalone disk capture alone does not contain a guest configuration. |
| Docker | [Stopped containers](NATIVE.md) with their image, configuration and plain local volumes. Restore to a new name and volumes. |
| Hyper-V | [Provider export](HYPERV.md) with VM settings and the virtual disk chain. The receiver verifies the files before importing a disconnected, stopped copy. Test on your Windows host before relying on this workflow. |
| Individual servers and other workloads | Discover systems and [map them to provisioned services](INVENTORY.md#site-connections). Each mapped service owns its capture and recovery. |
| Linux workstations | [Held ZFS snapshots](SETUP.md#workstation-backups), restartable encrypted packs, adaptive uploads, exact B2 version checks and sparse file recovery. A reporting connection shows points. With backup controls enabled, administrators can start a backup, scrub the latest point and stage selected paths. |
| Ceph and local storage | [Ceph RBD and LVM thin](INVENTORY.md#native-storage-sources) capture volume images. CephFS and mounted ZFS datasets capture regular files. Replacing a logical source starts a new baseline and retains earlier points. |
| Windows files | The separate [NTFS helper](../tools/airgap-ntfs/README.md) stages files from an existing VSS shadow copy and can reuse data from a verified baseline. |

The [engine store](ENGINE.md#the-store) deduplicates chunks, compresses them with zstd and encrypts them with XChaCha20-Poly1305. One primary target can be local storage, a mounted NFS or SMB share, or B2 with an online working copy and verified remote commit. Workstation packs, VM exports and mapped services use their own destinations. [Archive recovery](INVENTORY.md#recover-from-an-archive) stages a set before browsing. Rehydrate offline Azure blobs first.

## Additional workflows in the source build

These workflows are available in this checkout. The v0.1.1 package predates them. Check provider requirements before scheduling a production job.

| Workflow | What an administrator can do | Comparable workflow |
|---|---|---|
| [Automatic membership](MEMBERSHIP.md) | Include vCenter folders, clusters and tags. Preview exclusions and changes before saving. | [Veeam containers](https://helpcenter.veeam.com/docs/vbr/userguide/backup_job_vms_vm.html) and [NAKIVO policies](https://helpcenter.nakivo.com/User-Guide/Content/Overview/Policy-Based-Data-Protection.htm) |
| [Native capture](NATIVE.md) | Verify the provider and workload identity, capture the bundle, verify it and restore a new isolated copy. See the provider limits above. | Proxmox VM protection in [Veeam](https://helpcenter.veeam.com/docs/vbr/userguide/proxmox_ve.html) and [NAKIVO](https://helpcenter.nakivo.com/User-Guide/Content/Overview/Proxmox-VE-Backup.htm) |
| [Portable configuration](PORTABLE.md) | Export encrypted settings, verify an archive and prepare a rebuild in an empty directory. Supply credentials, storage and the repository key separately. | [Veeam configuration backup](https://helpcenter.veeam.com/docs/vbr/userguide/vbr_config.html) and [NAKIVO Self-Backup](https://helpcenter.nakivo.com/User-Guide/Content/Overview/Self-Backup-Feature.htm) |
| [Repository setup and approvals](REPOSITORY-SETUP.md) | Inspect storage, prepare a private store, check B2 retention capabilities and require independent review for selected actions. The local store still depends on host access controls. | [Veeam hardened repositories](https://helpcenter.veeam.com/docs/vbr/userguide/hardened_repository.html) and [four-eyes authorization](https://helpcenter.veeam.com/docs/vbr/userguide/four_eyes_authorization.html) |
| [Coordinated VM snapshots](PROXMOX-STORAGE.md) | On Proxmox VE, capture a QEMU VM’s configuration and supported Ceph RBD, LVM-thin and ZFS disks together. A running guest needs the guest agent for freeze and thaw. | Backup from storage snapshots in [Veeam](https://helpcenter.veeam.com/docs/vbr/userguide/backup_from_storage_snapshots.html) and [NAKIVO](https://helpcenter.nakivo.com/User-Guide/Content/Overview/Backup-from-Storage-Snapshots.htm) |
| [Placement and capacity](REPOSITORY-CAPACITY.md) | Add up to 16 extra filesystems to one working repository. Place new packs by free space after reserves, pause writes and forecast backup days from measured growth. | [Veeam scale-out](https://helpcenter.veeam.com/docs/vbr/userguide/backup_repository_sobr.html) and [NAKIVO federated repositories](https://helpcenter.nakivo.com/User-Guide/Content/Deployment/Architecture/Federated-Repository.htm) |
| [Application recovery](APPLICATION-RECOVERY.md) | Open a SQLite database and its matching write-ahead log from one recovery point. Export selected rows to a verified, separate database. | [Veeam Explorers](https://helpcenter.veeam.com/docs/vbr/userguide/restore_veeam_explorers.html) and [NAKIVO Exchange objects](https://helpcenter.nakivo.com/User-Guide/Content/Recovery/Granular-Recovery/Object-Recovery-for-Microsoft-Exchange/Object-Recovery-for-Microsoft-Exchange.htm) |
| [Synthetic fulls](SYNTHETIC-FULLS.md) | Each point contains a complete recovery map. Extend existing VM or workstation protection without another source read. | [Veeam synthetic full backups](https://helpcenter.veeam.com/docs/vbr/userguide/synthetic_full_hiw.html) |
| [Replication and failback](REPLICATION.md) | Prepare a Proxmox VE QEMU or supported VMware replica, drill in isolation, perform a planned cutover and return changes to a fresh VM. Both sites must be reachable. | VMware failback in [Veeam](https://helpcenter.veeam.com/docs/vbr/userguide/failback.html) and [NAKIVO](https://helpcenter.nakivo.com/User-Guide/Content/Recovery/Planning-Disaster-Recovery/Replica-Failback-for-VMware/Replica-Failback-for-VMware.htm) |

## Scope and deployment

Replica cutover and return use full copies and coordinated guest shutdowns. The VMware path supports two separately enrolled standalone hosts, either direct or managed by vCenter outside a cluster. See [VMware prerequisites and test scope](REPLICATION.md#vmware-vsphere). Application recovery covers SQLite exports. Check the guides for storage, guest and receiver prerequisites before enabling a job.

Keep a recoverable copy of your repository key, site configuration and service definitions separate from the backup server. The [setup guide](SETUP.md) lists the files and dependencies.
