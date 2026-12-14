# Cross-site Proxmox VE replication

Airgap prepares a stopped QEMU VM on a second, independently enrolled Proxmox VE site from an authenticated native recovery point. The console can boot a separate copy with no virtual NIC, perform a planned cutover, and return the workload with changes made at the recovery site. Each prepared copy uses a fresh VMID. The console retains original, previous, drill, and failed partial copies for inspection.

## Configure both sites

Use two distinct Proxmox VE 9.3 or later instances with reachable management connections. Follow the [native Proxmox setup](NATIVE.md#proxmox-ve) on both. The origin VM must be on the origin site's configured restore node. A replica plan pins the enrolled sources, Proxmox instance identities, nodes, and connection profiles. Moving the VM to another node or changing a pinned profile pauses the operation until site access and state have been reconciled.

Set `replica_bridge` in each site's `native` profile to the existing active Proxmox bridge that should carry service traffic at that site. Use a restore storage that supports VM images and has room for full copies. This is an example of the native section at the recovery site.

```json
{
  "nodes": { "pve-west": "pve-west-airgap" },
  "restore_node": "pve-west",
  "restore_storage": "local-lvm",
  "replica_bridge": "vmbr7"
}
```

On each node, put the configured bridge immediately after the restore storage in the key’s forced command. If the same key also enables [coordinated storage snapshots](PROXMOX-STORAGE.md), put `--coordinated-storage` last. Use a dedicated SSH key and pinned host key for each site. The receiver checks the storage and bridge in every replica control request against the forced command.

```text
restrict,command="/usr/bin/airgap-console native-request proxmox /srv/airgap-spool local-lvm vmbr7" ssh-ed25519 PUBLIC_KEY
```

Use an ordinary QEMU VM with one bridged, untagged NIC at `net0`, no pending Proxmox configuration, no Proxmox HA membership, and Start at boot disabled. Keep the guest on its pinned node during the workflow. Include all application disks in the native backup and keep dependencies such as application credentials and networking available at both sites. Airgap refuses external or omitted disks, host device access, VirtioFS, and external cloud-init fragments. Provision service routing, DNS and DHCP for the newly assigned MAC and identity before moving traffic. Airgap verifies the Proxmox VM state and configured link. Verify guest and application health separately. [Proxmox QEMU guest settings](https://github.com/proxmox/qemu-server/blob/master/src/PVE/QemuServer/Network.pm), [Proxmox network configuration](https://github.com/proxmox/pve-docs/blob/master/pve-network.adoc)

## Prepare and cut over

1. In Inventory, open Replication and save a plan with the origin VM and recovery site. Airgap checks both sites directly.
2. Prepare a replica with an unused recovery-site VMID. Capture a fresh point or choose an exact native point for the currently serving origin VM. Configure a regular native backup job to keep source points available. Repeat Prepare replica with a fresh VMID to refresh the stopped copy. Airgap reads every byte back from the repository before importing the VM. It inspects the archive for disabled autostart before import and verifies the clone's distinct Proxmox UID, stopped state and disconnected link.
3. Run an isolated drill with a different unused recovery-site VMID. Airgap removes the drill VM's NIC before starting it and confirms the VM is running. Use the Proxmox console for guest checks. Stop drill requests a graceful shutdown and retains the drill VM and the untouched prepared replica.
4. For a planned cutover, coordinate the write freeze, gracefully shut down the origin VM, and check the timestamp of the prepared replica. To include the latest writes, prepare a new replica while the origin VM is stopped. Select Cut over and type the confirmation shown. Airgap checks that the exact origin VM is stopped, disconnects its NIC, sets the Proxmox configuration lock `migrate`, verifies the fence, maps the replica's NIC to the configured recovery bridge, and confirms the replica is running. The original stays stopped and fenced. [Proxmox backup and restore](https://github.com/proxmox/pve-docs/blob/master/vzdump.adoc), [Proxmox VM start and lock implementation](https://github.com/proxmox/qemu-server/blob/master/src/PVE/QemuServer.pm)

## Return with changes

Open the plan, select Return with changes, enter a fresh origin-site VMID, and type the requested confirmation. Airgap disconnects the recovery VM's link, requests a graceful shutdown, and captures and verifies its final powered-off point. Airgap fences the recovery VM and restores the final point as a fresh VM at the origin site. It checks the recovery and previous fences before starting the returned copy and verifies the new serving state. The old origin and recovery VMs remain stopped and fenced. Later replication uses the UID of the returned VM and fresh recovery-site VMIDs.

## Recovery from interruptions

Use the plan's pending operation and the console action log to see the last verified state. Resume reuses the durable operation, any verified final point and the pinned identities. It rechecks site identity and fencing before resuming activation. If import did not confirm ownership and the slot is occupied, inspect it in Proxmox and use an unused VMID on Resume. Airgap preserves the uncertain slot and any earlier copies. If a runtime change succeeded but its reply was lost, Resume reconciles the observed state before taking another action.

This is full-copy, operator-driven replication for planned recovery with both sites reachable. Data at cutover is current through the selected prepared point. Return includes the verified final stopped capture. Allow time and storage for full native backup and restore on both paths. PVE configuration locking, network isolation and disabled autostart fence a stopped guest during normal management. Keep root overrides, direct VM starts, manual changes, and external VM orchestration outside the workflow. If either site, an identity or a required fence is unverifiable, Airgap blocks promotion. Recover site access and check both VMs before resuming.
