# Protect Amazon EFS and FSx file systems

Airgap requests on-demand file-system backups in AWS Backup. AWS keeps the backup data in the configured account and Region. Airgap saves the source ARN, recovery point ARN, vault ARN and provider capture time in its encrypted receipt.

| File system | Inventory target kind | Recovery destination |
|---|---|---|
| Amazon EFS Regional or One Zone | `efs` | New EFS file system in an isolated network |
| Amazon FSx for Windows File Server | `fsx_windows` | New file system with compatible deployment and directory settings |
| Amazon FSx for Lustre, persistent and without a linked data repository | `fsx_lustre` | New file system with compatible deployment and storage settings |
| Amazon FSx for OpenZFS | `fsx_openzfs` | New file system with explicit network, security group and key settings |

Use a commercial AWS Region that supports the selected service and deployment. AWS Backup protects FSx for NetApp ONTAP at the volume level, which uses a separate resource and recovery workflow. [AWS Backup regional availability](https://docs.aws.amazon.com/aws-backup/latest/devguide/backup-feature-availability.html), [FSx for ONTAP volume backups](https://docs.aws.amazon.com/fsx/latest/ONTAPGuide/using-backups.html)

## Enroll file systems

Install AWS CLI v2 and configure a dedicated profile under the connection's `auth_home`. Use the default ISO 8601 timestamp format. Read each file system's ID and ARN from the account and Region you will enroll. [Cloud protection](CLOUD.md#aws), [AWS CLI v2 timestamps](https://docs.aws.amazon.com/cli/latest/userguide/cliv2-migration-changes.html#cliv2-migration-output-parsing)

```sh
aws efs describe-file-systems --profile airgap-files --region us-east-1 --file-system-id fs-c7a0456e --query 'FileSystems[].{Id:FileSystemId,Arn:FileSystemArn,State:LifeCycleState}'
aws fsx describe-file-systems --profile airgap-files --region us-east-1 --file-system-ids fs-abcdef01234567890 --query 'FileSystems[].{Id:FileSystemId,Arn:ResourceARN,Type:FileSystemType,State:Lifecycle}'
aws backup describe-backup-vault --profile airgap-files --region us-east-1 --backup-vault-name Airgap-Files
```

Add the `cloud` block under the connection's `native` configuration. Set `files_backup.vault` to an existing standard AWS Backup vault and `files_backup.iam_role_arn` to the full ARN of an AWS Backup service role in the same account.

```json
{
  "provider": "aws",
  "auth_home": "/var/lib/airgap/cloud/aws",
  "profile": "airgap-files",
  "account": "111122223333",
  "region": "us-east-1",
  "targets": [
    {
      "kind": "efs",
      "name": "fs-c7a0456e",
      "identity": "arn:aws:elasticfilesystem:us-east-1:111122223333:file-system/fs-c7a0456e"
    },
    {
      "kind": "fsx_windows",
      "name": "fs-abcdef01234567890",
      "identity": "arn:aws:fsx:us-east-1:111122223333:file-system/fs-abcdef01234567890"
    }
  ],
  "files_backup": {
    "vault": "Airgap-Files",
    "iam_role_arn": "arn:aws:iam::111122223333:role/service-role/AirgapBackup"
  }
}
```

Give the profile `elasticfilesystem:DescribeFileSystems` and `backup:ListTags` for EFS or `fsx:DescribeFileSystems` and `fsx:ListTagsForResource` for FSx. Add `fsx:DescribeDataRepositoryAssociations` for Lustre. Allow `backup:DescribeBackupVault`, `backup:StartBackupJob`, `backup:DescribeBackupJob` and `backup:DescribeRecoveryPoint` in the configured Region. Grant `iam:PassRole` for the exact service role with `iam:PassedToService` set to `backup.amazonaws.com`. Give that role AWS Backup trust and the source, backup, tag and KMS permissions required for its file systems. Keep restore access with the operator. [AWS Backup service roles](https://docs.aws.amazon.com/aws-backup/latest/devguide/iam-service-roles.html), [AWS Backup authorization](https://docs.aws.amazon.com/service-authorization/latest/reference/list_backup.html), [Backup tag permissions](https://docs.aws.amazon.com/aws-backup/latest/devguide/access-control.html#access-control-copy-tags), [FSx tags](https://docs.aws.amazon.com/cli/latest/reference/fsx/list-tags-for-resource.html)

Airgap omits a deletion lifecycle from the backup request. Use a vault policy that accepts an on-demand point with that lifecycle. Keep the AWS recovery point, its `AirgapPoint` request tag and its encryption keys for the life of the Airgap receipt. AWS manages vault retention and encryption. [AWS Backup vault settings](https://docs.aws.amazon.com/aws-backup/latest/APIReference/API_DescribeBackupVault.html), [AWS Backup encryption](https://docs.aws.amazon.com/aws-backup/latest/devguide/encryption.html)

## Capture and check a point

Scan the connection in Inventory, select the file system and choose `Back up native workload` or add it to a backup job. The availability check reads the file system and vault. If AWS denies the request, check the exact profile, account, Region, vault policy, service role and allowed KMS keys. A Lustre source must use a persistent deployment and have an empty data repository association inventory.

Airgap polls for up to ten minutes for AWS to complete the job and expose the exact point. A lookup already in progress can finish after that window. Choose `Retry unsuccessful systems` on the original run when AWS is still working or a response was lost. Airgap reuses the saved job ID or sends the same AWS idempotency token with the same request parameters. Keep the console's state directory with the installation. [AWS Backup job API](https://docs.aws.amazon.com/aws-backup/latest/APIReference/API_StartBackupJob.html)

Use `Check provider snapshot` on the exact point. Airgap rereads the point in its original vault, checks its file-system lineage and request tag, and compares its provider timestamp with the receipt. Keep the connection's file-system and vault enrollment while you need the historical receipt. The check verifies provider metadata. Use an isolated restore to check file data and permissions.

## Recover in AWS Backup

![EFS recovery point with the AWS account, Region, vault and ARN](images/aws-files.png)

In the AWS Backup console, switch to the account and Region shown on the verified point. Open the displayed vault, find the exact recovery point ARN and choose Restore. Select the operator's restore role and a new isolated file system with the intended keys and network access.

- For EFS, choose full or item-level recovery into the new file system. Configure private mount targets and verify data, ownership and modes from the recovery directory before copying files. [Restore EFS](https://docs.aws.amazon.com/aws-backup/latest/devguide/restoring-efs.html)
- For FSx, check the required subnet, security groups and file-system-specific settings. For Windows, confirm the directory configuration before submitting the restore. For Lustre and OpenZFS, select compatible storage and deployment options. Confirm the restored file system and check file data and access from an isolated client before connecting any workload. [Restore FSx](https://docs.aws.amazon.com/aws-backup/latest/devguide/restoring-fsx.html)

## Local checks

The Rust test fixture covers read-only inventory, source and vault checks, capture and retry, recovery point identity and time, and operator recovery references. It exercises EFS plus FSx Windows, persistent Lustre and OpenZFS response shapes through the console's cloud adapter. The fixture scope is the AWS CLI contract. A recovery rehearsal requires an AWS account, vault, sample file systems and an isolated restore destination.
