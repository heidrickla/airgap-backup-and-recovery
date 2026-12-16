# Azure Files snapshots

Airgap protects classic SMB and NFS shares under `Microsoft.Storage/storageAccounts` in Azure public cloud. The read-only snapshot stays with its source share. Airgap stores an encrypted receipt and verifies the snapshot through Azure Resource Manager. The receipt provides no separate copy of the files.

## Enroll a share

Install the current Azure CLI in a system executable directory. Sign in to the enrolled tenant with the dedicated Entra identity using the Azure CLI profile in the connection's `auth_home`. Keep the profile readable by the console service account. The identity needs these Azure Resource Manager actions.

| Action | Scope |
|---|---|
| `Microsoft.Storage/storageAccounts/read` | Enrolled storage account |
| `Microsoft.Storage/storageAccounts/fileServices/shares/read` | Enrolled storage account, for listing and reading snapshots |
| `Microsoft.Storage/storageAccounts/fileServices/shares/write` | Enrolled share, for creating snapshots |

Use a custom role with these actions. The capture and readback commands use Azure Resource Manager with Entra authentication. Leave account-key listing, share deletion and data access out of the Airgap role. [Azure Storage permissions](https://learn.microsoft.com/en-us/azure/role-based-access-control/permissions/storage)

Use the account's `properties.creationTime` and the share's `systemData.createdAt` as the two identities. Copy the exact timestamp strings. If Azure omits the share's creation timestamp, leave that share unenrolled. A replacement account or share needs a new enrollment. Mount a new NFS share once before capturing snapshots. [Azure storage account properties](https://learn.microsoft.com/en-us/rest/api/storagerp/storage-accounts/get-properties?view=rest-storagerp-2025-06-01), [Azure share properties](https://learn.microsoft.com/en-us/rest/api/storagerp/file-shares/get?view=rest-storagerp-2025-06-01), [Azure NFS snapshots](https://learn.microsoft.com/en-us/azure/storage/files/storage-snapshots-files#nfs-file-share-snapshots)

```sh
subscription=00000000-0000-0000-0000-000000000012
account_id="/subscriptions/${subscription}/resourceGroups/prod/providers/Microsoft.Storage/storageAccounts/inventoryfiles"
share_id="${account_id}/fileServices/default/shares/inventory-share"
az rest --subscription "$subscription" --method get --url "https://management.azure.com${account_id}?api-version=2025-06-01" --query '{region:location,identity:properties.creationTime}' --output json
az rest --subscription "$subscription" --method get --url "https://management.azure.com${share_id}?api-version=2025-06-01" --query systemData.createdAt --output tsv
```

Set `native.cloud` in the connection profile.

```json
{
  "provider": "azure",
  "auth_home": "/var/lib/airgap/cloud/azure",
  "tenant": "00000000-0000-0000-0000-000000000013",
  "subscription": "00000000-0000-0000-0000-000000000012",
  "region": "eastus",
  "targets": [
    {
      "kind": "file_share",
      "resource_group": "prod",
      "name": "inventory-share",
      "identity": "2026-12-15T19:20:21.123Z",
      "storage_account": {
        "name": "inventoryfiles",
        "identity": "2026-12-15T19:12:10.321Z"
      }
    }
  ]
}
```

## Capture and verify

- In Inventory, rescan the cloud connection, select the share and choose Back up now. Confirm Create provider snapshot. Add the enrolled share to a job for scheduled runs.
- Open the point's Recovery options in Inventory and choose Check provider snapshot. Airgap checks the encrypted receipt, the enrolled account and share generations, and the exact provider snapshot timestamp and ETag. [Azure share snapshot listing](https://learn.microsoft.com/en-us/rest/api/storagerp/file-shares/list?view=rest-storagerp-2025-06-01)
- If the share is unavailable, check the configured tenant, subscription, region, generation timestamps and read permissions. If creation times out, check Azure availability and quotas, then use Retry unsuccessful systems on the same job run. Azure stores that request's marker as snapshot metadata. Airgap reuses a single matching snapshot and rejects duplicate markers. If the snapshot is still missing, the [saved request](CLOUD.md#verification-and-retries) prevents a second submission. Check the operation in Azure before starting another job.

## Recover to a private client

![Checked Azure Files recovery point with its storage account and snapshot time in UTC](images/azure-files.png)

- Choose Check provider snapshot in Airgap and wait for it to pass. Reopen the point and match its tenant, subscription, storage account and share to Azure. Use Share snapshot (UTC), including all fractional seconds. Stop if the check failed or the timestamp is missing.
- From the isolated recovery client, confirm the Azure Files hostname resolves to the private endpoint and open the designated source share. For SMB, sign in with an authorized SMB identity and open the matching snapshot using Previous Versions in Windows File Explorer. For NFS, mount the share read-only from the authorized private network and open the matching directory under `.snapshot`. [Private endpoints](https://learn.microsoft.com/en-us/azure/storage/files/storage-files-networking-endpoints), [SMB identity-based access](https://learn.microsoft.com/en-us/azure/storage/files/storage-files-active-directory-overview), [Snapshot access and file recovery](https://learn.microsoft.com/en-us/azure/storage/files/storage-snapshots-files)
- Copy the required files or the full snapshot tree into a newly created, empty directory on the isolated client. Compare file counts and hashes with the read-only snapshot and check any permissions, ownership and timestamps the application requires before handing over the copy.

## Retention

Set the provider retention schedule independently from Airgap's receipt retention. Each classic share supports up to 200 snapshots. Azure bills for incremental storage. Plan snapshot cleanup around the required recovery points. Deleting the storage account or base share removes access to the associated snapshots. Keep the associated encryption keys usable for the entire retention period. [Azure Files snapshot retention and limits](https://learn.microsoft.com/en-us/azure/storage/files/storage-snapshots-files#share-snapshot-limits)
