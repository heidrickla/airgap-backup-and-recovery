# Cross-site replication

Airgap prepares stopped replicas from verified native recovery points. Keep both sites reachable for preparation, isolated drills, planned cutover, and return with changes.

## Proxmox VE

Airgap prepares a stopped QEMU VM on a second, independently enrolled Proxmox VE site from an authenticated native recovery point. The console can boot a separate copy with no virtual NIC, perform a planned cutover, and return the workload with changes made at the recovery site. Each prepared copy uses a fresh VMID. The console retains original, previous, drill, and failed partial copies for inspection.

### Configure both sites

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

### Prepare and cut over

1. In Inventory, open Replication and save a plan with the origin VM and recovery site. Airgap checks both sites directly.
2. Prepare a replica with an unused recovery-site VMID. Capture a fresh point or choose an exact native point for the currently serving origin VM. Configure a regular native backup job to keep source points available. Repeat Prepare replica with a fresh VMID to refresh the stopped copy. Airgap reads every byte back from the repository before importing the VM. It inspects the archive for disabled autostart before import and verifies the clone's distinct Proxmox UID, stopped state and disconnected link.
3. Run an isolated drill with a different unused recovery-site VMID. Airgap removes the drill VM's NIC before starting it and confirms the VM is running. Use the Proxmox console for guest checks. Stop drill requests a graceful shutdown and retains the drill VM and the untouched prepared replica.
4. For a planned cutover, coordinate the write freeze, gracefully shut down the origin VM, and check the timestamp of the prepared replica. To include the latest writes, prepare a new replica while the origin VM is stopped. Select Cut over and type the confirmation shown. Airgap checks that the exact origin VM is stopped, disconnects its NIC, sets the Proxmox configuration lock `migrate`, verifies the fence, maps the replica's NIC to the configured recovery bridge, and confirms the replica is running. The original stays stopped and fenced. [Proxmox backup and restore](https://github.com/proxmox/pve-docs/blob/master/vzdump.adoc), [Proxmox VM start and lock implementation](https://github.com/proxmox/qemu-server/blob/master/src/PVE/QemuServer.pm)

![Ledger replica plan showing the serving VM, the prepared recovery copy and the separate drill and cutover actions](images/replication.png)

### Return with changes

Open the plan, select Return with changes, enter a fresh origin-site VMID, and type the requested confirmation. Airgap disconnects the recovery VM's link, requests a graceful shutdown, and captures and verifies its final powered-off point. Airgap fences the recovery VM and restores the final point as a fresh VM at the origin site. It checks the recovery and previous fences before starting the returned copy and verifies the new serving state. The old origin and recovery VMs remain stopped and fenced. Later replication uses the UID of the returned VM and fresh recovery-site VMIDs.

### Recovery from interruptions

Use the plan's pending operation and the console action log to see the last verified state. Resume reuses the durable operation, any verified final point and the pinned identities. It rechecks site identity and fencing before resuming activation. If import did not confirm ownership and the slot is occupied, inspect it in Proxmox and use an unused VMID on Resume. Airgap preserves the uncertain slot and any earlier copies. If a runtime change succeeded but its reply was lost, Resume reconciles the observed state before taking another action.

This is full-copy, operator-driven replication for planned recovery with both sites reachable. Data at cutover is current through the selected prepared point. Return includes the verified final stopped capture. Allow time and storage for full native backup and restore on both paths. PVE configuration locking, network isolation and disabled autostart fence a stopped guest during normal management. Keep root overrides, direct VM starts, manual changes, and external VM orchestration outside the workflow. If either site, an identity or a required fence is unverifiable, Airgap blocks promotion. Recover site access and check both VMs before resuming.

### Proxmox test coverage

An isolated Proxmox VE 9.3.1 node exercised the receiver against a Linux VM with two disks. The test captured the stopped VM, imported a copy, found the same copy on retry, booted a separate drill with its NIC removed and shut it down through the guest agent. It fenced the original VM, promoted the replica, wrote new data, stopped it and imported a fresh capture into a fourth VM. The fourth VM booted with the original and new data. Both older service VMs were still stopped, network-isolated and locked.

The lab used different VMIDs on one disconnected node. Automated fixtures cover coordination between sites. Rehearse the plan with your own storage, bridges, guests and two independent sites before moving a service.

## VMware vSphere

### Configure VMware sites

Enroll two [secondary VMware connections](NATIVE.md#additional-vcenter-and-standalone-esxi) with distinct management instances and physical hosts. Use direct ESXi, vCenter-managed standalone hosts outside clusters, or one of each. On each site, use a connected host outside maintenance mode, its root resource pool, and a datastore accessible from that host. Use exact paths from the endpoint's inventory. With `govc` connected to that endpoint, the command `govc find -i -l -type HostSystem /` lists host paths.

Configure `restore.network` as an isolated standard port group on a switch without physical uplinks or host adapters. Set `replica_network` to the service port group on a separate standard switch. Use port groups without VLAN trunking. Keep the origin VM on the enrolled host with its NIC on that site's service port group.

```json
{
  "platform": "vcenter",
  "address": "vcenter-west.example.test",
  "credential": "VMWARE_WEST",
  "ca_bundle": "/etc/airgap/vmware-west-ca.pem",
  "native": {
    "vmware": {
      "quiesce": true,
      "replica_network": "/RecoveryDC/network/Service",
      "restore": {
        "datacenter": "/RecoveryDC",
        "datastore": "/RecoveryDC/datastore/Recovery disks",
        "folder": "/RecoveryDC/vm/Imported copies",
        "pool": "/RecoveryDC/host/esxi-west.example.test/Resources",
        "host": "/RecoveryDC/host/esxi-west.example.test/esxi-west.example.test",
        "network": "/RecoveryDC/network/Isolated recovery"
      }
    }
  }
}
```

For a direct host, use `"platform": "esxi"` and replace the placement paths with those from that endpoint. In addition to native backup and import permissions, grant the account read access to host networking and AutoStart, permission to edit and remove VM adapters, permission to change VM annotations and advanced settings, and permission to power on imported VMs.

Use an ordinary BIOS VM with persistent VMDKs and one E1000, E1000e, or VMXNET3 adapter on a standard port group. Disable VM AutoStart. Keep templates, HA, Fault Tolerance, externally managed guests, and hardware outside the native OVF backup boundary on separate protection workflows. Plan service routing, DNS, DHCP and licensing for the fresh identity and MAC at each site.

### Prepare, drill and cut over

1. In Inventory, open Replication and save a plan. Select Prepare replica and enter an unused name in the recovery folder. Capture a fresh point or select an exact native point for the serving VM. Airgap reads the bundle back from the repository and verifies the OVF checksums. After import, it checks disk count, VM identity and placement, and confirms that the VM is powered off with its NIC isolated.
2. Select Start isolated drill with another unused name. Airgap imports a separate copy, removes its NIC and confirms it is running. Use the VMware console to check guest boot and application data offline. Shut down the drill from inside the guest, then select Stop isolated drill to verify its stopped state. Airgap retains the drill and the prepared replica.
3. Coordinate the write freeze and shut down the origin from inside the guest. To carry the latest writes, prepare a fresh replica after shutdown. Cut over uses the selected prepared point. Check its timestamp before confirming.
4. Select Cut over and enter the confirmation shown. Airgap verifies the stopped origin, disconnects its NIC, moves it to the isolated port group and records a fence against its VM UUID. It checks the fence before connecting and starting the prepared copy on the recovery service port group. Verify guest health and application access from the intended service network before resuming traffic and writes.

### Return VMware changes

Coordinate another write freeze and shut down the serving recovery VM from inside the guest. Select Return with changes, enter an unused name in the origin folder, and type the confirmation shown. Airgap fences the recovery VM before capturing its final powered-off OVF point. It verifies and imports that point as a fresh origin VM, checks the existing fences, and starts the return copy on the origin service port group. Verify application health and the expected recovery-site writes before resuming service. Airgap retains the former serving VMs stopped and isolated. Future preparations use the returned VM's identity.

For either move, an explicit VMware report of an unclean shutdown blocks the fence. Recover the affected guest and shut it down gracefully before resuming. When VMware omits shutdown cleanliness, the operator's graceful shutdown remains the prerequisite.

### Resume a VMware operation

Check the pending operation and action log for the last verified step, then use Resume operation. Airgap rechecks both sites, the exact VMs and the required fences. It reuses the verified final point and completed import when available. A VMware return stops if the source fence is missing after capture. Keep both guests isolated and check for newer writes before continuing. A new fence alone cannot prove that the data stayed unchanged. If an import left an occupied name without confirming ownership, inspect that VM in VMware and choose a fresh name on Resume. Airgap retains partial and previous copies.

Allow time and storage for a full export, repository verification and import during return. A failure after a planned shutdown can extend the service interruption until Resume completes. During retries, preserve the source's stopped state. The VMware fence relies on verified network isolation, disabled AutoStart and an identity marker. Leave fenced VMs stopped and isolated, and keep manual power and network overrides and external VM orchestration outside the workflow.

### Tested scope

Automated provider fixtures cover a planned VMware return with changes, including a fresh return identity, preserved old copies, refusal after a reported unclean shutdown or a lost fence, and restart after lost import and power-on replies. The test verifies that the recovery site's writes arrive once, with no second import or power-on. Browser tests exercise the plan and actions in Inventory.

Loopback tests with simulated ESXi and vCenter endpoints covered importing an OVF fixture to a selected host, datastore and resource pool, reconfiguring the NIC, disconnecting it for isolation and booting a separate drill with its NIC removed. Both simulators transferred a disk from a running snapshot and confirmed removal of that snapshot while the VM remained powered on.

The stock simulators lack powered-off export and OVF descriptor generation. A separate lab added those operations with a fixed single-disk descriptor, host port group data and an in-memory copy of the transferred disk. Airgap used govc to create a plan, prepare a stopped replica, start and stop an isolated drill and promote the replica. A synthetic write changed the disk at the recovery site. The lab interrupted return after import, before power-on. Resume used the same imported VM. Its disk matched the modified disk byte for byte and both predecessors stayed off.

These tests cover orchestration and data transfer. They do not establish guest bootability or application consistency on physical hosts. Before a production move, rehearse with a disposable guest on both sites and verify guest applications, routing and return data. No production failover was performed.
