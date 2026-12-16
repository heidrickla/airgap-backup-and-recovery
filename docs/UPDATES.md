# Scheduled Airgap maintenance

Airgap maintenance is opt-in. The server role can apply a reviewed Airgap package and update the local Ubuntu, Debian or Arch host. The worker role can replace only the enrolled Airgap binaries under `/usr/local/libexec/airgap`. Guest operating systems and worker operating systems are outside both roles. A reboot remains an operator action.

## Enrollment

Configuration shows the local result, the next maintenance window and the most recent worker reports. The schedule editor and Check and install require administrative access. They use the repository approval policy. The manual check starts after the console action has exited so that it can detect other active operations. Changing a schedule does not change the allowed packages, verification key, roles or feed. A deferred run retries at the next scheduled check.

Use root-owned directories with mode 0755 for `/etc/airgap-updates` and `/var/lib/airgap-updates`. The console only needs to see whether the policy is installed and to read the public status file. Keep the configuration file at mode 0600 and incoming and transaction directories at 0700. Upgrade the receiving console before enabling worker status on newer agents.

Install the reviewed Airgap package and its systemd units before enrolling a server. A server release upgrades an already installed package. Follow the [setup guide](SETUP.md) for Debian and Ubuntu, or install the reviewed Arch package with `pacman -U`. Create `/etc/airgap-updates/config.json` as root. Set `public_key` to the 64 hexadecimal characters of the release signer's raw Ed25519 public key. Use a site-unique `target`, which the signer includes in each authorization.

```json
{
  "role": "server",
  "target": "backup-server-01",
  "public_key": "REPLACE_WITH_ED25519_PUBLIC_KEY",
  "os_updates": false,
  "extra_jobs": ["site-backup.service"]
}
```

Omit `os_updates` or leave it `false` for package-only maintenance. Set it to `true` only on the designated backup server after approving OS updates there. The updater discovers Airgap backup, archive, recovery and scheduler units, including `vm-image-backup`. List additional systemd services that operate on the same repository in `extra_jobs`. An active job or recovery mount defers maintenance. Confirm that the stock `airgap-console.service` and job overrides point to the packaged programs before enrollment.

For a worker, install the reviewed updater at `/usr/bin/airgap-engine` and the updater units in the system systemd manager. Set `worker_slots` to the files it may replace. The `engine-adapters` and `console` slots refer to `/usr/local/libexec/airgap/engine-adapters` and `/usr/local/libexec/airgap/airgap-console`. Each enrolled path must already be a root-owned regular executable under a root-controlled directory. Point the worker's job at that exact path. The updater pauses jobs in the system manager, including extra services named in `extra_jobs`. For jobs launched by a user timer or from a shell, pause their launchers for the maintenance window and let the executables exit. Omit `worker_url` for local staging, or set it to the worker's HTTPS release directory to use that feed.

```json
{
  "role": "worker",
  "target": "backup-worker-01",
  "public_key": "REPLACE_WITH_ED25519_PUBLIC_KEY",
  "worker_slots": ["engine-adapters"]
}
```

To set the maintenance window, add a drop-in for `airgap-updates.timer` with an empty `OnCalendar=` followed by the selected `OnCalendar=` value. The default window begins Saturday at 12:00 UTC, spread over 30 minutes. Missed runs wait for the next scheduled window.

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now airgap-updates.timer
airgap-engine updates status
```

## Authorize a release

Create dedicated Ed25519 release signing keys for the server and worker enrollments on the operator's signing system. Place only the corresponding public key on each updater host. Keep the native OS repository and pacman keyrings under their own trust policies. `manifest.json` contains strict JSON. Sign the exact bytes and preserve them when copying the manifest.

```sh
umask 077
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
| `sequence` | Positive integer greater than every previous installation attempt for the enrolled target |
| `issued_at`, `expires_at` | Unix UTC seconds. Issue the release before its first run and allow up to 31 days of validity. |
| `artifacts` | Array of objects with `slot`, `name`, `version`, `bytes`, and `sha256` |

Verify the release artifact against the reviewed build checksum before signing it. Inspect the server package's name, version, architecture and contents with `dpkg-deb --info` and `dpkg-deb --contents` on Debian or Ubuntu, or `pacman -Qip` and `pacman -Qlp` on Arch. For a server, sign both `package` and `rollback-package` artifacts. Each must have the package name `airgap-backup-and-recovery` and the enrolled architecture. `package` must have a newer native package version. `rollback-package` must be the reviewed artifact for the exact fully installed version. Supply `.deb` files on Debian and Ubuntu and `.pkg.tar.zst` on Arch. If local pacman policy requires a native signature, add `package-signature` and `rollback-package-signature` entries for the corresponding `.pkg.tar.zst.sig` files with the package versions. Pacman checks these using its configured keyring.

For a worker, verify the exported executable on the enrolled Linux architecture and sign exactly the slots in `worker_slots`. Worker release files must be native Linux ELF executables for the same architecture and word size as the installed updater. Staged files can be read-only. The updater preserves the existing executable's installed mode.

Artifact `name` values are filenames in the release directory. Reserve `manifest.json`, `manifest.sig` and `pending.json` for updater metadata. `bytes` is the exact file size and `sha256` contains 64 hexadecimal digits. Get the values with `stat -c %s FILE` and `sha256sum FILE`. For local staging, copy the artifacts and `manifest.sig` into `/var/lib/airgap-updates/incoming` as root-owned regular files. Publish `manifest.json` last with an atomic rename in that directory. For HTTPS workers, publish the same set through the enrolled HTTPS origin. The updater uses the enrolled slots and their fixed destination paths and verifies every artifact against the signed manifest before applying it.

## Upgrade the receiver first

Before the first worker rollout, upgrade the receiving Console and the executable used by its restricted `backup-progress receive` command. Send a report from the existing worker and verify its arrival. Older receivers reject the entire message if a new worker includes an `updates` field. Check the executable paths in local overrides, user timers and scheduled services. A launcher pinned to an older filename keeps using that build even after the enrolled slot updates.

## Check the result and recover

`airgap-engine updates status` reads `/var/lib/airgap-updates/status.json`. Check local status and the updater journal if the worker has no result in the receiving Console. A deferred attempt reports the active job it is waiting for by class. `reboot_required` is the host package indicator on Debian and Ubuntu. On Arch the updater checks whether the running kernel's module directory is still installed. Worker status leaves `reboot_required` empty.

[Check delivery without starting a backup](INVENTORY.md#check-delivery-without-starting-a-backup). The receiver keeps the last accepted report when it rejects a new one. Check the reporter’s service log for the reason.

| Receiver message | What to check |
| --- | --- |
| `backup status report is out of date` | Check both clocks, the reporting interval and delivery latency. The observation can be up to 120 seconds old or 10 seconds ahead of the receiver. |
| `invalid backup status timestamps` | Check the observation time and whether the job start falls after it. |
| `invalid worker update receipt` | Check the worker role, installed versions and update timestamps. A worker can report only Airgap updates. It cannot claim an OS upgrade or a reboot decision. |

When `os_updates` is `true`, the backup server runs the native OS upgrade before the signed Airgap package, including on checks with no new Airgap release. Ubuntu and Debian refresh signed package indexes, preserve pinning and holds, and refuse package removal. Arch refreshes its indexes and upgrades the system in one transaction using repositories that require trusted package signatures. Native package transaction logs give package-level errors. Correct package-manager errors before retrying.

A higher manifest sequence cannot authorize an older or identical server package. For a planned rollback, use the package manager while idle. Keep the enrollment and release counter intact. Check the staged release before re-enabling the timer so a pending update cannot undo your rollback.

Before applying a release, keep a separate copy of the previous verified package or worker executables and any affected local configuration. After an `updated` result, check the loaded executable and exercise the Console health endpoint or a worker job. `updated` reports installation and readback. If that check fails, pause the affected timers, let active jobs finish and stop the Console. Reinstall the previous verified package with `dpkg --install` or `pacman -U`, reload systemd, check the Console and restore the prior timers. For a manual worker rollback, wait for the enrolled programs to exit, restore the prior executable at its enrolled path with the original ownership and mode, and repeat the worker check.

After an Airgap install failure, maintenance restores the previous package or worker executables. Recover an OS transaction through its native package manager. Use `sudo systemctl start airgap-updates.service` for an immediate run or to retry a pending recovery after clearing the reported blocker. Leave enrollment and `/var/lib/airgap-updates/transaction` in place until recovery has reconciled the saved job schedules. Check status before starting another release. The sequence remains recorded once installation starts, including after rollback. Sign a new sequence for a corrected release.
