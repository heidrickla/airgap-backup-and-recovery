# Changelog

Each heading is the package revision you can install from the [releases page](https://github.com/heidrickla/airgap-backup-and-recovery/releases). Every release page carries its installers, checksums and full notes.

## 0.2.0-20 (2026-12-25)

Added

- Back up opens one page: choose a system, choose where its backups go, and press Back up now. Airgap picks the way that recovers the most and installs nothing on the system where it can, says why, runs the first backup and repeats it every night.
- Back up connects a system or a destination on the page itself, and changes or removes it again. A login is typed when Airgap asks for it, and goes only to the step that asked. A step that waits for an answer can be stopped, and is found again after a reload. Removing a system also deletes the job that Back up made for it alone.
- A second disk or network share can hold copies. Choose it for a system, and each finished backup is copied there. A copy that was missed is made when the place is back. If the first place is lost, Airgap reads the copy, says what can be restored from it, and goes on with it.
- Backblaze B2 connects with one key that you paste once. Airgap makes the locked bucket and its own limited keys with it and does not keep yours. A job can name B2 as its destination, and each finished backup is copied there. A copy that fails is tried again and shown beside the backup.
- A computer that is often off can be marked as such. Airgap then offers to put its backup program on it, and can update or remove that program. Removal is reported only once the program is stopped and gone, and names the Backblaze key that is left to delete.
- A system can be taken off the Inventory list and put back. A VM whose files are gone shows its name and what happened to it.
- Clean up is in the menu. It lists the old backups no job needs, says what deleting them frees, and removes what you choose here and in Backblaze B2. For B2 it asks once for your Backblaze key and makes the limited keys it deletes with. Taking a VM off the Inventory list says which backups it still has and links there.
- A vCenter, an ESXi host or a Proxmox VE server connects with an address and a login. Airgap shows the certificate to accept, makes a limited account of its own, asks before it keeps any other login, lists the machines and says which can be backed up and what the others need. Restoring to VMware needs no further settings, and machines that start with UEFI keep their boot settings. On a server without `govc`, Airgap fetches the official release for the first VMware system and checks it before use.
- The 30-day recovery timeline shows each workstation's backups on their own row. Selecting a point opens it in Restore, or in Recovery points when the workstation cannot take a restore request right now.
- A workstation backup can collect files from outside its ZFS datasets, such as `/etc` and the home folder, while the computer is in use. Collection runs before the snapshot, so the point holds both together.
- Inventory shows how each system is backed up and lists its recovery points beside it. Coverage by an application or configuration backup is labelled separately from a full system backup.
- A destination on the same machine as the first one says that both are lost together.
- The exported folder of an NFS server can be typed, for servers that do not list what they share.

Changed

- Plain labels on the main screens: VM backups for the engine, Max age for the recovery point objective, Read only changes for changed block tracking, and Save backups here for the primary target. The exact terms are in the tooltips and in Storage under Connection requirements.
- Overview lists only what the server backs up. The earlier Back up view is under More options for VMware VMs.
- Every time in the console is shown in the backup server's own time zone, the one its schedules run in, with that zone's name.
- A connected server goes by the name it gives itself, with its address beside it.
- Restore shows the kinds of backup a server has. Show other kinds lists the rest.
- A place for backups says how much of its disk is kept free. Adding the first network share says that programs are being installed.
- Removing a job says which finished backups are not copied to its other places yet, since those copies are then not made.
- Inventory leaves out machines that are recreated on demand: vCenter's own vCLS machines and Airgap's `airgap-proxy-<host IP>` machines. Job rules that select a cluster or folder skip them.
- Low-space warnings follow the working store to a share or another disk and call it by its name.
- A native backup or a restore cut off by a power failure no longer leaves its unencrypted files behind, on this server or on the system's own host. The next one or the Console's next start removes them.
- Setting up a disk or share ends with a restore of a small test file. An NFS share whose top folder others can write to is used through a folder of its own named `airgap`, so restores from it work too. A share with root squash and a disk that other accounts can write to are refused with what to change.
- A native restore or backup that the engine refuses says why, such as a store that another folder replaced.
- The Arch Linux package builds directly from source.
- Updated rustls, tokio, tar, rpassword, zeroize and getrandom.
- Jobs leaves out the timers that come with the package and were never used. Show unused jobs lists them.
- Overview says of a disk whether the backups are on it.

Fixed

- The backups of a connected server count as that server on Overview, Recovery points, Restore and in Backblaze B2 lists. They were listed a second time as an unknown VM, which also kept Restore from opening their files.
- The disk for instant VMs is reported missing only on a server where it was set up.
- VMs backed up over a VMware connection are no longer refused for settings that vCenter writes for every machine, or for a floppy drive, a serial or parallel port or a disc image. A drive that held an image is restored empty.
- A VMware export reserves working space by what the disks hold, not by their full size, and says so when there is too little. Large machines have 23 hours to finish.
- The next scheduled run is shown on servers whose time zone is not UTC. The Overview said that no job was coming up.
- The space a cleanup says it freed leaves out what it only moved to another file. It was reported too high.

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
