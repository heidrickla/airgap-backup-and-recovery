# Protect Amazon Redshift

Airgap requests a manual snapshot of an encrypted provisioned cluster or a snapshot of a Serverless namespace. AWS retains the data. Airgap keeps an encrypted receipt, verifies the source and snapshot identifiers and shows the operator which snapshot to use. Recovery takes place in AWS.

## Enroll a warehouse

Set up the [AWS CLI profile](CLOUD.md#managed-credentials-and-inventory) for a single account and Region. In that profile, read the namespace ARN and name for each source.

```sh
aws redshift describe-clusters --cluster-identifier sales-west --query 'Clusters[].{name:ClusterIdentifier,identity:ClusterNamespaceArn}'
aws redshift-serverless get-namespace --namespace-name sales-daily --query 'namespace.{name:namespaceName,identity:namespaceArn}'
```

Place the selected targets in the `cloud` block of the connection's `native` configuration. Replace these example identities with the exact ARNs. Airgap supports lowercase names starting with a letter and finite retention from 1 through 3,653 days. Specify retention on each warehouse. Keep the enrollment for existing recovery points when migrating to a new namespace.

```json
{
  "provider": "aws",
  "auth_home": "/var/lib/airgap/cloud/aws",
  "profile": "airgap-analytics",
  "account": "111122223333",
  "region": "us-east-1",
  "targets": [
    {"kind": "redshift", "name": "sales-west", "identity": "arn:aws:redshift:us-east-1:111122223333:namespace:18d8953e-1111-4260-947b-de30ce111111", "retention_days": 30},
    {"kind": "redshift_serverless", "name": "sales-daily", "identity": "arn:aws:redshift-serverless:us-east-1:111122223333:namespace/18d8953e-2222-4260-947b-de30ce222222", "retention_days": 30}
  ]
}
```

Grant the profile access to describe the enrolled source and list its snapshots. For provisioned clusters it needs `redshift:DescribeClusters`, `redshift:DescribeClusterSnapshots`, `redshift:CreateClusterSnapshot` and permission to tag snapshots. For Serverless it needs `redshift-serverless:GetNamespace`, `redshift-serverless:ListSnapshots`, `redshift-serverless:CreateSnapshot`, `redshift-serverless:TagResource` and `redshift-serverless:ListTagsForResource`. Keep keys and grants available for the entire recovery period. Review provider charges and snapshot quotas. Use a separate recovery role to create destinations. [AWS cluster snapshots](https://docs.aws.amazon.com/redshift/latest/APIReference/API_CreateClusterSnapshot.html) and [Serverless snapshots](https://docs.aws.amazon.com/redshift-serverless/latest/APIReference/API_CreateSnapshot.html) describe the two APIs.

## Capture and verify

1. In Inventory, scan the source and select the warehouse. Choose Back up now or add the warehouse to a scheduled job.
2. Wait for the snapshot to become available. Airgap checks the account, Region, namespace, request tags, time and retention. Preserve the [request state](CLOUD.md#verification-and-retries). Retry the same run after an interrupted request. Review conflicts in AWS before starting another run.
3. Select the recovery point and use Check provider snapshot. Reopen the verified point and compare its snapshot name, source, account, Region and capture time with AWS. Deleting the snapshot, expiring it or changing the checked metadata can invalidate the receipt. A receipt alone cannot recover the warehouse.

## Restore a provisioned cluster

![Verified Redshift cluster point showing the snapshot to match in AWS](images/redshift.png)

Use [Restore from cluster snapshot](https://docs.aws.amazon.com/cli/latest/reference/redshift/restore-from-cluster-snapshot.html) to create a new cluster with a distinct identifier, isolated subnet group and private network access. Confirm ownership, encryption, parameter groups, users and representative query results before admitting clients.

## Restore a Serverless namespace

![Verified Serverless snapshot with the warning about replacing destination data](images/redshift-serverless.png)

Restoring to a Serverless namespace overwrites its data. Create a separate, empty destination namespace and workgroup in an isolated network. Verify the destination ARN differs from every protected source. Review encryption and integration settings before using [the AWS Serverless restore procedure](https://docs.aws.amazon.com/redshift/latest/mgmt/serverless-snapshot-restore.html). Check permissions, schemas and representative data before connecting clients.

The automated tests use synthetic AWS CLI responses. They cover interrupted submissions, retry, changed sources, invalid retention, ambiguous snapshots, expiry and manual recovery instructions. No live AWS capture or restore was performed.
