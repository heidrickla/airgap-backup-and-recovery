# Airgap Console design

Airgap Console runs on the backup server. It combines recorded backup and infrastructure state with administrator requests for protection, verification, recovery and maintenance. Provider-specific capture and restore depend on enrolled connections and supported workload and destination types. [Operator guide](INVENTORY.md), [workload catalog](WORKLOAD-CATALOG.md), [coverage comparison](COMPARISON.md).

## Service boundaries

The Rust `airgap-console` binary embeds the browser assets. The interface uses native dialogs and controls, respects reduced motion and retains focus across background refreshes. [Modern Web Guidance](https://github.com/GoogleChrome/modern-web-guidance).

| Part | Service account | Responsibility |
|---|---|---|
| `airgap-console serve` | `airgap` | Serve HTTPS, authenticate operators, read state and write validated action requests. |
| `airgap-console inventory` | root | Refresh the 15-minute inventory, collect report observations and due scheduled reports, and deliver alert changes. |
| `airgap-console b2-metrics` | root | Collect the hourly B2 settings, version listings and usage in `b2-metrics.json` on its own timer. |
| `airgap-console cleanup-due` | root | Remove approved old backups whose locks have ended and follow the standing rules, hourly from the first removal in Clean up. It leaves at once when nothing waits. |
| `airgap-console cleanup-facts` | root | Print which systems the jobs cover now, as JSON. The engine asks before each step of a clean-up. |
| `airgap-console act <id>` | root | Revalidate one request, apply the applicable approval policy, and record the result and log. |
| `airgap-console run-job JOB`, `retry-job JOB`, `retry-jobs` | root | Run a configured job, retry the missing members of one job, or check for due retries across jobs. |
| `airgap-console archive-job ID` | root | Copy eligible recovery points on the archive schedule. |
| `airgap-console workstation-request` | Restricted workstation receiver | Check and dispatch the requested workstation operation. |
| `airgap-console workstation-full-run` | root on the workstation | Start the [independent writer](WORKSTATION-INDEPENDENT-BACKUP.md) against the reviewed baseline. |
| `airgap-console guest-serve <instance>` | root | Keep a read-only view of one engine snapshot disk available to the file browser in its own unit. |
| `airgap-engine updates run` | root | Apply the locally enrolled maintenance policy in `airgap-updates.service` and publish the last result. |

Under `/var/lib/airgap-console/`, the web user writes `requests/<id>.json`. The worker writes `results/<id>.json` and `results/<id>.log` in a root-owned directory. A polkit rule lets the web user start `airgap-act@<id>.service` for a valid request ID and `airgap-inventory.service`. The worker validates the requested action and its target again before starting provider work or a job. Run `airgap-console overview` to inspect the read side from the shell.

### Sign-in and credentials

[Server setup](SETUP.md#connect-the-console) selects one sign-in method. Both use `/etc/airgap-console/oidc.env` for compatibility with existing installations. The file belongs to `root:airgap` with mode `0640`. A missing sign-in method in a legacy file selects OpenID Connect. A provider outage never enables local sign-in.

With `AIRGAP_SIGN_IN=local`, setup stores one administrator name and a salted Argon2id password hash. Only a server administrator can change the method or reset the password. The sign-in form accepts submissions from the configured HTTPS address. The service limits attempts across all clients. Changing the local username retains the same approval identity.

OpenID Connect uses the authorization code flow with PKCE. Setup records the issuer, client and allowed groups. A confidential client can set `AIRGAP_OIDC_CLIENT_SECRET`. The Console checks the issuer's TLS certificate against `console.ca_bundle` and verifies the ID token's RS256 signature, issuer, audience, nonce and expiry. The userinfo subject must match the token subject and belong to an allowed group. Airgap joins the [discovery path](https://openid.net/specs/openid-connect-discovery-1_0.html#ProviderConfig) to the issuer with one slash. Set `AIRGAP_OIDC_ISSUER` to the exact published value. The discovery response and ID token must match it exactly.

The site file maps each permitted request host to a registered redirect URI. TLS material lives in `/etc/airgap-console/`. HTTPS prefers the hybrid post-quantum key exchange X25519MLKEM768 and falls back to X25519 or TLS 1.2 for a browser without it. Setup selects one HTTPS port. Legacy sites without an explicit setting listen on 443 and 8443. The packaged service has `CAP_NET_BIND_SERVICE` for the privileged port. Sessions use an HttpOnly, Secure, SameSite=Lax cookie and expire after 12 hours. Restarting the process clears its in-memory sessions. Browser API writes require a session and `x-airgap-request: 1`. If the request supplies Origin, it must match the request host.

The monitoring endpoint `GET /api/status` uses a separately configured bearer. Store its SHA-256 in `/etc/airgap-console/status-token.sha256` with owner `root:airgap` and mode `0640`. With no configured hash the endpoint refuses the request. The response includes recovery objectives, protection and offsite state, alerts, and the time the first verdict can become stale.

Backup credentials are delivered to root units through `/etc/backups/creds.env`. The web process runs with its own sign-in and TLS configuration. Console child-process helpers strip delivered backup credential names and the reserved guest and forge families from the inherited environment. An integration supplies the specific credentials its command needs. If a root process cannot read the list of delivered names or parse its assignment lines, the helpers refuse the spawn or redaction. Keep provider accounts scoped to their enrolled workloads and recovery destinations. [Setup](SETUP.md#connect-the-console), [hardening](HARDENING.md).

Systems and destinations connected in the Console are listed in `/var/lib/airgap-console/connections.json` (`root:airgap`, mode `0640`), which holds no secret. A login Airgap keeps for one is in `/etc/airgap/credentials.d/<id>`, a root-only file of `NAME=value` lines in a root-only directory. The site file and `creds.env` win over both. Setup and the first saved login create the directory, and `setup --check` reports wrong access to it.

Removing a destination first adds its id to `removing` in that list, then takes `/run/airgap-engine/<id>.lock` alone, looks again whether a job or program needs it, and only then takes it down. Copies, archive tasks, program installation and a change to the copy take the same lock before they look at the mark, so either they come first and the removal is refused, or they see the mark and refuse. After a removal that failed the mark is taken off. One left by a power cut stays until the destination is removed again.

When the first place is lost and a copy takes over, the action writes `/var/lib/airgap-console/takeover.json` before the engine changes the working store, and deletes it once the jobs name the new place. `airgap-job-retry` finishes or drops a note it finds, so a restart is enough. While that fails it starts no backup and no copy, and Alerts shows why.

A login typed in the browser is not part of the request. The running action publishes what it needs in its result, listens for up to 3 minutes on `/run/airgap-console/secret/<action id>.sock`, and accepts one answer of at most 16 KiB from the web process. Each question has an id that its answer repeats and one deadline by which the whole answer has to be there. An answer that does not fit is refused and leaves the question open; the person can also stop it, which ends the action. Where the question shows a fingerprint, the answer has to repeat that too. `POST /api/actions/<id>/secret` passes the answer on for the administrator who started the action and requires Origin. Both services run with `LimitCORE=0`. Where the [approval policy](REPOSITORY-SETUP.md) covers `repository`, connecting from the browser is refused, because an approved request runs after the person has left the page.

## Backups in progress

![Backups in progress in the Airgap Console using synthetic data](images/backup-progress.png)

[View the mobile layout](images/backup-progress-mobile.png).

The dashboard reads the current systemd state of local backup services and running per-VM backup requests on each 30-second overview refresh. It shows elapsed time and available cgroup disk counters. The counters include all device I/O charged to the service since its start, including staging and verification. They cannot measure backup completion or bytes committed remotely. For a scheduled service, a finish estimate uses the median of up to five successful runs of that service from the preceding 30 days. It needs at least three prior runs and expires once that median deadline passes.

To include a remote writer, add an entry such as `"backup_progress_hosts": {"workstation": "Workstation backup"}` to `/etc/airgap-console/console.json`. On the writer, periodically run `airgap-console backup-progress observe example-backup.service` as an unprivileged user. It reads systemd and cgroup counters and emits a single timestamped status record, even when the service is idle. Pass the record over a site-managed authenticated channel to `airgap-console backup-progress receive /var/lib/airgap-backup-progress/workstation/status.json`. The receiving account needs write access only to that source's directory, and the Console needs read access to its files. Use a dedicated account with a forced SSH command or an equivalent file-delivery restriction. The receiver validates and atomically replaces the status. For the current receiver, use `backup-progress observe-rollup` to include [verified map and retention evidence](SYNTHETIC-FULLS.md#upgrade-an-existing-workstation). Upgrade the server first. The Console treats a report older than two minutes as unavailable and shows when it last heard from that source. To remove a source, stop its reporter and remove the corresponding configuration entry and receiving access.

For a workstation writer that emits progress, the reporter reads the last numeric journal sample from the current systemd invocation. The dashboard shows logical source bytes and entries during processing, then the number of packs verified. Once three similar workstation runs have completed, the backup ETA adds the median of the later phases from prior successful runs to the current phase estimate. Phase and backup estimates expire when the writer has not reported for 45 seconds. Manifest preparation and final publication have separate states. Older writers keep elapsed time and disk activity without a measured percentage.

VM recovery points also shows each reporting workstation's recent offsite commits from the root-owned journals of its configured backup units. The latest commit stays visible when the writer is idle. Expand its history for earlier commits reported within 30 days. These rows record the writer's commit and give the run ID for workstation recovery. VM-only actions are available on the VM rows.

## Site file

The values that differ from one installation to the next are in `/etc/airgap/site.json` (the environment variable `AIRGAP_SITE` names another file), which the backup engine reads too; each binary takes its own keys and ignores the rest. The file is read where a value is used, so an operation that needs none runs without it, and a missing file or key is an error naming both. The console reads:

| Key | Type | Read by |
|---|---|---|
| `forge_url` | string, the forge's base URL | Push to forge (`act`): the API is `<forge_url>/api/v1` |
| `forge_owner` | string | Push to forge: the owner of the restored repository |
| `vcenter_fqdn` | string | govc in `inventory` and `act`, when `VCENTER_FQDN` is not in the environment |
| `console.alert_to` | string, an email address | the alert mail, when `ALERT_TO` is not in the environment |
| `console.url` | string | the link at the end of the alert mail |
| `console.ha_host` | string, `user@address` | ssh to Home Assistant for a configuration rollback |
| `console.callbacks` | object, Host header to redirect URI | sign-in (`serve` stops without it) |
| `console.ca_bundle` | path | Trust bundle for the identity provider. |
| `console.inventory_connections` | object | Registered provider discovery profiles and native or service routes. |
| `console.cloud_connections` | object | Registered independent archive connections. |
| `console.workload_protection`, `console.ad_forests` | object, list | Workload role definitions and forest backup, discovery and enrollment policies. |
| `console.reports.email_notifications` | boolean | Permits scheduled report notices through the site alert relay. |
| `confirm_fix_vms` | list of VM names | Make ready: a live fix of a listed VM needs its name typed; when the file or key cannot be read, every VM's does |

[Run setup](SETUP.md#connect-the-console) to create the site file. New sites use `console.inventory` set to `auto` to monitor configured sources without requiring VMware or a cloud archive. Existing sites keep their monitoring settings. [The site example](../etc/airgap/site.example.json) illustrates more fields. Console preferences such as `out_of_scope_groups` and `backup_progress_hosts` live in `/etc/airgap-console/console.json`. [Inventory connections](INVENTORY.md#site-connections), [forest coverage](WORKLOAD-PROTECTION.md), [updates](UPDATES.md#enrollment).

For legacy image, vCenter and CA backups, Recovery points can report the literal default from the installed job script. The engine publishes its own recorded retention policy.

## Data

| View | Source |
|---|---|
| Job state and history | `/var/lib/backup-history/runs.jsonl` (job rows and per-VM rows) for the jobs it records; for the others, systemd's own start and finish records in the journal; `systemctl show` for each enabled timer and its service |
| Schedule | the timers' `OnCalendar`, `NextElapseUSecRealtime`, `LastTriggerUSec` |
| VM recovery points | `rclone lsjson -R vmcrypt:<vm>`, completeness by the rule `vm_image_backup.export_complete` uses (every file the `.ovf` names, with a size) |
| vCenter points | `rclone lsjson vmcrypt:vcenter-dr` |
| Repository mirrors | `/srv/git-mirrors` and its `.last-change.json` |
| HA configuration versions | `git log` of `/opt/ha-config` |
| Root CA backups | `/var/backups/ucm/*.ucmbkp` |
| Storage | Mounted working repository and volume measurements, stored engine bytes, B2 listings and independent archive profile results. The staging path is `/var/backups/vmimages/restore/`. |
| B2 archive | Hourly B2 settings and version listings in `b2-metrics.json`, VM export inventory, engine store and production offsite run evidence. |
| Inventory and workload protection | Enrolled provider catalog, exact backup identities, repository and provider checks, saved job membership, imported forest discovery and optional signed directory reviews. |
| Reports | Root-written observations and completed action evidence in `/var/lib/airgap-console/reports/`. |
| Alerts | failed units (the jobs' and the engine's), the newest non-success row per job, a recovery point older than its objective, a console action that failed within the last day (an action whose unit stopped without a result counts as failed), the backup jobs' GitHub token (`/var/lib/backups/github-token.json`: a last answer other than ok, or a personal access token within 14 days of expiry), an alert mail that could not be sent |

Compression is shown only for a measured pair; anything else is "n/a" with the reason on hover.

| Asset | Ratio | Notes |
|---|---|---|
| VM image point | the VM's committed (used) bytes in vCenter, read by `govc vm.info` when the inventory first sees the point, divided by the point's exported bytes in B2; space saved is the difference | paired only when the reading is within 24 hours of the point, since the VM keeps changing afterwards; readings are kept in `points-state.json`. The export is a streamOptimized VMDK, so the ratio is the export's own compression and thin provisioning, before rclone crypt (which adds a little). Provisioned bytes are recorded beside it |
| Repository mirrors | the summed object sizes (`git cat-file --batch-all-objects --batch-check='%(objectsize)'`) divided by `git count-objects -v` size-pack plus loose size | per mirror and per group |
| HA configuration | the worktree size without `.git` divided by the `.git` size | the history of every version against one checkout |
| vCenter | n/a | the archive is the appliance's own compressed VAMI backup, encrypted; there is no uncompressed size to pair |
| Root CA | n/a | the `.ucmbkp` is the certificate manager's own backup format; there is no uncompressed size to pair |

Objectives: VM images 8 days, vCenter 8 days, mirrors 2 days, HA configuration 2 days, Root CA 2 days.

Each inventory pass reevaluates alerts. An alert clears when its source confirms the cause is gone. An unavailable source can keep an existing alert open.

- A failed unit's alert clears when a later run succeeds or the unit is reset-failed: a failed history row stands only while systemd still reports a failure (or cannot be read). A unit whose timer is disabled or masked and not running is out of service and raises nothing.
- A failed action's alert clears when a later action of the same kind and target (the same summary) succeeds. A request refused at validation (bad input or a mistyped confirmation; `refused` in its result) shows in the action log and is never an alert, and neither is any action requested by `automated-test`.
- Use `out_of_scope_groups` in `/etc/airgap-console/console.json` for retained assets that no longer have a recovery objective. The setting matches an exact slash-delimited group name or VM name component. The asset and its recovery points remain visible.

## Backblaze page and recovery points page

Overview opens on Summary. Engine, Activity, Infrastructure and All panels reuse the same cards and their saved order. Recovery points groups available backups by type. B2 archive shows provider storage and point evidence. Each can open a matching point in Restore for review.

Overview and Recovery points share one inventory count. Engine snapshots in the store and committed workstation points appear separately on the summary card. Other points include complete VM images, vCenter archives, repository mirrors, Home Assistant configuration history and CA backups. The browser shows a recent slice of configuration history and keeps unfinished or unconfirmed VM images visible for troubleshooting. Its filter counts describe the entries in the browser. The recovery total includes older versions and excludes those unconfirmed images. Restore tests provide separate evidence of recoverability.

The overview pairs each measurement with its source, observation time and freshness window. Failed refreshes retain the last reading with its original time. Figures with insufficient evidence appear as unknown. The browser refetches every 30 seconds, marks the overview stale after `valid_until` and discards responses requested earlier than the one already shown. Recovery points totals require current sizes for all measured types. Deduplicated stores report their shared size.

The hourly B2 collector uses the B2 Native API for key capabilities, bucket settings and file-version listings, within a bounded per-pass deadline. It merges settings per bucket and keeps the origin of each measurement. A usage total requires an unprefixed key with listing access to the entire bucket and an explicitly completed listing. Partial pagination leaves the last complete reading in place. The estimate uses current whole-bucket totals and identifies unavailable inputs. The provider's billing and policy pages remain the source for actual charges and caps.

B2 lists current uploads, older versions, hidden names and unfinished large uploads. The scratch rollup classifies exact benchmark and lock-test prefixes before grouping system recovery points. Scratch rows summarize current pack and metadata uploads, current and expired lock evidence, unknown fields and recognized run receipts. Shared pack ownership and reclaimable bytes require separate evidence. The Console can export its read-only review with the exact listing timestamps. [B2 archive review](INVENTORY.md#review-old-backups-in-b2).

Production offsite copy evidence is bound to the configured production bucket and store prefix. Test subsets and other destinations have separate outcomes. A point name or bucket total alone cannot prove a successful copy. The report checks the recorded errors and pending count when classifying success.

The Recovery points view distinguishes retained points, shared store sizes and per-type retention evidence. For legacy image, vCenter and CA exports, a literal script default can be displayed alongside unknown effective retention. Signed-in Home Assistant history requests anchor older pages to an exact retained commit. File listings and rollback validate that revision when used.

## Coverage and report evidence

Inventory uses the current provider identity, a matching recovery point and the local repository's evidence before assessing point age and retained history. A cloud receipt requires a current provider check. Automatic job enrollment records the matching workload and active job, with missing routes or membership shown independently of the backup result. A forest view also requires current complete discovery and matching controller identity. A signed directory review measures its verified scope separately from machine backup coverage. [Workload protection](WORKLOAD-PROTECTION.md).

The inventory worker records report observations and runs due recurring slots. The Console reads this bounded history for interactive reports, print and CSV. Missing source observations or verification prevent a complete fleet percentage. Skipped jobs, missed members and pending offsite copies have explicit outcomes. Replica evidence uses the recovered point's capture time and the separate preparation receipt. Live placement and isolation are checked at the provider. Scheduled output stays in a private archive, with notification only when the site and the schedule enable it. [Reporting](REPORTS.md).

## Actions

Every action is a request file, a unit run and a result. Operations shows the request history and log. Restore shows receipts tied to the exact selected recovery point.

Run history, Engine runs and Action log rows expand in place and keep the disclosure and focus over refresh. Job details include the member results and a bounded excerpt from the latest unit journal. Engine run details show each VM's recorded outcome, failure step and cleanup information. The inventory worker redacts credential values and URL user information before truncating journal excerpts. Use Operations to open the available action log and request status.

| Action | Effect | Review or confirmation |
|---|---|---|
| Run a job now | Starts the selected configured protection job or supported service. | Job and workload are revalidated. |
| Verify a recovery point | for a VM image, completeness against B2 and a read of the disk's VMDK header through the crypt remote; for vCenter, the archive's `Salted__` header; for a mirror, `git fsck` | none |
| Stage a point | pull and decrypt to `/var/backups/vmimages/restore/<id>/`, or the `restore` folder [beside the working store](ENGINE.md), checked with `rclone check`, after a check that the backup disk has room | none |
| Browse a staged VM or download a file | verify the completed stage receipt and the self-contained VMDK referenced by its OVF, open it read-only in a private mount namespace and release the stage lock after the request | none |
| Discard a staged copy | removes `/var/backups/vmimages/restore/<id>/` | none |
| Deploy a VM image | the export goes to ESXi as a new, powered-off VM named `<vm>-restored-<stamp>`, never over the original | type the new VM's name |
| Stage vCenter | the decrypted VAMI archive in `/var/backups/vmimages/restore/<id>/`, with the appliance's restore steps | none |
| Repository bundle | `git bundle` of a mirror for download, kept two hours | none |
| Repository back to the forge | push a mirror to a new forge repository `<name>-restored-<date>` | type the repository name |
| Roll back an HA file | diff of one file between a version and the live `/homeassistant`; the live file is copied to `/homeassistant/.airgap-rollback/<timestamp>/` first, then replaced and its sha256 checked; `ha core check` runs after | type the file path |
| Root CA backup | download of a `.ucmbkp` | none |
| Native restore or replication | Uses an exact verified point and a provider-specific destination. | Destination and applicable live recovery policy are checked. |
| Cleanroom execution, resume, containment | Recovers or stops exact owned copies on the enrolled recovery site. | Typed confirmation and a different signed-in administrator. |

An ESXi VM image deploy streams the complete export to `govc import.ovf` through a read-only loopback `rclone serve http` process. The worker stops the file server when the import ends. The new, thin-provisioned VM stays powered off. This image deploy retains the original placement and network labels. Use an isolated native or cleanroom recovery workflow when the copy will start in a recovery network.

VM image staging and deployment require the OVF descriptor and every referenced file at its reported size. Downloads expire after two hours. A staged point retains its original receipt for matching the VM, archive and disk while the stage remains available.

Push to forge needs `FORGE_TOKEN_RW`. The worker creates a new private repository under the configured owner and publishes the mirror's branches and tags. It passes authorization separately from command arguments and URLs. Use a trusted HTTPS URL for the configured forge.

### Approval and recovery state

The approval ledger is root-owned. It binds a request to its digest, policy and expiry. A second administrator's OIDC identity is checked independently of the browser session. Configure optional approval categories in `/etc/airgap-console/approvals.json`. Cleanroom execution, resume and containment always require a different administrator.

Cleanroom stores the pinned native point, recovery destination and import ownership intent durably under `/var/lib/airgap-console/cleanrooms/`. Resume rechecks the previous steps and adopts only a provider-confirmed copy of the same intent. Containment checks owned destinations in reverse order and preserves their disks. An Active Directory evidence gate requires a signed directory review for the selected domain and isolation identity before later steps run. [Cleanroom orchestration](CLEANROOM.md), [Active Directory recovery](DIRECTORY-RECOVERY.md).

Configuration can inspect and prepare an isolated repository workspace. It can also export an encrypted settings archive and verify and prepare its contents for administrator installation. Software updates expose the installed schedule and status. The updater authenticates releases against its root-managed enrollment and defers while covered jobs are active. The Console can queue a policy check or edit the schedule. The server role can update the local operating system. Worker enrollment permits only specified Airgap binaries. [Repository setup](REPOSITORY-SETUP.md), [portable configuration](PORTABLE.md), [scheduled maintenance](UPDATES.md).

## Live fix recovery journal

Each fix owns a journal id and a snapshot name formed from a short hash of that id and a random suffix. The name stays below 80 characters. The journal acquires the snapshot before `snapshot.create` and records each step before running it. A newer row supersedes an older row only after its acquire is durable. A row with an uncertain external outcome stays open.

Reconcile observes the VM's snapshot tree and current snapshot reference through vCenter. An unsent or refused create is closed when its snapshot is absent after the client's create timeout; a listed snapshot is removed. Before a revert, the journal records the previous current snapshot reference. A lost revert response is proven only if that reference changed to the intended snapshot. When it was already current, the outcome remains unknown: the snapshot stays until a person inspects the VM, reverts if needed, removes the snapshot, and runs reconcile. An uncertain revert is never issued twice.

A completed step is considered safe only when the guest login and sudo precheck and the same guest command check used by the live fix pass. VMware Tools status is one part of that check. A snapshot is removed after a proven safe completed step or a proven revert. An unknown create, revert, guest check, or removal retains the row and snapshot for another reconciliation or a person. Fault injection stops execution immediately before and after each journal write and vCenter call; the next reconcile must preserve the rollback point while needed, avoid a second revert, and eventually remove a snapshot when safety is proven.

## Alert mail

The inventory worker compares the current alert keys with `/var/lib/airgap-console/alerts-sent.json`, the root-owned record of what the relay accepted. One message per pass can contain newly opened and confirmed cleared alerts. An unchanged alert keeps its identity even when the wording or observed value changes. A failed delivery records the error and leaves the prior mail state available for retry.

A failed action ages out without a cleared message unless a later matching success resolves it. When a backing state file is unavailable, alerts derived from it remain open until collection can evaluate them again. The relay uses the configured alert recipient and receives the redacted body over stdin. Overview reports delivery failures with its alerts. Use Test alert delivery to check the route without changing production alert state.

## The backup engine on the page

The [backup engine](ENGINE.md) writes machine-readable state under `/var/lib/airgap-engine/`. The Console reads it on each overview. The root inventory worker supplies the active repository's snapshot and disk list, worker and mount evidence. The action worker uses current inventory and receipts to verify the selected targets. Missing or malformed state leaves its dependent outcome unknown. A partial read retains supported rows and records unreadable inputs.

| View | Source |
|---|---|
| VM recovery points, in the timeline and the assets table beside the OVF points | the store listing, backups.json rows and runs.jsonl rows per snapshot: bytes read against the disk size, new and stored bytes, disk against stored (dedup and compression), new against stored (compression alone), ingest MB/s, hash backend, boot check, and capture-time power or guest consistency when recorded. See [VM snapshot consistency](INVENTORY.md#vm-snapshot-consistency) |
| Engine runs | runs.jsonl: result per VM, stored bytes, ratio, store size, retention and GC (deferred while a snapshot is mounted) |
| Hash backends and remote GPU workers | workers.json per backend: availability and why, hash, network and end-to-end GB/s, last run use and chunks, sample checks, last self-test; the end-to-end trend from bench-history.jsonl. No remote entry: "not deployed" |
| Transports | transports.json: MB/s of the last read per transport, the default first |
| Proxies | proxies.json when it exists, otherwise "not deployed" |
| Boot checks | bootchecks.json: last result per VM, time to heartbeat, restore time, host and datastore, the isolated port group as the network |
| Readiness for Proxmox | readiness.json and readyfix.json: ready, or each missing item with its fix; a VM with snapshots but no report is "not inspected". A card that is not ready offers Make ready: a live fix in the guest under a vCenter snapshot (only with a guest login; a listed VM's name typed), or a mark for virt-v2v-in-place at `restore-kvm` ("ready by conversion"). After a live fix the card reads "fixed, waiting for the next backup" until a snapshot taken after the fix is inspected |
| vCenter notices | vcenter.json `notices` (VMs that moved, datastores or hosts that appeared or went), datastores and the VMs read |
| Mounts | mounts.json and `/proc/self/mountinfo` for the guest file systems |

Engine asset rows carry no objective until `airgap-engine-backup.timer` is enabled; from then on, 2 days, and a VM of the image job without an engine snapshot is outside it.

Engine alerts, each recomputed every pass from the engine's current state, so it clears when its cause does:

- a failed self-test, an unreachable worker, sample checks that mismatched the CPU, and anything the engine lists in a backend's `alerts`;
- an engine unit (`airgap-engine-backup`, `-bootcheck`, `-worker-test`, `-offsite`) in the failed state; it clears on the unit's next success or a reset-failed;
- each VM whose newest backup result failed (`runs.jsonl` `vms[].ok`), until a later run backs that VM up, so a one-VM console run of another VM clears nothing;
- A failed or killed backup run names the workloads still awaiting a successful backup. Later successes clear the workloads they actually protected. Airgap uses the recorded `configured_vms` list when removing retired workloads from this alert.
- the newest production offsite copy (a failed run of unknown destination counts against it), the newest offsite test run and the newest run to another destination, each on its own; offsite objects pending over two days (offsite.json `pending` and `pending_since`, else bounded by the last run);
- from backups.json `health`: GC deferred over two days (`gc.deferred_since`, with `deferred_reason`), GC not finished for over three days (`gc.last_finished`), GC failing (`gc.failing_since` and `last_error`, or `gc.error` when gc.json is unreadable), GC blocked by a manifest that cannot be read (`gc.blocked` {snapshot, error}, key `engine-gc-blocked:<snapshot>`, standing until a person repairs or moves it aside and a GC runs unblocked); packs in quarantine (`quarantined_packs`), packs not loaded (`unreadable_packs`), damaged snapshots (`damaged_snapshots`), unreadable snapshots (`unreadable_snapshots`); each clears when the engine next writes backups.json without it;
- the store, root or scratch disk under the engine's thresholds (`health.space.<disk>.floor_bytes` full and bad, `warn_bytes` low and a warning; the engine's values when absent), read from the console's own df where the inventory has the disk, so freeing space clears the alert on the next pass, else from `health.space.<disk>.free_bytes`; a store or scratch path that is not its own mount point (the inventory checks both against mountinfo; or the engine's `level: unmounted` when the inventory has no reading); the engine's `level: unreadable` with no df reading is a warning;
- an instant VM `keeping` for over six hours (instant.json `keeping_since`, else bounded by `updated`);
- a failed KVM restore (kvm-restores.json `status: failed`, key `kvm-restore:<name>`), with its error, until a later restore of that VM is ready;
- each entry of backups.json `leftovers` (something a job made that is still out there: {job, cmd, kind, what, since, attempts, last_error}), until reconcile removes it and rewrites the list. A run's `cleanup.errors` and a VM's `cleanup_errors` raise nothing of their own: what is still out there is in `leftovers`, and what the run's own sweep removed is resolved;
- the newest `kind: "reconcile"` line of `runs.jsonl` with a removal refused by the engine's rules (an error starting `refused`), for a week: the row was released and nothing of the engine's is left, so no later state clears it;
- a failed latest boot check; a proxy with errors or any state starting with "broken"; a state file that does not parse.

A field the engine does not write is unknown and raises nothing; the inventory reports a disk it could not read. A busy worker is never an alert. backups.json `health.alerts` is the engine's own text for the command line and is not read.

An action result left "running" (the unit killed, the 6 h start limit, a panic under `panic = "abort"`), or a request still queued two minutes after its unit died, is settled from systemd: if `airgap-act@<id>` is inactive or failed, it shows as failed, "the action stopped without a result (unit failed, result signal, exit status 9)", and alerts like any failed action. The units are read before the files, so an action that finished in between is never overwritten. The web process settles it in memory; each inventory pass, as root, writes it back atomically and removes the request.

### Engine actions

Engine operations use the same root action worker and target checks. Live readiness fixes apply the site's typed-confirmation policy. Restore and other state-changing requests apply the relevant confirmation and approval rules. Boot checks create temporary copies on the isolated port group.

| Action | Effect | Checked against |
|---|---|---|
| Back up now, on VM backups | `airgap-engine backup --vms <vm>` (waits for the engine lock) | a VM the image job covers or one with engine snapshots |
| Verify a snapshot | `airgap-engine check-restore <snapshot>` authenticates each restored chunk and compares every whole-file BLAKE3 hash recorded at capture. It reports missing whole-file evidence and exits unsuccessfully if it cannot make the comparison. | a snapshot in the store |
| Mount and browse | `airgap-engine mount`, then `airgap-console-guest@<run>_<vm>_<disk>` (guestmount `--ro -i`) in its own unit, so it outlives the action; the directory is listed by `act` and returned in the result | a snapshot in the store, a disk it has, a plain absolute guest path |
| Download one file | the file copied out to the downloads folder (two hours), at most 16 GiB and what `/` can spare | as browse; a regular file |
| Unmount | the guest units stopped (and any guest mount left by the engine's own `ls --keep`), then `airgap-engine unmount` | a snapshot in the store or mounted |
| Boot check | `airgap-engine bootcheck-point <snapshot>` for a selected point, or `bootcheck --vms <vm>` to test the newest | A VM snapshot still present in the store. Manual point results are independent of scheduled health. |
| Worker self-test | `airgap-engine worker-test <worker>`, or `all` | a remote worker in workers.json |
| Make ready, live fix | `airgap-engine ready-fix <vm>`: the missing items fixed in the running guest under a vCenter snapshot it reverts to on a failure (ENGINE.md, Make ready); a listed VM's name must be typed and is passed as `--confirm <vm>` | a VM with an engine snapshot |
| Make ready, convert at restore | `airgap-engine ready-mark <vm> convert`, or `none` to clear the mark | a VM with an engine snapshot; the mark convert or none |
| Restore from an engine point | `airgap-engine restore-vm <snapshot>` | A VM snapshot in the store. The restored VM has a new name, starts powered off and uses the isolated network. |

Guest browsing resolves every path component inside the selected read-only guest view and refuses unsafe symlink traversal. Downloads use `O_NOFOLLOW` and require a regular file. Mounts hold off engine garbage collection. Use Unmount when browsing is complete.

## Build and gates

The [packaged service setup](SETUP.md) installs the binaries and systemd units. Install the packaged polkit rule and keep site overrides under `/etc/systemd/system/`.

Use [the project gate script](../tools/gate.sh) for formatting, Clippy, engine and Console tests, dependency checks and JavaScript syntax checks. The Chromium UI gate uses the embedded assets and synthetic overview, authorization and result fixtures. It exercises keyboard navigation, narrow layout, preserved focus and the operator paths for protection jobs, recovery, storage and reports. Provider-specific exercise scope is documented in the relevant guides, including [cleanroom recovery](CLEANROOM.md).
