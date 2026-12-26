# Repository setup and approvals

Open Configuration in the Console to inspect a mounted setup workspace, verify a Backblaze B2 archive's prerequisites, or review operations waiting for a second administrator.

## Prepare an isolated repository

Mount dedicated backup storage independently from the operating system. Apply `nodev,nosuid,noexec` where the storage and workload support them. Keep administrative access to the storage and its immutable copy separate from the backup writer.

On a new host, create a non-login writer and private workspace. Replace `/mnt/new-backups` with the mounted destination. Use a filesystem different from that mount for the key directory.

```sh
sudo groupadd --system airgap-repo
sudo useradd --system --gid airgap-repo --no-create-home --shell /usr/sbin/nologin airgap-repo
sudo install -d -m 0700 -o airgap-repo -g airgap-repo /var/lib/airgap-repo
sudo install -d -m 0700 -o airgap-repo -g airgap-repo /mnt/new-backups/airgap-repository-setup
sudo -u airgap-repo airgap-engine repository-setup keygen /var/lib/airgap-repo/setup.key
```

Place a protected recovery copy of the key in independent storage. In Configuration, select the mount and choose Inspect storage. The Console lists the standard backup mount, supported network mounts, and ext4, XFS, Btrfs or ZFS mounts below `/mnt` or `/srv`. Review the dedicated writer identity, directory owner and mode, effective write access, reported mount flags, current capacity, and separate key location. Choose Prepare isolated repository to create and verify the empty encrypted repository beneath the workspace. This leaves the active repository, service identities and schedules in place. If repository approvals are enabled, an independent administrator must release the preparation. [Linux mount information](https://man7.org/linux/man-pages/man5/proc_pid_mountinfo.5.html)

The CLI can use an explicit workspace with the same checks. Run it as the dedicated writer. Use the review digest returned by inspection.

```sh
sudo -u airgap-repo airgap-engine repository-setup inspect /mnt/new-backups/airgap-repository-setup /var/lib/airgap-repo/setup.key
sudo -u airgap-repo airgap-engine repository-setup prepare /mnt/new-backups/airgap-repository-setup /var/lib/airgap-repo/setup.key REVIEW_DIGEST
sudo -u airgap-repo airgap-engine repository-setup verify /mnt/new-backups/airgap-repository-setup /var/lib/airgap-repo/setup.key
```

The preparation verifies the empty repository with its key and publishes it only at an unused path. It does not migrate the active store or grant existing workers access to the new repository. To migrate an existing working repository, use the separately verified primary destination switch in Storage. Follow [Setup](SETUP.md) for service and credential provisioning.

## Verify retained remote storage

Select a registered B2 archive in Repository setup and choose Inspect storage. The audit observes bucket Object Lock, the writer's restricted bucket and prefix, required read and write capabilities, and actual prefix listing access. It uploads and removes nothing. Reported compliance retention is the archive writer's policy for future copies. Check a verified, exact-version archive receipt and run a recovery check to confirm that a specific copy is usable and retained. [Backblaze Object Lock](https://www.backblaze.com/docs/cloud-storage-object-lock)

Filesystem permissions and repository encryption do not make local data immutable. Protect an independent copy with provider-enforced retention or a separately administered storage policy.

## Require a second administrator

Install `/etc/airgap-console/approvals.json` as `root:airgap` with mode `0640`. Choose the operations that need a second administrator and a review window between 5 and 120 minutes. An absent policy leaves existing behavior in effect.

```json
{
  "require": ["repository", "retention", "live-recovery"],
  "window_minutes": 30
}
```

| Policy | Console operations |
| --- | --- |
| `repository` | Isolated preparation, legacy store initialization, archive profile add and remove, primary switch, capacity changes, native storage enrollment and confirmed replacement, software update schedules and manual update checks. Connecting a system or destination with a typed login is refused in the browser: add it on the backup server |
| `retention` | VM and workstation roll-ups, manual store garbage collection, backup job definitions and enablement, archive and report schedules, inventory enrollment removal |
| `live-recovery` | VM deployment including OCI and KVM, native workload restore, replication plans and operations including retries, instant recovery changes, live guest readiness fixes, Home Assistant rollback, workstation restore, and Forge push-back |

Cleanroom execution, resume and containment always require a second administrator. Validation and dry runs can proceed without that approval.

Submit the operation normally. Under Configuration → Approvals, another signed-in administrator expands the request, checks its exact parameters and chooses Approve or Reject. The requester can withdraw it by rejecting it. A decision applies to the reviewed request and policy. Expired, changed and previously decided requests require a new submission. Approval releases a single execution attempt. Follow the action receipt for its outcome.

Audit records are stored in `/var/lib/airgap-console/approvals` with root-owned write access. Protect that directory separately if required for audit retention. Portable configuration excludes the policy, pending approvals and audit records. The policy applies to Console requests received through the trusted Console service and its OIDC provider. Administrators with direct host access retain the capabilities of their OS identities and systemd units. [OpenID Connect identity claims](https://openid.net/specs/openid-connect-core-1_0.html#ClaimStability)

| If a check stops | Check |
| --- | --- |
| The writer cannot open the workspace | Check that the selected mount is present, the dedicated writer can traverse it, and the workspace is owned by that writer with mode `0700`. |
| The separate-key check is unavailable | Verify mode `0600`, writer ownership and a different filesystem. Keep an intact recovery copy before trying another key. |
| The reviewed setup or approval changed | Inspect storage or resubmit the operation, then review its current parameters. |
| B2 writer scope is refused | Provision a key for the archive bucket and configured prefix. Give it list, read, write and object-retention permissions. Leave delete, governance bypass and bucket-retention changes with the storage administrator. |
