# Google Cloud SQL backups

Airgap creates a standard on-demand backup of an enrolled MySQL, PostgreSQL or SQL Server primary instance. Google stores the database backup in the selected location. Airgap stores its receipt in the encrypted repository. The recovery unit is the whole instance. [Google Cloud backup options](https://docs.cloud.google.com/sql/docs/postgres/backup-recovery/backup-options)

## Enrollment

Install the Google Cloud CLI on the backup worker and prepare an operator-controlled home with a named gcloud configuration and account. Use one persistent home for every worker submitting requests for that connection. The worker needs write access to the home to reserve backup submissions. Use the public Google Cloud endpoints and the named account's credentials in this profile. Enable the Cloud SQL Admin API. Grant the backup identity `resourcemanager.projects.get`, `cloudsql.instances.get`, and `cloudsql.backupRuns.create`, `get` and `list`. Use a separate identity for recovery. [Cloud SQL permissions](https://docs.cloud.google.com/sql/docs/postgres/iam-roles)

Add the following `cloud` object under the connection's `native` settings. Cloud SQL and Compute Engine targets can share one connection.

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
      "kind": "cloud_sql",
      "name": "inventory-db",
      "identity": "2026-01-01T15:00:00.001Z",
      "region": "us-central1",
      "backup_location": "us-east1",
      "database_version": "POSTGRES_17"
    }
  ]
}
```

Read the exact `createTime`, region, engine version and backup tier with the enrolled profile. The provider's output-only creation timestamp distinguishes an instance from a later instance with the same name. Capture requires a runnable primary reporting `STANDARD` backup tier. Choose a supported backup storage region or multi-region. [Instance fields](https://docs.cloud.google.com/sql/docs/mysql/admin-api/rest/v1/instances), [backup locations](https://docs.cloud.google.com/sdk/gcloud/reference/sql/backups/create)

```sh
gcloud --configuration=airgap-production --account=backup@example.test --project=example-production sql instances describe inventory-db --format='json(name,region,createTime,databaseVersion,instanceType,state,settings.backupConfiguration.backupTier)'
```

## Capture and check

1. In Inventory, scan the enrolled cloud source. Select the database and add it to a backup job. Run the job or wait for its schedule.
2. Open the point under Native recovery points and select Check provider snapshot. Airgap checks the encrypted receipt, project number, source creation time, exact backup run ID, request description, storage location, engine version and successful completion. Its capture time is the provider's backup start time. Keep the enrolled instance and account accessible for this check. A policy change to the database version or future backup location preserves checks of earlier receipts. [Backup run fields](https://docs.cloud.google.com/sql/docs/mysql/admin-api/rest/v1/backupRuns)
3. After a timeout, choose Retry unsuccessful systems on the same job run. Cloud SQL assigns the backup ID. Airgap reserves each request once in a hidden `.airgap-*.cloud-sql-submitted` file in the connection's home and reads the backup inventory for its unique description. A duplicate description or failed provider state stops the check. If the worker reports an already reserved submission, inspect the instance's backup runs and operations. Retry the same run when the backup appears. Start a new job run only after confirming the previous submission failed or never reached Google. Keep the reservation with the job's retry history. [Manage standard backups](https://docs.cloud.google.com/sql/docs/postgres/backup-recovery/manage-standard-backups)

## Recover to a new private instance

Airgap leaves Cloud SQL recovery to the operator. Google's CLI accepts an existing destination for a numeric backup ID, and the name-based restore accepts both existing and new instances. The CLI documents no condition requiring the target name to be unused. An overwrite can destroy the target database. [Google CLI restore reference](https://docs.cloud.google.com/sdk/gcloud/reference/sql/backups/restore)

1. Check the provider snapshot in Airgap. To read the exact backup ID and request description, use `airgap-engine native-read <snapshot> <new-private-file>` with the operator's repository access. Read the last segment of `points[0].locator` and the `name` field from that JSON receipt.
2. Prepare an empty recovery project with one authorized provisioner, an isolated private VPC and private services access. Restrict public IP assignment by organization policy in the recovery project and limit recovery IAM to this project and the selected source backup. Confirm the separate recovery operator has `cloudsql.instances.create` and `cloudsql.instances.restoreBackup` on the destination and `cloudsql.backupRuns.get` on the source. Retain access to any required customer-managed key. [Cloud SQL recovery](https://docs.cloud.google.com/sql/docs/postgres/backup-recovery/restoring), [Cloud SQL organization policies](https://docs.cloud.google.com/sql/docs/postgres/org-policy/org-policy)
3. In the source project's Cloud SQL Backups page, match the standard backup's source instance, numeric run ID and description to the receipt. For a different destination project, follow Google's cross-project restore procedure. Use the project-level backup name for new-instance CLI settings. Match its `backupRun` resource path and description to the receipt. Set the target project, region, unused instance ID, isolated private network, public IP disabled, and TLS settings explicitly. Confirm the target project is still empty and under the recovery operator's exclusive control. Stop if the backup is ambiguous or the private settings cannot be applied before creation. [Backup resource fields](https://docs.cloud.google.com/sql/docs/mysql/admin-api/rest/v1/Backups), [cross-project restore](https://docs.cloud.google.com/sql/docs/postgres/backup-recovery/restoring), [network override behavior](https://docs.cloud.google.com/sql/docs/postgres/backup-recovery/restore)
4. Wait for the provider operation to finish. Inspect the new instance's project, identity, engine, VPC and addresses. From an authorized host in the recovery network, check database consistency and representative application reads. Keep the recovery network isolated while validating the result.

Standard on-demand backups incur provider storage charges and normally remain until deleted. Configure retained backups before deleting an instance if its backups must survive deletion. Project loss, lost encryption keys or expired retention can make a receipt unusable. Enhanced Backup and DR vaults, point-in-time recovery and database-level exports use separate workflows. [Retention and storage](https://docs.cloud.google.com/sql/docs/postgres/backup-recovery/backup-options)
