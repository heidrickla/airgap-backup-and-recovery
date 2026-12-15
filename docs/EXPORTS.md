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

If you omit `recovery`, capture remains available. With a recovery directory, choose a fresh destination name when restoring. Airgap stages the original export with the extension for its enrolled format. Review it and use your vendor's restore procedure to recover to a separate target.

For Kubernetes and OpenShift, use the [workload configuration and CSI projection](KUBERNETES.md).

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

Keep staging outside the mount. Install GNU tar and coreutils. Airgap records the start of the read, checks the mount identity and streams one filesystem with numeric owners, sparse files, ACLs and extended attributes. It stops if the archiver reports skipped members. A live tree can change during the read. Use an immutable server snapshot for consistent data and track the original snapshot age separately. For an older snapshot with a known timestamp, register a prepared file instead to preserve that time. Recover to a private directory, inspect the archive first, then extract into an empty staging area.
