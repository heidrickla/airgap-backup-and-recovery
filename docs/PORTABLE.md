# Portable configuration

Configuration archives carry the Airgap settings needed to reconstruct a backup server. Keep a copy off the server and repeat the export after changing configuration. In Console, open Configuration, download a recovery key if you need one, select that key file, and download the encrypted archive. Keep the key in a separate recovery location. Losing it makes its archives unreadable.

To export and verify from a shell, run these commands in a private recovery directory with unused output names. The export uses the running installation's paths, including the site file pointed to by `AIRGAP_SITE` when set. An optional fourth argument selects the root of an offline installation with standard paths.

```sh
airgap-console portable keygen airgap-recovery.key
airgap-console portable export airgap-configuration.airgap airgap-recovery.key
airgap-console portable preview airgap-configuration.airgap airgap-recovery.key
```

The version 1 archive uses ring's ChaCha20-Poly1305 with an HKDF-SHA256 key derived from a random 256-bit recovery key and a fresh salt. The version header and salt are authenticated. A failed authentication, unsupported schema or malformed configuration stops recovery before any files are prepared.

| Included | Provision separately |
| --- | --- |
| Site configuration, console preferences and named connection bindings | TLS certificates and private keys, local administrator password hashes, OIDC client settings and secrets, trusted CA material, SSH configuration and keys |
| Source identities and backup-access assignments, VM selections, jobs and cloud destination definitions | Worker credentials, cloud application keys and service principals, and workstation systemd credentials |
| Primary repository selection and identity, managed backup and archive calendars and persistent boot enablement recorded in the preview | The original repository and its original store key, storage mounts, filesystem and systemd packages, custom units and scripts |

The archive covers the schema supported by this Airgap build. Host-local bootstrap, administrator-authored unit overrides, runtime enablement, backup data, run history and access-test receipts have separate recovery paths. Preserve `/var/lib/airgap-console/reports/` independently for recurring schedules, reports and history. Re-enroll [software maintenance](UPDATES.md) and restore its timer separately. Protect a copy of local overrides and credentials independently. Reissue host-bound systemd credentials on the replacement server from the original secure inputs.

## Prepare a replacement

Install the Airgap package and restore its prerequisites using [Setup](SETUP.md). Leave jobs and timers inactive. Use the console when the replacement already has working HTTPS and administrator sign-in. Select the archive and key, choose Verify and preview, review the file list and schedules, then choose Prepare recovery files. The console displays the private directory it prepared. That directory belongs to the web service account and is suitable for inspection.

Use the CLI to recover before the web console is configured, or when preparing files for installation by a system administrator. From a private directory on the replacement, verify the archive again and prepare a new directory. The tool creates it only after validation, preserves existing output paths and creates no systemd enablement links.

```sh
airgap-console portable preview airgap-configuration.airgap airgap-recovery.key
airgap-console portable prepare airgap-configuration.airgap airgap-recovery.key recovered
```

`recovered/recovery.json` lists the file paths, backup-job IDs and schedules. Inspect the reviewed files and install them at the matching absolute paths on the clean server. Adjust callback hosts, endpoints and mount paths only where the replacement differs. Retain a protected copy of any existing configuration before making an explicit replacement. For example, on a fresh host with the `airgap` group already created, the site file installs as follows.

```sh
sudo install -D -o root -g airgap -m 0640 recovered/etc/airgap/site.json /etc/airgap/site.json
```

| File path in the recovery directory | Owner and mode on the server |
| --- | --- |
| `etc/airgap/site.json`, `etc/airgap-console/console.json` | `root:airgap`, `0640` |
| `var/lib/airgap-console/{sources,jobs,destinations,primary}.json` | `root:airgap`, `0640` |
| Generated files under `etc/systemd/system/` | `root:root`, `0644` |
| `recovery.json` | Keep with the review; it has no live configuration path |

Use the local installation's trusted package for service files. Reattach the original backup stores, store keys and service credentials out of band. Review the destination and endpoint identities before running any jobs. Reload systemd, start the console, scan sources again, test backup access and verify a recovery point against the attached repository. Enable the required schedules explicitly after those checks, using the source enablement in the preview as a reference. Remove the prepared directory when the review and installation are complete.

| If recovery stops | Check |
| --- | --- |
| The archive did not authenticate | Obtain the matching key and another intact copy of the archive. |
| Export reports unsupported settings or schedules | Check that both hosts run a compatible build. Preserve custom unit changes separately and use the console's managed schedule editor for calendars in the archive. |
| The output already exists | Choose another new directory, or review and remove the earlier recovery directory before retrying. |
