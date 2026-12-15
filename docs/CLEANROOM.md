# Cleanroom orchestration

Use Restore > Cleanroom orchestration to recover workloads in dependency order at a separately enrolled Proxmox or VMware site. Cleanroom uses authenticated native VM backups already held in the working repository and the recovery placement from a saved [replication plan](REPLICATION.md). The production site's recorded workload identity selects the eligible points. Provider operations target the enrolled recovery endpoint and copies stay off service networks.

## Prepare a plan

1. Enroll the origin and the recovery site and save a replica plan for each workload. The plan must still identify the origin as serving with no pending replica operation. Use distinct provider instances and the placement required in [Cross-site replication](REPLICATION.md). Install the current Linux Console helper at the enrolled Proxmox recovery node, including the read-only isolation check for a running drill.
2. In Restore, expand Cleanroom orchestration and select New plan. Give each recovery step a unique ID, choose its replica plan and exact native point, and enter a fresh recovery-site VMID or VMware VM name. Choose whether to keep the copy stopped or start it offline. Put prerequisites earlier in the plan and enter their IDs in each dependent step. A plan can contain up to 24 steps.
3. Save and validate the draft. Validation records the exact native point, origin lineage, and recovery identity and rejects duplicate slots. Verify dry run to read the full backup back from the repository, check the recovery endpoint and placement, and confirm each destination is empty. Allow time for full verification. The dry run changes only the plan's local evidence.
4. Request execution within 30 minutes of the dry run completing. Enter the displayed confirmation. A different signed-in administrator opens Configuration > Approvals and reviews the revision and proof through Review cleanroom plan. Edits and subsequent validation or dry runs supersede pending requests for an older revision.

Airgap imports a distinct copy into the pinned slot and checks its ownership, power state and isolation. For a stopped recovery, the provider verifies its disconnected link. For an offline start, Airgap verifies the running copy has no virtual NIC. Use the provider console for application startup and guest cleanliness checks. Service availability requires a separate acceptance test.

## Resume or contain

Open the saved plan and refresh its evidence. The review shows the checkpoint, exact point and placement, provider identity, step errors, timestamp, and related action IDs. Operations shows action logs. Configuration > Approvals retains the separate requester and approving administrator.

For an interrupted or blocked run, select Request resume. After the second approval, Airgap checks the prior copies and any directory evidence again, then continues from the saved checkpoint. Each import is preceded by a durable ownership record. If its response was lost, Airgap reuses only the copy that the provider can verify for that same slot and owner. A foreign or incompletely marked slot blocks the run. Inspect disputed slots directly at the recovery provider. A replacement slot requires a new plan and approval. Airgap retains all uncertain copies.

To stop the owned recovery copies, select Request containment. After the second approval, Airgap stops or verifies absence of copies in reverse plan order. Proxmox requests a graceful guest shutdown. On VMware, shut down a running copy from its console, then request containment to verify its stopped state. Airgap reports unresolved targets. Recheck them through a separately approved request. Containment retains the recovery disks and checks absent targets with a read-only lookup.

The Console stores checkpoints under `/var/lib/airgap-console/cleanrooms`. `airgap-console cleanroom list` and `airgap-console cleanroom show PLAN` read the same records with local filesystem permissions. The authenticated Console action path handles all plan changes and approvals.

## Require Active Directory evidence

Add an Active Directory evidence gate after the relevant recovery step. Use the exact signed plan ID, SHA-256, selected DNS domain and isolation ID from [Active Directory recovery](DIRECTORY-RECOVERY.md). The directory tool must be installed on the Console host and the operator's signed plan and review records published there. Validation and dry run authenticate the selected directory plan. During execution or resume, Airgap also calls the directory scope verifier and requires current signed replication evidence covering the selected domain in the isolated recovery network. A failed verification blocks later steps.

The Active Directory workflow prepares and runs its Windows recovery separately on the designated hosts. A cleanroom VM boot has no directory connectivity and produces only provider evidence. The evidence gate records what the signed directory review established for the named domain. Operations requiring a live forest rehearsal or service activation need their own environment and acceptance checks.
