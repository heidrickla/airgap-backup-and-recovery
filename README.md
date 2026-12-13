# Airgap Backup & Recovery

Airgap is a self-hosted web console and Rust engine for scheduling encrypted backups, tracking progress and restoring individual files or entire VMs.

The [engine](docs/ENGINE.md#the-store) stores duplicate chunks once and compresses new data before encryption. Backblaze B2 Object Lock can protect offsite copies from early deletion.

![Airgap overview showing a backup at 78%, its estimated finish time, 14 days of activity and protection status](docs/images/console-overview.png)

## Try it on Linux

For Debian 13 or Ubuntu 24.04 on x86-64, use the `airgap-debian-amd64` artifact from a successful CI run. Extract the `.deb` and matching `.sha256` into an empty directory and run these commands there.

```sh
sha256sum -c airgap-backup-and-recovery_*_amd64.deb.sha256 &&
sudo apt install ./airgap-backup-and-recovery_*_amd64.deb
```

The package installs the engine and console in `/usr/bin`. No compiler is required. You choose when to configure the server and enable backups. [Upgrading a manual install](docs/SETUP.md#move-an-existing-installation) or [building from source](docs/SETUP.md#build-from-source) is also supported.

Try a local hash benchmark without a VM, cloud account or backup credentials.

```sh
demo=$(mktemp -d)
AIRGAP_STATE_DIR="$demo" AIRGAP_WORKERS_CONF="$demo/workers.json" RAYON_NUM_THREADS=2 airgap-engine bench-hash
```

Look for `the selector would choose: cpu` after the throughput result. [Set up systemd, HTTPS and OpenID Connect](docs/SETUP.md) to run the console.

## From inventory to recovery

Import vCenter, standalone ESXi, Proxmox VE, Hyper-V, Docker and individual servers. Select a system to test access, edit its jobs or open a recovery point. The screenshots use sample systems.

![Inventory with seven sources, a selected VMware guest, its backup jobs, access checks and recovery options](docs/images/inventory.png)

- [Jobs](docs/INVENTORY.md#schedule-and-run-a-backup-job) keep running when a member is offline. A returning system can catch up inside the backup window.
- [Back up](docs/INVENTORY.md#vm-snapshot-consistency) lets you enable changed block tracking (CBT) and see whether the VM was powered off, quiesced or crash-consistent. [Storage snapshots](docs/INVENTORY.md#native-storage-sources) cover Ceph RBD, CephFS, thin LVM and ZFS.
- [Workstations](docs/INVENTORY.md#workstation) resume encrypted ZFS backups from checkpoints. Track throughput and estimated finish time on desktop or mobile.
- [Storage](docs/INVENTORY.md#primary-storage-and-archive-copies) supports local disks, NFS, SMB and Backblaze B2 with a working copy. Schedule B2 or Azure Blob Archive copies independently.
- [B2 archive](docs/INVENTORY.md#review-old-backups-in-b2) flags systems missing from inventory and exports a review without deleting data.
- [Restore](docs/INVENTORY.md#find-a-system-and-recover-a-point) opens the exact point you choose. Browse guest files, verify a snapshot, boot in isolation or export to KVM.

[Operations](docs/INVENTORY.md#monitor-and-test) brings together maintenance, diagnostics and action history. Right-click an inventory row or use its menu button on a phone.

## How Airgap compares

Airgap backs up the primary vCenter directly. Additional vCenters, standalone ESXi, Docker, Hyper-V and Proxmox VE use [backup services you configure](docs/INVENTORY.md#site-connections).

| Workflow | Airgap | Veeam Backup & Replication | NAKIVO Backup & Replication |
|---|---|---|---|
| VMware incremental backups | [vSphere CBT](docs/ENGINE.md#the-daily-backup-vadp) | [CBT](https://helpcenter.veeam.com/docs/vbr/userguide/changed_block_tracking.html) | [Changed blocks](https://helpcenter.nakivo.com/User-Guide/Content/Overview/Virtual-Machine-Backup.htm) |
| Start a VM from backup | [Isolated instant recovery](docs/ENGINE.md#instant-recovery) | [Instant Recovery](https://helpcenter.veeam.com/docs/vbr/userguide/instant_recovery.html) | [Flash Boot](https://helpcenter.nakivo.com/User-Guide/Content/Overview/Instant-VM-Recovery-Flash-Boot.htm) |
| Proxmox VE | [Mapped jobs](docs/COMPARISON.md#platforms-and-storage) today. Native backups coming soon. | [Native VM backup](https://helpcenter.veeam.com/docs/vbr/userguide/proxmox_ve.html) | [Native VM backup](https://helpcenter.nakivo.com/User-Guide/Content/Overview/Proxmox-VE-Backup.htm) |
| Enroll new VMs by rule | Coming soon | [Folders, clusters and tags](https://helpcenter.veeam.com/docs/vbr/userguide/backup_job_vms_vm.html) | [Policy rules](https://helpcenter.nakivo.com/User-Guide/Content/Overview/Policy-Based-Data-Protection.htm) |
| Replica failback | Coming soon | [Failback](https://helpcenter.veeam.com/docs/vbr/userguide/failback.html) | [VMware failback](https://helpcenter.nakivo.com/User-Guide/Content/Recovery/Planning-Disaster-Recovery/Replica-Failback-for-VMware/Replica-Failback-for-VMware.htm) |

“Coming soon” means planned, with no release date. [Compare backup and recovery workflows and see which systems need a backup service](docs/COMPARISON.md).

[Console tour](docs/INVENTORY.md) · [Engine](docs/ENGINE.md) · [Console design](docs/DESIGN.md) · [Contributing](docs/SETUP.md#contributing) · [MIT license](LICENSE) · [Credits](engine/NOTICE)
