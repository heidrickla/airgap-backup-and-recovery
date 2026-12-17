# Cleanroom orchestration

Use Restore > Cleanroom orchestration to recover workloads in dependency order at a separately enrolled Proxmox or VMware site. Cleanroom uses authenticated native VM backups already held in the working repository and the recovery placement from a saved [replication plan](REPLICATION.md). The production site's recorded workload identity selects the eligible points. Provider operations target the enrolled recovery endpoint and copies stay off service networks.

## Prepare a plan

1. Enroll the origin and the recovery site and save a replica plan for each workload. The plan must still identify the origin as serving with no pending replica operation. Use distinct provider instances and the placement required in [Cross-site replication](REPLICATION.md). Install the current Linux Console helper at the enrolled Proxmox recovery node. The helper checks the exact archive before approval and verifies isolation before and after a drill boot.
2. In Restore, expand Cleanroom orchestration and select New plan. Give each recovery step a unique ID, choose its replica plan and exact native point, and enter a fresh recovery-site VMID or VMware VM name. Choose whether to keep the copy stopped or start it offline. Put prerequisites earlier in the plan and enter their IDs in each dependent step. A plan can contain up to 24 steps.
3. Save and validate the draft. Validation records the exact native point, origin lineage, and recovery identity and rejects duplicate slots. Verify dry run to read the full backup from the repository, check it against the import requirements, and confirm the recovery endpoint, placement and empty destinations. Allow time and private staging space on the Console and Proxmox recovery node. The check discards its staging data and leaves the recovery slots empty.
4. Request execution and enter the displayed confirmation. Execution must start within 30 minutes of the dry run completing, including the wait for approval. Run a fresh dry run when the evidence expires or predates the archive check. A different signed-in administrator opens Configuration > Approvals and reviews the revision and proof through Review cleanroom plan. Starting a new validation or dry run supersedes the previous proof and approval, even if the new check fails or is interrupted.

![Validated finance recovery drill with two prerequisites for billing and a request for separate approval](images/cleanroom.png)

Airgap imports a distinct copy into the pinned slot and checks its ownership, power state and isolation. For a stopped recovery, the provider verifies its disconnected link. For an offline start, Airgap verifies the running copy has no virtual NIC. Use the provider console for application startup and guest cleanliness checks. Service availability requires a separate acceptance test.

## Resume or contain

Open the saved plan and refresh its evidence. The review shows the checkpoint, exact point and placement, provider identity, step errors, timestamp, and related action IDs. Operations shows action logs. Configuration > Approvals retains the separate requester and approving administrator.

For an interrupted or blocked run, select Request resume. After the second approval, Airgap checks the prior copies and any directory evidence again, then continues from the saved checkpoint. Previously verified steps show Awaiting recheck until the current attempt observes them. Each import is preceded by a durable ownership record. If its response was lost, Airgap reuses only the copy that the provider can verify for that same slot and owner. A foreign or incompletely marked slot blocks the run. Inspect disputed slots directly at the recovery provider. A replacement slot requires a new plan and approval. Airgap retains all uncertain copies.

To stop the owned recovery copies, select Request containment. After the second approval, Airgap stops or verifies absence of copies in reverse plan order. Proxmox requests a graceful guest shutdown. On VMware, shut down a running copy from its console, then request containment to verify its stopped state. Airgap reports unresolved targets. Recheck them through a separately approved request. Containment retains the recovery disks and checks absent targets with a read-only lookup.

The Console stores checkpoints under `/var/lib/airgap-console/cleanrooms`. `airgap-console cleanroom list` and `airgap-console cleanroom show PLAN` read the same records with local filesystem permissions. The authenticated Console action path handles all plan changes and approvals.

## Require Active Directory evidence

Add an Active Directory evidence gate after the relevant recovery step. Use the exact signed plan ID, SHA-256, selected DNS domain and isolation ID from [Active Directory recovery](DIRECTORY-RECOVERY.md). The directory tool must be installed on the Console host and the operator's signed plan and review records published there. Validation and dry run authenticate the selected directory plan. During execution or resume, Airgap also calls the directory scope verifier and requires current signed replication evidence covering the selected domain in the isolated recovery network. A failed verification blocks later steps.

The Active Directory workflow prepares and runs its Windows recovery separately on the designated hosts. A cleanroom VM boot has no directory connectivity and produces only provider evidence. The evidence gate records what the signed directory review established for the named domain. Operations requiring a live forest rehearsal or service activation need their own environment and acceptance checks.

## Proxmox VE exercise

On 2026-12-15, two separately enrolled Proxmox VE 9.3.1 nodes exercised the HTTPS Console action path with signed OpenID Connect sessions, independent approval and host-pinned SSH. A native capture of a synthetic Linux VM with two disks supplied the encrypted recovery point. Both nodes ran on a private QEMU link. The origin's SSH listener was stopped after dry-run verification. Its VM configuration and data disk hash matched after recovery.

| Check | Provider and Console readback |
|---|---|
| Dry run | Refused an occupied destination. After that VM was removed, verified the exact point and both empty slots without creating copies. |
| Independent approval | Refused approval from a second session of the requester. A different administrator approved the same request. |
| Ordered execution | Booted the first copy with no network adapter. The guest agent read the expected data and saw only loopback. A foreign VM in the second slot blocked the next step and kept its identity and configuration. |
| Resume | After a Console restart and fresh independent approval, kept the first copy's provider UID, QEMU process and guest boot ID. Staged the second copy with its link disconnected, automatic startup disabled and the expected data on disk. |
| Interrupted import | The action worker was killed after Proxmox recorded ownership and before Airgap saved the import receipt. An approved resume honored the provider's operation lock. A fresh approval after the lock cleared recovered the exact stopped VM with the same UID and configuration. |
| Containment | A separate approval stopped the running copy. Both copies, their identities and their data were retained. The Console recorded the completed containment of both slots. |

The exercise covers Proxmox QEMU guest recovery and provider isolation checks. VMware recovery, Active Directory, and application availability have separate acceptance procedures.
