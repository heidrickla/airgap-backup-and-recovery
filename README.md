# Airgap Backup & Recovery

Airgap is a self-hosted web console and Rust engine for scheduling encrypted backups, tracking progress and restoring individual files or entire VMs.

The [engine](docs/ENGINE.md#the-store) stores duplicate chunks once and compresses new data before encryption. Backblaze B2 Object Lock can protect offsite copies from early deletion.

![Airgap overview showing a backup at 78%, its estimated finish time, 14 days of activity and protection status](docs/images/console-overview.png)

## Try it on Linux

Choose the Debian package for a backup server or Cargo for a local build.

### Debian or Ubuntu package

Before replacing an existing installation, follow the [upgrade steps](docs/SETUP.md#move-an-existing-installation).

On Debian 13 or Ubuntu 24.04 for x86-64, download the [Debian package](https://github.com/heidrickla/airgap-backup-and-recovery/releases/download/v0.1.1/airgap-backup-and-recovery_0.1.1-1_amd64.deb) and its [SHA-256 checksum](https://github.com/heidrickla/airgap-backup-and-recovery/releases/download/v0.1.1/airgap-backup-and-recovery_0.1.1-1_amd64.deb.sha256) into the same folder. In that folder, verify the download and install both programs.

```sh
pkg=airgap-backup-and-recovery_0.1.1-1_amd64.deb
sha256sum -c "$pkg.sha256" && sudo apt install "./$pkg"
```

The package installs the engine and console in `/usr/bin`. No compiler is required. On a new server, services and backup timers stay off until you enable them.

### Build from source with Cargo

Install Git, Rust 1.100.1 with Cargo and a [C toolchain](docs/SETUP.md#requirements). On Debian and Ubuntu, `build-essential` supplies the C toolchain. Cargo installs both programs in `~/.cargo/bin` by default. Add that directory to your `PATH` if needed.

```sh
cargo install --locked --git https://github.com/heidrickla/airgap-backup-and-recovery airgap-engine airgap-console
```

For a server build with systemd units and the polkit rule, [build the Debian package from source](docs/SETUP.md#build-from-source).

### Check either installation

Run a local hash benchmark without a VM, cloud account or backup credentials. The CPU result measures BLAKE3 on the same 48 MiB of memory each time. It excludes disk reads, chunking, compression, upload checksums and network transfers.

```sh
demo=$(mktemp -d)
AIRGAP_STATE_DIR="$demo" AIRGAP_WORKERS_CONF="$demo/workers.json" RAYON_NUM_THREADS=2 airgap-engine bench-hash
```

Look for `the selector would choose: cpu` after the throughput result. For the packaged console, start with `/usr/share/airgap/site.example.json` and [configure HTTPS, OpenID Connect and systemd](docs/SETUP.md#connect-the-console).

## From inventory to recovery

Import vCenter, standalone ESXi, Proxmox VE, Hyper-V, Docker and individual servers. Select a system to test access, edit its jobs or open a recovery point. The screenshots use sample systems.

![Inventory with seven sources, a selected VMware guest, its backup jobs, access checks and recovery options](docs/images/inventory.png)

- [Jobs](docs/INVENTORY.md#schedule-and-run-a-backup-job) keep running when a member is offline. A returning system can catch up inside the backup window.
- [Back up](docs/INVENTORY.md#vm-snapshot-consistency) lets you enable changed block tracking (CBT) and see whether the VM was powered off, quiesced or crash-consistent. [Storage snapshots](docs/INVENTORY.md#native-storage-sources) cover Ceph RBD, CephFS, thin LVM and ZFS.
- [Workstations](docs/INVENTORY.md#workstation) resume encrypted ZFS backups from checkpoints. Track throughput and estimated finish time on desktop or mobile.
- [Synthetic fulls](docs/SYNTHETIC-FULLS.md) in the source build let you roll up a VM or workstation recovery point without reading the source again. See shared storage and verified retention for the original capture.
- [Storage](docs/INVENTORY.md#primary-storage-and-archive-copies) supports local disks, NFS, SMB and Backblaze B2 with a working copy. Schedule B2 or Azure Blob Archive copies independently.
- [B2 archive](docs/INVENTORY.md#review-old-backups-in-b2) flags systems missing from inventory and exports a review without deleting data.
- [Restore](docs/INVENTORY.md#find-a-system-and-recover-a-point) opens the exact point you choose. Browse guest files, verify a snapshot, boot in isolation or export to KVM.

[Operations](docs/INVENTORY.md#monitor-and-test) brings together maintenance, diagnostics and action history. Right-click an inventory row or use its menu button on a phone.

## How Airgap compares

The v0.1.1 package supports the primary vCenter directly and uses [mapped services](docs/INVENTORY.md#site-connections) for additional providers. The source build adds [native backup and isolated recovery](docs/NATIVE.md) for additional vCenters, standalone ESXi, Proxmox VE and stopped Docker containers, plus a [Hyper-V receiver](docs/HYPERV.md).

In the source build, [add backup volumes and forecast capacity](docs/REPOSITORY-CAPACITY.md), [export selected SQLite records](docs/APPLICATION-RECOVERY.md) or [take coordinated Proxmox storage snapshots](docs/PROXMOX-STORAGE.md). Configuration lets you [export encrypted settings](docs/PORTABLE.md) and [require a second administrator for selected changes](docs/REPOSITORY-SETUP.md).

| Workflow | Airgap | Veeam Backup & Replication | NAKIVO Backup & Replication |
|---|---|---|---|
| VMware incremental backups | [vSphere CBT](docs/ENGINE.md#the-daily-backup-vadp) | [CBT](https://helpcenter.veeam.com/docs/vbr/userguide/changed_block_tracking.html) | [Changed blocks](https://helpcenter.nakivo.com/User-Guide/Content/Overview/Virtual-Machine-Backup.htm) |
| Start a VM from backup | [Isolated instant recovery](docs/ENGINE.md#instant-recovery) | [Instant Recovery](https://helpcenter.veeam.com/docs/vbr/userguide/instant_recovery.html) | [Flash Boot](https://helpcenter.nakivo.com/User-Guide/Content/Overview/Instant-VM-Recovery-Flash-Boot.htm) |
| Proxmox VE | [Native VM and container recovery](docs/NATIVE.md) in source. | [Native VM backup](https://helpcenter.veeam.com/docs/vbr/userguide/proxmox_ve.html) | [Native VM backup](https://helpcenter.nakivo.com/User-Guide/Content/Overview/Proxmox-VE-Backup.htm) |
| Enroll new VMs by rule | [Preview vCenter folders, clusters and tags](docs/MEMBERSHIP.md) in source. | [Folders, clusters and tags](https://helpcenter.veeam.com/docs/vbr/userguide/backup_job_vms_vm.html) | [Policy rules](https://helpcenter.nakivo.com/User-Guide/Content/Overview/Policy-Based-Data-Protection.htm) |
| Replica failback | [Planned cutover and return on Proxmox VE](docs/REPLICATION.md) in source. Coming soon for VMware. | [Failback](https://helpcenter.veeam.com/docs/vbr/userguide/failback.html) | [VMware failback](https://helpcenter.nakivo.com/User-Guide/Content/Recovery/Planning-Disaster-Recovery/Replica-Failback-for-VMware/Replica-Failback-for-VMware.htm) |

“Coming soon” means planned, with no release date. [Compare backup and recovery workflows and provider requirements](docs/COMPARISON.md).

[Console tour](docs/INVENTORY.md) · [Engine](docs/ENGINE.md) · [Console design](docs/DESIGN.md) · [Contributing](docs/SETUP.md#contributing) · [MIT license](LICENSE) · [Credits](engine/NOTICE)
