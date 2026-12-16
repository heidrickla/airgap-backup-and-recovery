# Protect Amazon DynamoDB tables

Airgap uses DynamoDB on-demand backups to capture the full table. AWS retains the backup and its data. Airgap stores an encrypted receipt with the account, Region, immutable table ID, backup ARN and AWS capture time. Recovery creates a separate table in the same commercial AWS account and Region. [DynamoDB backup and restore](https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/CreateBackup.html)

## Enroll an active table

Install AWS CLI v2 and prepare a dedicated profile in the connection's `auth_home` as described in [Cloud protection](CLOUD.md). Keep the profile's default ISO 8601 timestamp format. Read the exact, case-sensitive table name and `TableId` from AWS.

```sh
aws dynamodb describe-table --profile airgap-dynamodb --region us-east-1 --table-name Orders_Prod --query 'Table.{Name:TableName,Arn:TableArn,Identity:TableId}'
```

Add the AWS `cloud` block under the connection's `native` configuration. Omit `dynamodb_restore` to enroll for backup and verification only.

```json
{
  "provider": "aws",
  "auth_home": "/var/lib/airgap/cloud/aws",
  "profile": "airgap-dynamodb",
  "account": "111122223333",
  "region": "us-east-1",
  "targets": [
    {"kind": "dynamodb", "name": "Orders_Prod", "identity": "12345678-1234-1234-1234-123456789abc"}
  ],
  "dynamodb_restore": {"prefix": "ddb-recovery"}
}
```

Keep the original connection and table ID binding while its receipts are needed. If a table is recreated under the same name, enroll the new ID under a separate connection to preserve access to the old receipts. Verification and restoration read the backup's recorded source metadata even when the original live table is unavailable. [AWS backup description](https://docs.aws.amazon.com/amazondynamodb/latest/APIReference/API_DescribeBackup.html)

## Scope the AWS role

- For capture and verification, give the profile `dynamodb:DescribeTable` and `dynamodb:CreateBackup` on enrolled table ARNs, plus `dynamodb:DescribeBackup` on those tables' `backup/*` ARNs. Allow `dynamodb:ListBackups` on `*` in the configured Region.
- For recovery, also allow `dynamodb:ListTables` on `*` in that Region, `dynamodb:RestoreTableFromBackup` on the enrolled backups, and `dynamodb:DescribeTable` and AWS's required item operations on `table/ddb-recovery-*` only. AWS lists `BatchWriteItem`, `DeleteItem`, `GetItem`, `PutItem`, `Query`, `Scan` and `UpdateItem` as restore dependencies. Keep production application roles outside the recovery namespace and reserve that namespace for this Airgap connection. Review existing broad allow policies before enabling recovery. Keep table and backup deletion permissions with a separate operator role. [DynamoDB IAM examples](https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/backuprestore_IAM.html), [DynamoDB authorization reference](https://docs.aws.amazon.com/service-authorization/latest/reference/list_dynamodb.html)
- Keep the encryption key used by each backup enabled and available to the AWS service and restoring principal until the last dependent recovery point expires. Customer-managed keys require matching key policy or grant permissions. Airgap uses AWS's same-Region restore defaults. [DynamoDB encryption key use](https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/encryption.usagenotes.html)

## Back up and recover in the console

1. Scan the connection in Inventory, select the table and choose `Back up now` and confirm `Create provider snapshot`, or add it to a backup job. Airgap checks the immutable table ID and waits for AWS to mark the named backup `AVAILABLE`.
2. Open the exact point in Restore or Inventory and choose `Check provider snapshot`. Airgap rereads the AWS backup metadata and compares it with the sealed receipt.
3. Choose `Restore in cloud`, review the displayed AWS account and Region, and enter an unused name beginning with `ddb-recovery-`. The console accepts up to 63 characters using lowercase letters, digits and internal hyphens. Confirm `Create resource`.
4. When AWS reports the new table `ACTIVE` with restore complete, Airgap checks its exact ARN, table ID and originating backup. Use a permitted recovery identity to verify expected records, keys and indexes. Set the required scaling, access policies, monitoring, tags, streams, TTL, deletion protection and point-in-time recovery separately before any application cutover. [AWS restore behavior](https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/pointintimerecovery_restores.html)

![DynamoDB restore with a new table name and a reminder to review resource charges](images/dynamodb.png)

If a write is interrupted, choose `Retry unsuccessful systems` for the original backup run, or retry the same recovery point and destination. Airgap saves request state with its console state and checks AWS before retrying. An unresolved write stays read-only on replay, including after a console restart. Check the AWS backup list or table state and CloudTrail before starting a different request or choosing a new recovery name. Keep the console state with the console installation and use one Airgap writer for the recovery namespace.

Airgap waits up to 10 minutes for a backup to become available. It waits up to two minutes for a new recovery table to appear, then up to one hour for AWS to finish the restore. Each inventory lookup stops after 128 pages or 60 seconds plus the current CLI call. Longer AWS operations can be checked by reopening the same request.

## Retention and scope

Native user backups stay in DynamoDB until deleted and may incur storage and restore charges. Airgap repository retention applies to the encrypted receipts. Those receipts depend on the AWS backup and relevant KMS keys. This workflow covers a whole-table on-demand backup and a standalone recovery table in the configured account and Region. Cross-account or cross-Region recovery, AWS Backup vault retention and immutability, point-in-time selection, item-level recovery and global-table topology are outside this workflow. [DynamoDB native backups](https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/CreateBackup.html), [AWS Backup for DynamoDB](https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/GettingStartedBackupsAWS.html)
