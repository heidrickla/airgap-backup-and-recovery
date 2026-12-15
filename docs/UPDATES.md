# Scheduled Airgap maintenance

Airgap maintenance is opt-in. The server role can apply a reviewed Airgap package and update the local Ubuntu, Debian or Arch host. The worker role can replace only the enrolled Airgap binaries under `/usr/local/libexec/airgap`. Guest operating systems and worker operating systems are outside both roles. A reboot remains an operator action.

## Enrollment

Configuration shows the local result, the next maintenance window and the most recent worker reports. The schedule editor and Check and install require administrative access. They use the repository approval policy. The manual check starts after the console action has exited so that it can detect other active operations. Changing a schedule does not change the allowed packages, verification key, roles or feed. A deferred run retries at the next scheduled check.

Use root-owned directories with mode 0755 for `/etc/airgap-updates` and `/var/lib/airgap-updates`. The console only needs to see whether the policy is installed and to read the public status file. Keep the configuration file at mode 0600 and incoming and transaction directories at 0700. Upgrade the receiving console before enabling worker status on newer agents.

Install the updater and its systemd units. On a worker, keep the reviewed updater at `/usr/bin/airgap-engine`, outside the worker replacement paths. Create a root-owned `/etc/airgap-updates` directory and `config.json` with these settings. Replace `public_key` with the 64 hexadecimal characters of the release signer's raw Ed25519 public key. Use a site-unique `target`, which the signer includes in each authorization.

```json
{
  "role": "server",
  "target": "backup-server-01",
  "public_key": "REPLACE_WITH_ED25519_PUBLIC_KEY",
  "os_updates": true,
  "extra_jobs": ["site-backup.service"]
}
```

The updater discovers Airgap backup, archive, recovery and scheduler units, including `vm-image-backup`. List additional systemd services that operate on the same repository in `extra_jobs`. Use the updater on a host whose jobs it can quiesce. A launch or catch-up in progress defers maintenance for the next invocation. A console installation that does not use the stock service name needs an equivalent site maintenance window before enrollment.

For a worker, use `"role": "worker"`, omit `os_updates`, and set `worker_slots` to the installed files it may update. Valid slots are `engine-adapters` and `console`, corresponding to `engine-adapters` and `airgap-console`. Set `worker_url` to this worker's HTTPS release directory. The optional local staging source uses the same signed files as the server. Keep job launches in managed systemd services and list additional jobs in `extra_jobs`. The installer also checks for running processes using the enrolled executables before replacing them.

```json
{
  "role": "worker",
  "target": "backup-worker-01",
  "public_key": "REPLACE_WITH_ED25519_PUBLIC_KEY",
  "worker_slots": ["engine-adapters"],
  "worker_url": "https://updates.example.net/backup-worker-01"
}
```

To set the maintenance window, add a drop-in for `airgap-updates.timer` with an empty `OnCalendar=` followed by the selected `OnCalendar=` value. The default window begins Saturday at 12:00 UTC, spread over 30 minutes. Missed runs wait for the next scheduled window.

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now airgap-updates.timer
airgap-engine updates status
```

## Authorize a release

Create an Ed25519 signing key on the operator's signing system. Place only the public key on the updater host. `manifest.json` contains strict JSON. Sign the exact bytes. Reformatting the JSON after signing changes those bytes.

```sh
openssl genpkey -algorithm ED25519 -out airgap-release-signing.pem
openssl pkey -in airgap-release-signing.pem -pubout -outform DER | tail -c 32 | xxd -p -c 32
openssl pkeyutl -sign -rawin -inkey airgap-release-signing.pem -in manifest.json -out manifest.sig.bin
xxd -p -c 64 manifest.sig.bin > manifest.sig
```

| Manifest field | Value |
| --- | --- |
| `schema` | `1` |
| `role`, `target` | Exact local enrollment values |
| `platform` | `debian` for Ubuntu and Debian servers, `arch` for Arch servers, `linux` for workers |
| `arch` | Native package architecture for a server, such as `amd64` on Ubuntu or `x86_64` on Arch. The Linux architecture name for a worker, such as `x86_64` or `aarch64`. |
| `sequence` | Positive integer greater than every previous attempt for the enrolled target |
| `issued_at`, `expires_at` | Unix UTC seconds. Issue the release before its first run and allow up to 31 days of validity. |
| `artifacts` | Array of objects with `slot`, `name`, `version`, `bytes`, and `sha256` |

For a server, sign both `package` and `rollback-package`. Each must have the package name `airgap-backup-and-recovery` and the enrolled architecture. `package` must have a newer package version and `rollback-package` must match the fully installed version. Supply `.deb` files on Debian and Ubuntu and `.pkg.tar.zst` on Arch. If local pacman policy requires a native signature, add `package-signature` and `rollback-package-signature` entries for the corresponding `.pkg.tar.zst.sig` files using the matching package versions. Pacman checks the signatures using its configured keyring. For a worker, sign exactly the slots in `worker_slots`.

Artifact `name` values are filenames in the release directory. `bytes` is the exact file size and `sha256` contains 64 hexadecimal digits. Get the values with `stat -c %s FILE` and `sha256sum FILE`. On the server, stage the reviewed artifacts and signature together in `/var/lib/airgap-updates/incoming`. Publish `manifest.json` last with an atomic rename. For HTTPS workers, publish the same set through the enrolled HTTPS origin. The updater authenticates all artifacts itself before applying them. The release format accepts no scripts, argument lists, destination paths or remote commands.

## Check the result and recover

`airgap-engine updates status` reads `/var/lib/airgap-updates/status.json`. A deferred attempt reports the active job it is waiting for by class. `reboot_required` is the host package indicator on Debian and Ubuntu. On Arch the updater checks whether the running kernel's module directory is still installed. Worker status leaves `reboot_required` empty.

The server refreshes signed package indexes and applies the native OS upgrade plan. Ubuntu and Debian preserve pinning and package holds and refuse package removal in the upgrade step. Arch refreshes its indexes and upgrades the system in a single transaction. The reviewed Airgap package takes its own signed release path. Native package transaction logs give package-level errors. Correct package-manager errors before retrying.

After an Airgap install failure, maintenance restores the reviewed previous package or the worker's original binaries. OS transactions retain their own package manager recovery paths. If a run is interrupted, the saved updater restores an interrupted application transaction and reconciles the saved job schedules. Check status after recovery. An application sequence that reached installation stays recorded even if it was rolled back. Sign a new sequence when issuing a corrected release.

Use `sudo systemctl start airgap-updates.service` for an immediate run. If a transaction requires another recovery attempt, resolve the reported blocker and start the service again. The existing transaction is recovered before another release can enter maintenance. Keep the reviewed package, the rollback copy and the native OS package manager available until recovery finishes.
