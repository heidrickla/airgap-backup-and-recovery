# Protect an export or a file share

Choose an export when the source platform already produces a complete backup. Airgap validates the registered workload, original capture time, size and SHA-256 of the export. It seals the data into the engine repository. Test the recovered file with the platform's own importer.

Use the [PostgreSQL logical backup adapter](POSTGRESQL.md) to generate an archive during a scheduled Export job. Use the [oVirt appliance workflow](OVIRT.md) to verify and protect a native VM export from oVirt, RHV, or Oracle Linux Virtualization Manager. Use the [SQL Server file guide](SQL-SERVER-EXPORT.md) to prepare and validate an operator-produced full backup for file import.

## Register a producer

Create separate, root-owned directories with mode 0700 for the spool and recovery. Keep their parents root-owned and closed to other writers. Mount them on persistent filesystems with room for a complete export. Choose one spool per connection. Under [site connections](INVENTORY.md#site-connections), add a connection such as `finance`.

```json
{
  "platform": "export",
  "address": "db.example.test",
  "native": {
    "export": {
      "provider": "postgresql",
      "installation": "west",
      "tenant": "finance",
      "project": "ledger",
      "spool": "/srv/airgap/finance/incoming",
      "recovery": "/srv/airgap/finance/restored",
      "max_age_seconds": 86400,
      "workloads": [
        {"id":"ledger","identity":"cluster-34-database-297","name":"Ledger","format":"pg-custom"}
      ]
    }
  }
}
```

Use a stable identity that changes on replacement. Keep tenant and project values stable. A VCF export also requires `namespace`. See the [catalog](WORKLOAD-CATALOG.md#export-source-labels) for source labels.

After your producer closes the export, run the following with the original capture time in place of the example. Supply a time zone. Use an ordinary single-link file with no group or public write access. Reject partial exports at the producer.

```sh
airgap-console register-export finance ledger 2026-12-15T12:00:00Z /srv/out/ledger.dump
```

The command publishes a verified file and then updates its pointer. A registration does not itself create a backup. Import the connection in Inventory and run Backup now or add the member to a job. Arrange a fresh export before each run. A missing, stale or changed export fails that member. Retain spool files while any reader might use them. The spool and the original export need separate access and retention policies.

## Stage a recovery point

If you omit `recovery`, capture and Verify remain available. To stage a file, select the recovery point and choose an unused name. The point's workload, kind and format must match the current enrollment. If the format has changed, use the original enrollment for that point. Airgap writes a verified copy to the private recovery directory and reports its size and SHA-256. Transfer the file to an isolated target and check it with the producer's restore tool.

| Provider | Enrolled format | Staged extension | Recovery guide |
|---|---|---|---|
| `sql-server` | `mssql-bak` | `.bak` | [SQL Server](SQL-SERVER-EXPORT.md) |
| `smb`, `nfs`, `nas`, `file-server` | `posix-tar` | `.tar` | [File shares](FILE-SHARES.md) |
| `postgresql`, `rds`, `azure-postgresql` | `pg-custom` | `.dump` | [PostgreSQL](POSTGRESQL.md) |
| `ovirt`, `rhv`, `oracle-linux-virtualization` | `ovirt-ova` with disk enrollment | `.ova` | [oVirt appliances](OVIRT.md) |
| `xcp-ng`, `xenserver` | `xva` | `.xva` | [Xen VM appliances](LEGACY-EXPORTS.md#xcp-ng-and-xenserver) |
| `aix` | `mksysb`, `savevg` | `.mksysb`, `.savevg` | [AIX volume groups](LEGACY-EXPORTS.md#aix) |
| `solaris` | `flash-archive`, `unified-archive`, `zfs-send` | `.flar`, `.uar`, `.zfs` | [Solaris recovery archives and datasets](LEGACY-EXPORTS.md#solaris) |
| `kubernetes`, `openshift` | Pinned workload projection | `.json` | [Kubernetes configuration and CSI references](KUBERNETES.md) |

Other provider and format pairs stage as `.bundle`, including earlier oVirt complete-file exports enrolled with the generic `ova` label. The file name follows the saved format and enrollment. For producer files, Verify checks repository bytes. The producer's media checks and an isolated restore establish whether those bytes are recoverable.

## Capture a read-only mount

For `nfs` or `smb`, configure the correct read-only mount on the backup server. Give the workload the exact remote source shown in the backup process's mount table. A local directory left after an unmount cannot substitute for the share.

```json
{
  "id": "engineering",
  "identity": "filer-2-snapshot-share",
  "name": "Engineering files",
  "format": "posix-tar",
  "mount": {
    "directory": "/mnt/engineering",
    "remote": "filer.example.test:/exports/engineering"
  }
}
```

Keep staging outside the mount. Install GNU tar and coreutils. Use an immutable server snapshot for consistent data and track the original snapshot age separately. To preserve the timestamp of an older snapshot, register a prepared archive with that timestamp. The [file-share guide](FILE-SHARES.md) covers mount checks, archive inspection and a restore rehearsal.
