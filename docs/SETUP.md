# Set up Airgap

To start, use a Linux server with systemd, administrator access and a web browser on a computer that can reach it. You can choose your first backup source later. You can use Airgap without VMware, cloud storage or an external sign-in service.

- On Arch Linux, [install the Arch package](ARCH.md), then [connect the Console](#connect-the-console).
- On Debian or Ubuntu, follow the package instructions below.
- Already installed package `0.2.0-17` or later? [Start the wizard](#connect-the-console).
- Upgrading a working server? [Keep your settings and backup data](#move-an-existing-installation). You can continue using your current sign-in method.

## Debian and Ubuntu

For a new Debian 13 or Ubuntu 24.04 x86-64 server, save the [package](https://github.com/heidrickla/airgap-backup-and-recovery/releases/download/v0.2.0-20/airgap-backup-and-recovery_0.2.0-20_amd64.deb) and [checksum](https://github.com/heidrickla/airgap-backup-and-recovery/releases/download/v0.2.0-20/airgap-backup-and-recovery_0.2.0-20_amd64.deb.sha256) in an empty directory. Open a terminal in that directory.

```sh
pkg=airgap-backup-and-recovery_0.2.0-20_amd64.deb
sha256sum --strict --check "$pkg.sha256" && sudo apt install "./$pkg"
```

If the checksum fails, stop and get both files again from the same release. On a disconnected server, provide the dependencies from a trusted local package source. The package installs three programs in `/usr/bin` and the [operator guides](README.md) in `/usr/share/doc/airgap-backup-and-recovery/`. On a new installation the services stay off until you run setup.

## Connect the console

On the backup server, run the wizard in a terminal. You can also use an interactive SSH connection.

```sh
sudo airgap-console setup
```

1. Enter the name or IP address you will use in the browser. For example, if this server is at `192.0.2.40`, enter `192.0.2.40`. For a different port, enter a name and port such as `backups.example.com:8443`. Use your own address. `localhost` only works from the server itself.
2. Choose `1` to create a certificate. This identifies the server and encrypts the browser connection. Choose `2` if you already have a matching certificate and private key on this server. The wizard asks for the file paths.
3. Choose `1` for a local administrator. Accept the suggested name, `admin`, or enter your own. Choose a unique passphrase of at least 15 characters. The terminal hides it while you type. This login is just for Airgap. If your organization already has a sign-in service, you can [use OpenID Connect](#use-an-organizations-sign-in-service) instead.
4. Check the proposed address, sign-in method and changes. Confirm to apply them. If required software is missing, review the package manager's request.
5. Open the exact HTTPS address shown at the end. If you generated a certificate, the browser may warn that it does not recognize the issuer. Compare the server certificate's SHA-256 fingerprint in the browser with the one printed by setup. Stop if they differ. Sign in and look for the first backup instructions on the dashboard.

Setup prepares the service account, folders, permissions, job access and configuration. It starts the Console and sets it to start at boot. On a new server it also collects the initial inventory and refreshes it every 15 minutes. It leaves backup schedules and data alone. You can close the browser here and return when you know what to protect.

### Finish a setup started with an older package

If you copied sample settings and have no sign-in provider, install the current package and run `sudo airgap-console setup`.

1. Answer `yes` if asked whether to change the existing settings.
2. If setup recognizes the sample systems and asks to remove them, choose `yes` only if they are examples. Setup saves the original file and keeps your edits.
3. Enter your server address. Keep a matching certificate if offered or choose `1` to create one.
4. Choose sign-in method `1`, even if the wizard offers to keep the old settings. Set a local administrator password and review the changes.

You can sign in before choosing a backup disk or connecting a system. Leave existing backup keys and data in place.

### Use an organization's sign-in service

Choose sign-in method `2` for OpenID Connect. Register Airgap as a web application with the provider. Select Authorization Code with PKCE, which checks that the browser sign-in belongs to the request Airgap started. Copy the exact return address printed by the wizard into the provider's Redirect URI field, for example `https://backups.example.com/auth/callback`.

| Setting | Where to get it |
|---|---|
| Issuer URL | Copy the provider's published issuer, including its path and any final slash. An example is `https://login.example.com/realms/team`. |
| Client ID | The application identifier assigned by the provider, such as `airgap-console`. |
| Client secret | Use the value from the application registration. Leave it blank only for a public client. |
| Administrator groups | List the exact group names sent in the `groups` field, for example `backup-admins,operations`. Membership of any listed group grants administrator access. |
| Trusted certificates | Press Enter for the system trust store. For a private issuer, supply the readable certificate bundle on this server, for example `/etc/ssl/certs/company-ca.pem`. |

Verify the full return to Airgap with a member of an allowed group. A local administrator is a single identity. For actions requiring [a second administrator](DESIGN.md), use separate provider accounts.

### Choose what to protect

1. In [Storage](INVENTORY.md#primary-storage-and-archive-copies), choose where backups go. For a new local disk, follow the next section. You can also use a configured network destination.
2. Open [Inventory](INVENTORY.md#discover-a-server), add a server and check backup access. The sign-in you just created lets you manage Airgap. Each source needs its own access to read the systems you select.
3. In [Jobs](INVENTORY.md#schedule-and-run-a-backup-job), select the systems, schedule and how long to keep backups. Run the job, check the new recovery point and test a restore.

### Initialize an empty local store

A store is where Airgap writes encrypted backup data. Use a dedicated filesystem mounted at `/var/backups/vmimages` on the backup server. Check the device with `findmnt --mountpoint /var/backups/vmimages`. The disk needs space for your backups plus the 15 GB reserve. Airgap does not format the disk.

In Storage, choose Prepare backup disk, check the destination and enter `INITIALIZE STORE` when prompted. To do the same from the server terminal or resume an interrupted initialization, run this command.

```sh
sudo airgap-console setup --storage
```

Keep a secure, separate copy of `/etc/airgap-engine/store.key`. Only root should be able to read it. You need the original key to recover your backup data. For an existing store, preserve the original disk, settings and key. For a separate repository on another disk, see [Repository setup](REPOSITORY-SETUP.md).

### Check the setup

```sh
sudo airgap-console setup --check
```

This checks the files, permissions, running service, HTTPS certificate, signed-out access protection and sign-in page or provider redirect. It shows the address and certificate fingerprint. Complete a browser sign-in to check your account.

- To change a forgotten local password from the backup server, run `sudo airgap-console setup --reset-password`. This ends existing Console sessions.
- To renew the generated certificate before its one-year expiry, run `sudo airgap-console setup` again. Keep the same address, create a new certificate and choose to keep the current sign-in settings. Verify the new fingerprint.
- If setup stops midway, rerun `sudo airgap-console setup`. Follow the recovery prompt before trying again. Setup saves previous Console settings in a private `before-setup-*` folder under `/etc/airgap-console`. Protect these copies as carefully as the live configuration.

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

For a server package on Arch Linux, follow the [Arch build instructions](ARCH.md#build-the-package). Both packages use static musl binaries with the CPU backend.

To build the Debian package, run these commands from the checkout on an amd64 Debian or Ubuntu host with Rust 1.100.1. Run the build as a regular user.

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
| Backup server | Linux with systemd. Install only the services and drivers your sources use. Choose dedicated storage before your first backup. |
| Console | A reachable IP address or DNS name. Setup checks for polkit (job permissions), curl 7.88 or later with certificate reporting, the SSH client, system certificates, iproute2 and util-linux. |
| VMware only | vCenter, [`govc`](INVENTORY.md#govc), `curl`, snapshot and disk access, an account with the required permissions and an isolated port group with no uplinks for test boots. Per-host proxies use an Ubuntu cloud-init template. |
| Guest recovery | FUSE for read-only mounts, libguestfs for guest files and readiness checks, `virt-v2v-in-place` for marked KVM conversions |
| Storage | [Driver and snapshot requirements](INVENTORY.md#native-storage-sources) for each Ceph, LVM or ZFS source. Mount NFS or SMB on the backup server before selecting a share. |
| Offsite | A provisioned cloud connection for each destination. The VM export path uses `rclone`. Workstation backups require a B2 bucket with Object Lock. |
| Alert mail | A [mail helper](DESIGN.md#alert-mail) at `/opt/backups/send_mail.py` when using email alerts |

Airgap’s engine and console server are written in Rust. Cargo uses a C compiler to build the Zstandard compression library and the AWS-LC and `ring` cryptography libraries. On x86-64 the toolchain also assembles optimized BLAKE3 routines. Cargo compiles a Rust crate named `cmake`, but the default Linux build works without the CMake program. Neither binary needs a compiler or CMake to run.

For [application recovery](APPLICATION-RECOVERY.md), install SQLite 3.37 or later at `/usr/bin/sqlite3` on the console server. Other recovery workflows run without SQLite.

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
| `status=1/FAILURE`, missing `oidc.env`, or the service is skipped | Run `sudo airgap-console setup --check` on the server. On a new install, run [the wizard](#connect-the-console) before starting the service. Check `sudo journalctl -u airgap-console -n 30 --no-pager` for the first error. |
| `identity provider answered an error (curl exit 2)` or a sample provider address | Without a provider, [switch to local sign-in](#finish-a-setup-started-with-an-older-package). With a provider, check the issuer and trusted certificate file. A sample file path can stop the request before it reaches the provider. |
| Provider sign-in starts but fails on return | Check the exact address, port and redirect URI. Verify the issuer, clock and group membership with the provider. See [sign-in settings](DESIGN.md#sign-in-and-credentials). |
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

Both builds collect crate licenses and notices from the locked dependencies alongside the project and musl notices. On Arch, the package installs them in `/usr/share/licenses/airgap-backup-and-recovery/LICENSE`. The release checks use the verified Debian artifact to compare the packaged programs, units, manuals and notices across both formats.

The optional `engine-test-gpu` gate needs a Vulkan device or software driver. The [Windows NTFS helper](../tools/airgap-ntfs/README.md) has its own Cargo manifest and tests.
