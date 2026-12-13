# Set up Airgap

The [Linux quickstart](../README.md#try-it-on-linux) installs two binaries in `~/.cargo/bin` by default. The benchmark exercises local hashing with two threads. Your throughput will vary. Its temporary directory contains `bench-history.jsonl` and `workers.json`. The benchmark leaves the backup store alone.

## Requirements

| Component | What to provide |
|---|---|
| Build | Linux, Git, Rust and Cargo 1.100.1, and a C toolchain such as GCC with binutils and system headers |
| Backup server | Linux with systemd, polkit and dedicated repository storage. Ubuntu 24.04 is one supported setup. Install only the services and drivers your sources use. |
| Console | A DNS name, TLS certificate and key, an OpenID Connect provider, a trusted CA bundle and an administrator group |
| VMware | vCenter, `govc`, `curl`, snapshot and disk access, an account with the required permissions and an isolated port group with no uplinks for test boots. Per-host proxies use an Ubuntu cloud-init template. |
| Guest recovery | FUSE for read-only mounts, libguestfs for guest files and readiness checks, `virt-v2v-in-place` for marked KVM conversions |
| Storage | [Driver and snapshot requirements](INVENTORY.md#native-storage-sources) for each Ceph, LVM or ZFS source. Mount NFS or SMB on the backup server before selecting a share. |
| Offsite | A provisioned cloud connection for each destination. The VM export path uses `rclone`. Workstation backups require a B2 bucket with Object Lock. |
| Alert mail | A [mail helper](DESIGN.md#alert-mail) at `/opt/backups/send_mail.py` when using email alerts |

Airgap’s engine and console server are written in Rust. Cargo uses a C compiler to build the Zstandard compression library and the AWS-LC and `ring` cryptography libraries. On x86-64 the toolchain also assembles optimized BLAKE3 routines. Cargo compiles a Rust crate named `cmake`, but the default Linux build works without the CMake program. Neither binary needs a compiler or CMake to run.

## Connect the console

1. Create the `airgap` service user and group. Install the binaries under `/usr/local/bin` as expected by the [systemd units](../etc/systemd/system). Keep their ownership and service definitions under administrator control.
2. Copy [site.example.json](../etc/airgap/site.example.json) to `/etc/airgap/site.json`. Set the [site and engine fields](ENGINE.md#site-file) and [console fields](DESIGN.md#site-file) for your installation. Register the HTTPS callback URLs with the provider.
3. Place the HTTPS certificate chain and private key in `/etc/airgap-console/tls.crt` and `/etc/airgap-console/tls.key`. Give the service user read access. Create `/etc/airgap-console/oidc.env` with the settings below. The example uses a public OpenID Connect client with PKCE. Replace the example values and ensure the provider supplies the allowed group.
4. Provide the server’s [state directories](../console/src/paths.rs), including `/var/lib/airgap-console/requests` writable by `airgap`. Install the [polkit rule](../etc/polkit-1/rules.d/50-airgap-console.rules) and the units for your chosen operations. Use systemd drop-ins for local paths and hooks. Keep backup credentials with the worker services.
5. On a new, empty repository, run `airgap-engine init` as the backup administrator and save a recovery copy of `/etc/airgap-engine/store.key` separately. For an existing store, use its original key.
6. Reload systemd and start `airgap-console.service`. Sign in, [import a system and check backup access](INVENTORY.md#discover-a-server), then [test the destination](INVENTORY.md#primary-storage-and-archive-copies). Enable inventory and the required backup timers. Enable `airgap-job-retry.timer` for catch-up. Review the first recovery point and test its recovery before relying on a schedule.

Example `oidc.env` for a console listening on HTTPS port 443

```ini
AIRGAP_OIDC_CLIENT_ID=airgap
AIRGAP_OIDC_ISSUER=https://id.example.com/
AIRGAP_ALLOWED_GROUPS=backup-admins
AIRGAP_LISTEN=0.0.0.0:443
```

## Workstation backups

The workstation writer reads held ZFS snapshots and uploads encrypted packs to B2. A separate verification step checks each stored version’s length, SHA-256 and retention before recording its receipt. [Enable progress reports and controls](INVENTORY.md#workstation) to see progress, run a scrub or stage selected paths. The [workstation guide](ENGINE.md#workstation-design-limits) covers restart behavior, sparse files, metadata and permissions.

Example `/etc/airgap-engine/workstation.json` for the [systemd writer](../etc/systemd/system/airgap-engine-tree-backup.service). Replace the bucket, `<region>` in the S3 endpoint, dataset and path. The unit loads the B2 credential and store key separately.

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

## Troubleshooting

| Symptom | Next step |
|---|---|
| `airgap-engine: command not found` after installation | Add Cargo’s binary directory to `PATH` or run `~/.cargo/bin/airgap-engine` directly. |
| `serve: /etc/airgap-console/oidc.env: No such file or directory` | Create the OIDC file above, check that `airgap` can read it and restart the console service. |
| `serve` names `console.callbacks` or `console.ca_bundle` | Set the named field in the site file. Check the exact callback host, port and provider trust chain. |
| `wrong store key` | Stop and recover the original key from its separate backup. Keep the repository intact. |
| A discovered system has no backup action | Check [service mappings and access](INVENTORY.md#access-and-discovery-checks) and rescan the source. |

## Contributing

Start with a small change and a test that exercises the operator workflow. Use sample systems and addresses in documentation. Keep deployment files, live data and credentials out of changes. Include the behavior you verified in your pull request.

From a checkout, install `rustfmt`, Clippy, Node.js 24 and Chromium or Google Chrome. Fetch dependencies before running the offline gates.

```sh
cargo fetch --locked --manifest-path engine/Cargo.toml
cargo fetch --locked --manifest-path console/Cargo.toml
bash tools/gate.sh fmt
bash tools/gate.sh clippy
bash tools/gate.sh clippy-gpu
bash tools/gate.sh engine-test
bash tools/gate.sh console-test
bash tools/gate.sh node-check
bash tools/gate.sh ui-test
```

Run `AIRGAP_UI_DOCS="$PWD/docs/images" bash tools/gate.sh ui-test` to refresh the gallery. The browser uses the console’s own assets and fixed sample data. It checks the views before capture and rejects action submissions. Inspect the images at README width. Both CI hosts render the gallery in a temporary directory.

The optional `engine-test-gpu` gate needs a Vulkan device or software driver. The [Windows NTFS helper](../tools/airgap-ntfs/README.md) has its own Cargo manifest and tests.
