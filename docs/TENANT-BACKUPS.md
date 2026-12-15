# Tenant-aware VMware backups

Use one Inventory connection per tenant scope. The backup server uses two separately provisioned accounts. The management service attests to the scope of each approved guest. vCenter supplies the VM, disks and snapshot. A name alone does not select a workload.

Configure a [secondary VMware connection](NATIVE.md) in [site connections](INVENTORY.md#site-connections). Keep the address and VMware credential tied to vCenter. Use `platform: tenant` and add `native.tenant` next to `native.vmware`. For example, this capture-only connection protects one VM.

```json
{
  "platform": "tenant",
  "address": "vcenter.example.test",
  "credential": "VCENTER_BACKUP",
  "native": {
    "vmware": {"quiesce": true},
    "tenant": {
      "vcenter": "00000000-0000-4000-8000-000000000004",
      "access": "west",
      "control": {
        "provider": "cloud-director",
        "host": "director.example.test",
        "version": "39.0",
        "org": "00000000-0000-4000-8000-000000000005",
        "vdc": "00000000-0000-4000-8000-000000000006",
        "vim_server": "00000000-0000-4000-8000-000000000007"
      },
      "workloads": [{
        "resource": "00000000-0000-4000-8000-000000000001",
        "moref": "vm-35",
        "bios_uuid": "00000000-0000-4000-8000-000000000002",
        "instance_uuid": "00000000-0000-4000-8000-000000000003"
      }]
    }
  }
}
```

Use actual UUIDs in lower case. Enroll the vCenter instance UUID and the resource UUID from the management service. Pin the VM managed object reference, BIOS UUID and instance UUID as a set. Guest moves to another tenant require review and enrollment in the new scope. Import in Inventory, check backup access and add the approved objects to Jobs. Older backups retain their original ownership.

## Management services

- VMware Cloud Director uses the [administrative VM query](https://developer.broadcom.com/xapis/vmware-cloud-director-api/latest/doc/operations/GET-ExecuteQuery.html). It requires one live VM record matching organization, virtual datacenter, registered vCenter and VM reference. Use an API version supported by the installation.
- HPE Morpheus Enterprise uses the [host record](https://apidocs.morpheusdata.com/reference/gethost) for a VMware-backed server. Replace `control` with `{"provider":"morpheus-enterprise","host":"morpheus.example.test","account":12,"zone":34}`. The record must identify the server by UUID and return the expected account, zone and VMware external ID. For Morpheus VM Essentials on another hypervisor, use the [export path](EXPORTS.md).
- VMware Cloud Foundation Automation requires a Supervisor namespace and a [VM Operator object](https://vm-operator.readthedocs.io/en/docs-stable/concepts/workloads/vm/). Set `resource` to its UID, add `vm_name` to the workload, and use a `control` like the example below. The site must enforce the ownership labels and prevent tenant edits to them. Confirm the namespace UID independently. The binding checks the live resource identity and namespace at the Supervisor.

```json
{
  "provider":"vcf-automation",
  "supervisor":"supervisor.example.test",
  "context":"west",
  "org":"west",
  "project":"ledger",
  "namespace":"finance",
  "namespace_uid":"00000000-0000-4000-8000-000000000008",
  "org_label":"site.example/org",
  "project_label":"site.example/project"
}
```

Use your existing secret delivery process. Under `/etc/airgap/tenant-access/`, root provisions an authorization header file named `west.header` for HTTPS queries or a restricted `west.kubeconfig` for Supervisor reads. The stem comes from `access`. Optionally set `trust` for the HTTPS connections to the stem of a dedicated PEM file in that directory. Use private root-owned files with one link. Keep tokens out of site JSON and rotate them before expiration. Install curl for HTTPS or kubectl for the Supervisor connection.

## Recovery boundary

Airgap verifies ownership before and after capture and retains scope in the recovery map. For recovery, configure a VMware restore destination on an isolated network. Replica network overrides are disabled. Test the recovered copy separately before restoring control-plane membership or attaching production networking. The connector does not recreate the tenant portal, rights, billing or network policy. Verify those with the owning service.
