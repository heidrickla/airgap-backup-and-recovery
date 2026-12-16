# Airgap Backup & Recovery

Airgap is a self-hosted backup console and Rust engine. Schedule encrypted backups, see which systems have usable recovery points and rehearse restores in isolation.

![Airgap overview showing a backup at 78%, its estimated finish time, 14 days of activity and protection status](docs/images/console-overview.png)

To preview the console offline, open `dashboard/mockup.html` in a source checkout. Select a view to see a full-size screenshot and a short explanation. The preview uses sample data and makes no connection to a backup server.

## Try it on Linux

### Released installer

The [v0.2.0 release](https://github.com/heidrickla/airgap-backup-and-recovery/releases/tag/v0.2.0) installs the engine and console in `/usr/bin`. Services and timers start disabled on a new server. The screenshots and feature guide below show the current source, which also includes the directory recovery tool, Reports and signed maintenance.

On Debian 13 or Ubuntu 24.04 for x86-64, download the [Debian package](https://github.com/heidrickla/airgap-backup-and-recovery/releases/download/v0.2.0/airgap-backup-and-recovery_0.2.0-1_amd64.deb) and its [SHA-256 checksum](https://github.com/heidrickla/airgap-backup-and-recovery/releases/download/v0.2.0/airgap-backup-and-recovery_0.2.0-1_amd64.deb.sha256) into the same folder. In that folder, verify the download before installing.

```sh
pkg=airgap-backup-and-recovery_0.2.0-1_amd64.deb
sha256sum -c "$pkg.sha256" && sudo apt install "./$pkg"
```

### Build the current source

From a checkout with Rust 1.100.1, Cargo and a [C toolchain](docs/SETUP.md#requirements), install the three programs in `~/.cargo/bin`. For server units and offline guides, build the [Debian](docs/SETUP.md#build-from-source) or [Arch Linux](docs/ARCH.md#build-the-package) package instead.

```sh
for crate in engine console tools/airgap-directory; do
    cargo install --locked --path "$crate" || exit 1
done
```

Test either installation with a local CPU hash benchmark. It needs no credentials and measures hashing only.

```sh
demo=$(mktemp -d)
AIRGAP_STATE_DIR="$demo" AIRGAP_WORKERS_CONF="$demo/workers.json" RAYON_NUM_THREADS=2 airgap-engine bench-hash
```

[Check the installed commands](docs/SETUP.md#check-the-installed-commands), [configure the Console](docs/SETUP.md#connect-the-console) or [upgrade an existing server](docs/SETUP.md#move-an-existing-installation).

## From inventory to recovery

Select a VM, server or container, test its backup access and add it to a job. When a member is offline, the other members can finish. Airgap retries missing members during the backup window. Screenshots use sample data.

![Inventory with seven sources, a selected VMware guest, its backup jobs, access checks and recovery options](docs/images/inventory.png)

- [Manage jobs](docs/INVENTORY.md#schedule-and-run-a-backup-job) across vCenter, standalone ESXi, Proxmox, Hyper-V, Docker and workstations. [Membership rules](docs/MEMBERSHIP.md) can enroll new VMs.
- [Keep incremental backups](docs/SYNTHETIC-FULLS.md) with verified synthetic fulls. Choose an [independent workstation backup](docs/WORKSTATION-INDEPENDENT-BACKUP.md) when you need a new generation.
- [Choose storage](docs/INVENTORY.md#primary-storage-and-archive-copies) and schedule archive copies separately. Review [B2 objects and retention locks](docs/INVENTORY.md#review-old-backups-in-b2) before cleanup.
- [Preserve VMware tenant identity](docs/TENANT-BACKUPS.md), [capture changed volumes](docs/OPENSTACK.md) and [review the workload catalog](docs/WORKLOAD-CATALOG.md).
- [Manage AWS, Azure and Google Cloud](docs/CLOUD.md). Capture Redshift and Spanner snapshots, protect EFS and supported FSx file systems, or record Azure SQL and Cosmos DB recovery points. Each guide shows which restores run in Airgap and which finish in the provider console.
- [Recover a file or a VM](docs/INVENTORY.md#find-a-system-and-recover-a-point), [restore eligible Linux images to OCI](docs/OCI.md), [return a replica](docs/REPLICATION.md) or [rehearse a cleanroom recovery](docs/CLEANROOM.md).
- [Monitor domain controller coverage](docs/WORKLOAD-PROTECTION.md) and [verify Active Directory recovery](docs/DIRECTORY-RECOVERY.md) separately. Check a replacement controller’s readiness before final verification, or repair selected domains and verify replication in both directions.
- [Protect SMB and NFS shares](docs/FILE-SHARES.md), [recover legacy exports](docs/LEGACY-EXPORTS.md) or [stage Kubernetes configuration](docs/KUBERNETES.md). Check volume protection with the CSI provider.

## See what needs attention

[Reports](docs/REPORTS.md) separates overdue backups from systems with incomplete evidence. Review protection trends, job outcomes, repository capacity and recovery history. Schedule reports or export results for review.

![Protection report for a sample retail site showing the overdue Accounts backup, latest points and daily coverage](docs/images/reports.png)

[Configuration](docs/INVENTORY.md) brings together repository setup, encrypted settings transfers and approvals. [Signed maintenance](docs/UPDATES.md) lets you schedule server patches and update enrolled Airgap binaries on workers.

## Compare coverage

Start with the [Airgap, Veeam and NAKIVO comparison](docs/COMPARISON.md) for differences in capture, recovery and reporting. Use the [operator guides](docs/README.md) for platform limits and recovery steps, or see [how to contribute](docs/SETUP.md#contributing).
