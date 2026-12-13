# airgap-backup-and-recovery

Airgap backs up vSphere VMs, Linux workstations, Ceph RBD and CephFS, thin LVM volumes and ZFS filesystems. Administrators can discover systems, edit multi-system jobs, monitor progress, manage copies and recover data in the web console.

![Airgap Console overview with synthetic recovery points, alerts, protected assets and storage targets](docs/images/console-overview.png)

| Part | What it does |
|---|---|
| `airgap-engine` (`engine/`) | Reads each VM through VADP (Changed Block Tracking on a snapshot, only changed 1 MiB blocks) via per-host proxies, NBDSSL or HTTP, into its own content-defined, deduplicated, zstd-compressed store sealed with XChaCha20-Poly1305; verifies, mounts snapshots read-only, copies single files out of guest disks, boot-checks restores on a port group with no uplinks, runs a VM straight from a snapshot over NFS, restores to vSphere or to KVM, and copies the store to an S3-compatible bucket with Object Lock |
| `airgap-console` (`console/`) | The administrator dashboard: HTTPS with OpenID Connect sign-in, backup state, recovery points, storage, schedule and run history, and the actions above as audited requests run by systemd |

Start with [Inventory, Jobs and Storage](docs/INVENTORY.md). Additional vCenter, standalone ESXi, Docker, Proxmox VE, Hyper-V and individual server connections support discovery and backup through mapped services. Local disks and mounted NFS or SMB shares can hold the working repository. Backblaze B2 can serve as primary with a working copy, or as a separate archive. Azure Blob Archive uses independent archive jobs.

Learn how to [download files from a VM](docs/INVENTORY.md#download-a-file-from-a-vm) or [review older backups in B2](docs/INVENTORY.md#review-old-backups-in-b2). See [feature coverage and limits](docs/COMPARISON.md), [engine design](docs/ENGINE.md) and [Console design](docs/DESIGN.md).

## Workstation backups

Airgap reads files from held ZFS snapshots and sends encrypted packs to Backblaze B2 with Object Lock. The console shows source bytes and entries processed, verified pack counts, and estimates when recent progress supports them.

The workstation pack queue separates sending a pack from checking the stored version. An upload slot becomes available once the storage adapter identifies the object's exact version. The queue keeps at most four sealed packs across both stages and saves a receipt after verifying that version's length, SHA-256 and retention. Backblaze B2 is the implemented adapter. See [workstation setup and credentials](docs/ENGINE.md#workstation-design-limits).

Example `/etc/airgap-engine/workstation.json` for a B2 bucket with Object Lock. Replace the bucket, S3 endpoint, and ZFS dataset and path. The example uses systemd credentials.

```json
{
  "repository": "workstation-demo",
  "bucket": "example-backups",
  "prefix": "workstation-demo",
  "endpoint": "https://s3.<region>.backblazeb2.com",
  "roots": [{"name": "files", "dataset": "tank/workstation", "path": "/srv/workstation"}],
  "retention_days": 14,
  "pack_target": 67108864
}
```

## Install

```
cargo install --locked --git https://github.com/heidrickla/airgap-backup-and-recovery airgap-engine airgap-console
```

This builds both binaries into `~/.cargo/bin`. On the backups VM they are installed as `/usr/local/bin/airgap-engine` and `/usr/local/bin/airgap-console` (Setup, below). A static build for another Linux host is `cargo zigbuild --release --target x86_64-unknown-linux-musl` in `console/`; the engine's is in ENGINE.md (Build and gates).

## Example

The hash benchmark runs on any Linux machine and touches no VM. `AIRGAP_STATE_DIR` keeps its state file out of `/var/lib/airgap-engine`:

```
$ AIRGAP_STATE_DIR=$(mktemp -d) airgap-engine bench-hash
cpu (backups VM, 16 threads): 44.28 GB/s
ingest: no backup run measured yet
the selector would choose: cpu
```

The figure is this machine's BLAKE3 rate; the thread count is its cores. `airgap-engine` with no arguments lists every command.

## Requirements

| Part | Needs |
|---|---|
| Build | Stable Rust (built with 1.100), on Linux |
| Backups VM | Linux (built and run on Ubuntu 24.04), systemd, FUSE for mounts, a disk for the store, `govc`, `rclone`, `curl`; libguestfs for single-file restores and readiness checks, `virt-v2v-in-place` for KVM conversion |
| vSphere | vCenter with the VMs to back up, an account allowed to snapshot, clone and read disks, a template (Ubuntu with cloud-init) for the per-host proxies, and a standard port group with no uplinks for isolated restores |
| Offsite copy | An S3-compatible bucket (written for Backblaze B2), Object Lock optional |
| Console sign-in | An OpenID Connect provider (written for authentik) with the console's callback URLs registered |
| Console alert mail | A mail helper at `/opt/backups/send_mail.py` that takes `--to`, `--from-name`, `--subject` and `--body-stdin` (DESIGN.md, Alert mail) |

## Setup

Copy [the example site file](etc/airgap/site.example.json) to `/etc/airgap/site.json` and fill in your vCenter, backups, and console sign-in settings. The [engine guide](docs/ENGINE.md) and [console guide](docs/DESIGN.md) describe the site keys, credential files, and services. Keep an off-machine copy of the store key created by `airgap-engine init`.

Install the systemd units and polkit rule from `etc/`. Create the `airgap` system user, reload systemd and enable the console and the timers your site uses. Put site-specific hooks in systemd drop-ins.

## Troubleshooting

| Symptom | Fix |
|---|---|
| `site file /etc/airgap/site.json: ...` naming a key | The command needs that key: add it from `etc/airgap/site.example.json` |
| `serve` stops at start naming `console.callbacks` or `console.ca_bundle` | Sign-in needs both: set them in the site file |
| `wrong store key` | `/etc/airgap-engine/store.key` is not the key the store was made with: restore the copy kept off the VM |

## Development

| Check | Command |
|---|---|
| One gate | `bash tools/gate.sh fmt\|clippy\|clippy-gpu\|engine-test\|engine-test-gpu\|console-test\|node-check\|ui-test` |
| All gates | `gates.toml` lists them; `.github/workflows/ci.yml` runs the same steps |

`ui-test` loads the console page in headless Chromium or Google Chrome against a fixture the console writes, and fails without a browser. `engine-test-gpu` needs a Vulkan device (or Mesa's llvmpipe).

Run `AIRGAP_UI_DOCS="$PWD/docs/images" bash tools/gate.sh ui-test` to refresh the documentation screenshots. The browser uses synthetic systems, fixed dates and sample status data. It has no connection to a live console.

## License

MIT, see [LICENSE](LICENSE). `engine/NOTICE` credits OpenVDDK, whose documented wire layout the NBDSSL client follows.
