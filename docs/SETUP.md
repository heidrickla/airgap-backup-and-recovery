# Set up Airgap

The current Debian and [Arch Linux](ARCH.md) packages install `airgap-engine`, `airgap-console` and `airgap-directory` in `/usr/bin`. Start with the [operator guides](README.md) in `/usr/share/doc/airgap-backup-and-recovery/` after installation. The earlier [v0.2.0 release](https://github.com/heidrickla/airgap-backup-and-recovery/releases/tag/v0.2.0) ships the engine and console only.

## Debian and Ubuntu

Use the package and SHA-256 file from the same trusted build. After unpacking the downloaded artifact, check the digest in an otherwise empty directory. On a disconnected server with the required runtime tools already installed, `sudo dpkg --install ./airgap-backup-and-recovery_*_amd64.deb` installs the package without network access.

The package supplies server units in `/usr/lib/systemd/system`, an example site file and a polkit rule in `/usr/share/airgap`, and a setup guide in `/usr/share/doc/airgap-backup-and-recovery`. Installation leaves services stopped and timers disabled on a new server. It never initializes a store or changes administrator files.

For [application recovery](APPLICATION-RECOVERY.md), install SQLite 3.37 or later at `/usr/bin/sqlite3` on the console server. This optional feature exports selected records from a guest database to a new file. Other recovery workflows run without SQLite.

## Move an existing installation

1. Save a recovery copy of the current executables, configuration under `/etc/airgap*`, job and inventory state under `/var/lib/airgap*`, relevant units, drop-ins and timer settings. Protect the copy as you would the store key. Verify it can be read.
2. Note the active schedules. Pause timers that could start work, wait for active backup, restore and archive operations to finish, then stop the console. Install the package.
3. Check `systemctl cat airgap-console.service airgap-engine-backup.service`. Local units in `/etc/systemd/system` take precedence over packaged units. Move matching originals to the backup, keep custom hooks and schedules in drop-ins, and change only the Airgap executable paths in local commands to `/usr/bin`. Include `90-airgap-console.conf` for VM and image jobs, and any restricted backup progress commands on this host. Leave remote receivers on their existing paths until upgraded. Existing proxy VMs update the binary they already launch.
4. Move the previous binaries out of `PATH`. Run `systemctl daemon-reload` and restart the configured console. Verify the loaded executable, HTTPS, sign-in, job membership, schedules, recent workstation reports and recovery points. Resume the same timers. Use `dpkg --verify airgap-backup-and-recovery` to check installed files.
5. For rollback, pause the same timers and stop the console while idle. Remove the package or reinstall the prior version. Restore the saved binaries, unit files and any changed overrides, reload systemd and restore the original service and timer states. Keep the existing store, manifests and keys in place.

For manual package upgrades, use the same idle window. To schedule future maintenance, set up [signed updates](UPDATES.md) separately on each server or worker. The package leaves running processes alone. Reload systemd and restart the console to use the new executable. Before removal, disable the timers and stop idle services that use the package. `sudo apt remove airgap-backup-and-recovery` leaves local data and configuration intact.

## Build from source

To run the benchmark without installing system services, install Git, Rust 1.100.1 with Cargo and the build tools below. Run these commands at the root of this checkout. Cargo installs into `~/.cargo/bin` by default.

```sh
for crate in engine console tools/airgap-directory; do
    cargo install --locked --path "$crate" || exit 1
done
```

To make a package from a checkout, run these commands on an amd64 build host with Rust 1.100.1. The package uses static musl binaries with the CPU backend. Run the build as a regular user.

```sh
sudo apt install build-essential musl-tools dpkg-dev jq
rustup target add x86_64-unknown-linux-musl
make -f packaging/debian.mk check
```

The installer and SHA-256 file are in `target/debian/` or `$CARGO_TARGET_DIR/debian/` if you set a target directory. The check extracts the package, checks all three programs, compares the units and offline manual with the source, and runs the engine and console on temporary data.

## Requirements

| Component | What to provide |
|---|---|
| Build from source only | Linux, Git, Rust and Cargo 1.100.1, and a C toolchain such as GCC with binutils and system headers |
| Backup server | Linux with systemd, polkit and dedicated repository storage. Ubuntu 24.04 is one supported setup. Install only the services and drivers your sources use. |
| Console | A DNS name, TLS certificate and key, an OpenID Connect provider, a trusted CA bundle and an administrator group |
| VMware | vCenter, `govc`, `curl`, snapshot and disk access, an account with the required permissions and an isolated port group with no uplinks for test boots. Per-host proxies use an Ubuntu cloud-init template. |
| Guest recovery | FUSE for read-only mounts, libguestfs for guest files and readiness checks, `virt-v2v-in-place` for marked KVM conversions |
| Storage | [Driver and snapshot requirements](INVENTORY.md#native-storage-sources) for each Ceph, LVM or ZFS source. Mount NFS or SMB on the backup server before selecting a share. |
| Offsite | A provisioned cloud connection for each destination. The VM export path uses `rclone`. Workstation backups require a B2 bucket with Object Lock. |
| Alert mail | A [mail helper](DESIGN.md#alert-mail) at `/opt/backups/send_mail.py` when using email alerts |

Airgap’s engine and console server are written in Rust. Cargo uses a C compiler to build the Zstandard compression library and the AWS-LC and `ring` cryptography libraries. On x86-64 the toolchain also assembles optimized BLAKE3 routines. Cargo compiles a Rust crate named `cmake`, but the default Linux build works without the CMake program. Neither binary needs a compiler or CMake to run.

## Connect the console

1. Create a dedicated `airgap` service user and group. The packaged [systemd units](../etc/systemd/system) use `/usr/bin/airgap-engine` and `/usr/bin/airgap-console`.
2. Copy [site.example.json](../etc/airgap/site.example.json) to `/etc/airgap/site.json`. Set the [site and engine fields](ENGINE.md#site-file) and [console fields](DESIGN.md#site-file) for your installation. Register the HTTPS callback URLs with the provider.
3. Place the HTTPS certificate chain and private key in `/etc/airgap-console/tls.crt` and `/etc/airgap-console/tls.key`. Give the service user read access. Create `/etc/airgap-console/oidc.env` with the settings below. The example uses a public OpenID Connect client with PKCE. Replace the example values and ensure the provider supplies the allowed group.
4. Prepare the [state directories](../console/src/paths.rs). Keep `/var/lib/airgap-console` owned by root and readable by group `airgap`. Give `airgap` write access to its `requests` directory only. Review and install `/usr/share/airgap/50-airgap-console.rules` under `/etc/polkit-1/rules.d/`. Use systemd drop-ins for local paths and hooks. Keep backup credentials with the worker services.
5. The action, inventory, managed job and catch-up services read `/etc/backups/creds.env`. Create it only if absent. Keep it owned by root with mode `0600` in a root-controlled directory. Use shell-compatible variable assignments for the worker integrations you enable. The file can be empty if those services need no credentials. Keep this file separate from the console’s sign-in settings.
6. On a new, empty repository, run `sudo airgap-engine init` as the administrator on the backup server and save a recovery copy of `/etc/airgap-engine/store.key` separately. For an existing store, use its original key.
7. Run `sudo systemctl daemon-reload` and `sudo systemctl enable --now airgap-console.service` to start the web server now and on subsequent boots. Sign in, [import a system and check backup access](INVENTORY.md#discover-a-server), then [test the destination](INVENTORY.md#primary-storage-and-archive-copies). Enable inventory and the required backup timers. Enable `airgap-job-retry.timer` for catch-up. Review the first recovery point and test its recovery before relying on a schedule.

Example `oidc.env` for a console listening on HTTPS port 443

```ini
AIRGAP_OIDC_CLIENT_ID=airgap
AIRGAP_OIDC_ISSUER=https://id.example.com/
AIRGAP_ALLOWED_GROUPS=backup-admins
AIRGAP_LISTEN=0.0.0.0:443
```

## Workstation backups

On a workstation, install the relevant units from `/usr/share/airgap/workstation/` into `/etc/systemd/system/` and run `systemctl daemon-reload`. The server keeps these templates separate so workstation jobs appear only where configured.

The workstation writer reads held ZFS snapshots and uploads encrypted packs to B2. A separate verification step checks each stored version’s length, SHA-256 and retention before recording its receipt. [Enable progress reports and controls](INVENTORY.md#workstation) to see progress, run a scrub or stage selected paths. The [workstation guide](ENGINE.md#workstation-design-limits) covers restart behavior, sparse files, metadata and permissions.

Example `/etc/airgap-engine/workstation.json` for the [systemd writer](../etc/systemd/system/airgap-engine-tree-backup.service). Replace the bucket, `<region>` in the S3 endpoint, dataset and path. The unit loads the B2 credential and store key separately.

```json
{
  "repository": "workstation-demo",
  "bucket": "example-backups",
  "prefix": "workstation-demo/",
  "endpoint": "https://s3.<region>.backblazeb2.com",
  "roots": [{"name": "files", "dataset": "tank/workstation", "path": "/srv/workstation"}],
  "retention_days": 14,
  "pack_target": 268435456
}
```

The optional `pack_target` sets the target in bytes. New workstation backups default to 256 MiB. Existing settings and saved packs stay in effect. Leave the settings unchanged until any interrupted backup has finished.

## Troubleshooting

| Symptom | Next step |
|---|---|
| `airgap-engine` is missing or starts an old build | Use `type -a airgap-engine` and `dpkg -S /usr/bin/airgap-engine`. Check for a previous local or Cargo installation earlier in `PATH`. |
| `serve: /etc/airgap-console/oidc.env: No such file or directory` | Create the OIDC file above, check that `airgap` can read it and restart the console service. |
| `serve` names `console.callbacks` or `console.ca_bundle` | Set the named field in the site file. Check the exact callback host, port and provider trust chain. |
| `wrong store key` | Stop and recover the original key from its separate backup. Keep the repository intact. |
| A discovered system has no backup action | Check [service mappings and access](INVENTORY.md#access-and-discovery-checks) and rescan the source. |

## Contributing

Start with a small change and a test that exercises the operator workflow. Use sample systems and addresses in documentation. Keep deployment files, live data and credentials out of changes. Include the behavior you verified in your pull request.

For the test suite, install `rustfmt`, Clippy, Node.js 24, Chromium or Google Chrome and the SQLite CLI. The console and browser tests use `/usr/bin/sqlite3` by default. Set `AIRGAP_TEST_SQLITE` to its absolute path if installed elsewhere. Fetch dependencies before running the offline gates.

```sh
cargo fetch --locked --manifest-path engine/Cargo.toml
cargo fetch --locked --manifest-path console/Cargo.toml
cargo fetch --locked --manifest-path tools/airgap-directory/Cargo.toml
cargo fetch --locked --manifest-path tools/airgap-ntfs/Cargo.toml
bash tools/gate.sh fmt
bash tools/gate.sh clippy
bash tools/gate.sh clippy-gpu
bash tools/gate.sh engine-test
bash tools/gate.sh console-test
bash tools/gate.sh directory
bash tools/gate.sh node-check
bash tools/gate.sh ui-test
```

Run `AIRGAP_UI_DOCS="$PWD/docs/images" bash tools/gate.sh ui-test` to refresh the gallery. The browser uses the console’s own assets and fixed sample data. It checks each view, rejects action submissions and requires exactly one fresh capture per gallery PNG. Both CI hosts render the gallery in a temporary directory and compare file names. Review the images at README width and run `bash tools/gate.sh node-check` to check the links. When retiring a view, remove its capture step, image and references together.

To run the additional engine tests, install `qemu-img`, `qemu-io` and `qemu-nbd`. Allow space for two backup generations on the test host. The Windows script export needs a separate output directory.

```sh
AIRGAP_PS_DUMP="$(mktemp -d)" cargo test --offline --locked --manifest-path engine/Cargo.toml -- --ignored --test-threads=1
```

Run `bash tools/gate.sh dependencies` with cargo-deny and its local advisory database to audit the locked dependencies. The gate checks advisories, bans and source provenance across all platforms. Its license check covers x86-64 Linux builds for glibc and musl, the GPU feature for glibc, and x86-64 Windows recovery helpers. The root policy allows the permissive licenses in those builds. A direct unfiltered license check also examines inactive targets such as WASM. The GPU check resolves dependencies without using GPU hardware. [cargo-deny license configuration](https://embarkstudios.github.io/cargo-deny/checks/licenses/cfg.html)

Debian collects crate license and notice files from the locked static Linux dependencies, alongside the project and musl notices. The Arch recipe carries that same file into `/usr/share/licenses/airgap-backup-and-recovery/LICENSE`.

The optional `engine-test-gpu` gate needs a Vulkan device or software driver. The [Windows NTFS helper](../tools/airgap-ntfs/README.md) has its own Cargo manifest and tests.
