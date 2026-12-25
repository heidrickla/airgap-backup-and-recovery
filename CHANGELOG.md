# Changelog

Each heading is the package revision you can install from the [releases page](https://github.com/heidrickla/airgap-backup-and-recovery/releases). Every release page carries its installers, checksums and full notes.

## Unreleased

Added

- The 30-day recovery timeline shows each workstation's backups on their own row. Selecting a point opens it in Restore, or in Recovery points when the workstation cannot take a restore request right now.
- A workstation backup can collect files from outside its ZFS datasets, such as `/etc` and the home folder, while the computer is in use. Collection runs before the snapshot, so the point holds both together.
- Inventory shows how each system is backed up and lists its recovery points beside it. Coverage by an application or configuration backup is labelled separately from a full system backup.

Changed

- Inventory leaves out machines that are recreated on demand: vCenter's own vCLS machines and Airgap's `airgap-proxy-<host IP>` machines. Job rules that select a cluster or folder skip them.
- The Arch Linux package builds directly from source.
- Updated rustls, tokio, tar, rpassword, zeroize and getrandom.

## 0.2.0-17 (2026-12-18)

Added

- `sudo airgap-console setup` prepares a new backup server: address, HTTPS certificate, service account, folders and sign-in, then checks the result. It works without VMware or an identity provider.
- Local administrator sign-in, as an alternative to OpenID Connect.
- Dashboard steps for choosing storage, adding a system and creating the first job.

## 0.2.0-16 (2026-12-17)

Changed

- Retention verifies replacement blocks before it deletes older maps, and a bad block holds cleanup.
- A roll-up keeps the machine's original capture time.
- A file restore checks the restored data before it publishes the file and leaves an existing destination untouched.
- VMware capture checks that a snapshot contains the expected disks before it falls back to a full copy.
- Job retries follow the systems that were missed and still belong to the job.
- Cleanroom rehearsals check import compatibility and isolation.

## 0.2.0-15 (2026-12-16)

Added

- Reports for overdue backups, missing evidence, job performance, capacity and recovery history, with schedules and exports.
- Workload protection, Active Directory recovery plans, cleanroom recovery and tenant-aware VMware backups.
- A workload catalog for cloud databases, file shares, virtual machines and legacy exports.
- Signed maintenance for the backup server and enrolled workers. Server patching is opt-in.
- An Arch Linux package.

## 0.2.0 (2026-12-14)

Added

- Job membership rules by vCenter folder, cluster or tag.
- Isolated backup and restore for additional vCenters, standalone ESXi, Proxmox VE, stopped Docker containers and Hyper-V.
- Synthetic fulls from shared data, repository growth with a capacity forecast, and prepared repositories with independent approval.
- Export of selected SQLite records, encrypted transfer of Console settings, and planned cutover and return for replicas.

## 0.1.1 (2026-12-14)

Changed

- Offsite workers save each result before they take the next item.
- `bench-hash` names the CPU and reports the size of its memory batch.

## 0.1.0 (2026-12-14)

First public release: encrypted VM and system backups, job progress, and restores of files or whole machines.
