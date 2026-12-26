# Native workload backup

A vCenter, ESXi host or Proxmox server that was [connected by login](INVENTORY.md#connect-a-hypervisor-by-login) already has native backup, and the settings below do not apply to it. For any other source, enable native backup on a [site connection](INVENTORY.md#site-connections). Import the source in Inventory, select a workload, and open Backup access. Choose the native profile and select Save and test. Back up the selected object directly or add it to a managed job. The job result links to its exact recovery point.

## Recovery

From a workload, choose its recovery point and open Recovery options. Inventory also has Native recovery points for finding an older point or one whose workload has been removed. Verify point checks the entire bundle. Restore as copy verifies it again, requires a new destination ID or name, and leaves the copy stopped and isolated. The configured source connection and restore destination must still match the original source. Before commissioning a copy, review its console, configuration, data, and network settings.

Airgap binds each point to the enrolled source, provider instance, and workload identity. A reused name or VMID does not inherit the old point. Native bundles use the encrypted engine repository and its retention policy. When the primary is B2, the job waits for the verified B2 primary commit before reporting success.

The backup server needs its backup disk mounted at `/var/backups/vmimages` with a private, root-owned `restore` directory. A server whose first store the Console put on a share, or beside other data, uses the `restore` directory beside that store. The temporary bundle can be as large as the workload. Size the backup disk and provider spool for full captures and restores, including Docker image and volume archives. Use encrypted filesystems for staging protected data.

## Linux servers

[Linux servers](LINUX-SERVER.md) are read over SSH straight into the encrypted store, so the backup server needs no room for a second copy. Their files can be browsed, downloaded one at a time or restored to a folder.

## Proxmox VE

Use Proxmox VE 9.3 or later. Each guest must already have the UID shown on the guest Summary screen. Configure a native SSH alias for each eligible node, including the chosen restore node. A guest can move among configured nodes. The inventory connection discovers the current node, and the receiver checks the guest UID and cluster before capture. A standalone source uses the provider's cluster ID from its node entry in `/cluster/status`. A standalone node that omits this field uses a scoped fingerprint of its installation ID. [Proxmox cluster ID documentation](https://lore.proxmox.com/pve-devel/20261119191914.2336934-39-t.lamprecht@proxmox.com/).

```json
{
  "platform": "proxmox",
  "address": "pve.example.test",
  "ssh": "pve-inventory",
  "native": {
    "nodes": {
      "pve-a": "pve-a-airgap",
      "pve-b": "pve-b-airgap"
    },
    "restore_node": "pve-b",
    "restore_storage": "local-lvm"
  }
}
```

Copy the matching `airgap-console` binary to the provider node and create a private, root-owned spool with protected parent directories. Set one dedicated, host-key-pinned [SSH alias](INVENTORY.md#ssh-inventory) per node. Its authorized key needs a forced command.

```text
restrict,command="/usr/bin/airgap-console native-request proxmox /srv/airgap-spool" ssh-ed25519 PUBLIC_KEY
restrict,command="/usr/bin/airgap-console native-request proxmox /srv/airgap-spool local-lvm" ssh-ed25519 PUBLIC_KEY
```

Use the first form on capture-only nodes. Use the second on the configured restore node with the permitted storage ID. For capture-only enrollment, omit both restore settings. The backup server needs `zstd` to validate the received archive stream.

Airgap uses `vzdump` snapshot mode to capture guest configuration and its included disks. Keep all required disks and container mount points enrolled in Proxmox storage with backup enabled. Guests with external drives, excluded mount points, attached host devices, detached volumes, or custom host configuration must have those dependencies addressed before capture. Snapshot behavior follows the guest and storage backend. A restored VMID must be unused in the cluster. Proxmox assigns a new UID and MAC addresses. Airgap disables automatic startup and disconnects every restored network link. [Proxmox VE backup and restore](https://github.com/proxmox/pve-docs/blob/master/vzdump.adoc)

For a running QEMU guest with a working guest agent and supported disks, [coordinated storage capture](PROXMOX-STORAGE.md) also records the freeze result and the storage used by each disk. [Planned replication](REPLICATION.md) needs a separate bridge setting and the ability to fence the old VM before promotion.

In an isolated Proxmox VE 9.3.1 lab, a stopped unprivileged LXC container was backed up and restored to a new VMID. The copy had a new UID and MAC, a disconnected link and automatic startup disabled. Its file contents, mode and symbolic link matched the original. If Proxmox reports a permission error during an unprivileged backup, check that the container's mapped user can traverse the provider's temporary directory. Keep the Airgap spool private.

## Docker

Use a standalone Linux Docker Engine with a stable daemon ID, a local Unix socket at `/var/run/docker.sock`, and `curl` on the provider host. Use a local utility image that contains GNU tar at `/usr/bin/tar`. Pin the utility image by its complete local `sha256:` ID. The receiver starts the utility with networking disabled and only the selected volume mounted. It never pulls the image during backup or restore.

```json
{
  "platform": "docker",
  "address": "containers.example.test",
  "ssh": "docker-inventory",
  "native": {
    "ssh": "docker-airgap"
  }
}
```

Provision the binary, an independent pinned SSH alias, and a private root-owned spool with protected parents. Set the authorized key's forced command to the Docker receiver. Replace the example image ID with the installed utility image ID.

```text
restrict,command="/usr/bin/airgap-console native-request docker /srv/airgap-spool sha256:0000000000000000000000000000000000000000000000000000000000000000" ssh-ed25519 PUBLIC_KEY
```

Stop the container and all Docker workloads sharing its volumes for the duration of the operation. Keep the local volumes free of direct host writers while the job runs. The bundle includes container and host configuration, the image with the container's writable filesystem, and a separate archive for each plain local named or anonymous volume. Bind mounts, external or driver-configured volumes, tmpfs, and Swarm-managed containers require a separate protection workflow. Configuration can contain credentials. Keep the repository key and staging disk access restricted. [Docker commit](https://docs.docker.com/reference/cli/docker/container/commit/), [Docker volume backup](https://docs.docker.com/engine/storage/volumes/#back-up-restore-or-migrate-data-volumes)

Restore enters a new container name on the enrolled daemon and creates new volumes for its copied data. The copy keeps the image configuration, environment, command, mount destinations, and supported limits. It starts with no network, published ports, restart policy, host device mappings, or orchestration labels. Use the retained source configuration when commissioning a copy into a production network. [Docker Engine API](https://docs.docker.com/reference/api/engine/version/v1.46/)

For Compose workloads, use an engine that saves a single untagged image with both OCI and Docker manifests. The receiver removes the project's labels from the staged image and container request, preserving the saved point and user labels. An unsupported image layout stops the restore before import. After recovery, confirm that `docker compose ls -a` still lists only the original projects and inspect the copy before connecting it to a network.

A disposable Linux VM tested Docker Engine 29.7.2 and Compose 2.40.3 with both the containerd and classic overlay2 image stores. The test captured a stopped container, changed the source volume, read the encrypted point back, and restored a new stopped copy. It checked the writable layer, two volumes, permissions, owners, symlinks, network isolation, project membership and refusal to overwrite an existing name. The test did not run a production application.

## Additional vCenter and standalone ESXi

The backup server needs [`govc`](INVENTORY.md#govc) with snapshot export, which version 0.55.1 has. Configure a secondary VMware connection with a dedicated account and a CA bundle. Airgap uses that server's inventory identity, VM managed-object reference, and VM UUID. The provider account needs to read the VM and snapshot properties, export the VM, and create and remove its backup snapshot. Restore also needs rights to import into the configured folder, resource pool, and datastore, use the isolated port group, and disconnect the new VM's virtual adapters.

```json
{
  "platform": "vcenter",
  "address": "secondary-vcenter.example.test",
  "credential": "VCENTER_SECONDARY",
  "ca_bundle": "/etc/airgap/secondary-vcenter-ca.pem",
  "native": {
    "vmware": {
      "quiesce": true,
      "restore": {
        "datacenter": "/RecoveryDC",
        "datastore": "/RecoveryDC/datastore/Recovery disks",
        "folder": "/RecoveryDC/vm/Imported copies",
        "pool": "/RecoveryDC/host/Recovery cluster/Resources",
        "host": "/RecoveryDC/host/Recovery cluster/recovery-host.example.test",
        "network": "/RecoveryDC/network/Isolated recovery"
      }
    }
  }
}
```

For a direct host connection, set `platform` to `esxi` and use its inventory paths. The host's managed-object and hardware UUID evidence come from that endpoint. Omit `restore` for a capture-only connection. Use a port group with no production uplinks for restored copies.

For a running VM, Airgap creates a disk-only snapshot, exports its disks through VMware's NFC lease, and removes the temporary snapshot. The VM stays running. If the site enables quiescing and VMware Tools is running, Airgap requests guest quiescing. A point is labeled Guest-quiesced only when the provider confirms it. Other running points are Crash-consistent. A powered-off source is exported directly. [VMware snapshot export API](https://developer.broadcom.com/xapis/vsphere-web-services-api/latest/vim.vm.Snapshot.html), [VMware OVF manager](https://developer.broadcom.com/xapis/vsphere-web-services-api/latest/vim.OvfManager.html)

On a site connection, use this path for ordinary BIOS guests with persistent VMDKs. A system [connected by login](INVENTORY.md#connect-a-hypervisor-by-login) also takes EFI guests: Airgap reads the `.nvram` file with the boot entries from the datastore, stores it with the disks and puts it beside the restored VM. Keep vTPM guests, and EFI guests on a site connection, encrypted VMs, passthrough hardware, raw or shared disks, and workloads with custom OVF guest properties on a protection path that supports their additional state. Airgap checks the exported descriptor against the disk and adapter inventory, verifies each SHA-256 member, and imports a new VM with power off. It maps the adapters to the isolated port group and verifies that they are disconnected and disabled at power on. Allow space for both the exported files and the verified bundle during staging.

## Troubleshooting

| Symptom | Check |
|---|---|
| Native access is unavailable | Rescan the source. Confirm the original daemon or cluster, a configured node alias, and the provisioned forced command. For Docker, confirm the container and its volume users are stopped. |
| Backup staging failed | Check the backup mount, free capacity, and the private spool on the provider. Native capture requires space for a complete bundle. |
| Restore was not confirmed | Inspect the entered VMID or name with the provider. A stopped partial copy may reserve the destination. Use a distinct unused destination or resolve the partial copy before retrying. |
| VMware snapshot cleanup was not confirmed | Find the specific snapshot named in the job result on the stated VM. Verify that it belongs to that attempt before removing it. |
