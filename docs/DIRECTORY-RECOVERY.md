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
| `id`, `issued_at`, `expires_at` | Unique plan identifier and UTC Unix seconds. The window starts at issue and can last up to 24 hours. Sign a new plan after expiration. |
| `forest` | DNS name, root directory GUID, complete report less than 24 hours old at validation, tombstone lifetime in days, domains and source controller identities. Domain entries keyed by DNS name carry `directory_guid`, `parent` and `controllers`. |
| `scope` | A scope from the table and its exact selection. |
| `isolation` | Reviewed switch or port group ID, review time less than 24 hours old at validation, private IPv4 `network` and `prefix`, and exact expected controller DNS names and peer IPv4 addresses. Disable uplinks and routing outside the recovery network before signing. |
| `targets` | Ordered recovery destinations with `id`, domain, new computer name, SMBIOS UUID, physical or virtual type, MAC, IPv4 and prerequisite destination IDs. Supply the exact pristine destination disk `empty_disks` IDs for WinRE. |
| `method` | `replica` with source DNS name and controller GUID, or `seed` with the chosen verified point. A selected recovered seed uses its earlier target ID in `dependencies` and a null `source_guid`; its authenticated receipt and original controller GUID are required. |

```sh
openssl pkeyutl -sign -rawin -inkey operator.pem -in plan.json -out plan.sig.bin
xxd -p -c 64 plan.sig.bin > plan.sig
airgap-directory preview plan.json plan.sig /etc/airgap-directory/operator.pub
airgap-directory stage plan.json plan.sig /etc/airgap-directory/operator.pub target-dc /absolute/path/to/recovery-bundle
```

For a staged VM image, `ARTIFACT` is the existing image. For a bare-metal point, it is the root of the local Windows Server Backup volume. For an Airgap native or archive point, select a new artifact path. The program compares signed digests and sizes before acknowledging the stage.

## Recover the first controller

Use the Windows binary locally on the designated destination. Keep a separate copy of the signed plan, trusted public key, executable and receipts. After promotion, a domain account can have a different profile directory from the original local administrator.

1. Prepare WinRE with Windows Server Backup, PowerShell, CIM and the Storage module. Check that `wbadmin get disks`, `Get-Disk` and `Get-Partition` work. If the network cmdlets are unavailable, disconnect all network adapters. The helper must see only loopback interfaces in that case.
2. Attach the Windows Server Backup disk as a read-only GPT disk. Map the exact drive letter in the signed plan. Disconnect every other data disk. The target disks must be writable, online and RAW. Check their unique IDs against `empty_disks`. A USB source can hold the backup. Select internal disks for the destination.
3. Run the bare-metal command below. Airgap checks the media GUID against the Windows disk list, checks the entire file inventory before and after hashing, and reports SHA-256 progress. It checks the destination again before starting Windows recovery. A changed file, an extra disk or a writable backup disk stops the recovery.
4. Review the Windows prompt before allowing disk recreation. The command restores all volumes and explicitly excludes the backup media by its GPT disk GUID. Recreating disks destroys their existing layout. A `bare-metal-applied` receipt establishes that the native restore completed. Keep physical and virtual production networks disconnected.
5. Shut down, remove the boot and backup media and start the destination on the reviewed isolated network. Check time, addresses, DNS, directory identity and the expected data from the selected point before proceeding.

For a clean replica, first install the Active Directory PowerShell management module on the new Windows Server. Use the promotion command below after the recovery source is healthy. If the source is a restored first controller, append the signed preliminary review with its `seed-ready` receipt.

```powershell
airgap-directory.exe windows bare-metal plan.json plan.sig target-dc target-dc "$env:USERPROFILE\bare-metal.json"
airgap-directory.exe windows promote plan.json plan.sig target-dc target-dc "$env:USERPROFILE\promotion.json"
```

Promotion checks the local target and queries the selected source through the approved DNS address. Windows prompts for authorized directory credentials and the new controller's DSRM password. The adapter passes them directly to the AD DS command and leaves reboot to the operator. On failure after a matched operation, it closes the selected recovery adapter and checks whether any other adapters remain active. `containment-required` means the operator must immediately check the destination's isolation. [Install-ADDSDomainController](https://learn.microsoft.com/en-us/powershell/module/addsdeployment/install-addsdomaincontroller) [Windows BMR](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/wbadmin-start-sysrecovery)

## Validate the recovered directory

Follow [Microsoft's initial forest recovery procedure](https://learn.microsoft.com/en-us/windows-server/identity/ad-ds/manage/ad-forest-recovery-perform-initial-recovery) for the first writable controller. Keep the original controllers offline. The operator remains responsible for recovery-specific steps such as role checks, authoritative SYSVOL initialization, cleanup of failed controllers and security review. Never perform these steps against a healthy production domain as a test.

Check the recovered server's share list and the current DFS Replication state. A restored controller can publish both shares while it is still waiting for an old partner. Run this read-only check locally.

```powershell
Get-SmbShare -Name SYSVOL,NETLOGON
Get-CimInstance -Namespace root/MicrosoftDFS -ClassName DfsrReplicatedFolderInfo -Filter "ReplicatedFolderName = 'SYSVOL Share'" | Select-Object ReplicatedFolderName,State
Get-WinEvent -FilterHashtable @{LogName='DFS Replication'; Id=4602,4604} -MaxEvents 5 | Select-Object TimeCreated,Id
```

Require one SYSVOL record in state 4 (Normal). Recovered targets also need event 4602 or 4604 after the plan was issued. A new first controller awaiting a partner needs the [authoritative SYSVOL procedure](https://learn.microsoft.com/en-us/windows-server/identity/ad-ds/manage/forest-recovery-guide/ad-forest-recovery-authoritative-recovery-sysvol). Use it only on the designated first controller. See [Microsoft's DFSR state checks](https://learn.microsoft.com/troubleshoot/windows-server/networking/troubleshoot-missing-sysvol-and-netlogon-shares).

Recheck the discovery report, directory objects, DNS records and replication partners after [retiring old controller metadata](https://learn.microsoft.com/en-us/windows-server/identity/ad-ds/deploy/ad-ds-metadata-cleanup). A successful cleanup command alone cannot establish that the old identity is gone. Complete the independent scan with current definitions. Review the result and investigate any detection before signing.

## Review the receipts

Wait for the destination to reboot, publish DNS records and share SYSVOL and NETLOGON. Compare UTC times on the recovery machines and the signing system before collecting evidence. A future observation fails verification. Receipts, checks and the last successful replication must be less than an hour old when reviewed.

Run the first command on the isolated writable source for each replica. Use the new replica's target ID in both commands. The source check only reads the local directory. Confirm it succeeds before running the second command on the replacement. Each output path must be new.

```powershell
airgap-directory.exe windows source plan.json plan.sig target-dc target-dc "$env:USERPROFILE\source.json"
airgap-directory.exe windows verify plan.json plan.sig target-dc target-dc "$env:USERPROFILE\replication.json"
```

For a seed or a target with prerequisites, append `review.json review.sig` to the destination command. That preliminary review must already contain the seed checks and any prerequisite receipts. A first controller can reach `seed-ready` after the operator's checks and working DNS, SYSVOL and NETLOGON. A failed destination check can isolate its adapter. Keep console access available.

Prepare the final `review.json` with `schema` 1, `plan_sha256`, `reviewed_at` in UTC Unix seconds, a `receipts` array of final destination observations, a `source_checks` array with one complete source result per replica, and `seed_checks` for restored first controllers. A promotion receipt requesting a reboot cannot establish replication. Each seed check names its target and recent review time and records the selected-point restore, independent cleanliness scan, SYSVOL initialization, metadata cleanup and cross-domain review where applicable. Sign the exact review bytes as for the plan.

For a recovered domain, include a seed check with the first controller's target ID, UTC review time and the results of the operator checks. Use `selected_point_restored`, `clean_scan_passed`, `sysvol_recovery_checked` and `metadata_cleanup_checked`. Set `cross_domain_review` to the actual result. Multi-domain plans require it. An original controller that has been explicitly retired after metadata cleanup belongs in that seed check's optional `retired_controllers` list. Each entry has a `controller` (original fully qualified DNS name) and `controller_guid` (original computer object GUID). Use only entries from that domain's signed inventory. Never list an active source, selected destination or recovery peer. An empty list preserves the original controller set.

Sign the initial checks before verifying the restored seed. Collect its receipt and sign an updated review before promoting a dependent replica. After promotion, reboot the destination and recheck replication on both machines. In the final review include both destination receipts and a source check for every new replica. Use a fresh inventory from the recovered domain to confirm all retained, retired and newly promoted identities. Sign the review after the latest observation.

For a single replacement controller with no seed, copy the two JSON files to the signing system and prepare the review as follows.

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

Publish the signed plan and review files in `/var/lib/airgap-directory-recovery/plans/PLAN_ID` under their standard filenames. Give the console service account read access. Open Overview > Engine > Recovery options. Under Active Directory recovery, enter the signed plan ID and select Review plan. Check the selected destinations and verified domains. The console keeps Windows operations in the isolated destination's local workflow.

![Active Directory plan review showing the restored first controller, the new replica and verified replication](images/directory-review.png)

## Rehearsal scope

Two Windows Server 2025 exercises used a single, isolated test domain.

- For a single-controller repair, Airgap promoted a clean VM from a healthy writable controller. A signed review established replication in both directions.
- For a domain recovery, both original controllers stayed off. The helper verified 22 files totaling 16,335,859,166 bytes on read-only media. Windows restored all three volumes including the EFI system partition to a blank UEFI VM. The restored controller booted with its original directory identity and both original test objects. The full Defender scan reported zero detections. Authoritative SYSVOL initialization produced event 4602 and state 4. The operator removed the failed peer's metadata and checked the actual directory and DNS results. A clean replacement then joined from the recovered controller.

The final observations on both controllers showed successful inbound replication of the domain, configuration, schema, DomainDnsZones and ForestDnsZones partitions. A new organizational unit created on each machine appeared with its original object GUID on the other. The Ubuntu console rejected the new inventory without the signed retirement and accepted it with the exact retired name and GUID. Both lab VMs remained unmapped, so backup compliance stayed unknown.

These exercises used virtual targets. Physical hardware, multi-domain recovery, recovery of a production forest and return to a production network remain unverified. A successful scan alone does not establish that an incident has been eradicated.
