# Airgap Backup & Recovery

Airgap backs up your servers, virtual machines and computers to storage you own. Choose a system, choose where its backups go and press Back up now. Airgap works out the best way, tells you why, runs the first backup and repeats it every night.

![Back up page with a system and a backup disk chosen, the plan Airgap made for them and the Back up now button](docs/images/start.png)

- Add a Linux server, vCenter, ESXi host or Proxmox server with its address and a login. A Linux server needs no backup program, only a limited login with a small script that Airgap adds.
- Airgap sets up the destination for you: a disk, a network share or a Backblaze B2 bucket that nobody can delete from before its lock ends.
- A Linux laptop or desktop that is often off can get a backup program that sends its ZFS file systems to Backblaze B2 whenever it is on. Airgap installs, updates and removes that program.
- Backups are encrypted, and only changed data is stored again. Each one can be copied to a second place.
- Get back one file, a whole VM or a whole server, and test a VM restore on an isolated network first.
- Clean up lists old backups no job needs and says what deleting them frees.

To look around first, open `dashboard/mockup.html` in a source checkout. It shows every view with sample data and connects to nothing.

## Try it on Linux

### Install a package

[Airgap 0.2.0-20](https://github.com/heidrickla/airgap-backup-and-recovery/releases/tag/v0.2.0-20) includes the console, backup engine, directory recovery tool and offline guides. The programs install in `/usr/bin`. On a new server, services and timers stay disabled until you configure them. [Upgrading an existing server?](docs/SETUP.md#move-an-existing-installation) Save your configuration and wait for jobs to finish first.

On Debian 13 or Ubuntu 24.04 for x86-64, save the [Debian package](https://github.com/heidrickla/airgap-backup-and-recovery/releases/download/v0.2.0-20/airgap-backup-and-recovery_0.2.0-20_amd64.deb) and its [SHA-256 checksum](https://github.com/heidrickla/airgap-backup-and-recovery/releases/download/v0.2.0-20/airgap-backup-and-recovery_0.2.0-20_amd64.deb.sha256) in the same empty folder. Run these commands there.

```sh
pkg=airgap-backup-and-recovery_0.2.0-20_amd64.deb
sha256sum -c "$pkg.sha256" && sudo apt install "./$pkg"
```

On Arch Linux for x86-64, download the [Arch package](https://github.com/heidrickla/airgap-backup-and-recovery/releases/download/v0.2.0-20/airgap-backup-and-recovery-0.2.0-20-x86_64.pkg.tar.zst) and its [SHA-256 checksum](https://github.com/heidrickla/airgap-backup-and-recovery/releases/download/v0.2.0-20/airgap-backup-and-recovery-0.2.0-20-x86_64.pkg.tar.zst.sha256). Follow the [pacman instructions](docs/ARCH.md).

If the checksum fails, stop and download both files again from the same release.

### Start the Console

After installing either package on a new backup server, open a terminal on it and run the [setup wizard](docs/SETUP.md#connect-the-console).

```sh
sudo airgap-console setup
```

Choose the address you will open in your browser. Airgap can create the HTTPS certificate and a local administrator, or use your existing certificate and OpenID Connect provider. It prepares the service account, folders and permissions, then tests the sign-in page. Open the address it prints, sign in and choose Back up.

Already tried the old setup without an identity provider? [Switch to a local administrator](docs/SETUP.md#finish-a-setup-started-with-an-older-package).

### Build from source

From a checkout with Rust 1.100.1, Cargo and a [C toolchain](docs/SETUP.md#requirements), install the three programs in `~/.cargo/bin`. For server units and offline guides, build the [Debian](docs/SETUP.md#build-from-source) or [Arch Linux](docs/ARCH.md#build-the-package) package instead.

```sh
for crate in engine console tools/airgap-directory; do
    cargo install --locked --path "$crate" || exit 1
done
```

### Check the installation

Run a local CPU benchmark without credentials. The first line reports BLAKE3 throughput in GB/s. This measures hashing in memory. Backup speed also depends on storage and network throughput.

```sh
demo=$(mktemp -d)
AIRGAP_STATE_DIR="$demo" AIRGAP_WORKERS_CONF="$demo/workers.json" RAYON_NUM_THREADS=2 airgap-engine bench-hash
```

[Check the installed commands](docs/SETUP.md#check-the-installed-commands), [configure the Console](docs/SETUP.md#connect-the-console) or [upgrade an existing server](docs/SETUP.md#move-an-existing-installation).

## Your first backup

1. Open Back up and choose Add a system. Type its address and a login. Airgap shows the certificate or host key to accept, makes its own limited access and does not keep an administrator login.
2. Choose where the backups go, or add a disk, a network share or Backblaze B2 there.
3. Read the plan and press Back up now.
4. When it has finished, choose Try getting a file back. For a VM that can only be restored as a whole, the button is See what you can get back.

[Back up a system](docs/INVENTORY.md#back-up-a-system) explains each step. [Linux servers](docs/LINUX-SERVER.md) and [hypervisors](docs/INVENTORY.md#connect-a-hypervisor-by-login) list exactly what Airgap may do on them.

## See and recover everything

[Check which systems are backed up](docs/INVENTORY.md#check-which-systems-are-backed-up) in one list. See how each system is protected, when its latest point was captured and where only application or configuration data is available.

A job can hold many systems. If one is offline, the others finish, and Airgap tries the missed ones again within the backup window. Screenshots use sample data.

![Inventory showing backup methods, capture times, service-only coverage and recovery options for a VMware guest](docs/images/inventory.png)

- [Manage jobs](docs/INVENTORY.md#schedule-and-run-a-backup-job) across vCenter, standalone ESXi, Proxmox, Hyper-V, Docker and workstations. [Membership rules](docs/MEMBERSHIP.md) can enroll new VMs.
- [Keep incremental backups](docs/SYNTHETIC-FULLS.md) with verified synthetic fulls. Before retiring older points, Airgap checks the replacement data and [holds cleanup](docs/SYNTHETIC-FULLS.md#when-cleanup-can-proceed) if it cannot verify a block. You can also start an [independent workstation backup](docs/WORKSTATION-INDEPENDENT-BACKUP.md).
- [Choose storage](docs/INVENTORY.md#primary-storage-and-archive-copies) and schedule archive copies separately. [Clean up old backups](docs/INVENTORY.md#clean-up-old-backups) here and in Backblaze B2 once their locks end.
- [Preserve VMware tenant identity](docs/TENANT-BACKUPS.md), [capture changed volumes](docs/OPENSTACK.md) and [review the workload catalog](docs/WORKLOAD-CATALOG.md).
- [Manage AWS, Azure and Google Cloud](docs/CLOUD.md). Protect RDS, DynamoDB, Redshift, EFS and supported FSx file systems. Track Azure SQL, Cosmos DB, Cloud SQL and Spanner recovery points. Each guide shows which restores run in Airgap and which finish in the provider console.
- Schedule [PostgreSQL logical backups](docs/POSTGRESQL.md), protect [oVirt appliances](docs/OVIRT.md) or [recover selected database records](docs/APPLICATION-RECOVERY.md) to a separate file.
- [Recover a file or a VM](docs/INVENTORY.md#find-a-system-and-recover-a-point), [restore eligible Linux images to OCI](docs/OCI.md), [return a replica](docs/REPLICATION.md) or [rehearse a cleanroom recovery](docs/CLEANROOM.md).
- [Monitor domain controller coverage](docs/WORKLOAD-PROTECTION.md) and [verify Active Directory recovery](docs/DIRECTORY-RECOVERY.md) separately. Check a replacement controller’s readiness before final verification, or repair selected domains and verify replication in both directions.
- [Protect SMB and NFS shares](docs/FILE-SHARES.md), [recover legacy exports](docs/LEGACY-EXPORTS.md) or [stage Kubernetes configuration](docs/KUBERNETES.md). Check volume protection with the CSI provider.

## See what needs attention

[Reports](docs/REPORTS.md) separates overdue backups from systems with incomplete evidence. Open a workload to see the policy, job and recovery point behind its status. Schedule reports or export results for review.

![Protection report for a sample retail site showing the overdue Accounts backup, latest points and daily coverage](docs/images/reports.png)

[Configuration](docs/INVENTORY.md) brings together repository setup, encrypted settings transfers and approvals. [Signed maintenance](docs/UPDATES.md) lets you schedule server patches and update enrolled Airgap binaries on workers.

## Compare coverage

Start with the [Airgap, Veeam and NAKIVO comparison](docs/COMPARISON.md) for differences in capture, recovery and reporting. The [operator guides](docs/README.md) cover platform limits and recovery steps.

[Changelog](CHANGELOG.md) · [Contributing](docs/SETUP.md#contributing) · [MIT license](LICENSE)
