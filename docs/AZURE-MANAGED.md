# Azure SQL Database and Cosmos DB recovery points

Airgap records existing Azure recovery points and stores encrypted receipts. Azure retains the database data. Verify the receipt before starting a separate, private recovery in Azure.

| Source | Recovery point | Enrollment |
|---|---|---|
| Azure SQL Database | Operator-approved full long-term retention (LTR) backup in the Hot access tier | One live user database on a logical server and its approved backup names |
| Azure Cosmos DB for NoSQL | A specific time within the verified continuous restore window | One live container and the Azure Resource Manager location of its account |

Use the SQL path for online Basic, Standard, Premium, General Purpose, Business Critical and Hyperscale databases. SQL Managed Instance, dedicated SQL pools, short-term SQL point-in-time restore and archived LTR backups require their own recovery workflows. Use the Cosmos path for the continuous 7-day or 30-day tiers. Periodic Cosmos backups, other Cosmos APIs and account-level backups through Azure Backup have separate recovery workflows. [Azure SQL LTR](https://learn.microsoft.com/en-us/azure/azure-sql/database/long-term-retention-overview), [Cosmos continuous backup](https://learn.microsoft.com/en-us/azure/cosmos-db/continuous-backup-restore-introduction), [Cosmos vaulted backup](https://learn.microsoft.com/en-us/azure/backup/backup-azure-cosmos-db-overview)

## Enroll the sources

Install the current Azure CLI in a system executable directory and sign in to the enrolled tenant using the dedicated Entra identity and Azure CLI profile under `auth_home`. SQL enrollment requires ARM read permission on the database and the regional LTR backup resources. Cosmos enrollment requires ARM read permission on the account, database, and container and the regional restorable account inventory, including its child resources. Authorize the Cosmos continuous backup information query and its asynchronous status reads. Keep the Azure restore, policy write and database data permissions in the separate operator identity. [Azure SQL and Cosmos RBAC operations](https://learn.microsoft.com/en-us/azure/role-based-access-control/permissions/databases), [Cosmos restorable account permissions](https://learn.microsoft.com/en-us/azure/cosmos-db/continuous-backup-restore-permissions), [Cosmos backup information API](https://learn.microsoft.com/en-us/rest/api/cosmos-db-resource-provider/sql-resources/retrieve-continuous-backup-information?view=rest-cosmos-db-resource-provider-2025-10-15)

Read the source identities from ARM. Preserve the case and any padding in Cosmos resource IDs. Use a fresh enrollment when a source is replaced.

```sh
subscription=00000000-0000-4000-8000-000000000001
base="/subscriptions/$subscription/resourceGroups/prod/providers"
sql="$base/Microsoft.Sql/servers/prod-sql/databases/orders"
cosmos="$base/Microsoft.DocumentDB/databaseAccounts/orders-docs"
db="$cosmos/sqlDatabases/Inventory"
container="$db/containers/Orders"
az rest --subscription "$subscription" --method get --url "https://management.azure.com$sql?api-version=2025-01-01" --query '{region:location,identity:properties.databaseId}' --output json
az rest --subscription "$subscription" --method get --url "https://management.azure.com$cosmos?api-version=2025-10-15" --query '{region:location,identity:properties.instanceId,tier:properties.backupPolicy.continuousModeProperties.tier}' --output json
az rest --subscription "$subscription" --method get --url "https://management.azure.com$db?api-version=2025-10-15" --query properties.resource._rid --output tsv
az rest --subscription "$subscription" --method get --url "https://management.azure.com$container?api-version=2025-10-15" --query properties.resource._rid --output tsv
```

For SQL, list the database's LTR backups with `az sql db ltr-backup list --subscription "$subscription" --resource-group prod --location eastus --server prod-sql --database orders --output table`. Azure permits backups to be copied into a different database's LTR inventory and does not include the original source ID in ordinary LTR readback. Confirm the source for each backup before adding its complete, exact `name` to `sql_server.backup_names`. Keep names enrolled while their receipts need verification. Scheduled runs advance to newer SQL points after those backup names are approved. [SQL LTR backup inventory](https://learn.microsoft.com/en-us/rest/api/sql/long-term-retention-backups/list-by-resource-group-database?view=rest-sql-2025-01-01), [SQL LTR backup copy](https://learn.microsoft.com/en-us/rest/api/sql/long-term-retention-backups/copy-by-resource-group?view=rest-sql-2025-01-01)

Set `native.cloud` on the connection profile. Choose the maximum age for each source's recovery point and set the job's age objective to suit the application. SQL LTR usually needs a threshold measured in days. Cosmos continuous backup can use a threshold measured in hours. [Azure SQL backup scheduling](https://learn.microsoft.com/en-us/azure/azure-sql/database/long-term-retention-overview), [Cosmos timestamp calculation](https://learn.microsoft.com/en-us/azure/cosmos-db/latest-restore-timestamp-continuous-backup)

```json
{
  "provider": "azure",
  "auth_home": "/var/lib/airgap/cloud/azure",
  "tenant": "00000000-0000-4000-8000-000000000002",
  "subscription": "00000000-0000-4000-8000-000000000001",
  "region": "eastus",
  "targets": [
    {
      "kind": "sql_database",
      "resource_group": "prod",
      "name": "orders",
      "identity": "00000000-0000-4000-8000-000000000003",
      "sql_server": {
        "name": "prod-sql",
        "backup_names": ["55555555-6666-7777-8888-999999999999;131637960820000000;Hot"],
        "max_point_age_hours": 192
      }
    },
    {
      "kind": "cosmos_container",
      "resource_group": "prod",
      "name": "Orders",
      "identity": "PD5DALigDgw=",
      "cosmos_account": {
        "name": "orders-docs",
        "instance_id": "00000000-0000-4000-8000-000000000004",
        "database": "Inventory",
        "database_rid": "CqN+AA==",
        "max_point_age_hours": 4
      }
    }
  ]
}
```

## Record and verify a point

- In Inventory, rescan the connection and choose Record point on the enrolled source or run its scheduled job. SQL selects the newest readable backup among the approved names and reads its exact backup ID. Cosmos uses the container's latest restorable timestamp in the enrolled Region. Airgap checks the live source IDs, the available recovery window, the exact container generation at that timestamp, and the recovery inventory for that time. [SQL exact backup](https://learn.microsoft.com/en-us/rest/api/sql/long-term-retention-backups/get-by-resource-group?view=rest-sql-2025-01-01), [Cosmos recovery inventory](https://learn.microsoft.com/en-us/rest/api/cosmos-db-resource-provider/restorable-sql-resources/list?view=rest-cosmos-db-resource-provider-2025-10-15)
- Use the provider check in Recovery options to revalidate the saved point. The capture time is the time Azure reported for the data. Keep the console state directory across restarts so a retry can reuse its pinned point. A new run can record a newer provider point when Azure makes one available.
- If a new SQL LTR policy has no point, check Azure's available backups. The first copy can take up to seven days. If Cosmos reports an unavailable point, check the continuous backup tier, the container's watermark and its regional restorable account. A new container can take time to reach its first restorable timestamp. A point must remain in the Azure window and its recorded source generation must remain visible to the Airgap check. [SQL LTR availability](https://learn.microsoft.com/en-us/azure/azure-sql/database/long-term-retention-overview), [Cosmos watermark cases](https://learn.microsoft.com/en-us/azure/cosmos-db/latest-restore-timestamp-continuous-backup)

## Restore Azure SQL Database into a private logical server

![Azure SQL point with the approved long-term backup ID, server and database](images/azure-sql.png)

- Check the point in Airgap and match its subscription, Region, server, database, backup name and capture time to the Azure LTR entry. Obtain the exact ARM backup ID with `az sql db ltr-backup show` using those values, or from the SQL LTR backup listing. Use the historical locator to inspect Azure's LTR inventory if the source database was removed. [Azure SQL LTR restore](https://learn.microsoft.com/en-us/azure/azure-sql/database/long-term-backup-retention-configure?tabs=azure-cli&view=azuresql-db)
- Precreate a separate logical server in the same subscription and Region. Disable public network access, approve its private endpoint in the isolated recovery network and verify private DNS. Use a new database name. Make any required TDE key available to the target server before submitting the restore. [SQL private networking](https://learn.microsoft.com/en-us/azure/azure-sql/database/private-endpoint-overview), [Azure SQL backup recovery](https://learn.microsoft.com/en-us/azure/azure-sql/database/recovery-using-backups?view=azuresql)
- From the operator identity, run `az sql db ltr-backup restore --subscription "$subscription" --backup-id "$backup_id" --dest-resource-group isolated --dest-server recovery-sql --dest-database orders-recovered`. Wait for Azure to report the database online. From the isolated recovery client, verify logins, expected schema and data, and application queries before connecting clients.

## Restore a Cosmos container into a private account

![Cosmos DB point with the restorable account ID and precise time in UTC](images/cosmos.png)

- Check the point in Airgap. Match the source account's restorable instance ID, the recorded UTC time, Region, database and container. Use a new, globally unique Cosmos account name in an isolated recovery resource group in the same subscription and Region. [Cosmos restore from a live account](https://learn.microsoft.com/en-us/azure/cosmos-db/restore-account-continuous-backup)
- In Azure, submit a restore with public network access disabled. The ARM request below pins the original account instance and selects just the recorded container. Substitute the values from the checked receipt and enrollment. If you restore using the portal, verify the source instance and selected container before submitting. Set TTL behavior for the recovery exercise. The example disables TTL so records cannot expire during inspection. [Cosmos ARM restore properties](https://learn.microsoft.com/en-us/azure/cosmos-db/continuous-backup-restore-resource-model)

```json
{
  "location": "eastus",
  "kind": "GlobalDocumentDB",
  "properties": {
    "databaseAccountOfferType": "Standard",
    "publicNetworkAccess": "Disabled",
    "locations": [{"locationName": "East US", "failoverPriority": 0, "isZoneRedundant": false}],
    "createMode": "Restore",
    "restoreParameters": {
      "restoreMode": "PointInTime",
      "restoreSource": "/subscriptions/00000000-0000-4000-8000-000000000001/providers/Microsoft.DocumentDB/locations/eastus/restorableDatabaseAccounts/00000000-0000-4000-8000-000000000004",
      "restoreTimestampInUtc": "2026-12-16T00:00:00.051Z",
      "restoreWithTtlDisabled": true,
      "databasesToRestore": [{"databaseName": "Inventory", "collectionNames": ["Orders"]}]
    }
  }
}
```

- Submit the body to the new account's resource ID with [Database Accounts Create or Update](https://learn.microsoft.com/en-us/rest/api/cosmos-db-resource-provider/database-accounts/create-or-update?view=rest-cosmos-db-resource-provider-2025-10-15). Before using the restored data, confirm that public network access is disabled and that the source instance and timestamp match the receipt. Configure and approve a private endpoint, link its private DNS zone and grant only the recovery client the data access it needs. Reapply data-plane access rules and dependencies for the recovery environment. From the isolated client, validate the container's data, partition key and application queries. [Cosmos restore scope and limitations](https://learn.microsoft.com/en-us/azure/cosmos-db/continuous-backup-restore-introduction), [Cosmos private endpoint](https://learn.microsoft.com/en-us/azure/cosmos-db/how-to-configure-private-endpoints)

Restores can incur Azure charges. The receipt preserves point evidence for the Airgap retention period. Azure's LTR policy or continuous backup window determines how long the data remains restorable.
