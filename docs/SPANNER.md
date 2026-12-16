# Google Cloud Spanner backups

Airgap creates an on-demand backup of an enrolled Spanner database. Spanner stores the backup in the source instance's project and regions. Airgap saves the verified backup receipt in its encrypted repository. Use a separate Spanner backup copy for a different region or project. [Spanner backup overview](https://docs.cloud.google.com/spanner/docs/backup)

## Enrollment

Install the Google Cloud CLI on the backup worker, enable the Spanner API and configure an operator-controlled gcloud home with a named configuration and account. Use the public Google Cloud endpoints. Give the backup identity `resourcemanager.projects.get`, `spanner.databases.get`, `spanner.databases.createBackup`, `spanner.backups.create`, `spanner.backups.list` and `spanner.backups.get`. Use a separate identity for recovery. [Spanner IAM permissions](https://docs.cloud.google.com/spanner/docs/iam), [backup creation permissions](https://docs.cloud.google.com/spanner/docs/reference/rest/v1/projects.instances.backups/create)

Set `identity` to the exact `createTime` returned by the enrolled profile. Airgap checks the database's full resource name and creation time before submitting a backup. Re-enroll a database recreated under the same name with its new creation time. [Database resource fields](https://docs.cloud.google.com/spanner/docs/reference/rest/v1/projects.instances.databases)

```bash
CLOUDSDK_CONFIG=/var/lib/airgap/cloud/gcp/.config/gcloud gcloud spanner databases describe projects/example-production/instances/ledger-prod/databases/customer_ledger --configuration=airgap-production --account=backup@example.test --project=example-production --format='value(createTime)'
```

Add this `cloud` object under the connection's `native` settings.

```json
{
  "provider": "gcp",
  "auth_home": "/var/lib/airgap/cloud/gcp",
  "configuration": "airgap-production",
  "account": "backup@example.test",
  "project": "example-production",
  "project_number": "1122334455",
  "targets": [
    {
      "kind": "spanner",
      "instance": "ledger-prod",
      "database": "customer_ledger",
      "identity": "2026-01-01T15:00:00.001Z",
      "retention_days": 7
    }
  ]
}
```

Choose `retention_days` from 1 through 30. The backup uses the source database's encryption configuration. Airgap waits for `READY`, then checks the source, point-in-time and expiration metadata through a separate provider read. Google can remove the backup after expiration. The receipt records the backup's identity and binds the expiration reported at capture. Preserve the provider backup and its encryption keys for the required recovery window. [gcloud backup creation](https://docs.cloud.google.com/sdk/gcloud/reference/spanner/backups/create), [backup metadata](https://docs.cloud.google.com/spanner/docs/reference/rest/v1/projects.instances.backups)

Airgap records the submission before calling Spanner. Retry an interrupted job with the same request so Airgap can reconcile its backup name. If Airgap reports a reserved submission and the backup is absent, check Spanner operations and the backup inventory before starting a new job. Keep gcloud configuration separate from [Airgap request state](CLOUD.md#verification-and-retries).

## Recovery

![Spanner recovery details with the instance and database backup name](images/spanner.png)

Use the backup project, instance and ID from the recovery point in Airgap. Describe that backup with the recovery identity and check its full name, source database, `READY` state and expiration. Select an unused destination database name and a destination instance in the backup's project with the same instance configuration, compatible edition and adequate capacity. [Spanner restore requirements](https://docs.cloud.google.com/spanner/docs/backup/restore-backup-overview)

```bash
gcloud spanner backups describe projects/example-production/instances/ledger-prod/backups/"$AIRGAP_BACKUP_ID" --configuration=airgap-recovery --account=recovery@example.test --project=example-production --format=json
gcloud spanner databases restore --source-backup=projects/example-production/instances/ledger-prod/backups/"$AIRGAP_BACKUP_ID" --destination-database=projects/example-production/instances/ledger-recovery/databases/customer_ledger_recovery --configuration=airgap-recovery --account=recovery@example.test --project=example-production
```

Set `AIRGAP_BACKUP_ID` to the backup ID starting with `airgap-` shown for the selected point. Check the restored database, apply its database-level IAM policy, and reconfigure any row deletion policies before connecting applications. Spanner restores data and schema and inherits IAM from the destination instance. Change-stream internal data and pre-split points stay outside the restore scope. [Restore using gcloud](https://docs.cloud.google.com/sdk/gcloud/reference/spanner/databases/restore), [restored database contents and access](https://docs.cloud.google.com/spanner/docs/backup/restore-backup-overview)
