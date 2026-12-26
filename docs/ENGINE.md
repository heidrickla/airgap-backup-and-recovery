# Airgap engine design

`airgap-engine` is the Rust capture and recovery service for vSphere, Linux workstation trees and registered storage sources. The [Console operator guide](INVENTORY.md) covers job membership and destination selection. The engine uses an online repository for VM and native storage snapshots. Workstation trees use a separate versioned pack format.

On vSphere, Airgap reads through VADP, can reuse unchanged blocks with CBT, mounts snapshots read-only, extracts guest files, boot-checks on an isolated port group and can run a VM directly from a recovery point. The [Console](DESIGN.md) combines engine state with discovery, backup and recovery receipts.

## Incremental sources

Use a stable, unique name per disk. Run one job per image or shared directory from a backup host with its own repository. Keep that repository and its offsite copy independent of the source storage. The source adapters do not configure a cluster, create a guest consistency point, schedule a hypervisor job or move a VM. A caller backing up a running VM must first coordinate guest freeze, snapshots of all disks, thaw and retention of its VM configuration. A raw disk by itself does not contain that configuration.

```
airgap-engine image-backup rbd guest-100-disk-0 /dev/rbd0
airgap-engine image-backup rbd guest-100-disk-0 /dev/rbd1 PREVIOUS_SNAPSHOT
airgap-engine cephfs-backup media /mnt/shared/.snap/backup-1
airgap-engine restore SNAPSHOT disk.raw /recovery/guest.raw
airgap-engine restore MEDIA_SNAPSHOT template/iso/install.iso /recovery/install.iso
```

The first disk run reads all bytes. Supply the prior Airgap snapshot name to request reuse on subsequent runs. The engine authenticates that manifest, checks block geometry and pack references, and rereads every touched 1 MiB block including discarded data. It prints the snapshot name and read and reused bytes. Each resulting raw image has a complete chunk list and can be restored after the previous manifest expires. Missing or uncertain delta evidence triggers a full read. A changed or unsafe current source aborts publication. Use a new destination for restore. Run `airgap-engine verify` for independent store checks.

A full image capture records a whole-image BLAKE3 of the logical disk bytes in the same read that feeds storage. Sparse and discarded ranges contribute the bytes returned by the source, including zeros. Run `airgap-engine check-restore SNAPSHOT` to compare the restored `disk.raw` with this digest. A checkpoint-based capture or an older point can have only per-chunk evidence. If any file has no whole-file digest, `check-restore` reports that comparison as unavailable and exits with status 1.

- Ceph RBD uses a read-only Linux kernel mapping of a named user snapshot of a format 2 image in the default namespace. Retain both snapshots without renames until commit. Use Linux with BLKGETDISKSEQ and configure the ceph and rbd clients for the same cluster. The engine compares cluster, pool, image and snapshot IDs around [rbd diff](https://docs.ceph.com/en/latest/man/8/rbd/). Matching pool names on different sites never imply continuity. An unproven lineage after promotion starts a full read. Airgap does not enable features or change mirroring.
- CephFS reads regular files under an existing [snapshot](https://docs.ceph.com/en/latest/cephfs/snapshots/) on a read-only kernel mount. Supply an absolute path containing `/.snap/NAME`. Run this once for shared ISOs and templates. The engine reads and deduplicates file contents and verifies them by restoring to a sink. It rejects links, special files and mount crossings. Empty directories, permissions and ACLs are outside this content-only format.
- For QEMU or a Proxmox guest using standalone qcow2, use `image-backup qemu NAME PATH [PREVIOUS_SNAPSHOT]` with the disk offline. Requires qemu-img and qemu-nbd with persistent bitmap support. Before any further writes, add the reported next_bitmap to the exact same offline image using `qemu-img bitmap --add -f qcow2 PATH BITMAP`. Only supply the prior snapshot if recording has continued uninterrupted. Never recreate or clear a missed bitmap to claim continuity. Omit the base to restart. Airgap does not arm or delete bitmaps. Remove obsolete bitmaps separately when their checkpoints are retired.
- For a running LVM thin volume use `image-online NAME VG/LV`. This single-volume, crash-consistent capture creates a temporary read-only thin snapshot, reads the entire image into the encrypted store and removes the owned snapshot on success or ordinary backup failure. Use `restore SNAPSHOT disk.raw NEW_PATH` to recover the volume. Other volumes and EFI partitions require separate coverage. Applications may replay their journals on recovery.
- Use a separate store outside the source pool. Install LVM2 with device nodes managed by udev. The pool needs space for the entire logical volume to change with 10% of total capacity left over and metadata below 80% used. Monitor other writers. After an interruption check the temporary name printed on stderr, its matching tag and origin before cleanup. A plain mounted partition has no thin snapshot layer and is refused.
- For LVM use `image-backup lvm NAME PATH [PREVIOUS_SNAPSHOT]` on active read-only thin snapshots kept on the same boot. The comparison uses a short-lived thin pool metadata reservation and thin_delta. Check any reported reservation cleanup error even if the full read finishes.
- For Windows file-level change tracking, see [NTFS staging](../tools/airgap-ntfs/README.md). This helper needs an existing VSS shadow and separate secure storage for its manifest and objects.
- vSphere continues to use the backup command. Invalid CBT windows cause the engine to retry from allocated blocks or use the configured transport fallback.

### Workstation options

To build an independent baseline once, set the workstation pack target if needed and run `airgap-engine tree-backup --full-after LAST_RUN` with the normal credentials and writer options. Replace `LAST_RUN` with the latest committed workstation run ID. This reads every source file again and stores a fresh set of deduplicated packs. Allow space and transfer time for both generations. Previous points and their retention remain intact. The next ordinary backup can reuse the new baseline. An enrolled workstation can also start a [one-time independent backup from the console](WORKSTATION-INDEPENDENT-BACKUP.md).

A different pending checkpoint blocks this request. If the new backup is interrupted, the ordinary service resumes its saved mode, pack size and receipts. A stale run ID cannot start a second baseline. Keep this option out of recurring schedules. Use the same or a newer writer to resume a baseline.

Set `zfs_incremental` to true in workstation.json to retain one coordinated ZFS snapshot set after commit. Budget pool space for changed blocks. The first run builds the baseline. Subsequent runs walk the tree and reuse eligible large, single-link files only when the authenticated root mapping, held snapshot GUIDs, ZFS diff and file metadata agree. Missing or ambiguous change evidence causes reads. Turning the option off retires the owned base after the next successful backup.

#### Collect live files from a disk without snapshots

A root can also hold copies of live files from outside ZFS, such as `/etc` and signing keys on an ext4 system disk. Give the root its own `path` on a mounted dataset, outside every other root, and list the live files or directories in `include`:

```json
{
  "name": "system",
  "dataset": "tank/system",
  "path": "/srv/system/files",
  "include": ["/etc", "/root/.ssh", "/home/me/.ssh", "/home/me/.gnupg", "/home/me/.config"],
  "exclude": ["node_modules", "Cache", "/home/me/.config/example-app/logs"]
}
```

Each new run updates the copies and then takes its snapshot. `/etc/ssh` is stored as `/srv/system/files/etc/ssh` and restored with `system/etc/ssh`. A resumed run keeps the copies its snapshot already holds. An `exclude` entry is an absolute path or a name that matches at any depth. An included path inside an excluded directory is still collected.

- Copies keep ownership, mode, times, symbolic links, extended attributes, ACLs and hard links within the root. Files that have not changed are left alone, and copies of files that no longer exist are removed. A file counts as unchanged when its size, modification time, ownership, mode and extended attributes all match. Set `acltype=posixacl` on the dataset if any included file has an ACL.
- The engine creates the directory with mode 0700 if its parent exists. It refuses a directory that others can open, one that already holds other files, or one that overlaps an included path.
- A file that changes while it is copied is copied again. A SQLite database is copied together with its `-wal`, `-shm` and `-journal` files until all of them hold still, and a database that never does stops the run with its name. For any other file, such as a growing log, the last copy is kept and reported.
- The run reports included paths that do not exist and continues. An included file that cannot be read stops the run with its name. A failed collection saves no checkpoint, so the next run reads the corrected configuration.
- Sockets, pipes, devices and other file systems below an included path are skipped and reported. List a path on another file system separately to include it. Airgap's own configuration, keys and staging files are always left out, so keep the store key in its separate backup.

Set `AIRGAP_REUSE_INDEX=1` to reuse a previous authenticated index check for identical pack versions and identical ordered chunk extents. Each pack still requires a fresh retention check, except where the existing same-run verification journal applies. The default checks indexes again. Run `airgap-engine tree-scrub` independently to read every pack in the latest committed workstation tree, compare full digests and authenticate indexes. The optional monthly systemd units in etc/systemd/system use the workstation credentials. Review download costs and bandwidth before enabling the timer.

## Decisions

- Airgap stores encrypted, deduplicated chunks and recovery maps. [Initialize an empty local store](SETUP.md#initialize-an-empty-local-store) on a dedicated mount. The engine checks the mount and store under the engine lock before it can create a key. Initializing an existing store checks it with the current key. A missing key or damaged configuration requires recovery.
- `airgap-engine init --target ID --mount-id ID` creates the first store on another disk, an NFS or SMB share, or a filesystem that also holds other data. The Console passes the target it mounted and the kernel mount it checked. The engine tests writing, renaming and hard linking there, builds the store out of sight, renames it into place and records the selection. An interrupted run resumes with the same key. A store beside other data keeps the larger of 15 GB and a tenth of the filesystem free. The command refuses a server that already has a store or a key without one.
- Restores, native bundles and prepared downloads go beside the working store, in its folders `restore` and `airgap-downloads`. That is `/var/backups/vmimages`, unless the Console put the store on a share, on another disk or beside other data on this server. These files are not encrypted, on a share either. On an SMB share, which has one mode for everything on it, root and the Console's own account can read them. Beside other data, staging keeps the store's reserve free.
- The primary vSphere job reads a snapshot through VADP. With valid CBT, it can fetch only changed ranges. If the baseline cannot be used, the engine reads a new baseline. The full clone download remains a fallback.
- A vSphere rehearsal copy powers on only after Airgap checks every NIC against `airgap-isolated`, a port group on a standard vSwitch with no uplinks. A copy on the wrong network could answer requests meant for production. [Replica return](REPLICATION.md) has separate cutover checks.
- The vSphere boot check uses `zz-` VM names. The VADP backup job uses `airgap-engine-*` snapshots. Cleanup checks the resource type and name for each job.
- Hashing sits behind one trait. The CPU is the default, and other backends must give bit-identical results.
- The vSphere reader can use per-host proxies, NBDSSL and HTTP. Only configure remote hash workers that are trusted to handle the source data.
- VMware image points record raw disk blocks and guest hardware. [Native workload bundles](NATIVE.md), storage volumes and [workstation trees](#workstation-design-limits) carry different metadata. Restore through the workflow for that type of point.
- The [job journal](#job-journal-and-reconcile) records resources for cleanup after an interruption. `reconcile` retries eligible cleanup and reports anything it cannot safely remove. The [external calls](#external-calls) section describes timeouts and retries.

## Shape

| Path | What |
|---|---|
| `/usr/bin/airgap-engine` | the binary (static musl build) |
| `/etc/airgap-engine/store.key` | the store's master key, 64 hex digits, root 600; keep a copy off the backups VM, since without it the store cannot be read |
| `/etc/airgap/site.json` | this deployment's values: vCenter, the VMs, addresses, guest logins (see Site file) |
| `/etc/airgap-engine/workers.json` | remote hash workers (optional; absent means CPU only) |
| `/var/lib/airgap-engine/hashkeys/` | each worker host's client key and pinned host key (`known_hosts`), root 700, files 600 |
| `/var/backups/vmimages/airgap-store/` | the store |
| `<store folder>/.airgap-instance` | a random id of this one folder, written when a second place comes into use. The same share under another name shows the same id; a real copy has its own |
| `<disk or share>/.airgap-instance` | a random id of a disk or share that the Console added beside the first one, written before it is compared with all the others. Two names for one empty share are found by it |
| `/var/lib/airgap-engine/` | state files for the dashboard, and `journal.jsonl` |
| `/run/airgap-engine/mnt/<vm>/<run>/` | read-only snapshot mounts |
| `/run/airgap-engine/guest/...` | libguestfs mounts of guest file systems |
| `etc/systemd/system/airgap-engine-*` | units: daily backup, weekly boot check, mount template, daily worker self-test |

vCenter credentials come from `/etc/backups/creds.env` (`VCENTER_*` only). They reach govc through its environment, and curl through a config on stdin, never through a command line or a file.

### Site file

The values that belong to one deployment live in `/etc/airgap/site.json` (the environment variable `AIRGAP_SITE` names another file). The console reads the same file; shared keys sit at the top level, and the engine's own under `"engine"`. Nothing in the engine has a built-in default for them. Each value is read where it is used, so a command that needs none of them runs without the file, and a missing file or key is an error naming both. No credential belongs here: those stay in `creds.env`.

| Key | Type | Read by |
|---|---|---|
| `vcenter_fqdn` | string | every command that talks to vCenter; `VCENTER_FQDN` in `creds.env`, when set, overrides it |
| `backups_vm_address` | string | `instant`: the backups VM's address as the ESXi hosts reach it, the NFS server of the instant datastores |
| `vms` | list of VM names | `backup`, `bootcheck` and `readiness` without `--vms`, every inventory refresh, `reconcile --sweep`, and `configured_vms` in `backups.json` |
| `engine.proxy_template` | string | proxy deploys: the vCenter template (Ubuntu with cloud-init) each proxy is cloned from |
| `engine.guest_logins` | object | `ready-fix`, `readiness` and reconcile of a fix: `{"<vm>": {"user": "<name>" or "user_env": "<creds.env name>", "password_env": "<creds.env name>"}}` (see Make ready) |
| `confirm_fix_vms` | list of VM names | `ready-fix`, and the console's Make ready: VMs whose live fix needs `--confirm <vm>`. It must be present, `[]` for none: without it every live fix is refused |

An example:

```json
{
  "vcenter_fqdn": "vcenter.example.com",
  "backups_vm_address": "198.51.100.10",
  "vms": ["app-a", "app-b", "secrets"],
  "confirm_fix_vms": ["secrets"],
  "engine": {
    "proxy_template": "ubuntu-cloud-template",
    "guest_logins": {
      "app-a": {"user": "svc-admin", "password_env": "GUEST_SVC_ADMIN_PASSWORD"},
      "app-b": {"user_env": "GUEST_APP_B_USER", "password_env": "GUEST_APP_B_PASSWORD"}
    }
  }
}
```

## The store

Layout under `/var/backups/vmimages/airgap-store/`:

- `config.json`: format `airgap-store` version 1, the chunker sizes, the pack target, the cipher, and a key check (a sealed known value). Without the right key the repository does not open: "wrong store key".
- `packs/<2 hex>/<name>.pack`: magic `AGSTPK01`, then sealed chunks, then a sealed index of 48-byte entries (id, offset, sealed length, plain length), then a footer (index offset, index length, `AGSTEND1`). New stores target 256 MiB of sealed chunks per pack. An existing store keeps its configured target. A pack closes early if another entry would exceed the 16 MiB limit on the encrypted index.
- `snapshots/<run>_<vm>.snap`: the sealed manifest. It holds the VM, the run stamp, the time, the metadata (hardware, source, transport, CBT change IDs, statistics, whole-file BLAKE3 where read) and, per file, the ordered list of (chunk id, length).
- `tmp/`: writes go through here, are synced and renamed into place. GC removes files here older than a day (what interrupted writes left), under the engine and GC locks.
- `quarantine/<name>.pack` and `<name>.json`: packs that failed to load, moved aside by GC with a record {name, from, path, error, time}. Outside `packs/`, so offsite never uploads them.

Chunks:

- The chunk id is BLAKE3 of the plaintext.
- Each chunk is compressed with zstd level 3, then sealed with XChaCha20-Poly1305 (random 24-byte nonce). The AAD is the chunk id, `airgap-pack-index:<pack>` for a pack index, or `airgap-snapshot:<name>` for a manifest. A blob moved or swapped is refused.
- The blob key is `blake3::derive_key("airgap-store 2026-11-15 blob encryption", master)`.
- Disk images read by CBT are fixed 1 MiB blocks aligned to the disk, so an unchanged block is carried from the previous manifest without being read. Everything else (the full-download fallback, `.vmx`, `.nvram`, `manifest.json`) is cut by FastCDC v2020: average 1 MiB, minimum 256 KiB, maximum 4 MiB.
- Every read authenticates, decompresses and re-hashes the chunk. A chunk that does not match its id is never returned.

Retention keeps the newest run per VM for each of the newest 7 days, 4 ISO weeks (Monday to Sunday, UTC), 6 months and 1 year. Unparseable stamps, mounted points and active local roll-up holds are retained. Every surviving point must pass verification before any expiration. A missing dependency or an outstanding reconciliation deletion holds cleanup. See [synthetic fulls and retention](SYNTHETIC-FULLS.md).

Garbage collection, under the engine lock and `/run/airgap-engine/gc.lock` held exclusively. Where jobs make copies, a finished backup does not wait for a copy or another reader that has the lock: its cleanup is put off, and the next run does it. `airgap-engine gc` waits.

1. The engine authenticates manifests, confirms each surviving extent against its pack index and checks mount pins, journal entries and authenticated holds. An unreadable manifest, missing live chunk or damaged map blocks deletion. The backup keeps its own result. The console names the blocked point and records when the hold began.
2. With a locked production mirror, cleanup waits for a matching receipt for the current maps. The verified copy retries this cleanup. A pending copy, unreadable receipt or insufficient lock leaves the reason in `gc.json`.
3. A point that a job still has to copy to one of its destinations is kept past its retention and listed in `copy_held`. The records are in `/var/lib/airgap-console/copies`, one per job and destination. An unreadable record defers retention and GC.
4. Mounted snapshots pin their packs. The engine checks duplicate copies, data shared with expiring points and payloads that must be rewritten. When duplicates exist, a readable copy must survive. If the only copy that reads is elsewhere the engine moves its index and rewrites the damaged copy.
5. Once the checks pass, stale temporary files can be removed and damaged packs quarantined when no mounts are active. The engine deletes the obsolete manifests.
6. Packs with no live chunk are deleted first; that frees space and writes nothing, so a full disk can be reclaimed.
7. Packs less than half live are compacted one new pack at a time: the new pack is synced before its source packs are deleted. Each new pack first needs two pack targets (512 MiB at the new default) free, or compaction stops there and `compaction_skipped` says why. A source whose chunk cannot be read is kept.

Opening the repository never moves anything. A pack whose index cannot be read is skipped and listed in `bad_packs` (damaged when the content is truncated, has no footer, a size mismatch, a failed index authentication or an entry outside the data; unreadable when the file could not be read, which is left in place), so one bad pack never stops a backup, restore or mount. A later backup stores again any chunk that was only in it. A chunk read tries the indexed copy, then any other copy, and returns the first that authenticates and matches its hash.

Store readers (`verify`, `check-restore`, `restore`, `list`) hold the GC lock shared for as long as they read.

### Free space

Each write that could fill a disk is preceded by a check that names the disk; every refusal carries `no space:`.

| Disk | Size | Refused | Low |
|---|---|---|---|
| store, `/var/backups/vmimages` (`/dev/sdb`) | 316 GB | a new pack from a backup below 15 GB free; a manifest or GC pack only when it does not fit | below 30 GB |
| store on a share, on another disk or beside other data | any | a new pack below what backups leave free there: 15 GB, or a tenth of the disk beside other data if that is more | 15 GB above that |
| root, `/` (holds `/var/lib/airgap-engine`) | 19.7 GB | a state file when its size plus 4 MiB does not fit (no floor: the refused file could carry the alert) | below 2 GB; full below 512 MB |
| scratch, `/srv/airgap-scratch` (`/dev/sdc`) | 269 GB | `instant` below 20 GB free | below 40 GB |

A backup checks the store before each VM, and neither that refusal nor a kernel ENOSPC anywhere in the VADP path is retried through the full-clone fallback, which would fill the same disk (guard test `a_full_disk_never_falls_back_to_a_clone`). `backups.json` carries each disk's level in `health.space`; a store or scratch path that is not its own mount point is reported `unmounted`, never read as the root disk's space. Where the Console connected the storage, warnings and refusals call it by its name there.

`verify` re-reads and re-hashes every chunk of every pack, lists each pack the open skipped as an error, and checks that each snapshot's chunks exist; a snapshot committed after verify opened the repository has its new packs read before a chunk is called missing. `check-restore <snapshot>` restores every file to a hasher and compares it with the whole-file BLAKE3 recorded when the source was read. A CBT disk has a whole-file hash only on a `--verify-full` run, but every block is still checked against its id.

The remote leg is `airgap-engine offsite`; see The offsite leg.

## The offsite leg

`airgap-engine offsite [--prefix airgap-store/] [--creds B2_VMIMAGES] [--test-subset] [--state-dir DIR] [--jobs 8]` copies the store to B2 through the S3 API. `airgap-engine-offsite.timer` runs it nightly at 01:30 America/Chicago with `--creds B2_AIRGAP --jobs 8`, against the Object Lock bucket. Packs and manifests are immutable once renamed into place, so each is PUT once and never rewritten; B2 holds only what the store holds, ciphertext.

- It is a journaled job under the engine lock (reconcile first), so no backup or GC changes the store while it reads it.
- Credentials: `<creds>_KEY_ID`, `<creds>_APP_KEY` and `<creds>_BUCKET` from `/etc/backups/creds.env`, read in the process. The S3 endpoint comes from B2's `b2_authorize_account`. Requests are signed with AWS Signature Version 4 in `offsite/sigv4.rs` (ring's SHA-256 and HMAC) and sent by curl with its whole configuration on stdin, so no key, signature or bucket name is on a command line, and errors have the bucket and key replaced before they are shown.
- What to upload: the bucket listing under the prefix against the local `config.json`, `packs/**/*.pack` and `snapshots/*.snap`. Missing objects, and any whose remote size differs, are uploaded: config first, then packs, then manifests, so a manifest never lands before its packs. Remote objects with no local file (a pack GC removed) are left alone; this version never deletes remotely.
- Each PUT carries `Content-MD5` and the body's signed SHA-256, so B2 refuses a body that changed on the way. Afterwards a HEAD must show the local size and an ETag equal to the local MD5; with an opaque ETag, the managed copy reads back the entire pinned version in bounded ranges. Unlocked copies sample the first and last 64 KiB.
- The copy verifies retention for each exact version on a managed Object Lock destination. New uploads request compliance retention. Existing maps with less than 13 days left renew to 14 days. Longer requested deadlines take precedence. Each required pack and the repository configuration must be locked before a map can be published or extended. The production copy stops if the lock state is unreadable. A previously locked destination cannot silently fall back to unlocked copies. See [synthetic fulls](SYNTHETIC-FULLS.md#when-cleanup-can-proceed) and [Backblaze object retention](https://www.backblaze.com/apidocs/s3-put-object-retention).
- Uploads run `--jobs` at once (8 by default, 1 to 32) inside each batch; config, packs and manifests are separate batches, each finished before the next starts. Results return to one thread, which alone logs and writes the state file. When any upload before the manifests failed, the manifests are held back for the next run (`held_back` in the run line), since a manifest must not land while one of its packs is missing.
- `--test-subset` takes the newest manifest and the first two packs, and refuses the store's own prefix.
- State: `offsite.json` for the production copy, and a `runs.jsonl` line with `kind: "offsite"` (see State files). The production copy is a destination, bucket and prefix: the store's prefix `airgap-store/` in the bucket `B2_AIRGAP_BUCKET` names. Each run records its bucket, prefix and whether it was production. A run to any other destination (another bucket with the same prefix, a scratch prefix, a `--test-subset` run) keeps its own `offsite-<bucket>_<prefix>.json` beside it, so it never resets the copy's `pending_since`; an unreadable state file stops the run before any upload.

### Measured, 2026-11-25

The first copy to the Object Lock bucket: 1,491 objects, 95.87 GB, all verified. One upload at a time ran 12.8 MB/s (per pack 4.5 to 33.7 MB/s, one curl stream to B2's S3 endpoint), unchanged when the backups VM's egress was pinned to one WAN link. With `--jobs 8`, 1,192 objects (76.01 GB) took 771.7 s, 98.5 MB/s, which is the 1 Gb port of the backups VM's host; B2 answered two PUTs with HTTP 500 InternalError and both passed on retry. rclone to the bucket measured 16 MB/s with 1 transfer, 82 with 4 and 91 with 8 and 16.

### Measured, 2026-11-16

A `--test-subset` run against the existing bucket under the scratch prefix `airgap-offsite-test/`, from the backups VM: two packs (67,463,481 and 67,441,904 bytes) and the manifest `20261116-032713_secrets.snap` (1,444,649 bytes), 136,350,034 bytes in 7.1 s of PUTs, 19.3 MB/s (the packs at 24.3 and 18.4 MB/s). Each was verified by size and an ETag equal to the local MD5, which `md5sum` on the VM matched. The bucket's lock setting read as HTTP 403 AccessDenied (the current key), so no lock headers were sent. A second run found all three present and uploaded nothing. rclone listed exactly those three objects with those sizes, one version each; they were then hard-deleted and a listing with versions showed nothing left under the prefix.

A new bucket: put its key in `creds.env` under a new name set and point the run at it with `--creds <NAME>`; prove it on a scratch prefix first, since compliance retention cannot be shortened or removed.

## The daily backup (VADP)

For each VM (`airgap-engine backup`, daily at 01:00 Central):

1. Under the engine lock, `reconcile` first removes what a job that died left (see Job journal and reconcile). Then snapshots named `airgap-engine-*` and a clone `zz-airgap-<vm>` that no journal knows are removed. Nothing else is touched.
2. If CBT is off, it is turned on: extraConfig `ctkEnabled=TRUE` and `<slot>.ctkEnabled=TRUE` per disk (`scsi0:0`, `nvme0:1`, ...), `ReconfigVM_Task` with `changeTrackingEnabled=true`, then a priming snapshot is created and removed. Each change is appended to `cbt-changes.jsonl`.
3. Airgap journals the snapshot `airgap-engine-<run>` and captures the disks without memory. With VMware Tools running, it requests guest quiescing and checks the resulting snapshot’s `quiesced` flag. If the request fails definitively, it retries without quiescing. An uncertain result stops the attempt so a second snapshot cannot hide the first. The engine records the source VM’s power state on both sides of capture. A powered-off clone alone tells us nothing about the source.
4. Airgap compares the snapshot's disk list with the hardware recorded before capture. Disk keys, sizes, backing paths and controller slots must agree, as must disk identifiers present in both records. A missing, extra, duplicate or changed disk stops that VM's backup without a clone retry. If all disks match but a snapshot disk lacks a usable CBT `changeId`, automatic mode can still download a full clone.
5. `QueryChangedDiskAreas` is called against the previous snapshot's `changeId` for that disk, or `*` (every allocated area) on a first run or when the previous ID is refused. The previous snapshot is the VM's newest one that is not awaiting deletion, whose manifest reads, and whose every chunk is in the store: a damaged snapshot (`health.damaged_snapshots`) is passed over for an older sound one, since the new image is the base plus the changed blocks (guard test `a_damaged_snapshot_is_never_the_cbt_base`). Per disk, the base must be the same disk: the base manifest's hardware record has the same device key for that part (a removed disk shifts the parts), and its `changeId` belongs to the same change-tracking instance (the part before the `/`, which CBT turned off and on again replaces); otherwise that disk is read whole and the log says why (guard test `a_cbt_base_from_another_disk_is_never_used`).
6. The changed 1 MiB blocks are read from the snapshot's disk by the first transport that works (see Read transports): HotAdd through the host's proxy, NBDSSL from the host, or HTTP Range on a full clone `zz-airgap-<vm>` (the running VM's base disk cannot be read over HTTP: `NFC_FILE_LOCKED`). Blocks outside the changed areas come from the previous manifest, or are zero on a first run.
7. Any clone is destroyed and the snapshot removed. A removal that fails does not discard a read that succeeded: the snapshot is committed, the failure is the VM's `cleanup_errors`, and the snapshot stays in the journal, so the end of the run and then `reconcile` try again. The new `changeId`s go into the manifest.

When the VADP read fails, the full clone download runs instead (`--transport auto`, the default; `vadp` or `clone` forces one). That path clones powered off, streams each flat disk through FastCDC, and records whole-file BLAKE3. The fallback runs only for a failure of the VADP path itself: never for a local failure (`[local]`: the store, a hash worker), never for a full disk, never while vCenter still fails after its retries (`[unavailable]`), never after a change of unknown effect (`[unknown]`), and never once the disks were read (`[final]`: a missing `.vmx` or EFI `.nvram`, the proof read). When every read transport fails, their own tags are dropped and the fallback runs. A brief vCenter fault is ridden out by the retries, so it no longer costs the next night a whole-disk read.

The `.vmx` is required on every path, and so is the `.nvram` of an EFI VM (its boot entries live there); each is read with retries, and the VM fails without it. A BIOS VM's missing `.nvram` is logged.

When an accelerated hash matches a stored block, the engine checks the incoming bytes on the CPU before reusing that block. For VM captures hashed by remote workers, the engine seals the packs and checks a restore of each file before publishing the recovery map. A failed check leaves no new CBT base. Reconciliation still handles outstanding deletions from older versions.

For a single-file restore, choose a new filename. Airgap writes to a temporary file in the destination directory, checks the data against the stored chunks and any recorded whole-file BLAKE3 digest, then publishes the file without replacing an existing destination. If verification fails, the destination remains untouched.

### Measured, CertStore (42.95 GB disk, 6.99 GB allocated), 2026-11-16

| Run | Areas | Read | Time | Stored |
|---|---|---|---|---|
| 1, `*` | 181 | 6666 blocks, 6.99 GB at 84 MB/s | 97 s end to end | 2.80 GB (6.15 GB of new chunks, zstd) |
| 2, natural churn 2 minutes later | 12 | 12 blocks, 12.6 MB | about 10 s without the proof read | 0.01 GB |

On run 2 (`--verify-full`), the snapshot's disk was also read whole (BLAKE3 `4b078274...`). `check-restore` then restored the image assembled from run 1's carried blocks and the 12 changed ones: identical, at 956 MB/s. `verify`: 43 packs, 5881 chunks, 0 errors. The source VM had no `airgap-engine-*` snapshot afterwards.

Earlier measurements for comparison: a full flat download runs at about 77 to 82 MB/s (42.95 GB in 558 s), and an OVF export of the same VM took 111 s for 3.25 GB.

### First VADP runs, 2026-11-16

Each turned CBT on (see Changes on ESXi and vCenter) and read every allocated area (`*`).

| VM | Disk | Transport | Read | Read rate | Run | Consistency |
|---|---|---|---|---|---|---|
| monitor | 42.95 GB | NBDSSL | 15.61 GB | 104 MB/s | 157 s | quiesced |
| sso | 42.95 GB | HotAdd via `airgap-proxy-192.0.2.12` | 17652 blocks | 176 MB/s | 126 s | quiesced |
| builder (powered off) | 322.12 GB | HotAdd via `airgap-proxy-192.0.2.12` | 60582 blocks | 144 MB/s | 445 s | powered off (originally recorded as crash) |
| secrets | 68.72 GB | HotAdd via `airgap-proxy-192.0.2.13` | 60642 blocks | 208 MB/s | 331 s | quiesced |

Proofs: a following incremental run of CertStore over HotAdd and of monitor over NBDSSL, each with `--verify-full`, read the snapshot's disk whole by another route; `check-restore` then found the image assembled from the first run and the changed blocks identical (CertStore BLAKE3 `6f95f849...`, monitor `e37a4978...`).

### Boot checks, 2026-11-16

One VM at a time on esxi-4, each restored through `airgap-proxy-192.0.2.14` onto `airgap-isolated`, after reading the host's free memory (51.8 to 55.3 GB free before each).

| VM | Snapshot | Written | Restore, verify included | Heartbeat | Result |
|---|---|---|---|---|---|
| CertStore | 20261116-023648 | 5.58 GB | 50 s | 40 s | pass |
| sso | 20261116-032713 | 18.26 GB | 84 s | 50 s | pass |
| monitor | 20261116-025215 | 14.98 GB | 77 s | 40 s | pass |
| secrets | 20261116-032713 | 63.58 GB | 197 s | 40 s | pass |
| builder | 20261116-032713 | 57.86 GB of 322.12 GB | 359 s | 40 s | pass |

The secrets VM itself was only snapshotted and read; only its restored copy `zz-bootcheck-secrets` powered on, on `airgap-isolated`. Every `zz-bootcheck-*` VM was destroyed and no `airgap-engine-*` snapshot remained on any source VM.

## Read transports

For each snapshot disk the engine tries, in order (`--read auto`, the default; `hotadd`, `nbdssl` or `http` forces one):

| Transport | How | Measured |
|---|---|---|
| HotAdd | the host's proxy hot-adds the snapshot's disk read-only and reads the changed blocks locally | CertStore, first run `*`: 8.10 GB (7722 blocks) in 35.1 s, 231 MB/s; the whole run 59 s against 97 s over HTTP |
| NBDSSL | the engine's own NFC-over-TLS client reads the snapshot's disk from the host on port 902 | monitor, first run `*`: 15.61 GB (14884 blocks) in 150.4 s, 104 MB/s, NFC version 11; the whole run 157 s |
| HTTP Range on a snapshot clone | the snapshot is full-cloned to `zz-airgap-<vm>` and its flat file read through vCenter's `/folder` | 80 to 84 MB/s; about 0.4 s of vCenter set-up per request, so six in parallel |
| HTTP Range on the base disk | refused: `NFC_FILE_LOCKED` | none |

When every VADP transport fails, `--transport auto` falls back to the full clone download (FastCDC over the whole flat file; 42.95 GB in 472 to 534 s, 98 MB/s). Each snapshot's manifest, `backups.json` and the `runs.jsonl` rows record `transport` (`hotadd`, `nbdssl`, `http-range` or `clone-download`) and `consistency` (`quiesced` or `crash`). `transports.json` holds the newest read per transport.

### NBDSSL

`src/nfc.rs` is the engine's own client. The wire layout follows OpenVDDK (Apache-2.0); its notice is in `engine/NOTICE`, and no OpenVDDK code is linked.

1. vCenter gives the ticket: `RetrieveInternalContent` for the NfcService, then `NfcGetVmFiles` for the VM.
2. TCP to the host's port 902, a `220 ` greeting, TLS pinned to the ticket's SHA-1 or SHA-256 thumbprint (rustls with a verifier that accepts only that certificate).
3. The text lines `SESSION <id>`, `BANNER `, `THUMBPRINT[_SHA2] PlainText` and `PROXY vpxa-nfcssl`, then a second TLS session directly on the socket.
4. Classic 264-byte frames for the handshake (43, 33 to 36, 51 with version 11, 54 and 55 from version 3, 52), then AIO frames (magic `0xA100DA7A`): open session, socket options, resource pool, OpenFile (4) read-only with flags `0x800e`, IO (7) of up to 16 MiB with raw and zero-skip pieces, eight in flight.

NFC writes are not built: OpenVDDK documents none, so restores without a proxy upload over HTTP instead.

## Per-host proxies

The backups VM's own host shares no local datastore with the other hosts, so the backups VM cannot hot-add their disks. Each host gets a small proxy VM that the engine manages. For example, with five hosts of which three run backed-up VMs:

| VM | Host | Datastore | State |
|---|---|---|---|
| `airgap-proxy-192.0.2.12` | 192.0.2.12 | esxi-2 | deployed, off between runs |
| `airgap-proxy-192.0.2.13` | 192.0.2.13 | esxi-3 | deployed, off between runs |
| `airgap-proxy-192.0.2.14` | 192.0.2.14 | esxi-4 | deployed, off between runs; writes boot-check restores |
| `airgap-proxy-192.0.2.11` | 192.0.2.11 | esxi-1 | not deployed: no backed-up VM there; the first run that needs it deploys it |
| `airgap-proxy-192.0.2.15` | 192.0.2.15 | esxi-5 | not deployed, as above |

- Name `airgap-proxy-<host IP>`, 2 vCPU and 2 GB, cloned from the site file's `engine.proxy_template` onto the host's local datastore, extraConfig `airgap.role=proxy`, `disk.EnableUUID=TRUE` and 32 MB of video memory. A proxy is a new VM beside the host's other VMs, which the engine never moves or touches.
- Deploy: the engine makes an ssh client key and an ssh host key in `/etc/airgap-engine/proxies/<vm>/` and a NoCloud seed (volume `CIDATA`) carrying root's `authorized_keys` line, which forces `airgap-engine proxy-serve`, the host key and the engine binary. The upload's size is checked on the datastore, since an upload that read nothing exits 0. The seed is ejected with the proxy powered off and deleted from the datastore on every outcome, because it carries the host key. A clone takes about 10 minutes when the template sits on another host's local datastore; seeding and the first answer about a minute; later power-ons answer in about 16 s.
- A proxy is powered on only for a run that needs its host, and only when `vcenter.json` shows 6 GB of free memory and CPU under 80 percent. Every run starts and ends with `cleanup` on every proxy: every disk but its own detached (files kept), the deltas the engine made deleted, power off. A panic or an error inside `proxy::guarded` does the same; the guard tests `an_error_path_detaches_every_disk_and_powers_off` and `a_panic_detaches_every_disk_and_powers_off` were shown red with the cleanup removed and green with it. Each power-on and each hot-added disk is journaled, so a run killed mid-step leaves them to `reconcile`. `proxy-cleanup` takes the engine lock, so it never detaches a restore target that a waiting job has just attached; the units no longer run it (see Job journal and reconcile).
- Power-on goes through `isolation::proxy_power_on`: the name, the role marker, the host and no foreign disk are checked first.
- Health: on each use the engine asks the proxy's status. A binary whose BLAKE3 differs from the engine's is replaced over the same channel (`U`, checked by its hash). A proxy that never answered after its seed is seeded again on the same clone; one that still fails is destroyed and cloned anew.
- HotAdd read: `vm.disk.attach -link=true` makes a child delta of the snapshot's disk in the proxy's folder, so the snapshot's disk is only opened read-only. The proxy finds the device by its WWN, which it reads from VPD page 0x83 itself (the kernel leaves sysfs `wwid` empty for ESXi's disks). It refuses a device anything holds (a mount, LVM, dm or md) and names the holder. Before serving it masks LVM's udev autoactivation (`69-lvm.rules`) and turns multipathd off, since the first hot-add found the guest's volume group activated on the proxy. It reads, hashes (BLAKE3) and compresses (zstd 3) the blocks, and only zstd frames cross ssh; the backups VM checks each frame against its id, then seals and stores it. The proxy holds no repository key and writes nothing to its disk.
- `proxies.json` (see State files) carries host, state, version, last run with its read rate, and errors.

## Hash backends and remote GPU workers

`HashBackend` has one method, `hash_batch`.

- `Cpu`: BLAKE3 with SIMD, chunks in parallel on rayon. It is the default, and every other backend is checked against it. On a backups VM with 8 vCPU of an i9-9900 (AVX2) it measured 19.2 GB/s on 1 MiB chunks (`airgap-engine bench-hash`, 2026-11-16). That is about 230 times the 84 MB/s ingest, so hashing takes under half a percent of a run.
- `Gpu` (`gpu` cargo feature, `src/gpu.rs`): BLAKE3 as a WGSL compute shader on wgpu (Vulkan on Linux). Each chunk sits at a 64-byte boundary, zero padded. One dispatch compresses every 1 KiB BLAKE3 leaf of every chunk, one invocation per leaf; then one dispatch per tree level joins pairs of chaining values, carrying an odd last node up unchanged, until each chunk has its root. The compression function is generated unrolled, with the message schedule as constant indices. A batch is cut into dispatch groups of at most 64 MiB of input; the backend holds about 80 MiB of GPU memory (93 MiB for the whole worker process, `nvidia-smi`, 2026-11-16) and as much mapped host memory, reused for every group. The musl build for the backups VM has no `gpu` feature: a static binary cannot load `libvulkan`, and the VM has no GPU.
  - Measured on an RTX 2000 Ada (PCIe 4.0 x8) in a GPU host, 48 MiB of 1 MiB chunks, 2026-11-16: compute and readback 48 MiB in 0.76 to 0.80 ms (about 63 GB/s); with staging (6.3 to 6.7 ms) and the PCIe copy (8.5 to 8.6 ms) the backend gives 3.2 GB/s. The host's own CPU backend measured 23 to 30 GB/s, so on that host the GPU loses by the copy alone.
- Remote worker: `airgap-engine hash-worker` on a GPU host. The protocol on stdin and stdout is `S` (status JSON: free, reason, backend, the worker's own measurements), `H` (n chunks in, compute time and n hashes out), `T` (as `H`, with the first hash wrong, for the self-test) and `Q`. The worker keeps one batch in memory and writes nothing.
  - `--backend auto` opens the GPU only when its own gate is free, checks it on the reference vectors and the benchmark batch against the CPU, measures both, and keeps the faster. `--backend gpu` fails rather than fall back. Under the forced command the client may send one word as the ssh command, `backend=cpu`, `backend=gpu` or `backend=auto`, and anything else is refused; a worker's configuration sends it as `request`.
  - It is reached by ssh with a dedicated key per host, whose `authorized_keys` line forces the command, for example: `restrict,no-pty,no-port-forwarding,no-agent-forwarding,no-X11-forwarding,from="198.51.100.10",command="/var/lib/airgap-worker/airgap-engine hash-worker --gate gpumonitor --gpumonitor http://127.0.0.1:8790/v1/snapshot --card 0 --voice http://198.51.100.20:8787/health --backend auto --adapter \"RTX 2000 Ada\"" ssh-ed25519 ...` (`from=` is the backups VM's address). Keys and pinned host keys live in `/var/lib/airgap-engine/hashkeys/`, and the worker list in `/etc/airgap-engine/workers.json`. Removing the key line removes the access.
  - The gate is checked before each run and every 30 s. There are three kinds (`--gate` on the worker, `gate` in its `workers.json` entry). `status-command`: the worker runs `<command> status --json` (`--gate-command PATH` or `AIRGAP_GATE_COMMAND`) and reads the entry for its host (`--gate-host NAME` or `AIRGAP_GATE_HOST`) in `{"hosts": [{"host", "verdict", "gpu": {"jobs": [...]}, "router": {"voice": n}}]}`: free only with verdict `free`, no GPU job and no voice call; neither value has a default. `gpumonitor`: the engine reads gpumonitor's `/v1/snapshot` for the card by the same rule: the resident model servers (llama-server, vLLM) may be loaded but must be idle; any other process, an active or unknown server, a gpumonitor error, or under 1 GiB free on the card means busy; the worker's own process does not count. A live session on the voice bridge (`/health`, `live_sessions`) also means busy. The worker applies the same gate on its host before it opens the GPU. Busy or unreadable means the CPU. Nothing loads or unloads a model.
  - A worker is used only if its end-to-end benchmark, network included, beats the CPU. The CPU re-hashes every chunk of batches of 8 or fewer, and a random quarter (at least 8) of larger ones. A mismatch, error or timeout marks the worker bad for the run, logs it loudly, and hashes the rest on the CPU. A snapshot a worker hashed is restore-checked on the CPU before it counts.
  - The self-test (`worker-test`, daily) runs the reference vectors, 64 random chunks against the CPU and a corrupted answer the sample check must catch. When the worker kept its CPU but its GPU opened, the test is run again with `backend=gpu`, so the shader is tested on the real host every day.
  - VMs in `LOCAL_ONLY_VMS` are always hashed on the CPU of the backups VM. The list is empty, and a test holds that.
  - Measured from the backups VM to a GPU host over gigabit, 2026-11-16, three `bench-hash` runs: the network 116 MB/s (gigabit), end to end 0.12 GB/s with the worker's CPU and 0.11 GB/s with its GPU pinned (`backend=gpu`, hash 3.1 GB/s), against the backups VM's CPU at 10.6 to 22.7 GB/s. The selector chose the CPU every time. The gigabit link caps any remote worker at about 0.12 GB/s, so a remote worker wins only over a link near 20 GB/s.
- Worker hosts: a worker host has a system user (for example `airgap-worker`) with the binary and the forced-command key line. Without `/etc/airgap-engine/workers.json`, backup runs use the CPU only. A worker entry, as a JSON list: `{"name": "gpu-host", "ssh": "airgap-worker@198.51.100.3", "key": "/var/lib/airgap-engine/hashkeys/gpu-host_ed25519", "gate": "gpumonitor", "gpumonitor": "http://198.51.100.3:8790/v1/snapshot", "card": 0, "voice": "http://198.51.100.20:8787/health"}` (the worker's `auto`) and the same with `"name": "gpu-host-gpu", "request": "backend=gpu"`, which pins the GPU so its rate reaches `workers.json` and the dashboard. A worker whose own gate is `status-command` has `"gate": "status-command"` here: the engine asks the worker, whose gate answers. `known_hosts` is optional.

## Mount and browse

`airgap-engine mount <vm> <run|latest>` starts `airgap-engine-mount@<run>_<vm>.service` (Type=notify). It serves a read-only FUSE view (`fuser`, pure Rust) at `/run/airgap-engine/mnt/<vm>/<run>/`: `disk0.raw`, `manifest.json`, `<vm>.vmx` and `<vm>.nvram`. Reads go through the same authenticate-and-rehash path as a restore, with a 64-chunk cache. `unmount` stops the unit, and its ExecStop unmounts (lazily in ExecStopPost if the server is already gone). Measured: the FUSE `disk0.raw` of CertStore compared byte for byte equal (`cmp`) with a restore of the same snapshot. Both took about a minute for 42.95 GB.

## Single files from a VM image

In the console, [Restore and Single files](INVENTORY.md#download-a-file-from-a-vm) open local engine snapshots and completed VM exports. The staged-image browser accepts only self-contained streamOptimized VMDKs referenced by the verified export. It uses a private read-only mount for each request.

`ls` and `cp` mount the snapshot if needed and open `disk0.raw` (or `--disk diskN`) with `guestmount --ro -i --format=raw` at `/run/airgap-engine/guest/<vm>/<run>/<part>`. They list a directory or copy one regular file out, then unmount what they mounted unless `--keep` is given. A guest path must be absolute, without `.` or `..`. `ls-image` and `cp-image` do the same on any image file, including a streamOptimized `.vmdk` from an OVF export.

Measured on CertStore:

- From the store: `ls /etc` returned 200 entries in 21 s, and `cp /etc/hostname` returned `certstore`, 12 bytes.
- From an OVF export's vmdk: `ls /etc` took 25 s, and the hostname was `certstore`.

## Boot checks

`airgap-engine bootcheck` runs weekly, Saturday 03:30 Central: clear of the weekly OVF job (Sunday 05:00 Central) and serialized with the daily backup by the engine lock. For each VM in turn:

1. The newest snapshot is mounted.
2. The host is the one with the most free memory among those carrying `airgap-isolated` on an uplink-free vSwitch. It needs the VM's memory plus 8 GB, or the VM is recorded as skipped.
3. Its local VMFS datastore needs the disks' capacity plus 10 percent.
4. `zz-bootcheck-<vm>` is created powered off, with its only NIC on `airgap-isolated` from creation, the hardware from the manifest, and extraConfig `airgap.restore=<stamp>`. An EFI VM also gets the `.nvram`.
5. The disks are written through the host's proxy (see Restore write path). Without a proxy, they are uploaded from the mount as flat extents with descriptors and read back by download.
6. The VM powers on through the isolation guard. It passes on a green VMware Tools heartbeat within 600 s, and is then powered off and destroyed.

Scheduled and VM-level checks write `bootchecks.json`. The Console’s point-level Boot check uses `airgap-engine bootcheck-point <snapshot>` instead. It reads the named manifest under the engine lock. A missing or mismatched manifest stops that check. The command never falls back to the newest snapshot.

Manual point results go to `point-checks.json` with a bounded history of 200 checks. The Console shows the latest known check for each exact snapshot and uses only the VM-level history for scheduled health.

Measured 2026-11-16, CertStore from the incremental VADP snapshot `20261116-005413_CertStore`:

- restored to esxi-4 on 192.0.2.14: 42.95 GB in 570 s, about 75 MB/s through `datastore.upload`;
- the guard confirmed every NIC on `airgap-isolated`;
- the VMware Tools heartbeat was green after 50 s: pass;
- the VM was destroyed, and no `zz-` VM remained.

### Restore write path

`restore::write_through_proxy` writes a snapshot into the disks of the VM the restore just created, and only those.

- The write guard runs before each disk is attached, against what vCenter says at that moment: the disk's VM must be in the restore's list of created VMs, be named `zz-*` or `<vm>-restored-<stamp>`, carry `airgap.restore=<stamp>`, and the disk must sit in that VM's own folder with no parent. Anything else, a production VM's disk above all, is refused and never attached. The guard test `a_production_disk_is_never_written` (Wiki's disk as the target) was shown red with the guard removed and green with it.
- The new VM's disk is hot-added read-write (`-link=false`) to the target host's proxy. The backups VM sends each nonzero chunk as its stored zstd frame; the proxy decompresses it, checks it against its BLAKE3 id, and writes it. Zero chunks are not sent, since a new thin disk reads as zeros.
- After `fdatasync` and dropping the page cache, the proxy hashes every chunk range of the disk as written, and each hash must equal the manifest's before the restore counts. Then the disk is detached; any error detaches everything and powers the proxy off.
- NFC writes are not built (OpenVDDK documents none). A host whose proxy cannot run gets the HTTP upload, verified by download.

Measured 2026-11-16, CertStore (42.95 GB disk) from the HotAdd snapshot `20261116-023648_CertStore` onto esxi-4 through `airgap-proxy-192.0.2.14`: 5319 nonzero chunks (5.58 GB) written in 13 s, all 40960 chunks read back equal to the manifest in 25 s, 50 s for the whole restore against 570 s for the earlier HTTP upload. The VMware Tools heartbeat was green 40 s after power-on. `restore-guard-check Wiki` and `restore-guard-check secrets` (read-only) showed the guard refusing both production disks, whether or not the VM was listed as created.

### The isolation invariant

`isolation::guarded_power_on` is the crate's only power-on. It reads the VM and host fresh and refuses unless:

- the name starts with `zz-`;
- every NIC is on the standard port group `airgap-isolated` (a distributed or opaque backing is refused);
- on that host, `airgap-isolated` sits on exactly one vSwitch with no physical uplink.

The guard test `any_nic_off_the_isolated_group_refuses` was shown failing against a version that checked only the first NIC, then passing. A source scan test fails if any other file issues a power-on.

`airgap-engine cleanup`, run after every boot check (`ExecStopPost`, followed by `reconcile --no-wait`) and by hand, takes the engine lock, so it never runs under a job mid-step. It destroys stale clones, `zz-bootcheck-*` and unverified `zz-restore-*` work VMs; renames a verified restore whose rename failed; and tears down a `zz-instant-*` VM only when `instant.json` does not record it as starting, running or keeping (a user's instant VM stays, with its mount). It removes only mounts it did not leave to someone: each mount's maker is recorded in `mounts.json` (`owner` browse, readiness, instant, bootcheck or restore, from the command that mounted it, with its pid and the pid's start time). A mount stays while its maker runs or an active instant VM runs from it; a boot check, restore, instant or readiness mount whose maker is gone is removed; a browse mount, or one nobody recorded (owner `unknown`, from when it was first seen), is removed only once 72 hours old. An unreadable `instant.json` leaves every instant VM and every mount; an unreadable `restores.json` leaves every `zz-restore-*` VM; an unreadable `mounts.json` leaves every mount. One failure does not stop the rest: cleanup tries every step and exits with an error listing every failure.

### Restore targets

`RestoreTarget` in `bootcheck.rs` builds a separate powered-off vSphere VM from the point’s disk images and hardware record. It refuses to overwrite an existing VM. Use [Restore for KVM](#restore-for-kvm) for a portable disk export or [Direct restore to OCI](OCI.md) for an eligible cloud import.

The manifest's hardware record:

- firmware (`bios` or `efi`) and secure boot;
- vCPUs, memory and the guest OS id;
- each disk's size and controller type (`pvscsi`, `lsilogic`, `nvme`, `sata`);
- each NIC's MAC, adapter type and port group.

A Proxmox target would need:

- each disk as a raw or qcow2 volume, created and filled through Proxmox's API (`pvesh` or the REST API, or `qm importdisk`);
- a mapping from each port group to a Proxmox bridge and VLAN, keeping the MAC;
- virtio drivers in the guest in place of pvscsi and vmxnet3 (see Proxmox preparation), or SATA and e1000 for a first boot;
- an OVMF VM with an EFI disk for `efi` guests.

For a vSphere point, [prepare the guest](#proxmox-preparation), export it with `restore-kvm`, then import the disks and configure the target in Proxmox. The vSphere restore action does not create the Proxmox guest. Points captured with [native Proxmox VE backup](NATIVE.md#proxmox-ve) have a separate return path.

## Instant recovery

`airgap-engine instant <vm> <run|latest>` mounts the snapshot and exports the mount read-only over NFS to one ESXi host. It uses knfsd: `ro,no_root_squash,no_subtree_check,sync,fsid=<hash>`, needed because a FUSE file system has no device number. The host mounts it as NFSv3 datastore `airgap-instant-<vm>`, read-only. Beside each `diskN.raw` the mount serves a made-up `diskN.vmdk` descriptor with a relative extent and `ddb.deletable = "false"`. A second export, `rw,no_root_squash,no_subtree_check,sync`, is `/srv/airgap-scratch/<vm>` on the backups VM's scratch disk (its own 256 GB thin VMDK, `/dev/sdc`, ext4 label `airgap-scratch`, on esxi-4), mounted on the host as `airgap-scratch-<vm>`. `zz-instant-<vm>` is created there with no disk; each disk is then added by `ReconfigVM_Task` as a linked child whose parent is `[airgap-instant-<vm>] diskN.vmdk` and whose file name is the scratch datastore alone, so the VM's folder, its swap file, the delta and every write land on scratch. No host datastore is used until the VM is kept, so a host with a single datastore can run and keep an instant VM, and a guest that fills scratch stops only itself. `instant` refuses while one is started, running or being kept, and refuses when the scratch file system is not mounted (the root file system's device) or has under 20 GB free. It powers on through the isolation guard. The state is recorded as `starting` before anything is made; a failure at any step undoes every step from that record. `instant-teardown` takes the engine lock, refuses while a keep's move is running, detaches the disks (files kept), destroys the VM, and only once it is gone removes both datastores, both exports, the scratch folder (then `fstrim`) and the mount, the mount only when this instant VM made it.

`airgap-engine instant-finish <vm>` keeps the instant VM: while it runs, `RelocateVM_Task` with `moveAllDiskBackingsAndConsolidate` moves it onto the host's roomiest VMFS datastore that holds the full disks plus the swap file (the VM's memory) with a tenth spare, each child and its NFS parent consolidated into one thick disk. Storage vMotion within one datastore does nothing (tried 2026-11-16: the task succeeded at once and left the parent), and `PromoteDisks_Task` is refused ("not supported"), which is why the VM starts on scratch. Before the move the state becomes `keeping` with the task's id; a Keep that was cut off or timed out resumes: it waits for that task if vCenter still runs it, and skips the move once no disk is on an engine NFS datastore or has a parent. A failed move returns the state to `running`. A missed task reading is retried; ten in a row, or the four-hour limit, end the wait as unknown, never as failure. The engine then reads every disk back, off NFS and without a parent, or it stops before touching NFS. Then the datastores, exports, scratch folder and mount go, and the VM is renamed `<vm>-restored-<stamp>`, which takes it out of the engine's `zz-` VMs; `instant.json` lists it under `kept` for good. It stays on `airgap-isolated`. Measured 2026-11-16 with CertStore on 192.0.2.14 from local VMFS: 43 GB consolidated in 6.5 min, VMware Tools running throughout.

`airgap-engine restore-vm <snapshot>` restores a snapshot as a new VM through the boot check's write path (HotAdd read-write through the host's proxy, HTTP upload as the fallback, every chunk read back against the manifest), on the host that carries `airgap-isolated` and its roomiest datastore. It writes into `zz-restore-<vm>-<stamp>`, which a failure destroys and `cleanup` knows, and renames it `<vm>-restored-<stamp>` once every disk is checked. The work name is marked verified in `restores.json` before the rename, which is tried three times; a verified restore whose rename failed is renamed by `cleanup`, never destroyed. The VM is powered off with its NIC on `airgap-isolated`. Measured 2026-11-16: CertStore, 42.95 GB in 65 s through `airgap-proxy-192.0.2.14`, 40960 chunks equal.

Why it is built this way (root cause of the 2026-11-16 failure, found with the VM's `vmware.log`, an NFS capture and probes on a throwaway VM): the first design put the descriptor on local VMFS naming `/vmfs/volumes/<nfs>/disk0.raw`. ESXi refuses to open a flat extent on another datastore than its descriptor's: the open fails with "Operation not permitted" before any NFS request is sent, also over a read-write ext4 export, so neither the read-only export nor FUSE was the cause. Moving the descriptor beside the raw file fixes the open. govc's `-link` then put the child beside its parent, on the read-only datastore, and linking a child writes `ddb.deletable` into the parent descriptor; both writes fail with "Read-only file system". A child named on the local datastore and a parent descriptor that already says `ddb.deletable = "false"` need no write on the NFS side; a probe VM so built powered on over a read-only export and a read-only NFSv3 mount. NFS 4.1 changed nothing.

## Job journal and reconcile

`/var/lib/airgap-engine/journal.jsonl` holds one JSON row per line, each synced as it is written. Every line-per-record file (`journal.jsonl`, `runs.jsonl`, `bench-history.jsonl`, `cbt-changes.jsonl`) is appended through `util::append_line`, which ends a torn last line first, and read as bytes line by line, so a line cut short, even inside a character, costs only itself (guard tests `a_row_appended_after_a_torn_line_is_read` and `a_row_cut_inside_a_character_hides_no_other_row`). A journal that exists but cannot be read is an error naming it, never an empty journal: reconcile removes and ends nothing and exits non-zero, no job starts, retention and GC do not run (gc.json records the failure), a backup gets no CBT base, and backups.json keeps the leftovers it last held (guard test `an_unreadable_journal_stops_reconcile_and_is_never_taken_for_empty`). Likewise mountinfo that cannot be read is never "nothing mounted": GC does not run and mounts.json is not rewritten. A job (`backup`, `bootcheck`, `restore-vm`, `instant`, `offsite`, `gc`, `cbt-enable`, `proxy-ensure`, `ready-fix`) takes the engine lock, runs `reconcile`, then writes `started` {cmd, run, pid, pid_start, boot}. Before it makes anything outside its process it writes `acquired` {id, res, undo}; once the thing is gone it writes `released` {id, how, by}, and a removal that failed writes `cleanup-failed` {id, error, by} and stays open. A backup writes a `note` with each VM's result. At its end the job sweeps what it still holds, then writes `ended` {result ok|failed|done|killed, error, by}; `done` is a job other than a backup that returned (its outcome is in its own state file). `cleanup`, `proxy-cleanup`, `instant-finish` and `instant-teardown` take the engine lock without being journaled jobs: they make nothing a dead job could leave, and reconcile runs at the start of the next job.

What is journaled (`res.kind`, with what removal needs): `snapshot` {vm, name} (`airgap-engine-<run>` and the CBT prime), `vm` {name} (a `zz-airgap-` clone, a restore's new `zz-` VM), `proxy-disk` {proxy, file, link} (a hot-add), `proxy-on` {proxy}, `store-tmp` {dir, since} (packs being written), `local-path` {path} and `datastore-file` {ds, path} (a proxy's seed, which carries its ssh host key), `store-snapshot` {name} (a failed snapshot to delete), `fix-snapshot` {vm, name, since, revert, steps_done, steps} (a live readiness fix's `airgap-readyfix-<stamp>` snapshot; see Make ready), `kvm-work` {dir} (a `restore-kvm` work directory; see Restore for KVM). Instant VMs and mounts are not journaled: they outlive their job on purpose.

`airgap-engine reconcile [--dry-run] [--no-wait] [--sweep]`, holding the engine lock, removes every open resource of each job that is not running (a job runs only while its pid has the same start time in the same boot) and writes `ended` `killed` for a job that died without one. Every removal first re-applies the engine's rules: only `zz-` VMs, only `airgap-engine-*` snapshots and, for a fix snapshot, only `airgap-readyfix-<stamp>`, only role-marked proxies (foreign disks detached, files kept), only proxy seeds and the store's `tmp/`; a row naming anything else is refused and never acted on (guard test `a_forged_row_naming_production_is_refused`, shown red with the check removed). A `zz-restore-*` VM listed in `restores.json` is kept for `cleanup` to rename; while `restores.json` is unreadable no `zz-restore-*` VM is destroyed, as in `cleanup` (it stays open with the error). A removal that fails stays open and is tried again by the next reconcile. For a dead backup it appends that run's `runs.jsonl` line (`ended: "killed"`, the VMs it finished) and makes it `last_run`; whenever it acted it appends a `kind: "reconcile"` line and rewrites `leftovers` in `backups.json`. It then drops jobs that ended more than 30 days ago with nothing open.

- It runs inside the lock at the start of every journaled job.
- `ExecStopPost` of `airgap-engine-backup` (`--no-wait --sweep`), `airgap-engine-bootcheck` (after `cleanup`, `--no-wait`) and `airgap-act@` (`--no-wait`), each prefixed `-` and with `TimeoutStopSec=30min`. `--no-wait` exits at once when a job holds the lock, since that job reconciled at its own start, after the dead one released the lock. With nothing open it reads no credentials and calls nothing, so it is harmless after a console action that is not the engine's.
- `--sweep` also removes what no journal knows (a run before the journal, an older binary): every proxy cleaned up, `airgap-engine-*` snapshots on the default VMs, `zz-airgap-<vm>` clones. Under the lock no job is running, so this is safe.
- `--dry-run` takes no lock, removes nothing, prints what it would do, and with `--sweep` only reads vCenter.

## External calls

govc and curl run through `src/exec.rs`. Each call has an overall limit and, for a stream, a stall limit (ten minutes without a byte); the watchdog kills the whole process group. stdout and stderr are always drained, so a full pipe never blocks the child, and a child is killed and reaped when its caller fails, returns early or panics. The clone download's deadlock (the store failing mid-stream while govc was blocked writing into a pipe that was still held, until the unit's time limit) is gone: a consumer error kills the child before anyone waits for it.

- Limits by govc verb: reads (`vm.info`, `ls`, `find`, `object.collect`, `device.ls`, `datastore.ls`, `host.info`) 5 minutes, small downloads 30 minutes; `snapshot.create` 1 hour, `snapshot.remove` 3 hours, `vm.clone` 4 hours, other changes 20 minutes to 2 hours. curl carries `connect-timeout = 30` and `max-time` (300 s for SOAP, 600 s for a Range read) and `speed-limit` 64 KiB/s over 120 s for Range reads, so a stall is curl's exit 28.
- Reads are retried five times with backoff from 2 s (about two minutes, enough for a vpxd restart): govc reads, login, `QueryChangedDiskAreas`, `RetrieveInternalContent`, `NfcGetVmFiles`, Range reads, `.vmx` and `.nvram` downloads. A change is repeated only when it never reached the far side (connection refused, name not resolved).
- Results are done, failed, or unknown. A change cut off by its limit or by a network fault is `[unknown]`: vCenter's task may still run, so what it may have made stays journaled. A read that still fails after its retries is `[unavailable]`. The classifier and the retry rule are under test (`the_classifier_separates_done_not_sent_transient_and_permanent`, `retries_only_what_is_safe_to_repeat`).
- Not covered: calls that other modules make with `util::capture` on `govc.cmd()` directly (`datastore.upload` in the boot check, some calls in instant recovery and the isolation guard) are drained but not time-limited. The proxies' ssh has `ServerAliveInterval=15` and NFC sockets have read timeouts.

## Proxmox preparation

`airgap-engine readiness` inspects each VM's newest snapshot through the read-only mount with libguestfs (nothing written anywhere) and writes `readiness.json`.

For Linux guests it reports:

- each of `virtio_blk`, `virtio_scsi`, `virtio_net` and `virtio_pci`: built into the default kernel (`=y` in `/boot/config-*`, or listed in `modules.builtin`), in its initramfs (`lsinitramfs`), or missing;
- fstab entries that use a `/dev/sdX`-style name;
- the default boot entry's `root=`, read where the guest boots from: on UEFI firmware a full `grub.cfg` on the ESP (RHEL 7 and 8) over the one under /boot, which is then stale (an ESP `grub.cfg` that hands over with `configfile` is a stub and is passed over); with BLS (`blscfg`, or loader entries and no `linux` line) the default entry in `/boot/loader/entries` (grubenv's `saved_entry`, else the last), its `$kernelopts` from grubenv. A `root=` that could not be read (no `grub.cfg`, no entry) is not stable: it was not checked. A `/dev/sdX` root under BLS or on the ESP, or one not read, is the kind `grub-root-layout`, which no live step rewrites; it goes to a person or to conversion at restore;
- network config (netplan `ethernets`, NetworkManager Ethernet profiles, ifupdown) that matches a physical interface by name, not MAC. Virtual interfaces are left out (VLANs `x.100`, aliases `x:1`, bonds, bridges, tunnels, WireGuard, by name prefix, NetworkManager `type=` or ifupdown options such as `bond-slaves` and `bridge_ports`): their names do not follow the bus and a `.link` cannot pin them;
- VMware-only packages.

For Windows guests it reads `Windows\System32\config\SYSTEM` from the guest mount and reports:

- the control set `Select\Current` names, which is what `CurrentControlSet` maps to at boot;
- for each of `viostor`, `vioscsi` and `netkvm`: whether its service key exists, its `Start` and `ImagePath`, and whether the driver file is on disk;
- the boot storage path: the storage drivers (viostor for a VirtIO Block disk, vioscsi for VirtIO SCSI) that are installed, set to `Start = 0` and present on disk. Where `Control\CriticalDeviceDatabase` binds PCI devices (Windows 7 and earlier), the driver also needs a `pci#ven_1af4` entry there. The guest is ready to boot from a virtio disk when one storage driver qualifies;
- netkvm installed and not disabled (`Start = 4`);
- whether the hive is dirty (its two sequence numbers differ): changes still in `SYSTEM.LOG1`/`LOG2` are not replayed, so a value can be older than the running guest's;
- the virtio-win drivers in the driver store, and the QEMU guest agent.

When the hive cannot be read, the driver store decides and the report says why the hive was not read.

The hive is parsed in the engine (`winreg.rs`, the regf format: base block, hbins, `nk`/`vk` cells, `lf`/`lh`/`li`/`ri` lists). The backups VM has libhivex but not `hivexget`, and a parser in the engine needs no process per value and runs in the tests. Every offset is checked against the file, a hive over 256 MiB is refused, and a malformed hive is an error in the report, never a crash.

Both kinds also get the firmware and a verdict: ready, or each missing item with its fix. `readiness --no-save` prints the reports and leaves `readiness.json` as it is.

The fixes all work while the VM is still on VMware, so a guest can be made ready ahead of time, by hand or by Make ready (below).

- Virtio modules in the initramfs:
  - On Debian and Ubuntu, add `virtio_blk`, `virtio_scsi`, `virtio_net` and `virtio_pci` to `/etc/initramfs-tools/modules`, then run `update-initramfs -u -k all`.
  - With dracut, put `add_drivers+=" virtio_blk virtio_scsi virtio_net virtio_pci "` in `/etc/dracut.conf.d/virtio.conf`, then run `dracut -f --regenerate-all`.
  - Modules built into the kernel need nothing.
- Mount by UUID: replace `/dev/sdXN` in `/etc/fstab` with `UUID=$(blkid -s UUID -o value /dev/sdXN)`, make sure `GRUB_DISABLE_LINUX_UUID` is not `true`, and run `update-grub`.
- Match the network by MAC: in netplan, give the interface `match: {macaddress: <mac>}` and `set-name: <name>`. In NetworkManager, use `mac-address=`. Alternatively, a systemd `.link` file can name the interface by MAC. Without one of these, `ens192` becomes `ens18` and the configuration no longer applies.
- open-vm-tools is harmless off VMware. Legacy VMware Tools should be replaced by open-vm-tools.
- Windows:
  - Install `virtio-win-gt-x64.msi` and `qemu-ga-x86_64.msi` from the virtio-win ISO. The drivers stay dormant on VMware.
  - Set `HKLM\SYSTEM\CurrentControlSet\Services\viostor\Start` and `...\vioscsi\Start` to 0 (boot start).
  - On Windows 7 and earlier, also add the virtio controller to `CriticalDeviceDatabase` (`pci#ven_1af4&dev_1004&subsys_00081af4&rev_00` for vioscsi, `...dev_1001&subsys_00021af4...` for viostor) with `Service` and the SCSI adapter `ClassGUID`, as virt-v2v does.
- At restore time, an image that was not prepared can be converted with `virt-v2v-in-place` (libguestfs, free). It installs virtio drivers and fixes the boot configuration of a Linux or Windows image.

Results on 2026-11-16, read from the latest snapshot of each VM (Linux; no Windows VM was available to test):

- CertStore: not ready. Kernel 7.0.0-43-generic has the virtio modules built in, root is `/dev/mapper/...` (stable), firmware BIOS, open-vm-tools present. The netplan file matches `ens160` by name, so the network would not come up under KVM. Fix: add `match: {macaddress: <mac>}` with `set-name: ens160`.
- Wiki: ready. Same kernel and root layout; the netplan file matches by MAC (`match: macaddress` with `set-name: ens160`), checked by copying the file out of the snapshot. No QEMU guest agent, which a Proxmox restore can live without.

`readiness.json` keeps every VM's latest report: a call for some VMs replaces theirs and keeps the rest, under `/run/airgap-engine/readiness.lock`. The console's Inspect button runs `readiness --vms <vm>`.

### Make ready

Inspect the newest stored backup after every change. When a newer recovery point appears, the console asks for a new inspection and hides the old repair options. Inspect again also works on a ready VM. The engine checks the report against the newest snapshot under its job lock before applying a live fix.

A VM that is not ready can be made ready by either of two routes. The console's Make ready button on its readiness card opens both under the card.

Route a, the live fix: `airgap-engine ready-fix <vm> [--confirm <vm>]` (`readyfix.rs`) applies the fix of each missing item in the running guest through vCenter guest operations (VMware Tools), under a vCenter snapshot.

- It plans from the newest readiness report: each missing item carries a `kind`, and a report without kinds (an older engine's) is refused until the VM is inspected again. Every value put into a guest script (a device, an interface name, a module, the kernel version) is checked to a closed shape first.
- Linux steps, each checking live state first and failing closed:
  - fstab: where `findmnt --verify` exists, the current `/etc/fstab` is verified first, and a file it already rejects is refused: a rejection of the rewrite only means something when the original passes. Each device-named entry is rewritten to `UUID=` from `blkid` on the live guest. An empty UUID fails the step, and so does a UUID that `blkid -c /dev/null -t UUID=<u>` finds on more than one device (a cloned disk would mount either). The new file is checked (same line count, `findmnt --verify`, no named device left) before it replaces the old one, which is kept as `/etc/fstab.airgap-<stamp>`.
  - grub: first it declines, before any change, the layouts readiness hands to a person: a full `grub.cfg` on the ESP of a UEFI guest, and BLS entries. Then `GRUB_DISABLE_LINUX_UUID` is set to false where it is set, and `update-grub` (or `grub2-mkconfig`) runs. The step fails unless the default entry's `root=` is then stable.
  - net: each physical interface matched by name gets `/etc/systemd/network/10-airgap-<name>.link` naming it by its MAC (`[Match] MACAddress=` and `OriginalName=eth[0-9] eth[0-9][0-9]`, `[Link] Name=`). `OriginalName=` matches the kernel's own name before any rename (`ethN` for a NIC on VMware and on KVM), so a VLAN, bond or bridge that carries the NIC's MAC under a name given in user space (`ens192.100`, `eth0.100`, `br0`) is never matched and renamed. `OriginalName=` is in systemd 218 and later (RHEL 7 has 219); an older systemd ignores the key and matches by MAC alone. A bond member's MAC is its permanent one (`bonding_slave/perm_hwaddr`), which udev sees when the device appears. A name with no device under `/sys/class/net` is virtual and is passed over, as readiness passes it over. Before any file is written, every name is checked: one that is not an interface now, or a physical interface that shares its MAC with another (a `.link` by MAC would name both), fails the step. The name then survives the new bus, so netplan, NetworkManager and ifupdown configs that name it keep working, and readiness counts a name pinned this way as ready (a `.link` with a name and no MAC pins nothing). A `.link` file, not a netplan edit: one mechanism covers all three config systems, and no YAML is rewritten. The netplan `match: {macaddress}` with `set-name` route is the alternative, still listed in the item's fix text. Either way, the Proxmox restore must keep the NIC's MAC.
  - initramfs: a module listed in the kernel's `modules.builtin` is present already and is named, not added. The rest are added to `/etc/initramfs-tools/modules` (or a dracut `add_drivers` file), the initramfs is rebuilt, and each module is checked to be in the default kernel's image.
- Windows steps, as PowerShell scripts copied to `C:\Windows\Temp` and run there:
  - the virtio-win drivers from `virtio-win-gt-x64.msi` and the QEMU guest agent from `qemu-ga-x86_64.msi`, each skipped when already installed and checked after `msiexec`. Both MSIs must be placed on the backups VM in `/var/lib/airgap-engine/virtio-win/` from the virtio-win ISO; nothing downloads them, and a fix that needs one refuses to start without it. Only x64 is staged.
  - On Windows 11 the driver binary may run directly from the Driver Store. If the MSI staged the package without creating a service on VMware, Make ready uses the service section of the matching Red Hat INF after verifying the signed catalog and driver.
  - Make ready sets `Start=0` for the installed VirtIO storage services and resets a pre-existing DWORD `StartOverride\0` to zero. It reads the settings back. Booting again without a VirtIO controller can restore a manual override, so inspect the final backup after the last VMware boot. If necessary, repeat Make ready before shutting down for the migration backup.
  - On Windows 7, Server 2008 R2 and earlier, the `CriticalDeviceDatabase` entries for both, with `Service` and the SCSI adapter `ClassGUID`; on later versions the step changes nothing.
  - `netkvm` `Start=3` when it was disabled.
- Legacy VMware Tools are left for a person; the card lists what the fix left.
 - The snapshot: `airgap-readyfix-<stamp>-<short-job-hash>-<random-suffix>`, with memory (`snapshot.create -m=true`), so a revert returns the VM running. The name stays below 80 characters. Its prefix is outside `airgap-engine-*`, which a backup and `reconcile --sweep` remove on sight. A VM that already carries an `airgap-readyfix-*` snapshot (one kept for a person), or has an open `fix-snapshot` row in the journal (a create whose outcome is unknown), gets no second fix until that one is decided.
- The journal row says where the fix stands. It is `fix-snapshot` {vm, name, since, revert, steps_done, steps}, and a fix keeps one open at a time: each new row is acquired before the one it replaces is released, so a kill between leaves both and reconcile reads the newer first. Before the create the row is `revert: false, steps_done: 0`; as step i starts it becomes `revert: true, steps_done: i`; when step i passes, `revert: false, steps_done: i+1`. A step that fails, or a guest that stops answering after the steps, reverts the VM to the snapshot and then removes it, however long the lock wait and the steps took; a revert that fails keeps the snapshot and never removes it (guard test `a_failed_revert_is_never_followed_by_the_remove`). Once every step passed and the guest answers (VMware Tools running and a no-op command returns), the snapshot is removed.
 - A `snapshot.create` cut off with its outcome unknown ran no step, so there is nothing to revert to. Reconcile observes the VM snapshot tree: it removes a late snapshot once listed and closes an absent create after the client's timeout window. Before that window ends, the row stays open.
- The `running` status is written only once the journal holds the snapshot's row, so every `running` has a row that reconcile closes.
 - Reconcile undoes a killed fix by its open row (guard tests kill before and after every vCenter call and journal write): a row with `revert` reverts and then removes; a row without only removes, so the steps that passed stay. A row with steps done whose guest fails the live fix's VMware Tools and guest command check keeps the snapshot for a person, since those steps may be why. Reconcile reverts automatically only within an hour of the snapshot (`REVERT_BOUND`); past that the guest may have done real work since, so the row stays open as a leftover naming the snapshot, for a person to revert to or remove in vCenter. When one row keeps a snapshot, every older row of it in the same pass keeps it too. The card's status follows: a fix that stopped reads failed, with what reconcile did, and one reconcile could not finish undoing reads failed and pending until a later pass finishes it.
 - A VM is reverted to one snapshot at most once. `readyfix.json` records the previous current snapshot reference and the revert as started (`reverted.done: false`) before it is asked for. A lost response is proven only when vCenter's current snapshot changes to the intended reference. If it was already current, the outcome remains unknown. An uncertain revert is never repeated; the card tells a person to inspect the VM, revert by hand if needed, remove the snapshot, and reconcile. An unreadable `readyfix.json` reverts and removes nothing, and no fix starts on it.
- A revert discards changes CBT may already have counted, so the next backup of the VM reads its disks whole: a CBT base from a run before the revert is refused. The floor is set when the revert is recorded as started, and also whenever reconcile removes, or finds gone, the snapshot of a row with a step run: while it was there a person may have reverted to it by hand (guard tests `a_snapshot_found_gone_after_a_step_sets_the_cbt_floor` and `a_snapshot_kept_for_a_person_and_reverted_by_hand_sets_the_cbt_floor`). While any `airgap-readyfix-*` snapshot is on the VM, a backup takes no CBT base at all, since a person may revert to it and keep it (guard test `a_fix_snapshot_on_the_vm_drops_the_cbt_base`).
- A revert also throws away whatever the guest wrote while the fix ran. The fix takes minutes; services keep running during it.
 - Logins: the logins already in use on each guest, from the site file's `engine.guest_logins`: usernames are configuration (`user`, or `user_env` for a username kept in `creds.env`), passwords come from `/etc/backups/creds.env` by the name `password_env` gives. VMs may share a login and its password name. A VM not listed has no live fix and offers only route b, as does one whose `creds.env` lacks a name it needs. Whatever writes `creds.env` must keep those names. Values are read as the shell reads them (a writer using Python's `shlex.quote` keeps a quote, a space or a `$` in a password). Before the snapshot, the fix logs in and checks the login can act as root with the same invocation the steps use: root as itself; otherwise `sudo -n` first, and when that asks for a password, `sudo -S -k` with the login's password (guard test `the_precheck_picks_the_sudo_the_steps_use_and_the_password_never_reaches_a_script`). With passwordless sudo the script goes on stdin and the password never does. With a password, the script is copied into the guest as `/tmp/airgap-readyfix-<step>.sh` and stdin carries only the password; `-k` makes sudo ask even with a cached timestamp, so the password is always read by sudo and never by a shell. The guest cleanup removes this upload even when sudo fails. A login that cannot become root either way makes nothing. On Windows, the built-in Administrator, or an administrator on a guest with UAC's remote token filtering off: UAC filters the token of any other administrator that logs in through VMware Tools, and the registry and msiexec steps then fail (and revert). The Windows `.ps1` upload is also removed after execution or failure. govc gets the login in `GOVC_GUEST_LOGIN` on the guest commands only, never as an argument, and every message from a guest command has the login taken out; it never reaches the journal, `readyfix.json` or an error (guard test `the_guest_login_reaches_only_guest_commands_and_never_an_argument_a_message_or_a_file`, run against a stand-in govc). `readiness` records whether the login is there (`live_fix_login`) and the creds.env names it needs (`live_fix_login_keys`, names only), so the card names what is missing; Inspect again (in the Make ready box) after `creds.env` gains one. A report from before Make ready carries no item kinds and is refused by the fix until it is inspected again.
- A VM in the site file's `confirm_fix_vms` (a secrets server, say) needs its own confirmation: the console asks for its name typed, and the engine refuses `ready-fix <vm>` without `--confirm <vm>`. Without the list in the site file every live fix is refused (guard test `a_confirm_vm_is_never_fixed_live_without_its_own_confirmation`).
- The job takes the engine lock like any job, so no backup reads the VM mid-fix.
- After the fix, the card reads "fixed, waiting for the next backup" until a snapshot taken after the fix is inspected (its Inspect again button reads the newest); that snapshot's verdict then decides.
- What the tests run: every Linux step through `sh -n`; the fstab step for real against a copy with a stand-in `blkid` and a `findmnt` that judges the file it is given; the net step against a stand-in `/sys/class/net`, with readiness then read from the result; the grub step against a stand-in `/boot` per layout; the initramfs step against a `modules.builtin`; every PowerShell step through the PowerShell parser (an ignored test writes them out), and the whole fix against a stand-in govc. No step has run in a real guest.

Route b, convert at restore. `airgap-engine ready-mark <vm> convert|none` records the choice in `readyfix.json` without changing the live VM. For a guest marked `convert`, `restore-kvm` runs `virt-v2v-in-place` on the restored disks. Linux conversion prepares the initramfs and boot configuration. Windows conversion needs a matching virtio-win ISO. [Check the export](#restore-for-kvm) before importing it.

### Restore for KVM

`airgap-engine restore-kvm <snapshot> <dir>` restores a snapshot for a KVM host: each disk as a raw image, sparse (a zero chunk is a hole, every other chunk read from the store authenticated and re-hashed), with the hardware record and, for a VM marked for conversion, a libvirt description, then `virt-v2v-in-place` on those images before anything boots them. The store is only read. Proxmox itself is not touched: importing is a person's step, `qm importdisk <vmid> <file> <storage>` per disk in order, with the VM's CPUs, memory, firmware and each NIC's MAC from `kvm.json`.

- Names: everything is written into `<dir>/<vm>-kvm-<stamp>.work`. Only when every image is written and, for a marked VM, the conversion exited 0, `kvm.json` is written and the directory is renamed to `<vm>-kvm-<stamp>`. The final name therefore only ever holds a complete restore, converted when marked. A name that exists in any of its three forms stops a new restore.
- A conversion that fails or overruns its four hours: the directory becomes `<vm>-kvm-<stamp>.failed`, with `v2v.log` (the converter's output) and `FAILED.txt` saying the images are half-converted and must not be imported or booted. `kvm-restores.json` marks the restore failed and the console raises an alert until a later restore of that VM is ready. Nothing was booted, and the backup is untouched.
- A failure before the conversion (a store read, a full disk) deletes the work directory and marks the restore failed.
- Journal: the work directory is the job's one resource (`kvm-work`), acquired before the directory is made. The journal's guard lets reconcile delete only an absolute `<vm>-kvm-<stamp>.work`. A job that dies, mid-conversion included, leaves the work directory; reconcile deletes it and marks the restore failed. Once the rename happened, reconcile finds the work name gone and the final name present and marks the restore ready. A converter left running by a killed job keeps writing only to the deleted files.
- Before anything is written: the conversion mark is read from `readyfix.json` (an unreadable file stops the restore; it is never taken for "not marked"); a marked VM needs `virt-v2v-in-place --version` to answer, a disk on a bus the libvirt XML can name (SCSI, SATA, IDE; an NVMe disk stops the conversion), and, for a Windows guest, `/var/lib/airgap-engine/virtio-win/virtio-win.iso`; and the destination needs the images' bytes without the holes, plus 1 GB for the converter's overlays when converting, plus 5%.
- The converter, from the virt-v2v 2.6.0 man pages (virt-v2v-in-place(1), virt-v2v(1)): `virt-v2v-in-place -i libvirtxml --root single --block-driver virtio-scsi --machine-readable <work>/domain.xml`, stdin closed. `-i libvirtxml` because `-i disk` takes a single disk. `--root single` stops on a multi-boot guest instead of asking on a terminal. `--block-driver virtio-scsi` gives a Windows guest the boot driver for Proxmox's default VirtIO SCSI controller (it has no effect on Linux), and `kvm.json` says to present that bus. `VIRT_V2V_TMPDIR` and `LIBGUESTFS_CACHEDIR` point at `<work>/v2v-tmp`, removed afterwards; `VIRTIO_WIN` at the ISO for a Windows guest.
- The libvirt description follows the man page's minimal template: name, memory in KiB, vCPUs, one `<disk type='file'>` per raw image on its VMware bus (pvscsi and lsilogic as `scsi`, `sda` on; SATA as `sata`; IDE as `ide`, `hda` on), and each NIC with its MAC. No firmware element: neither man page documents one, and the converter inspects the guest itself.
- What virt-v2v needs on the backups VM: the `virt-v2v` package (Debian 13 has 2.6.0), `rhsrvany` for Windows guests (only a Suggests of the package, but virt-v2v(1) lists `rhsrvany.exe` as required for Windows), the virtio-win ISO above, and KVM inside the backups VM (nested virtualization) or libguestfs runs its appliance emulated and slowly. A Windows guest backed up while running may refuse to mount for writing (Fast Startup or hibernation, virt-v2v(1) Windows notes); Debian and Ubuntu guests keep their default kernel (virt-v2v cannot set it under GRUB 2).
- The job takes the engine lock and the GC lock (shared) for its whole run, so a backup or GC waits for it.
- What the tests run: the whole path against a temporary store and a stand-in `virt-v2v-in-place` that records its arguments and environment, marks each image it is given and succeeds, fails, or records what a kill at that moment would leave. No real conversion has run.

## State files for the dashboard

All are JSON under `/var/lib/airgap-engine/`. Every write holds the file's own lock (`.<name>.lock` beside it) for the whole write or read-modify-write, goes to a temp file with a random name in the same directory, syncs it, renames it into place and syncs the directory, so a reader sees the old file or the new one, whole. A missing file reads as empty; an unreadable one is an error naming it, and nothing that depends on it is done. A file is accepted only in its exact shape: every state file is a JSON object, `bootchecks.json` needs its `history` array and `instant.json` its `vms` object, and anything else is unreadable, never an empty state. Times are RFC 3339 UTC, and every file carries `schema` and `updated`.

- `backups.json`: `configured_vms` (the site file's `vms`, kept as last written while the site file cannot be read; it ends what a failed run left owed for a VM no longer configured); `store` {path, bytes, bytes_at (when bytes was read), packs, snapshots}; `last_run` (the newest backup line of `runs.jsonl`, a killed run's included); `vms`, keyed by VM, each {snapshot, run, time, logical_bytes, files, stats, ingest_bytes_per_s, hash_backend, consistency (see [Inventory](INVENTORY.md#vm-snapshot-consistency)), transport hotadd|nbdssl|http-range|clone-download}; `leftovers`; and `health`.
  - `leftovers`: [{job, cmd, kind, what, since, attempts, last_error}], everything the engine made that is still out there for a job that is no longer running (a snapshot left on a production VM, a clone, a disk on a proxy, a proxy left on, a seed, a store snapshot awaiting deletion). `attempts` counts failed removals and `last_error` is the newest. Rewritten by every `write_state`, at the end of every journaled job and after every reconcile.
  - `health.space`: {store, root, scratch}, each {label, path, mounted true, free_bytes, total_bytes, floor_bytes, warn_bytes, level ok|low|full}, {label, path, mounted false, level unmounted, floor_bytes, warn_bytes}, or {label, path, level unreadable, error, floor_bytes, warn_bytes}.
  - `health.gc`: {last_finished, age_seconds, deferred_since, deferred_seconds, deferred_reason, failing_since, last_error, mounted, compaction_skipped, blocked, blocked_since}, from `gc.json`, or {error} when that file is unreadable.
  - `health.quarantined_packs`: [{name, from, path, error, time}]; `health.unreadable_packs`: [{name, path, error, damaged}] (skipped by this open, not yet quarantined); `health.damaged_snapshots`: [{snapshot, missing_chunks}]; `health.unreadable_snapshots`: [{snapshot, error}].
  - `health.alerts`: [text], one sentence each, for the command line and the log (the console derives its own keyed alerts from the fields above): a disk low, full, unmounted or unreadable; GC not finished for over 3 days; GC deferred for over 2 days; GC failing; packs in quarantine or not loaded; a damaged or unreadable snapshot. Empty when all is well.
- `gc.json`: {mounted, last_finished, deferred_since, deferred_reason, failing_since, last_error, blocked {snapshot, error}, blocked_since, last (the retention object of the last GC that ran)}. `deferred_since` and `failing_since` keep the start of the condition across runs and clear when a GC finishes.
- `runs.jsonl`: one line per run: {run, started, finished, seconds, ok, logical_bytes, stored_bytes, dedup_ratio, repo_bytes_before, repo_bytes, retention {deleted, held (due but mounted), gc {live_chunks, packs_deleted, dead_packs_deleted, compacted_packs, packs_written, rewritten_chunks, bytes_freed, compaction_skipped, pinned_snapshots, pinned_packs, damaged [{snapshot, missing_chunks}], quarantined, quarantine_deferred, tmp_swept, deferred, blocked, errors}} or {error}, vms: [{vm, ok, error, step (where a failed VM stopped: preflight, CBT base, vadp: CBT check, vadp: snapshot, vadp: read disks, commit to the store, full clone download, restore check of remote hashes), snapshot, logical_bytes, new_bytes, stored_bytes, chunks, new_chunks, seconds, ingest_bytes_per_s, hash_backend, consistency, transport, cleanup_errors: [text]}], cleanup {errors: [text], leftovers: [as in backups.json]}}. A VM can be `ok` with `cleanup_errors`: the backup is good, and something it made could not be removed. Each backup line carries `requested`, every VM the run was asked for. A run that failed before its end has `error` and the VMs it finished. A run that died is written by `reconcile` with `ended: "killed"`, `ok: false`, `error`, the VMs it finished, and `cleanup` {removed: [{job, kind, what, how}], errors, leftovers}. `reconcile` adds `{kind: "reconcile", time, by, ok, removed, failed: [{job, kind, what, error}], ended: [job], cleanup {errors, leftovers}}` whenever it acted.
- `journal.jsonl`: the job journal (see Job journal and reconcile). Not for the dashboard to parse beyond `backups.json` `leftovers`; its rows can change.
- `bootchecks.json`: {isolated_port_group, heartbeat_limit_seconds, latest: {vm: check}, history: [check]} (200 rows). Rewritten under its lock; an unreadable one is left as it is and the run fails at its end, since it holds the other VMs' latest results. A check is {vm, run, result pass|fail|skipped, reason, host, datastore, started, restore_seconds, heartbeat_seconds, restored_bytes, restore_via, written_bytes, chunks_verified}.
- `mounts.json`: {mounts: [{snapshot, vm, run, path, unit, owner browse|readiness|instant|bootcheck|restore|unknown, owner_pid, since}], owners: {snapshot: {owner, pid, pid_start, since, since_unix}}}. `owners` is the record cleanup reads; a record outlives its mount by ten minutes (a mount being started).
- `instant.json`: {vms: {vm: {status starting|running|keeping|kept|removed, run, host, datastore, vm, since, exports, datastores, mounted_here, task, target, keeping_since}}, kept: {name: {vm, run, datastore, since}}}. `keeping_since` is set when a keep's move starts, kept across a resumed keep, and cleared when the state returns to `running`.
- `restores.json`: {work name: final name} for verified restores not yet renamed.
- `kvm-restores.json`: {restores: {`<vm>-kvm-<stamp>`: {vm, run, dir (the final name), convert, status working|ready|failed, error, started, updated}}}.
- `transports.json`: {default, transports: {http-range: {status, how, last {vm, time, read_bytes, seconds, requests, mb_per_s}}, hotadd, nbdssl, base-disk-range: {status, reason}}}.
- `workers.json`: {selected, ingest_mb_per_s, local_only_vms, backends: [entry]}. An entry is {id, kind cpu|remote-gpu, host, gpu, available, status free|busy|unreachable|disabled, reason, checked, bench {hash_gb_per_s, network_mb_per_s, end_to_end_gb_per_s, measured}, last_run {run, used, chunks}, sample_checks {checked, mismatched}, self_test {ok true|false|null, time, detail}, alerts: [text]}. Alerts are a failed self-test, "unreachable while free", or "disabled for the run"; busy is not an alert. Sample: `engine/tests/samples/workers.json`.
- `bench-history.jsonl`: one line per benchmark: {time, id, host, gpu, hash_gb_per_s, network_mb_per_s, end_to_end_gb_per_s, ingest_mb_per_s}.
- `readiness.json`: {target, vms: {vm: {os, firmware, snapshot, kernel {kernel, initramfs, modules}, fstab_by_name, boot_root, boot_root_from, boot_layout (null, `bls` or `uefi-grub-cfg`), boot_root_stable, network_by_name, vmware_packages, qemu_guest_agent, verdict, missing: [{item, fix, kind}], inspected, live_fix_login, live_fix_login_keys, error}}}; `error` only with the verdict `not inspected`. A Windows VM has `driver_store` {viostor, vioscsi, netkvm} and `registry` {control_set, hive_dirty, services: {name: {present, start, image_path, driver_file, driver_file_present}}, critical_device_database: null or {in_use, virtio: [{device, service}]}, boot_storage: [driver]}, or `registry` {error}, in place of the Linux fields. Each missing item's `kind` is what a live fix plans from: `initramfs-module` {module}, `fstab` {device, mount}, `grub-root`, `grub-root-layout` {layout} (not fixed live), `net-name` {names}, `vmware-tools`, `win-storage`, `win-drivers`, `win-netkvm-start`, `win-agent`, `win-hive`.
- `readyfix.json`: {schema, updated, vms: {vm: {mark convert (absent when cleared), marked, live {status running|fixed|failed, at, at_stamp (fixed), snapshot, steps, left, step, error, reverted, snapshot_kept, pending, note}, reverted {snapshot, at, at_stamp, done, by, before, prior}}}}. Read only in that shape; `reverted.at_stamp` is the oldest run a CBT base of the VM may come from; `before` is the current snapshot reference observed before the revert, and `prior` preserves the earlier record.
- `cbt-changes.jsonl`: one line per CBT enablement: {time, vm, changes, reversal}.
- `proxies.json`: {schema, updated, engine_version, proxies: [{vm, host, host_ref, datastore, state on|off|not deployed|broken: disks left attached|failed, power, version, ip, foreign_disks, checked, last_ready_seconds, last_run {run, time, vm, read_mb_per_s}, errors: [text, the last five]}]}. A state starting `broken` is an alert; the text after the prefix may change.
- `offsite.json` (the production copy; a run to another destination writes `offsite-<bucket>_<prefix>.json`): {bucket, prefix, endpoint, creds (the variable names), lock enabled|disabled|unreadable, lock_detail, local_objects, local_bytes, remote_objects, remote_bytes, pending, pending_since (the start of the first run that found objects pending, cleared when none are), last_run, objects: {path: {size, md5, uploaded, verified, retain_until}}}. Its run line in `runs.jsonl` is {kind: "offsite", run, started, finished, seconds, ok, bucket, prefix, production, test_subset, lock, local_objects, present, uploaded, uploaded_bytes, upload_seconds, mb_per_s, verified, verified_by, replaced, remote_only, extended, pending, pending_since, errors}.
- `vcenter.json`: {hosts: {ref: {path, memory_mb, memory_used_mb, cpu_used_mhz, datastores}}, datastores: {name: {type, capacity, free, hosts}}, vms: {vm: {host, datastore, power, cbt, guest}}, notices: [text]}.

## vCenter inventory

Each backup run first reads vCenter into `vcenter.json`: hosts (memory, memory and CPU in use, datastores), datastores (type, capacity, free space, hosts), and each listed VM (host, datastore, power, CBT, and the guest identity: guestId, family, full name, Tools status, interfaces with MAC, network and IPs, and disk mappings). The same guest identity goes into each VADP snapshot's manifest. Differences from the previous read become `notices` (a VM moved, a datastore or host appeared or went, a new VM in the list); nothing is re-placed because of them.

## Changes on ESXi and vCenter

What the engine and its setup change outside the backups VM's own files, and how to undo each:

| Change | Reversal |
|---|---|
| On each host that runs restores: standard vSwitch `airgap-isolated`, no uplinks, MTU 1500, with port group `airgap-isolated` (promiscuous, forged transmits and MAC changes refused), so instant VMs, restores and boot checks can run on a host with a single datastore. Made by hand. | `govc host.portgroup.remove -host <host> airgap-isolated`, then `govc host.vswitch.remove -host <host> airgap-isolated` |
| CBT on each backed-up VM, on its first VADP run or by `airgap-engine cbt-enable <vm>`: extraConfig `ctkEnabled=TRUE` and `<slot>.ctkEnabled=TRUE` per disk (`scsi0:0`, `nvme0:0`, ...), `changeTrackingEnabled=true`; ESXi creates `<vm>-ctk.vmdk`. Each is recorded in `cbt-changes.jsonl`. | `govc vm.change -vm <vm> -e ctkEnabled=FALSE -e <slot>.ctkEnabled=FALSE`, `ReconfigVM_Task` with `changeTrackingEnabled=false`, then a snapshot create and remove |
| Proxy VMs `airgap-proxy-<host IP>` (2 vCPU, 2 GB, on each host's local datastore, extraConfig `airgap.role=proxy`, `disk.EnableUUID=TRUE`, `svga.vramSize=33554432`), powered off between runs | `airgap-engine` has no destroy command for them; `govc vm.destroy <name>` and delete `/etc/airgap-engine/proxies/<name>/` |
| backups VM: a 256 GB thin scratch disk (`/dev/sdc`, ext4 label `airgap-scratch`, mounted at `/srv/airgap-scratch` by UUID with `nofail`), the instant VMs' scratch datastore. Made by hand. | unmount, drop the `/etc/fstab` line, `govc vm.disk.change`/`device.remove -vm <backups VM>` of that disk without `-keep` |
| A worker host: a system user `airgap-worker` (shell `/bin/sh`, password locked), home (here `/var/lib/airgap-worker`) owned by root (755) with `airgap-engine` (root 755) and `.ssh/authorized_keys` (root 644) holding the one forced-command line above. Made by hand. | `sudo rm -r /var/lib/airgap-worker && sudo userdel airgap-worker` on that host |
| backups VM: `/var/lib/airgap-engine/hashkeys/` (root 700) with each worker's client key (root 600), its `.pub`, and `known_hosts` (root 600) pinning the worker host's ED25519 host key. Made by hand. | `sudo rm -r /var/lib/airgap-engine/hashkeys` |

## Installed on the backups VM

This example describes a vSphere backup server. New package installs leave services and timers disabled. Install the tools your workloads require, review the unit files and select the schedules for your site.

- `libguestfs-tools` and `qemu-utils` (Ubuntu archive, no recommends), `fuse3`, `nfs-kernel-server` (no exports unless instant recovery runs; then the snapshot mount read-only and `/srv/airgap-scratch/<vm>` read-write, to that one host), `genisoimage` (proxy seeds).
- The packaged timers use `America/Chicago`. `airgap-engine-backup.timer` starts daily at 01:00 with a service timeout of 3 hours 30 minutes. `airgap-engine-bootcheck.timer` starts Saturday at 03:30 and `airgap-engine-worker-test.timer` runs daily at 12:30. Check local overrides with `systemctl cat` and the next runs with `systemctl list-timers --all 'airgap-*'`.
- Proxy keys in `/etc/airgap-engine/proxies/<vm>/` (client key, pinned host key, `known_hosts`, `seeded` marker).
- Use the [setup guide](SETUP.md#move-an-existing-installation) to preserve keys, points, jobs and schedules during an upgrade.

## Build and gates

The [standard gates](SETUP.md#contributing) check formatting, Clippy, CPU tests, console and browser behavior, recovery tools and packaging. Clippy also compiles the GPU feature. The `engine-test-gpu` suite is separate and needs a Vulkan implementation. On Ubuntu, install `musl-tools` and run `CC_x86_64_unknown_linux_musl=musl-gcc cargo build --locked --release --target x86_64-unknown-linux-musl` from `engine/`. The musl compiler builds the AWS-LC and zstd C code against the same libc Rust targets. An ordinary glibc compiler can produce unresolved `__isoc23_*` references at link time.

The worker build for a GPU host (Ubuntu 24.04) is glibc, so wgpu can load `libvulkan`: `cargo zigbuild --release --features gpu --target x86_64-unknown-linux-gnu.2.39`. The GPU tests take `AIRGAP_GPU_ADAPTER=<part of the name>`; with no adapter they print `SKIPPED` and pass, unless `AIRGAP_REQUIRE_GPU=1`. Without a GPU they run on lavapipe (`llvmpipe`, the CPU) where Mesa is installed. On a real card: build the tests with the same zigbuild line and `--tests`, then run the test binary on the host with `AIRGAP_REQUIRE_GPU=1 AIRGAP_GPU_ADAPTER="RTX 2000 Ada" <bin> gpu::`; `--ignored gpu_rate` adds the rate, and `AIRGAP_GPU_PROFILE=1` times each dispatch group's phases. `AIRGAP_WORKERS_CONF` and `AIRGAP_STATE_DIR` point a trial binary at another worker list and state directory, so it leaves the dashboard's files alone.

Format tests:

- round trips of random, disk-like and real bytes;
- dedup of a changed image (less than a tenth added);
- a flipped byte in a pack, a pack index or a manifest found and refused (a pack with a bad index is skipped at open, not loaded);
- a damaged pack skipped at open and quarantined by GC, a missing live chunk holding cleanup, an unreadable manifest stopping GC before any delete, GC on a nearly full disk freeing dead packs first, a backup refused on a full store disk before writing, old `tmp/` files swept and fresh ones kept, a mount's stale index still reading after GC with its snapshot pinned, and verify reading packs written after it opened; each was shown failing with its fix reverted;
- state files: concurrent writers never leave a torn file, concurrent read-modify-writes lose nothing, unreadable is not missing; cleanup leaves what depends on unreadable state, follows mount ownership, and carries on past a failure; each shown failing with its fix reverted;
- a wrong or missing key refused;
- an interrupted write reclaimed by GC;
- the GC guard: a kept snapshot's shared chunks survive GC, and no pack left is mostly dead. It was shown failing against a GC that dropped mostly-dead packs without carrying their live chunks, then passing;
- a damaged indexed copy with a good duplicate: the read falls back to it, and GC keeps it whether its pack is otherwise dead or under half live, rewrites the damaged copy's pack, still reclaims a healthy duplicate, and keeps every copy when none reads; shown failing on the GC that counted only the indexed copy;
- the FUSE read path equals a restore for every alignment;
- the incremental CBT image equals a full read and reads only the changed blocks;
- the BLAKE3 reference vectors on the CPU, the sample check catching a wrong hash, and the local-only list;
- the GPU shader against the `blake3` crate: the reference vectors; lengths 0, 1, 63, 64, 65, 1023 to 1025, 2047 to 2049, 3072, each leaf-count boundary at 4, 8, 16, 1024, 2048 and 4096 KiB plus and minus one byte, 4 MiB plus and minus one byte and 16 MiB; four batches of 200 random lengths up to 4 MiB; and batches split across dispatch groups (40 chunks of 4 MiB, 70 000 one-byte chunks). They passed on an RTX 2000 Ada and on lavapipe, 2026-11-16;
- the gate: idle resident servers free, an active server, another process, under 1 GiB free, a gpumonitor error or a voice call busy; the forced command refusing any request but a backend word; the selector keeping the CPU unless a worker wins end to end.

Robustness guard tests, each shown red with its fix reverted on 2026-11-16 and green with it:

- `a_consumer_failing_mid_stream_returns_at_once` (`cat /dev/zero`, the consumer failing after 64 KiB): red with the original order, waiting on the child while the reader is still held, and no kill;
- `a_child_surviving_a_closed_pipe_is_killed_when_the_consumer_fails` (a child that ignores SIGPIPE and keeps writing): red without the kill on a consumer error;
- `a_sleeping_child_is_killed_at_the_limit` and `a_stalled_stream_is_killed`: red with the watchdog's kill removed;
- `a_panicking_consumer_leaves_no_child`: red without the kill and reap on drop;
- `a_forged_row_naming_production_is_refused`: red with reconcile's rule check removed;
- `reconcile_removes_what_dead_jobs_left_and_keeps_what_failed`: red when a running job is not told from a dead one;
- `retries_only_what_is_safe_to_repeat`: red when a change is retried after a connection reset.
- `a_full_disk_never_falls_back_to_a_clone`: red with the full-disk check removed from the fallback rule (an untagged `no space:` error then falls back);
- `a_damaged_snapshot_is_never_the_cbt_base`: red when a snapshot with a missing chunk may be the base.

The last two, `a_forged_row_naming_production_is_refused`, and the console's `leftovers_alert_until_reconcile_removes_them` and `gc_deferred_stale_and_failing_from_the_health_block` were shown red again on the merged tree (a clean `git archive` extract, 2026-11-16) and green restored. `health::tests::the_console_fixture_holds_only_fields_the_engine_writes` builds the `health` block and `leftovers` through the engine's own code and fails when the console's fixture names a field the engine does not write.

## Workstation design limits

- The workstation scan omits Unix-domain sockets and reports the count for each root with skipped sockets. Other unsupported source node types stop the run.
- Workstation recovery keeps each tree manifest in a single Object Lock version. The manifest stores ordered, authenticated frames with up to 4 MiB of uncompressed metadata per frame. The writer stages that object on disk and the reader uses bounded reads of its recorded version. Earlier sealed manifests remain readable.
- Workstation restores preserve Linux extended attributes along with the existing ownership, permissions, timestamps and links. The restore applies directory attributes before publishing the destination.
- Workstation restores reconstruct sparse files by leaving zero blocks in the authenticated contents unallocated. The manifest stores logical bytes, so the restored allocation layout may differ from the source.
- On each attempt, the writer counts logical bytes and entries from the held ZFS snapshots using a metadata-only pass through the same traversal used for ingest. Each hardlinked inode's data counts once per source root. Sockets are excluded and sparse files count their logical size. Processing counters advance after ingesting each chunk and recording each entry. A second phase counts packs after their index and retention checks. The writer emits bounded, numeric `AIRGAP_WORKSTATION_PROGRESS` journal messages with the phase, counts and a rolling estimate when recent samples show advancement. A recovery point is reported committed only after checking its terminal record and finishing snapshot cleanup. A resumed attempt recounts the immutable snapshot and reports its own pass; existing verified pack receipts remain reusable.
- Each successful workstation pack appends its receipt to the local staging journal. The atomic checkpoint publishes the readable byte count after the journal sync. Restart ignores receipt bytes beyond the committed offset and reconciles each in-flight upload by its exact version and digest. A checkpoint with queued uploads requires a writer that supports the queue. Its checkpoint returns to the prior format when the queue drains.
- Auto upload tuning starts at two concurrent packs and probes one additional sender at a time, up to four. It keeps a higher count only when exact verified bytes per second improve by at least 10%. An upload sample with a retry, host CPU at 90% or higher, low available memory, I/O pressure, or competing traffic reduces concurrency immediately. Host memory stalls must remain above the 1% full-pressure threshold across observations at least 15 seconds apart before they reduce concurrency. Auto skips isolated stalls when measuring throughput. After pressure clears, a new probe can run on measured CPU below 75% after the 30-second hold and at least three clean batches spanning six seconds. A probe that fails to improve throughput waits 60 seconds before another trial. Use `--upload-jobs 1` through `--upload-jobs 4` to hold a fixed count, or `--upload-jobs auto` for this behavior.
- The workstation pack queue releases an upload slot when the storage adapter identifies an exact object version. The checkpoint holds at most four sealed packs across upload and verification. The writer saves each receipt as its version's length, SHA-256 and immutable retention are verified, regardless of upload order. The B2 adapter can look up the exact key after curl consumes the body while the PUT response is pending. A version recovered this way passes the same readback and Object Lock checks.
- The workstation tree writer commits directly to B2. The separate [Azure Blob Archive profile](INVENTORY.md#primary-storage-and-archive-copies) copies a working repository on its own schedule. Choose [Recover from an archive](INVENTORY.md#recover-from-an-archive) to bring an offline set back to readable storage.
- `tree-backup` reads child metadata relative to the snapshot directory without following symlinks. It prepares small files and metadata in bounded batches using up to 12 CPU workers, reads ahead a bounded batch for large files, then uses the same pool to verify exact B2 pack versions and their authenticated indexes. `--jobs` caps the pool. During source processing, Airgap samples Linux CPU, memory and I/O pressure every five seconds, reduces the work admitted when CPU reaches 90% or memory or I/O is under pressure, and restores concurrency gradually as conditions improve. The writer preserves traversal and manifest order and owns all checkpoint updates. A native build with the `gpu` feature can use `--backend gpu --adapter NAME` for large-file chunk digests. It validates the adapter before scanning and samples digests against the CPU. The whole-file digest and small-file batches still use the CPU. Both backends use the same checkpoint and restore format.
- `tree-restore RUN PATH NEW-DIRECTORY` accepts additional `PATH NEW-DIRECTORY` pairs for the same recovery point. It checks the exact manifest and its retention once, then publishes each destination atomically. Each path still receives its file digest, pack retention, and metadata checks.
- Workstation backup logs show the reason when upload concurrency changes or a different limit keeps upload at one worker. The first durably saved receipt and each multiple of 16 report the count, encrypted bytes and worker milliseconds for completed upload and verification operations since the previous report, along with the current queue depths. Stage byte counts describe completed pack operations, including objects recovered by reconciliation. Worker times can overlap, so use them for per-worker rates. The verified receipt count is the end-to-end completion measure. The `tree backup committed` output confirms publication of the recovery point.
- Workstation B2 application keys are restricted to one bucket and the workstation prefix. `tree-restore` needs file listing, file reads and object retention reads. `tree-backup` also needs file writes and object retention writes. Both commands reject authority to delete files, bypass governance, or change bucket retention.
- Workstation configuration can name disjoint directory roots within a single ZFS dataset. All roots on that dataset share one held snapshot and each retains its own name for restores.
- The workstation service loads the encrypted systemd credentials `airgap-workstation-b2.json` and `airgap-workstation-store-key`. Omit the two key path fields to use these credentials. For manual recovery, supply absolute paths to root-owned files with mode 0400 or 0600. The B2 file contains `key_id` and `secret` strings, and the store key file contains a 64-digit hex key from the vault.
- A fresh staged seal reopens its name within the root-owned 0700 staging directory; a same-privilege replacement between creation and sealing is outside the source boundary.
