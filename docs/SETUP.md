# Set up Airgap

The Debian and [Arch Linux](ARCH.md) packages install `airgap-engine`, `airgap-console` and `airgap-directory` in `/usr/bin`. The [operator guides](README.md) are in `/usr/share/doc/airgap-backup-and-recovery/`. For an existing server, [save the configuration and pause jobs](#move-an-existing-installation) before installing.

## Debian and Ubuntu

For a new Debian 13 or Ubuntu 24.04 x86-64 server, save the [package](https://github.com/heidrickla/airgap-backup-and-recovery/releases/download/v0.2.0-16/airgap-backup-and-recovery_0.2.0-16_amd64.deb) and [checksum](https://github.com/heidrickla/airgap-backup-and-recovery/releases/download/v0.2.0-16/airgap-backup-and-recovery_0.2.0-16_amd64.deb.sha256) from the same release in an empty directory. Release downloads are ready to use. If you use a CI artifact instead, extract the ZIP first. Run these commands from the directory containing both files.

```sh
pkg=airgap-backup-and-recovery_0.2.0-16_amd64.deb
sha256sum --strict --check "$pkg.sha256" && sudo apt install "./$pkg"
```

If the checksum fails, stop and download both files again. On a disconnected server with the required runtime tools already installed, use `sudo dpkg --install "./$pkg"` after a successful checksum check.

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

## Check the installed commands

Check the package revision first with `dpkg-query -W airgap-backup-and-recovery` on Debian or `pacman -Q airgap-backup-and-recovery` on Arch. On older builds, appending `--help` can run the command.

Use the examples below with package `0.2.0-15` or later. The absolute paths select the packaged programs even if you have other copies on your search path. If you just installed from this checkout with Cargo, replace `/usr/bin/` with the exact installation directory, normally `"$HOME/.cargo/bin/"`.

Each program accepts `--help`, `COMMAND --help` and `--version` without loading site settings or starting a job. Use the first command word for a group such as `portable`. The programs print the application version without the package revision.

```sh
/usr/bin/airgap-console --help
/usr/bin/airgap-console portable --help
/usr/bin/airgap-engine tree-backup --help
/usr/bin/airgap-directory --version
```

Review custom service arguments before upgrading. The engine rejects unrecognized or repeated options and missing option values. Only `reconcile` supports a dry run. For a workstation restore, put `--` after the run ID before any file names that begin with `--`. The console supplies this separator automatically.

## Requirements

| Component | What to provide |
|---|---|
| Build from source only | Linux, Git, Rust and Cargo 1.100.1, and a C toolchain such as GCC with binutils and system headers |
| Backup server | Linux with systemd, polkit and dedicated repository storage. Ubuntu 24.04 is one supported setup. Install only the services and drivers your sources use. |
| Console | A DNS name, TLS certificate and key, OpenID Connect provider, trusted CA bundle, administrator group and `curl`. The setup checks use `jq`. |
| VMware | vCenter, `govc`, `curl`, snapshot and disk access, an account with the required permissions and an isolated port group with no uplinks for test boots. Per-host proxies use an Ubuntu cloud-init template. |
| Guest recovery | FUSE for read-only mounts, libguestfs for guest files and readiness checks, `virt-v2v-in-place` for marked KVM conversions |
| Storage | [Driver and snapshot requirements](INVENTORY.md#native-storage-sources) for each Ceph, LVM or ZFS source. Mount NFS or SMB on the backup server before selecting a share. |
| Offsite | A provisioned cloud connection for each destination. The VM export path uses `rclone`. Workstation backups require a B2 bucket with Object Lock. |
| Alert mail | A [mail helper](DESIGN.md#alert-mail) at `/opt/backups/send_mail.py` when using email alerts |

Airgap’s engine and console server are written in Rust. Cargo uses a C compiler to build the Zstandard compression library and the AWS-LC and `ring` cryptography libraries. On x86-64 the toolchain also assembles optimized BLAKE3 routines. Cargo compiles a Rust crate named `cmake`, but the default Linux build works without the CMake program. Neither binary needs a compiler or CMake to run.

## Connect the console

1. Create a dedicated `airgap` service user and group. The packaged [systemd units](../etc/systemd/system) use `/usr/bin/airgap-engine` and `/usr/bin/airgap-console`. On a new server, `sudo useradd --system --user-group --home-dir /var/lib/airgap-console --no-create-home --shell /usr/sbin/nologin airgap` creates both. Use the local path to `nologin`.
2. Copy [site.example.json](../etc/airgap/site.example.json) from `/usr/share/airgap/` to `/etc/airgap/site.json` as `root:airgap` with mode `0640`. Set the [site and engine fields](ENGINE.md#site-file) and [console fields](DESIGN.md#site-file) for your installation. Register the HTTPS callback URLs with the provider. Set `console.ca_bundle` to a readable PEM file that verifies the provider's certificate.
3. Place the HTTPS certificate chain and private key in `/etc/airgap-console/tls.crt` and `/etc/airgap-console/tls.key`. Create `/etc/airgap-console/oidc.env` with the settings below. The example uses a public OpenID Connect client with PKCE. Replace the example values and ensure the provider supplies the allowed group. Set the directory to `root:airgap` mode `0750` and the three files to `root:airgap` mode `0640`. Copy the issuer exactly as published by the provider, including any trailing slash.
4. Prepare the [state directories](../console/src/paths.rs) using the ownership table below. Review and install `/usr/share/airgap/50-airgap-console.rules` under `/etc/polkit-1/rules.d/`. Use systemd drop-ins for local paths and hooks.
5. The action, inventory, managed job and catch-up services read `/etc/backups/creds.env`. Create it only if absent. Keep it owned by root with mode `0600` in a root-controlled directory. Use shell-compatible variable assignments for the worker integrations you enable. The file can be empty if those services need no credentials. Keep this file separate from the console’s sign-in settings.
6. [Initialize a new local store](#initialize-an-empty-local-store) only if setting up a fresh repository. For an existing store, confirm the mounted storage and original key are available.
7. Run `sudo systemctl daemon-reload` and `sudo systemctl enable --now airgap-console.service` to start the web server now and on subsequent boots. [Check the setup](#check-the-setup), [import a system and check backup access](INVENTORY.md#discover-a-server), then [test the destination](INVENTORY.md#primary-storage-and-archive-copies). Enable inventory and the required backup timers. Enable `airgap-job-retry.timer` for catch-up. Review the first recovery point and test its recovery before relying on a schedule.

| Directory | Owner and group | Mode |
|---|---|---|
| `/etc/airgap`, `/etc/airgap-console`, `/var/lib/airgap-console` | `root:airgap` | `0750` |
| `/var/lib/airgap-console/requests` | `airgap:airgap` | `0750` |
| `/var/lib/airgap-console/results`, `/var/lib/airgap-console/downloads` | `root:airgap` | `0750` |
| `/var/lib/airgap-console/work`, `/etc/backups`, `/etc/airgap-engine` | `root:root` | `0700` |
| `/var/backups/vmimages/restore` on the mounted backup disk | `root:root` | `0700` |

Example `oidc.env` for a console listening on HTTPS port 443

```ini
AIRGAP_OIDC_CLIENT_ID=airgap
AIRGAP_OIDC_ISSUER=https://id.example.com/
AIRGAP_ALLOWED_GROUPS=backup-admins
AIRGAP_LISTEN=0.0.0.0:443
```

### Initialize an empty local store

Use this first-install example only on a new backup server with a dedicated local filesystem already mounted at `/var/backups/vmimages`. Confirm the device shown by `findmnt` first. For a separate repository on another disk, follow [Repository setup](REPOSITORY-SETUP.md). For an existing installation, follow [Move an existing installation](#move-an-existing-installation) and keep the original key.

```sh
findmnt --mountpoint /var/backups/vmimages
```

After checking the device, run this block as one command. It stops if the mount is missing, a store directory already exists, or a local key or primary selection is already present.

```sh
sudo sh -eu <<'AIRGAP'
mountpoint -q /var/backups/vmimages
for file in /etc/airgap-engine/store.key /var/lib/airgap-console/primary.json; do
    test ! -e "$file" && test ! -L "$file" || exit 1
done
store=/var/backups/vmimages/airgap-store
mkdir -m 0700 "$store"
chgrp airgap "$store"
chmod 2750 "$store"
umask 0027
/usr/bin/airgap-engine init
AIRGAP
```

Back up `/etc/airgap-engine/store.key` separately and verify that only root can read it. The directory's setgid bit passes the `airgap` group to the new subdirectories and configuration. The console can inspect the repository layout and read `config.json`. It cannot write there. The root worker owns the key with mode `0600`. Keep existing permissions on older stores unless you have checked their ownership and access requirements.

### Check the setup

For a new local store, run these checks after configuring the site. The first uses the service account and needs `jq`. Expect `true` for a 256 MiB pack target. An older repository can have a different size. The second checks HTTPS using the console’s real DNS name and your trusted CA.

```sh
sudo -u airgap /usr/bin/airgap-console overview | jq -e '
    .destinations.network |
    .current == "local" and .capacity.pack_bytes == 268435456 and
    any(.targets[]; .id == "local" and .available)'
curl --fail --silent --show-error https://backups.example.com/healthz
```

A healthy console answers `ok`. Check that a signed-out request to `/api/overview` returns HTTP 401. A redirect from `/auth/login` confirms discovery and the callback mapping. Complete sign-in with a member of the configured group and open Inventory to verify the return from the provider.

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
| Initialization refuses an occupied store or a missing original key | Stop. Check the mount, recover the original key and repository configuration from a trusted copy, and verify the existing points. Keep all remaining data in place. |
| Capacity reports `Permission denied` or a missing pack target | Check the mount and the service account’s read and search access to the store and its `packs`, `snapshots` and `tmp` directories. Check read access to `config.json`. Avoid recursive permission changes and keep the key private. |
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
