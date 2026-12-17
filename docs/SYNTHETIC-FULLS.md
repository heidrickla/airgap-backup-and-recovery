# Incremental backups and synthetic fulls

Each committed point contains the complete recovery map for that capture. An incremental backup can transfer only changed data. Restore opens the selected map and the objects it names directly. An older manifest can expire without breaking that path. The same encrypted pack can serve many points.

For example, a VM with blocks A, B and C changes only B. Its next map names A, the new B and C. A and C stay live when the first point expires. The obsolete version of B can be reclaimed only if no other point uses it. A roll-up preserves the second capture time even when an administrator extends its retention months later.

## Choose an operation

| Need | Action | Result |
| --- | --- | --- |
| Capture current changes | Run an ordinary scheduled backup or start it from Jobs | A new full map. VMware uses changed block tracking when the base is sound. Workstations reuse stored pack versions and can use ZFS change evidence to skip reads. |
| Keep an existing capture longer | In Inventory or Restore select its exact recovery point, choose Roll up and confirm the identifier | Airgap checks the stored map and protects it for 30, 90 or 365 days from its original UTC capture. No source read or extra restore point is needed. |
| Start a new workstation pack generation | Choose [Start independent backup](WORKSTATION-INDEPENDENT-BACKUP.md) on the workstation | A fresh read with its own pack set. Later ordinary captures can reuse this generation. |
| Audit a workstation point | Run `airgap-engine tree-audit RUN` with the workstation service's protected configuration | A read-only check of committed maps, maximum index and pack sizes, exact shared versions and observed deadlines. |

A longer hold always wins. Extending a compliance lock may increase charges and cannot be reversed. The optional [retention approval policy](REPOSITORY-SETUP.md#require-a-second-administrator) covers both roll-up actions. The CLI equivalents are `airgap-engine rollup SNAPSHOT DAYS` for a VMware point and `airgap-engine tree-rollup RUN DAYS` for a workstation. A successful queue acknowledgment means the request was accepted. Follow the point's verification and retention dates for the result.

## Read the evidence

- On a VMware point, inherited bytes describe logical disk ranges skipped using an actual CBT base. Sparse holes on an initial read do not count. A verified local hold also records how many logical bytes the map shared with earlier points of that VM at verification time.
- A workstation shows the number and size of referenced packs and, where recorded at capture, the subset inherited from the preceding map. These measures include shared bytes. Summing them across points overstates physical storage. An unknown value means the writer did not report it.
- A verified map establishes that the stored manifest and required pack indexes agree. A restore authenticates the payload that it reads. Use a separate scrub or full verification to read every payload. Keep independent recovery copies of encryption keys.

## When cleanup can proceed

The VM store keeps weekly, monthly and annual points alongside the daily ones. Mounted points and unexpired local holds survive ordinary expiration. A local hold is an authenticated record tied to the sealed map. When a VM was captured later than the start of its batch, a new hold records the actual capture time in version 2 of the hold file. The engine still reads version 1. An older engine that cannot read a version 2 hold pauses cleanup. Upgrade the engine before retrying.

Before deleting older maps, the engine checks every surviving map and pins mounted packs. It authenticates the data in the replacement points, including changed blocks, shared blocks that another VM still needs and any live blocks it must rewrite. A failed check leaves cleanup on hold with the affected point or cause. Repair the missing data from a known sound copy, then retry garbage collection.

For a managed Object Lock mirror the copy verifies retention of the configuration and every required pack version before publishing or renewing the corresponding manifest. Each shared dependency gets the latest deadline required by any of its maps. A manifest's standard lock is renewed to 14 days when fewer than 13 remain. Longer local roll-ups raise that minimum. The engine checks the provider's returned version and deadline. A missing version, short readback or unavailable lock cannot count as verified.

With this mirror, a new capture normally waits for the scheduled offsite copy before local cleanup. Cleanup requires the same set of current map fingerprints, matching verified deadlines and at least one day of remaining protection. A successfully verified production copy retries a pending cleanup under the usual locks. If that run was interrupted, rerun the copy. The console shows pending verification or a cleanup hold in the meantime. The mirror leaves remote-only objects alone. Separate archive profiles have their own copy sets, completion markers and retention schedules.

The workstation verifies exact pack versions through at least seven days beyond the point deadline. A manual roll-up first checks the captured map, then protects the packs, repository descriptor and encrypted tree manifest. The success record is extended last. A retry can finish an interrupted extension without shortening any lock. Repeating the same duration cannot move its deadline forward.

Before retiring any workstation data, recheck all committed points, pending writes and provider locks. The audit reports the last lock for versions exclusive to a point and the last lock across its entire pack set. A date is a time to recheck, never permission to delete a shared version. The repository descriptor, shared packs and versions still needed by a surviving point must remain available.

## Upgrade an existing workstation

Upgrade the server and report receiver first. Then upgrade the workstation engine, forced-command receiver and reporter. Change the reporter from `backup-progress observe` to `backup-progress observe-rollup` with the same service arguments and delivery route. Older reporters keep sending basic commit information. The console exposes roll-up requests only for a compatible, idle source with a current report. The observer accepts proof for an already committed point from its root service or the corresponding root audit service. A read-only audit can supply retention information for an existing point even if the earlier writer did not record inherited bytes.
