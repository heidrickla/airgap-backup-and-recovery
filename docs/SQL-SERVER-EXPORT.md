# Import a SQL Server backup file

Use a full SQL Server `.bak` produced by your database operator. An Export source labeled `sql-server` can seal the complete file into the encrypted Airgap repository and recover a verified file to private staging. [RDS SQL Server backup copy](CLOUD.md) uses separate provider-hosted snapshots and receipts.

## Prepare and check the file

Generate a full backup to a dedicated file with a recorded source identity and capture time. A one-off backup can use `COPY_ONLY` to avoid changing the normal differential backup base. Use checksums at backup time and close the file before transferring it. For example, on an authorized SQL Server instance use a fresh path accessible to its service account. [SQL Server backup checksums](https://learn.microsoft.com/en-us/sql/relational-databases/backup-restore/enable-or-disable-backup-checksums-during-backup-or-restore-sql-server?view=sql-server-ver17)

```sql
BACKUP DATABASE [Ledger]
TO DISK = N'D:\Airgap\ledger-export.bak'
WITH COPY_ONLY, CHECKSUM;
```

On an isolated SQL Server verification instance, use the native restore commands to select the expected backup set and inspect its database identity, dates and file names. The example selects backup set 1, the position of the only set in a fresh file. Use the actual Position from `HEADERONLY` for media with several sets. This single-file import workflow needs a complete backup set in one file. [SQL Server backup headers](https://learn.microsoft.com/en-us/sql/t-sql/statements/restore-statements-headeronly-transact-sql), [SQL Server verify-only](https://learn.microsoft.com/en-us/sql/t-sql/statements/restore-statements-verifyonly-transact-sql?view=sql-server-ver17)

```sql
RESTORE HEADERONLY FROM DISK = N'D:\Airgap\ledger-export.bak';
RESTORE FILELISTONLY FROM DISK = N'D:\Airgap\ledger-export.bak' WITH FILE = 1;
RESTORE VERIFYONLY FROM DISK = N'D:\Airgap\ledger-export.bak' WITH FILE = 1, CHECKSUM;
```

Check that the backup set is full and belongs to the intended database. Preserve the original capture time. Record the database or deployment identity so a restored clone or replacement receives its own history. Retain any separately protected TDE or backup encryption certificate and key needed for recovery.

## Import and recover

Follow [Register a producer](EXPORTS.md#register-a-producer) with `provider` set to `sql-server` and the workload `format` set to `mssql-bak`. Transfer the verified backup file to the protected intake location. Register it as an ordinary single-link file with the original capture timestamp, then add that workload to a backup job.

The Console verifies the recovered bytes and writes a fresh file into its private staging directory. Use SQL Server's media checks on that file. Rehearse an actual restore to a new database on an isolated instance, specifying new data and log paths using the names from `FILELISTONLY`. Run the database consistency and application checks required for recovery. SQL Server's media verification covers backup readability and available checksums. A successful application rehearsal provides separate recovery evidence.
