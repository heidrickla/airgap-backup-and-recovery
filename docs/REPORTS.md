# Reporting

Sign in to Airgap Console and open Reports. Choose a report, time window and any outcome or search filters, then select Run report. The 7, 30, 90 and 180 day windows include the current UTC day. Select a row's detail to review its source evidence and related observations. Use Download CSV for all filtered table rows, or Print report for a printable view of up to 1,000 rows per table.

| Report | What to review |
|---|---|
| Backup operations overview | Workload gaps, unknown coverage, low repository headroom, forest backup gaps, replica gaps and recent incomplete sessions. |
| Job performance | Completed protection jobs, systemd service sessions, engine backups and production engine offsite copies. Inspect durations, the 95th percentile, measured read throughput, weekly outcomes and available per-workload results. |
| Workload protection | Latest matching recovery point, assigned jobs, age and retention policy, and observed protection changes. Daily age-objective results cover the site-wide set of assessed workloads. |
| Repository capacity | Latest working volume measurements, stored backup bytes, B2 export listing size and archive copy results. Select a repository for its history and possible estimate to the write reserve. |
| Forest protection | Forest discovery, mapped domain controllers, recovery-point age and retention, exact automatic job enrollment, and prior forest status changes. A signed directory recovery review records its verified scope and the time it was checked. |
| Replica evidence | Origin and recovery site, recorded placement and preparation, age of the matching recovery point, and pending or interrupted operations. |
| Changes and audit | Observed changes to sources, jobs, repositories, forest posture and workload protection. Completed Console actions include the recorded requester and outcome where available. |

The report types follow the operational tasks described in the Veeam ONE catalog. [Veeam ONE reports](https://helpcenter.veeam.com/docs/one/userguide/reports.html), [job history](https://helpcenter.veeam.com/docs/one/userguide/job_history.html?ver=13), [protected computers](https://helpcenter.veeam.com/docs/one/userguide/protected_computers.html), [backup growth](https://helpcenter.veeam.com/docs/one/userguide/veeam_backup_files_growth.html), [backup infrastructure audit](https://helpcenter.veeam.com/docs/one/userguide/backup_infrastructure_audit.html), [report scheduling](https://helpcenter.veeam.com/docs/one/userguide/schedule.html?ver=13).

This example uses a separate retail site. Accounts last backed up 25 hours before the report, one hour beyond its daily objective. The other five workloads have current points. The chart shows 14 days of evidence in the 30-day window.

![Retail site workload protection showing five current systems and one overdue backup for Accounts](images/reports.png)

## Read the measurements

For a [Kubernetes or OpenShift workload](KUBERNETES.md), a recent configuration bundle establishes when the settings and snapshot references were captured. Reports leave volume recovery and retention unknown. Check that the CSI snapshots still exist and test a restore before counting the application's data as protected.

The Current, Known gaps and Unknown counts cover all matching rows, including later pages. Search and outcome filters narrow these counts. The daily chart still covers the whole site. A missing job catalog or unresolved membership can leave an observed point without a known policy. That point remains visible, and the affected day has no coverage percentage. Incomplete controller discovery also prevents a site-wide percentage. An unavailable role cannot establish that a machine is a domain controller.

- The existing `airgap-inventory.timer` updates reports every 15 minutes and shortly after boot. Reports read the collected ledger. The first collection can include existing session records still available from their source. Capacity and recovery-point age trends begin with saved observations. A gap in collection leaves missing sample days.
- Weekly job rates divide confirmed successes by successes, failures and partial outcomes in the selected evidence source. Observed skips and unknown outcomes have their own counts. Job detail shows recorded missed members and unconfirmed results. A production offsite copy needs an explicit zero pending count and no errors to count as a success. Use the Job evidence filter to review one source at a time when a protection job, engine run and systemd invocation describe the same work. The rates measure observed sessions. Review timer status for a schedule that has produced no session evidence. [Veeam ONE Latest Job Status](https://helpcenter.veeam.com/docs/one/userguide/latest_backup_job_status.html).
- Airgap displays a measured read rate only when the engine has both duration and read bytes for the exact session and its members. Stored bytes and uploaded bytes reflect their respective engine counters. Duration and member details depend on the originating telemetry.
- The latest observed protection row uses the exact identity and age policy from [Workload protection](WORKLOAD-PROTECTION.md). A site-wide daily age-objective percentage requires complete source and repository evidence for the sampled workload set. The current report rechecks observation and provider freshness and whether the saved point has aged past its objective. The Changes report timestamps differences at observation time. [Veeam ONE Protected VMs](https://helpcenter.veeam.com/docs/one/userguide/protected_vms.html?ver=13).
- Replica evidence links to the exact backup workload when the original provider and guest identities match. Point age uses capture time, and the report shows the separate time when preparation was recorded. Use the provider to verify current placement, power state and recovery-site isolation. Use Inventory to reconcile a pending or interrupted replica operation.
- Filesystem bytes and stored backup bytes can overlap. Read each series using its stated measurement. A forecast fits linear growth to the newest contiguous set of samples with the same capacity and reserve. It requires a fresh sample within 48 hours, at least three samples over seven days, increasing use, a known reserve and an R² of at least 0.60. Airgap presents approximate days to the reserve when the estimate falls within one year. Cloud archive profiles show copy evidence when the existing provider integration reports it. Keep using the relevant cloud console for service quotas and billing.
- Use the displayed source and observation time when making operational decisions. Each report describes what Airgap has observed, and a pending job or an unknown recovery state needs investigation.

## Schedule and retain reports

Open Recurring reports and select Schedule current report. Choose the report, period, outcome and optional job evidence source. An existing drilldown can be kept for recurring output. Free-text search is available in the interactive report. Choose a daily or weekly recurrence and a UTC time. The next inventory pass generates the latest due slot once when the server is running, so generation time can follow the configured slot. A slot from before the schedule was created or edited is skipped.

An administrator can edit, pause or remove a schedule. A site that requires a second administrator for retention and schedules reviews the change in Configuration. Removing a schedule leaves already generated reports available for their normal retention period. Open a generated report in Recurring reports to view, print or export its saved results.

Reports and schedules are under `/var/lib/airgap-console/reports/`. The files are owned by root and readable by the Console service group. The authenticated administrator Console serves them with `Cache-Control: no-store`. Report files contain operational names, timestamps and action actors. Store downloaded CSV and printouts with the access controls used for other backup records.

The history window retains up to 180 calendar days, 12,000 sessions, 16,000 change records and 512 capacity series. Session drilldown keeps up to 24 recorded members, and lifecycle reports indicate limits reached. The site can configure up to 24 schedules. The private archive retains up to 90 days, 512 generated reports and 256 MiB of report documents. Files expire on the inventory pass. Preserve this directory under your server's ordinary state-backup policy if reporting history needs to survive a rebuild.

## Enable email notices

Reports are archived locally by default. To allow notices, set `console.reports.email_notifications` to `true` in the [site file](SETUP.md#connect-the-console), then enable Email the site alert recipient on each selected schedule. Delivery uses the installed Console alert relay and the existing `ALERT_TO` override or `console.alert_to` site recipient. Each notice instructs the recipient to sign in to view the report.

The archive records whether the relay accepted the notice, returned a failure or had an uncertain outcome. An attempt is recorded before relay invocation. A report is kept even if the notice fails. A slot receives a single notice attempt. Operator access to the archive works independently of the mail relay.

The reporting interface uses the accessibility and responsive table guidance from [Modern Web Guidance](https://github.com/GoogleChrome/modern-web-guidance).
