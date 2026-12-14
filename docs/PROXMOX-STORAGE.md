# Coordinated Proxmox VM storage backups

A coordinated recovery point groups the snapshot-time Proxmox configuration and all admitted VM disks in one verified VMA archive. The VM can use several supported storage types in the same point. The running guest is thawed as soon as the storage snapshot task completes. All disk reads then come from immutable snapshots.

## Enroll a source

Provision the native Proxmox receiver and host-pinned SSH aliases as described in [Native workload protection](NATIVE.md). On each enrolled Proxmox VE node, add `--coordinated-storage` at the end of the restricted key's forced command. Include the restore storage before the flag when this key also permits restore. For example, the forced command can be `/usr/bin/airgap-console native-request proxmox /srv/airgap-spool recovery --coordinated-storage`. For [replication](REPLICATION.md), put the bridge after the restore storage and before the final flag, for example `native-request proxmox /srv/airgap-spool recovery vmbr7 --coordinated-storage`. Use the same private staging directory for that node’s Airgap keys so two captures of one guest cannot overlap.

Set `"coordinated_storage": true` in the controller source profile's `native` object. Each QEMU VM in that profile then uses coordinated storage capture when its native route is selected. LXC guests keep their native container route. The node needs Proxmox guest UID reporting, `vma create -d format=raw:…`, `qemu-img`, Zstandard, systemd timers and the utilities for the storage it serves. The receiver flag authorizes the operations for that key. The controller setting selects the capture method.

In Console Inventory, select the VM and use Backup access to test Proxmox VE coordinated storage backup. Start a backup from the workload or include it in a Backup jobs schedule. In Inventory, open the VM's Native recovery points or follow the completed point from the job receipt. The point shows its consistency, disk count, and storage types.

## Capture and restore

- Ceph RBD userspace images, local LVM-thin logical volumes and local ZFS zvols are supported. A configuration may include a managed EFI disk and an empty virtual CD drive. Storage must expose the expected snapshot of every attached volume. The check refuses excluded or shared disks, passthrough, TPM state, external media, cloud-init configurations, kernel RBD mappings, non-thin LVM, filesystem image files, and unrecognized layouts.
- A powered-off guest records Powered off. A running guest records Guest filesystems quiesced only when a reachable QEMU Guest Agent acknowledges freezing at least one filesystem, the Proxmox snapshot task recognizes the freeze, and the agent confirms thaw. The running-guest snapshot coordination deadline is 25 seconds. A separate local timer attempts thaw after 35 seconds if the receiver stalls. Failed thaw or cleanup suppresses the recovery point. The action log identifies the guest and the owned snapshot when operator recovery is needed.
- Temporary ZFS readers are read-only clones with an origin and ownership marker. Airgap removes those readers before deleting its own Proxmox snapshot. The compressed VMA is verified against the snapshot's disk names and sizes and its configuration files before the repository handles it. The encrypted repository reads back the complete bundle before it publishes the point.
- Verify point reads the stored archive and validates its digest. Restore as copy requires a different, free VMID and the preconfigured restore node and storage. Proxmox imports a configuration that disables host auto-start and lowers all guest network links before the copy exists. The VMA also preserves the original configuration. Proxmox allocates independent disks. The console confirms a different guest UID, a stopped guest and disabled network links.

Filesystem quiescence describes the guest agent's filesystem state. Application-specific hooks and freeze limits are governed by the guest and its agent. If a guest agent or storage topology fails the eligibility check, change the VM configuration or use a different supported backup route for that workload.

### Tested scope

An isolated Proxmox VE 9.3.1 lab captured a stopped VM on LVM-thin and ZFS, then a running Linux VM with one disk each on LVM-thin, ZFS and Ceph RBD. The QEMU guest agent reported thawed after capture. The source stayed online. The test checked snapshot cleanup, verified the VMA, stored it in an encrypted Airgap repository and restored it to a fresh, stopped VM on LVM-thin. Its disk contents matched, the UID and MAC changed, and the network link and automatic startup remained off.

The lab used nested KVM and a single Ceph node. Rehearse on your own hardware before relying on cluster failover, production load or application-specific quiescence.

Sources for operators include the [Proxmox VE Administration Guide](https://pve.proxmox.com/pve-docs/pve-admin-guide.html), [Proxmox guest snapshot implementation](https://github.com/proxmox/pve-guest-common/blob/master/src/PVE/AbstractConfig.pm), and [QEMU Guest Agent protocol](https://www.qemu.org/docs/master/interop/qemu-ga-ref.html).
