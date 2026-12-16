# Protect an oVirt virtual machine

Use the native Export to OVA action in oVirt, Red Hat Virtualization (RHV), or Oracle Linux Virtualization Manager (OLVM). Airgap keeps the entire appliance in its encrypted repository and can recover a byte-verified `.ova` for import to a separate VM.

## Enroll and capture

1. Record the VM UUID and the IDs of every attached image disk from the correct Manager, data center, and tenant or project. Use disk IDs from the Manager's disk list. Volume or snapshot UUIDs can change between exports. Use a powered-off guest with all its disks available in the Manager. Direct LUNs, external boot files, and backing chains that need separate images require their own protection.
2. Set up separate private spool and recovery directories as described in [Export connections](EXPORTS.md#register-a-producer). Add the connection to `console.inventory_connections`. Use `ovirt`, `rhv`, or `oracle-linux-virtualization` for the installed Manager. The example uses `engineering` as the Inventory connection ID passed to `register-export`.

```json
{
  "platform": "export",
  "address": "manager.example.test",
  "native": {
    "export": {
      "provider": "ovirt",
      "installation": "lab-manager",
      "tenant": "engineering",
      "project": "lab-datacenter",
      "spool": "/srv/airgap/ovirt/incoming",
      "recovery": "/srv/airgap/ovirt/recovered",
      "max_age_seconds": 86400,
      "workloads": [
        {
          "id": "buildhost",
          "name": "Build host",
          "identity": "10000000-1111-2222-3333-444444444444",
          "format": "ovirt-ova",
          "ovirt_ova": {
            "disk_ids": [
              "20000000-1111-2222-3333-444444444444",
              "20000000-1111-2222-3333-555555555555"
            ]
          }
        }
      ]
    }
  }
}
```

3. In the Manager select Compute, Virtual Machines, the guest, and Export to OVA. Choose a host in the data center and an absolute export directory available from that host. Wait for the successful export event before copying the closed archive into a private location readable by the backup service. The Manager may create and remove a temporary snapshot as part of export. Airgap reads the finished archive and makes no calls to the Manager. [oVirt VM guide](https://www.ovirt.org/documentation/virtual_machine_management_guide/index.html), [RHV VM guide](https://docs.redhat.com/en/documentation/red_hat_virtualization/4.4/html/virtual_machine_management_guide/sect-exporting_and_importing_virtual_machines_and_templates), [Oracle VM guide](https://docs.oracle.com/en/virtualization/oracle-linux-virtualization-manager/admin/admin-vm-tasks.html)
4. Publish the archive with the original capture time and time zone. In Inventory, import the connection and check the VM's backup access. Select Backup now or add the VM to an Export job. Publish a fresh successful appliance before each scheduled job.

```sh
airgap-console register-export engineering buildhost 2026-12-15T12:00:00Z /srv/out/buildhost.ova
```

Airgap checks the native OVF descriptor against the VM UUID, exact expected disk IDs, attached volume references, and standalone QCOW2 members. It preserves optional firmware data in the same archive and checks the entire file's SHA-256 during capture. The spool must be large enough for the appliance, and capture and recovery each need private staging space for a full copy. If registration fails, check the Manager's export event and the VM and disk UUIDs. Update the enrolled disk list when the source disk layout changes, then export a fresh appliance.

## Verify and restore

In Restore, select the point and run Verify. Airgap reads the sealed data, checks the workload and its archive structure, and verifies that the recovered bytes match the captured data. Choose a new name to stage the `.ova`. Earlier complete-file exports keep their original recovery format.

Transfer the OVA to a host available to the target Manager and grant its virtualization service access following the vendor guide. In Compute, Virtual Machines, Import, choose Virtual Appliance (OVA), then select the host and file path. Use a compatible cluster and storage domain, import as a separate VM, and map its NICs to an isolated network before power-on. Check disk count, guest boot and application data there. Airgap's Verify reports archive and byte integrity. The isolated import and boot exercise establishes recoverability on the chosen Manager. [oVirt import procedure](https://www.ovirt.org/documentation/virtual_machine_management_guide/index.html), [RHV import procedure](https://docs.redhat.com/en/documentation/red_hat_virtualization/4.4/html/virtual_machine_management_guide/sect-exporting_and_importing_virtual_machines_and_templates), [Oracle import procedure](https://docs.oracle.com/en/virtualization/oracle-linux-virtualization-manager/admin/admin-vm-tasks.html)
