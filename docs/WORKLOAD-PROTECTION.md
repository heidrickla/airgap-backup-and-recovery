# Workload protection

Open [Inventory](INVENTORY.md#check-which-systems-are-backed-up) for the list of systems, methods and latest points. Expand Protection objectives to check each workload’s policy. Filter by status or source, or select Domain controllers. The report shows the most recent qualifying point in the working repository, assigned jobs, and whether the workload meets its recovery age and history objectives. Select a point to open Restore. Select a job to review its settings.

| State | Meaning |
|---|---|
| Within objective | Airgap found a committed point whose capture time falls inside the age objective. |
| Overdue | The newest qualifying point exceeds the age objective. |
| Missing point | The working repository and its index were available and contained no qualifying point for this identity. |
| Evidence unavailable | The inventory or index needs a refresh, the workload has no supported point identity, or its current point depends on external recovery evidence. |
| Identity absent | Inventory did not report an explicitly mapped domain controller identity. |

VMware points carry the vCenter instance identifier, VM managed object reference, and BIOS UUID obtained at capture. Native points carry their provider lineage. A VM rename leaves the point linked to its identity. Historical VMware points and name-only exports stay available in Restore. A point omitted from the current repository, marked damaged or unreadable, or failed by an isolated boot check does not qualify. A committed point can qualify before an isolated boot check runs. A boot check tests its selected snapshot.

Protection objectives measure qualifying points in the working repository. The system list also shows evidence from workstation reports, storage snapshots, VM exports and linked service jobs. Storage reports archive copies, remote primary commits and their verification.

A confirmed image export requires a matching successful job receipt for the current guest and a complete image in a fresh archive listing. A matching folder name alone cannot establish which guest it belongs to. When another batch replaces the saved receipt, an older archive may remain visible in Recovery points with an unconfirmed identity in Inventory. A stale workstation report keeps its last known capture date visible. Refresh the source to confirm its current state.

The Offsite vCenter backup protects the vCenter appliance with VAMI archives. The Home Assistant configuration job stores configuration history in Git. Use Recovery points to find these records under their own backup types. VMware guest protection uses exact workload assignments and recovery point identities.

An administrator can link a service recovery record to its VMware guest from Inventory. Verify the service runs on the selected guest and review the link before saving. The link records the guest identity and leaves backup schedules and VM image membership unchanged. A guest rename keeps its link. If a guest is replaced or the linked identity is no longer visible, explicitly relink or remove the old link. Service recovery evidence shows its archive or configuration version separately from guest image coverage. For Home Assistant, the last successful sync can be newer than the latest configuration change.

For [Kubernetes and OpenShift projections](KUBERNETES.md), missing and overdue refer to configuration bundles with CSI snapshot references. Inventory and Reports preserve the original capture time. Reports count the retained bundles. A current bundle leaves full workload coverage and volume retention unknown because the CSI provider holds the persistent volume data. Check availability and retention with that provider.

## Set a job's objectives

Open a saved managed or engine job and choose Edit coverage policy. Audit is the default. Set a maximum point age in hours and an optional minimum history in days. The default age is 24 hours. Minimum history measures the age of the oldest qualifying point still available. It leaves the job’s retention policy in place. When multiple jobs cover one workload, Inventory shows the strictest age and history among its managed or engine jobs.

Choose Automatic to authorize additional backups through this enabled job. Its pinned systems, current rule matches and exclusions define the scope. Use Automatic membership to preview the rules and see what new VMware workloads can join. After editing the job’s members, rules or capture options, review the new scope and enable Automatic again. For automatic VMware runs, first run a regular engine backup or refresh the engine catalog on the updated engine so it can publish identity-bound evidence.

The catch-up timer checks existing job results first. When the job is idle and outside its prior backup window, it can start matching eligible VMware or native workloads with missing or overdue points. It waits at least one hour between starts of the same job. A result awaiting confirmation stays held. If two automatic jobs could select the same workload, use Audit on one of them or narrow their scope. A short history and an unavailable assessment are visible for review. Return to Audit to stop coverage-triggered runs or pause the job to stop its future scheduled and coverage-triggered starts. A run already started can finish.

An export that uses a registered producer file qualifies for a corrective run when its original capture time falls within the job's age objective. Airgap checks the registration again when it opens the file. The producer publishes new bundles on its own schedule.

## Discover an Active Directory forest

Configure each forest under `console.ad_forests` in the site's JSON file. Pin the DNS name of the forest root and its AD domain object GUID. List the Inventory source IDs authorized to match VMware workloads. Set the maximum point age, required recovery history and maximum discovery age for that forest. Audit and alerts are the default.

```json
{
  "console": {
    "ad_forests": [
      {
        "id": "example-forest",
        "dns_name": "corp.example.test",
        "directory_guid": "aaaaaaaa-0000-4000-8000-aaaaaaaaaaaa",
        "sources": ["20261117T011000-000001"],
        "max_age_hours": 24,
        "retention_days": 14,
        "discovery_age_minutes": 90,
        "automatic": false
      }
    ]
  }
}
```

Run [the forest collector](../tools/airgap-forest-inventory.ps1) on a Windows host with the ActiveDirectory PowerShell module. Its account needs directory read access to every domain and Kerberos CIM access to controllers whose VMware identity should be mapped. Schedule the collector and administrator import more often than the configured discovery age. Keep the JSON in the administrator's trusted transfer path.

Run the collector under an account that can read each domain from the collection host. In the lab, a remote sign-in could read the root but could not query the child domain. The report correctly showed `complete` as `false`. After changing to a local scheduled collection with the required access, check `complete`, the domain list and all controller counts before importing the report.

```powershell
.\airgap-forest-inventory.ps1 -ForestDns corp.example.test -OutputPath C:\Airgap\example-forest.json
```

```sh
sudo airgap-console import-forest example-forest < example-forest.json
```

The collector queries every domain and includes writable and read-only controllers. Its report carries domain topology, controller object GUIDs, and discovery completeness. Kerberos CIM checks the guest's AD domain and controller role before comparing VMware firmware identifiers. A verified BIOS UUID has to match one VM in the authorized inventory. Import pins that controller's AD GUID to the source, vCenter instance, managed object reference, and BIOS UUID. Duplicate BIOS UUIDs, a changed pin, a failed CIM check, and missing discovery remain visible for investigation. A controller can be visible even when VMware mapping is unavailable. A new import can fill a missing pin when verified inventory becomes available.

In Inventory, expand Protection objectives and open the forest under Active Directory forests. Backup compliance requires fresh complete directory discovery with domain GUIDs, at least one writable controller per domain, every controller's exact mapping and qualifying point within the age objective, and enough retained history for every controller. Points taken before the AD computer and NTDS Settings objects existed do not count. Coverage gaps and discovery problems use the normal alert feed and alert mail.

![A forest with one controller below its history objective and one unmapped read-only controller](images/forest-coverage.png)

To authorize additional protection runs, set the forest's `automatic` to `true` and set `job` to one saved, enabled engine or managed job ID. Enable Automatic in that job and use its pinned systems or membership rules to define the allowed workloads and exclusions. A newly discovered controller can qualify on the next review when the rule already covers its exact VM identity. Airgap checks that the controller is powered on, tests its backup access, and dispatches only that workload through the selected job. The forest report shows enrollment for each controller and gives a reason when the configured job is inactive, its membership is unknown, the controller is outside the job, or the route or repository evidence is unavailable. The next protection run still checks power, access and backup results. Set the forest's `automatic` to `false` to return it to audit and alerts.

To display a signed AD recovery review alongside machine backup coverage, optionally set `recovery_plan` to the ID of an existing [directory recovery plan](DIRECTORY-RECOVERY.md). The check matches the signed plan to the current discovery by forest root, domain GUID and parent, and controller GUID, DNS name and creation time. Full forest evidence requires verified receipts for every discovered domain. A reviewed controller, domain or partial scope appears with its own scope and check time. Renew discovery and review receipts after the evidence expires. Microsoft describes checking `repadmin` and controller health during recovery. [Microsoft forest recovery replication verification](https://learn.microsoft.com/en-us/windows-server/identity/ad-ds/manage/forest-recovery-guide/ad-forest-recovery-verify-replication). [Microsoft forest enumeration](https://learn.microsoft.com/en-us/powershell/module/activedirectory/get-adforest), [Microsoft Kerberos CIM sessions](https://learn.microsoft.com/en-us/powershell/module/cimcmdlets/new-cimsession?view=powershell-5.1), [VMware BIOS UUID](https://knowledge.broadcom.com/external/article/380672/how-to-locate-the-uuid-of-a-virtual-mach.html).

A rehearsal may leave the original inventory unchanged. When discovery includes promoted replicas, the report must contain every verified replica and every original controller except those explicitly retired in the signed [first-controller review](DIRECTORY-RECOVERY.md#review-the-receipts). A retirement names the original controller and computer GUID in that domain. The inventory must be at least as recent as the operator's cleanup check. Airgap also checks the domain, name, writable role, computer GUID and creation window of each new replica. A missing or renamed controller, an unexpected addition or a changed identity leaves the review unverified. Recovered scope and routine backup coverage appear separately. For example, after selecting two of three domains in the [recovery exercise](DIRECTORY-RECOVERY.md#rehearsal-scope), the Ubuntu console showed “Selected scope verified” for those two. The third domain still had to match the signed inventory.

## Declare a controller manually

An administrator can declare known controllers by copying their source ID, provider instance, object ID, and machine identity from Inventory. Set this optional list in the site's JSON file under `console.workload_protection.domain_controllers`:

```json
{
  "console": {
    "workload_protection": {
      "domain_controllers": [
        {
          "name": "dc01.example.test",
          "lineage": {
            "platform": "vcenter",
            "source": "20261117T011000-000001",
            "instance": "aaaaaaaa-0000-4000-8000-aaaaaaaaaaaa",
            "object": "vm-17",
            "identity": "bbbbbbbb-0000-4000-8000-bbbbbbbbbbbb"
          }
        }
      ]
    }
  }
}
```

The name labels an absent mapping. Available controllers match on identity. To retire a mapping, remove its entry. To track a replacement, record the new controller's identity and review job membership.

Manual declarations label workload coverage for known identities. Use a forest report for forest completeness and forest-wide policy. Veeam Backup & Replication 13.2 discovers forest inventory via LDAPS and checks job settings for application-aware processing, frequency, and retention. Veeam ONE’s Protected Computers report measures restore-point age. [Veeam forest SLA operation](https://helpcenter.veeam.com/docs/vbr/userguide/ad_forest_sla_hiw.html), [Veeam ONE Protected Computers](https://helpcenter.veeam.com/docs/one/userguide/protected_computers.html).

The monitoring endpoint `/api/status` includes workload and forest coverage counts and source availability under `protection.workload_coverage`. Sign in to the console for workload identities, policy details, and points.

Use [Reports](REPORTS.md) to review daily protection outcomes, observed forest and workload changes, or archive a recurring report.
