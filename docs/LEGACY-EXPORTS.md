# Recover a legacy platform export

Produce a complete file on the source platform, then [register it](EXPORTS.md#register-a-producer) with the original capture time and a stable workload identity. Use a separate workload for each VM, volume group, archive scope or dataset. In Restore, run Verify and stage a copy. Compare the staged SHA-256 after transfer, then test the file on a compatible isolated target.

## XCP-ng and XenServer

Use `provider` `xcp-ng` or `xenserver`, and `format` `xva`. Quiesce or shut down the guest using the platform's procedure. Export one VM selected by its UUID, with its disks. Check the source VM and VDI list before capture. Wait for the export to finish and separately protect any storage outside the VM export. [XCP-ng xe reference](https://docs.xcp-ng.org/appendix/cli_reference/), [XenServer VM export and import](https://docs.xenserver.com/us/en/xenserver/8/vms/import-export.html)

```sh
xe vm-export uuid=SOURCE_VM_UUID filename=/exports/server.xva metadata=false
```

On the recovery pool, import the staged `.xva` to the isolated storage repository. Record the new VM UUID, check the imported disk count and attach its NICs to an isolated network before boot. Check that the guest boots and can read its application data.

```sh
xe vm-import filename=/restore/server.xva sr-uuid=RECOVERY_SR_UUID preserve=false
```

## AIX

For `provider` `aix`, enroll the root volume group as `format` `mksysb` and each user volume group separately as `savevg`. Quiesce applications, record the volume group and use a private output filesystem with enough space. Capture user volume groups with their filesystems mounted. Protect raw logical-volume data and databases with their own backups. [IBM mksysb](https://www.ibm.com/docs/en/aix/7.2.0?topic=m-mksysb-command), [IBM user-volume-group backup and restore](https://www.ibm.com/support/pages/ibm-aix-howto-instructions-backup-and-restore-user-defined-non-rootvg-volume-group-vg)

```sh
mksysb -i /exports/server.mksysb
savevg -if /exports/datavg.savevg datavg
```

List the recovered `.mksysb` with `lsmksysb -f /restore/server.mksysb` and the `.savevg` with `listvgbackup -l -f /restore/datavg.savevg`. Register the system image as a NIM `mksysb` resource and use a matching SPOT to install a disposable LPAR. Check the target disk selection before starting the installation. Boot it on an isolated network. Restore the user volume group with `restvg` to explicitly selected scratch disks on the isolated host. Check logical volumes, mount paths and application files. [IBM lsmksysb](https://www.ibm.com/docs/en/aix/7.3.0?topic=l-lsmksysb-command), [IBM NIM recovery](https://www.ibm.com/support/pages/mksysb-restore-through-nim)

## Solaris

Use `provider` `solaris` and the format for the artifact produced by the installed release.

| Artifact and format | Produce and check | Test recovery |
|---|---|---|
| Solaris 10 Flash Archive, `flash-archive` | Create a full `.flar` with the release's `flarcreate` procedure. Record kernel architecture and disk layout. Use `flar info` for UFS archives. | Install the recovered archive with the matching Solaris 10 recovery or JumpStart procedure on an isolated system with compatible architecture and disks. Use the ZFS-specific installer procedure for a ZFS-root Flash Archive. Check boot and filesystem contents. [Flash recovery image](https://docs.oracle.com/cd/E23823_01/html/E23803/gkcay.html), [ZFS-root Flash installation](https://docs.oracle.com/cd/E26505_01/html/E37384/githk.html) |
| Solaris 11 Unified Archive, `unified-archive` | Create a recovery archive with `archiveadm create -r /exports/server.uar`. Check the source host, architecture, recovery flag and included systems with `archiveadm info -o SOURCE_HOST,ISA,RECOVERY,SYSTEMS /restore/server.uar`. | Use Automated Installer or compatible boot media for bare-system recovery. For an eligible zone archive, use the archive as the source for a new isolated zone. Check boot, storage and applications. [Unified Archive recovery and deployment](https://docs.oracle.com/cd/E37838_01/pdf/E60984.pdf), [archiveadm manual](https://docs.oracle.com/cd/E88353_01/html/E72487/archiveadm-8.html) |
| ZFS snapshot stream, `zfs-send` | Use a full stream from an existing snapshot, such as `zfs send tank/data@airgap > /exports/data.zfs`. Record the dataset, snapshot and Solaris release. | On a compatible isolated Solaris system, receive the staged file into a new dataset with `zfs receive -u rehearsal/data < /restore/data.zfs`. Check the received snapshot and read representative files after mounting under a scratch path. Protect boot environments and any other required datasets separately. [Oracle ZFS stream types](https://docs.oracle.com/en/operating-systems/solaris/oracle-solaris/11.4/manage-zfs/types-zfs-snapshot-streams.html), [Oracle zfs command](https://docs.oracle.com/cd/E23823_01/html/816-5166/zfs-1m.html) |
