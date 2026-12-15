# Workload protection

Open Inventory, then expand Workload protection. Filter by status or source, or select Domain controllers. The report shows the most recent qualifying point in the working repository, assigned jobs, and whether the workload meets its recovery age and history objectives. Select a point to open Restore. Select a job to review its settings.

| State | Meaning |
|---|---|
| Within objective | Airgap found a committed point whose capture time falls inside the age objective. |
| Overdue | The newest qualifying point exceeds the age objective. |
| Missing point | The working repository and its index were available and contained no qualifying point for this identity. |
| Evidence unavailable | The inventory or index needs a refresh, or this workload has no supported point identity. |
| Identity absent | Inventory did not report an explicitly mapped domain controller identity. |

VMware points carry the vCenter instance identifier, VM managed object reference, and BIOS UUID obtained at capture. Native points carry their provider lineage. A VM rename leaves the point linked to its identity. Historical VMware points and name-only exports stay available in Restore. A point omitted from the current repository, marked damaged or unreadable, or failed by an isolated boot check does not qualify. A committed point can qualify before an isolated boot check runs. A boot check tests its selected snapshot.

Coverage measures the working repository. Storage reports archive copies, remote primary commits and their verification. Workstations, storage volumes, and mapped services use their own recovery and receipt views until their evidence includes a workload identity supported by this report.

## Set a job's objectives

Open a saved managed or engine job and choose Edit coverage policy. Audit is the default. Set a maximum point age in hours and an optional minimum history in days. The default age is 24 hours. Minimum history measures the age of the oldest qualifying point still available. It leaves the job’s retention policy in place. When multiple jobs cover one workload, Inventory shows the strictest age and history among its managed or engine jobs.

Choose Automatic to authorize additional backups through this enabled job. Its pinned systems, current rule matches and exclusions define the scope. Use Automatic membership to preview the rules and see what new VMware workloads can join. After editing the job’s members, rules or capture options, review the new scope and enable Automatic again. For automatic VMware runs, first run a regular engine backup or refresh the engine catalog on the updated engine so it can publish identity-bound evidence.

The catch-up timer checks existing job results first. When the job is idle and outside its prior backup window, it can start matching eligible VMware or native workloads with missing or overdue points. It waits at least one hour between starts of the same job. A result awaiting confirmation stays held. If two automatic jobs could select the same workload, use Audit on one of them or narrow their scope. A short history and an unavailable assessment are visible for review. Return to Audit to stop coverage-triggered runs or pause the job to stop its future scheduled and coverage-triggered starts. A run already started can finish.

## Identify domain controllers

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

Airgap evaluates machine recovery points for declared domain controllers. Active Directory discovery, VSS application-aware verification, object recovery, and forest recovery require separate tooling. A point or isolated boot check does not certify an Active Directory restore. Veeam Backup & Replication 13.2 discovers forest inventory via LDAPS and checks job settings for application-aware processing, frequency, and retention. Veeam ONE’s Protected Computers report measures restore-point age. [Veeam forest SLA operation](https://helpcenter.veeam.com/docs/vbr/userguide/ad_forest_sla_hiw.html), [Veeam ONE Protected Computers](https://helpcenter.veeam.com/docs/one/userguide/protected_computers.html).

The monitoring endpoint `/api/status` includes workload coverage counts and source availability under `protection.workload_coverage`. Sign in to the console for workload identities, policy details, and points.
