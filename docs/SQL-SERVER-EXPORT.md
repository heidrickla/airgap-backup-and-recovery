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

In Restore, select the recovery point and stage it under a fresh name. Copy the resulting `.bak` to a location the recovery SQL Server service can read and compare its SHA-256 with the value reported by Airgap. Repeat the header, file-list and media checks above on that copy.

Restore to a new database on an isolated compatible instance. Replace the example logical file names with those from `FILELISTONLY` and choose unused paths for every data and log file. Use the actual backup-set position. Check database consistency and run an application read against the recovered data. [Restore to a new database](https://learn.microsoft.com/en-us/sql/relational-databases/backup-restore/restore-a-database-to-a-new-location-sql-server?view=sql-server-ver17)

```sql
RESTORE DATABASE [Ledger_Rehearsal]
FROM DISK = N'D:\Airgap\ledger-rehearsal.bak'
WITH FILE = 1, CHECKSUM,
     MOVE N'Ledger' TO N'D:\Airgap\Ledger_Rehearsal.mdf',
     MOVE N'Ledger_log' TO N'D:\Airgap\Ledger_Rehearsal.ldf';
DBCC CHECKDB (N'Ledger_Rehearsal') WITH NO_INFOMSGS;
```
