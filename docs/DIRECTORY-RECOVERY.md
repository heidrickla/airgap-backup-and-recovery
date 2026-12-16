# Active Directory recovery

Use a signed plan to select a Windows Server destination in an isolated network. When a known writable DC is healthy, `airgap-directory` can promote a clean server from that DC. When a domain has lost its writable DCs, recover the first controller from an eligible point, finish Microsoft's forest recovery checks, and promote additional clean servers from the recovered seed. A seed can be an isolated VM even when the final replacement is physical. [Microsoft forest recovery guide](https://learn.microsoft.com/en-us/windows-server/identity/ad-ds/manage/forest-recovery-guide/ad-forest-recovery-guide) [Redeploy remaining DCs](https://learn.microsoft.com/en-us/windows-server/identity/ad-ds/manage/forest-recovery-guide/ad-forest-recovery-restore-additional-dcs)

## Install the recovery helper

The Debian and Arch packages install `/usr/bin/airgap-directory` for preview, staging and verification. The Windows runner embeds the PowerShell adapter at build time. Build it on a trusted Windows host with Rust and the Microsoft C++ build tools, then take the executable and its independently recorded SHA-256 digest into isolation.

```powershell
cd tools/airgap-directory
cargo build --release --locked
Get-FileHash .\target\release\airgap-directory.exe -Algorithm SHA256
```

Check the digest again at the destination. Run `airgap-directory.exe --version` and provision the operator's public key as described below before transferring the signed plan. A replacement controller still needs the supported Windows roles and recovery tools for the selected method.

## Select a scope and point

| Scope `kind` | Selection |
| --- | --- |
| `controller` | One clean promotion in the named `domain` from an existing writable DC. |
| `domain` | Recovery of the named `domain`, with its chosen first controller when needed. |
| `partial-forest` | An explicit proper subset of multiple forest `domains`. Include an authenticated parent dependency when a selected parent is also being restored. |
| `forest` | All discovered domains, with one recovered seed per domain in parent-first order. |

Use a complete forest discovery report. Carry its root DNS name and directory GUID, observation time, and per-domain directory GUID and parent DNS name into the plan. Record each source controller's computer-object GUID, `read_only` value and creation time. Keep the age of a selected backup within the recovered forest's tombstone lifetime. Choose known-good points before the incident or corruption. Complete Microsoft's single-domain global catalog and lingering object review when unrelated domains are retained. [Recover a single domain](https://learn.microsoft.com/en-us/windows-server/identity/ad-ds/manage/forest-recovery-guide/ad-forest-recovery-recover-single-domain-multidomain-forest)

| Point format | Recovery route |
| --- | --- |
| `bare-metal` | Windows Server Backup full-server point. Identify the exact catalog version, backup machine, read-only source volume, and sizes and SHA-256 digests of its `WindowsImageBackup` files. Boot the designated blank destination in WinRE and use the native full-server recovery command. |
| `airgap-native` | Identify the exact native snapshot and workload lineage identity. `stage` verifies and exports it through the Airgap engine. Restore it with its native provider into the dedicated isolated destination. |
| `airgap-archive` | Identify the exact completed Airgap stage, snapshot and member index. `stage` verifies the snapshot through the engine and exports the selected member. |
| `vm-image` | Identify the selected VM image or full export and verify its size and SHA-256. Use the existing provider or Airgap VM restore operation to land it in the isolated destination. |

Windows Server Backup BMR supports restoring the full OS to different hardware. Observe Microsoft's disk count and size requirements and complete authoritative SYSVOL recovery afterward. A hypervisor point keeps its native restore format. Use a restored temporary VM to seed a clean physical replica when the only supported point is an image of a VM. A DC with a staging or boot receipt still needs the directory, SYSVOL and domain validation steps. [Full server recovery](https://learn.microsoft.com/en-us/windows-server/identity/ad-ds/manage/forest-recovery-guide/ad-forest-recovery-perform-full-server-recovery) [Authoritative SYSVOL recovery](https://learn.microsoft.com/en-us/windows-server/identity/ad-ds/manage/forest-recovery-guide/ad-forest-recovery-authoritative-recovery-sysvol)

## Authorize and operate

Plans are schema `1` JSON, signed over their exact bytes with an operator-owned Ed25519 key. Provision its raw 32-byte public key as 64 lowercase hex characters. Keep the signing key on the operator's signing system. Install the public key at `/etc/airgap-directory/operator.pub` for Recovery Console and under `%ProgramData%\Airgap\DirectoryRecovery\operator.pub` on a Windows runner. The Windows trust directory and its parent use ACLs with write access confined to Administrators and SYSTEM. Prepare those directories and key on the approved WinRE media when running offline recovery.

| Plan value | What to enter |
| --- | --- |
| `id`, `issued_at`, `expires_at` | Unique plan identifier and UTC Unix seconds for its approval window. Sign a new plan after expiration. |
| `forest` | DNS name, root directory GUID, complete and current report, tombstone lifetime in days, domains and source controller identities. Domain entries keyed by DNS name carry `directory_guid`, `parent` and `controllers`. |
| `scope` | A scope from the table and its exact selection. |
| `isolation` | Reviewed switch or port group ID, observation time, private IPv4 `network` and `prefix`, and exact expected controller DNS names and peer IPv4 addresses. Disable uplinks and routing outside the recovery network before signing. |
| `targets` | Ordered recovery destinations with `id`, domain, new computer name, SMBIOS UUID, physical or virtual type, MAC, IPv4 and prerequisite destination IDs. Supply the exact pristine destination disk `empty_disks` IDs for WinRE. |
| `method` | `replica` with source DNS name and controller GUID, or `seed` with the chosen verified point. A selected recovered seed uses its earlier target ID in `dependencies` and a null `source_guid`; its authenticated receipt and original controller GUID are required. |

```sh
openssl pkeyutl -sign -rawin -inkey operator.pem -in plan.json -out plan.sig.bin
xxd -p -c 64 plan.sig.bin > plan.sig
airgap-directory preview plan.json plan.sig /etc/airgap-directory/operator.pub
airgap-directory stage plan.json plan.sig /etc/airgap-directory/operator.pub target-dc /absolute/path/to/recovery-bundle
```

For a staged VM image, `ARTIFACT` is the existing image. For a bare-metal point, it is the root of the local Windows Server Backup volume. For an Airgap native or archive point, select a new artifact path. The program compares signed digests and sizes before acknowledging the stage.

Use the Windows binary locally on the designated destination. For clean promotion, prepare the Active Directory PowerShell management module on the clean Windows image. For BMR, use recovery media with the Windows Server Backup command and PowerShell, CIM and networking cmdlets. Mount the backup disk read-only and confirm the signed disk identities are still pristine. Native BMR prompts for its own confirmation. The workflow keeps the destination isolated after restoration.

```powershell
airgap-directory.exe windows bare-metal plan.json plan.sig target-dc target-dc "$env:USERPROFILE\bare-metal.json"
airgap-directory.exe windows promote plan.json plan.sig target-dc target-dc "$env:USERPROFILE\promotion.json"
```

Promotion checks the local target and queries the selected source through the approved DNS address. Windows prompts for authorized directory credentials and the new controller's DSRM password. The adapter passes them directly to the AD DS command and leaves reboot to the operator. On failure after a matched operation, it closes the selected recovery adapter and checks whether any other adapters remain active. `containment-required` means the operator must immediately check the destination's isolation. [Install-ADDSDomainController](https://learn.microsoft.com/en-us/powershell/module/addsdeployment/install-addsdomaincontroller) [Windows BMR](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/wbadmin-start-sysrecovery)

## Review the receipts

Wait for the destination to reboot, publish DNS records and share SYSVOL and NETLOGON. Compare UTC times on the recovery machines and the signing system before collecting evidence. A future observation fails verification. Receipts, checks and the last successful replication must be less than an hour old when reviewed.

Run the first command on the isolated writable source for each replica. Use the new replica's target ID in both commands. The source check only reads the local directory. Confirm it succeeds before running the second command on the replacement. Each output path must be new.

```powershell
airgap-directory.exe windows source plan.json plan.sig target-dc target-dc "$env:USERPROFILE\source.json"
airgap-directory.exe windows verify plan.json plan.sig target-dc target-dc "$env:USERPROFILE\replication.json"
```

For a seed or a target with prerequisites, append `review.json review.sig` to the destination command. That preliminary review must already contain the seed checks and any prerequisite receipts. A first controller can reach `seed-ready` after the operator's checks and working DNS, SYSVOL and NETLOGON. A failed destination check can isolate its adapter. Keep console access available.

Prepare the final `review.json` with `schema` 1, `plan_sha256`, `reviewed_at` in UTC Unix seconds, a `receipts` array of final destination observations, a `source_checks` array with one complete source result per replica, and `seed_checks` for restored first controllers. A promotion receipt requesting a reboot cannot establish replication. Each seed check names its target and recent review time and records the selected-point restore, independent cleanliness scan, SYSVOL initialization, metadata cleanup and cross-domain review where applicable. Sign the exact review bytes as for the plan.

For example, prepare a review for a single replacement controller with no seed after copying the two JSON files to the signing system.

```sh
jq -n --slurpfile r replication.json --slurpfile s source.json --argjson t "$(date +%s)" \
  '{schema:1,plan_sha256:$r[0].plan_sha256,reviewed_at:$t,receipts:$r,source_checks:$s,seed_checks:[]}' > review.json
openssl pkeyutl -sign -rawin -inkey operator.pem -in review.json -out review.sig.bin
xxd -p -c 64 review.sig.bin > review.sig
```

The final check matches controller identities and both directions of domain, configuration, schema and shared DNS partition replication. A source with no direct inbound link to the selected replica cannot confirm that pair. Check the [replication topology](https://learn.microsoft.com/en-us/windows-server/identity/ad-ds/manage/forest-recovery-guide/ad-forest-recovery-verify-replication), wait for convergence and collect new observations. Airgap uses [local replication neighbors](https://learn.microsoft.com/dotnet/api/System.DirectoryServices.ActiveDirectory.DomainController.GetAllReplicationNeighbors) so DNS application partitions are included. Cross-domain identity checks need a local global catalog. A multi-domain result also requires configuration-partition links connecting the selected domains. Production cutover requires its own validation.

```sh
airgap-directory verify-scope plan.json plan.sig /etc/airgap-directory/operator.pub review.json review.sig
```

Publish the signed plan and review files in `/var/lib/airgap-directory-recovery/plans/PLAN_ID` under their standard filenames. Give the console service account read access. In Recovery options, enter the signed plan ID to see its selected destinations and verified domains. The console keeps Windows operations in the isolated destination's local workflow.

## Rehearsal scope

In an isolated Windows Server 2025 forest, Airgap promoted a fresh VM, checked the rebooted controller and its writable source, and verified five partitions on each. An organizational unit created on each controller appeared under the same object GUID on the other. The Linux Console matched the signed review to the updated two-controller inventory. It reported the selected scope and left backup coverage unknown for both unmapped machines. This exercise covered a single controller. A physical WinRE restore, restoration of the first controller from backup, multi-domain replication and production cutover need separate rehearsals.
