# One-time independent workstation backup

In Inventory, open a workstation with a control channel and choose Start independent backup. The console displays the workstation and its latest reported committed run. Type that run ID to confirm the request. This reads the source again and writes a fresh set of deduplicated packs. Plan for additional transfer time and space for both generations. Existing recovery points keep their retention, and the regular job remains scheduled.

The console requires a current, idle report that advertises support. The workstation also checks for active or queued backup, scrub or restore work and confirms its latest commit from the writer journal. The engine checks the actual committed repository head while holding its writer lock. Queue acknowledgment means that systemd accepted the request. Look for a new committed point and the matching verified request receipt to establish completion.

An independent request reserves both its request ID and its baseline on persistent workstation storage. A lost acknowledgment, repeated button click or restarted instance cannot launch another independent backup after the same point. If a run leaves a saved checkpoint, start the regular backup or let its timer run. The regular writer resumes the saved mode. If the first request left no checkpoint, a regular backup can commit a newer point for a fresh independent request.

To keep an existing capture longer without rereading its source, choose [Roll up](SYNTHETIC-FULLS.md#choose-an-operation) instead.

## Provision an existing workstation

1. Upgrade the backup server's console and report receiver first. Upgrade the workstation's forced-command receiver and progress reporter to the same release. Keep the existing restricted SSH key and report identity.
2. On the workstation, install [the independent request service template](../etc/systemd/system/airgap-workstation-full@.service). The Debian package ships it in `/usr/share/airgap/workstation/`. Install it alongside the regular `airgap-engine-tree-backup.service` and `airgap-workstation-request@.service`, which continue to handle ordinary backups. The independent template is started only by a reviewed request.
3. Match the existing workstation writer's paths, credentials, environment, state and resource limits with an administrator-managed drop-in for `airgap-workstation-full@.service`. Use the installed console binary containing `workstation-full-run` and the same absolute engine path as the normal writer. Pass any existing supported writer options after the engine path, without the `tree-backup` subcommand. The launcher supplies that subcommand and the reviewed `--full-after` argument itself.
4. Check the chosen engine's `--help` output contains `tree-backup [--full-after LAST_RUN]`. Use `systemd-analyze verify` to check the template, then reload the manager and let the workstation send a fresh progress report. These checks read configuration and display status.

For example, a workstation that already uses twelve workers, automatic upload parallelism, the CPU backend and index reuse can give the independent template the same settings. Replace the example paths with the absolute paths already installed on the workstation. [systemd service command lines](https://www.freedesktop.org/software/systemd/man/latest/systemd.service.html#Command%20lines), [systemd template drop-ins](https://www.freedesktop.org/software/systemd/man/latest/systemd.unit.html#Description).

```ini
[Service]
Environment=AIRGAP_REUSE_INDEX=1
ExecStart=
ExecStart=/usr/bin/airgap-console workstation-full-run %i /opt/airgap/bin/airgap-engine --jobs 12 --upload-jobs auto --backend cpu
```

The launcher supports the ordinary `--jobs`, `--upload-jobs`, `--backend` and `--adapter` options. It passes values directly as arguments. The service keeps the same encrypted credentials as the regular writer. Reservations under `/var/lib/airgap-engine/workstation-full-requests/` preserve the request and baseline pairing across reboots.
