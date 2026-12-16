# Direct restore to Oracle Cloud Infrastructure

Restore a verified local engine point to a new private OCI virtual machine from Restore or from the engine CLI. Airgap imports a standalone QCOW2 boot disk into a private custom image and launches a compute instance from that image. OCI can charge for transfer, object storage, the custom image, the boot volume, and the instance. Confirm each restore before it transfers the disk.

## Prepare the recovery target

- Choose a dedicated OCI compartment directly under the tenancy. Create a private Standard Object Storage bucket in it with versioning disabled and no preauthenticated requests.
- Prepare an isolated VCN and private IPv4 subnet in the compartment. Use a subnet route table with no routes and keep the VCN isolated from production services. Airgap checks the compartment, VCN, subnet, availability domain and route table, then requests a single VNIC with public IPv4 and IPv6 assignment disabled.
- Install the OCI CLI, `qemu-img`, and `virt-inspector` on the engine host. Configure the existing OCI API-key profile in an operator-controlled private directory. Keep key material in the profile and credential storage. Give the profile read access to the tenancy, availability domains, compartment, network and bucket, and the permissions for staging objects, importing images, launching instances and reading their VNICs. Grant conditional staging-object deletion only if the target enables it.
- Prepare an approved single-disk x86-64 Linux guest with a BIOS bootloader, MBR and one active partition. The root filesystem must be readable without disk decryption. Install VirtIO disk and network drivers, configure guest addressing for the recovery network, and keep boot independent of other disks and production services. OCI custom image preparation also requires applicable OS licensing. [Oracle Linux image import requirements](https://docs.oracle.com/en-us/iaas/Content/Compute/Tasks/importingcustomimagelinux.htm)
- Set an image-size limit up to 400 GB. Allow local scratch space for twice the logical boot disk size plus 1 GiB. Use a conservative x86-64 Standard Flex shape and give the recovery account appropriate storage, image and compute quotas. [Oracle BYOI limits and modes](https://docs.oracle.com/iaas/Content/Compute/References/bringyourownimage.htm)

## Enable the site binding

Add `engine.oci_restore` to the site configuration. The key `lab` is the target shown by the CLI. Use the exact archived VM name in `approved_vms`. Use the full OCI identifiers and names from your environment.

```json
{
  "engine": {
    "oci_restore": {
      "version": 1,
      "targets": {
        "lab": {
          "label": "OCI recovery lab",
          "auth_home": "/var/lib/airgap/oci-lab",
          "profile": "RECOVERY",
          "tenancy": "ocid1.tenancy.oc1..aaaaaaaaaaaaaaaaaa",
          "compartment": "ocid1.compartment.oc1..aaaaaaaaaaaaaaaaaa",
          "region": "us-ashburn-1",
          "availability_domain": "Abcd:IAD-AD-1",
          "namespace": "examplenamespace",
          "bucket": "airgap-oci-staging",
          "vcn": "ocid1.vcn.oc1.iad.aaaaaaaaaaaaaaaaaa",
          "subnet": "ocid1.subnet.oc1.iad.aaaaaaaaaaaaaaaaaa",
          "shape": "VM.Standard.E5.Flex",
          "ocpus": 2,
          "memory_gib": 8,
          "max_image_bytes": 40000000000,
          "name_prefix": "recovery",
          "approved_vms": ["demo"],
          "remove_staging_object": false
        }
      }
    }
  }
}
```

The engine reads the API-key profile from `auth_home/.oci/config`. Keep that directory writable only by the trusted identity administering the profile. Keep OCI CLI configuration and the site file outside browser control.

## Restore and verify

In Restore, choose an approved VM's local engine point. Select the OCI target, enter a distinct instance name that starts with the configured prefix and a hyphen, and type the confirmation shown. If the site requires [live recovery approval](REPOSITORY-SETUP.md), another administrator must approve the request in Configuration before the Console starts the restore. The action log reports completion or the phase that needs attention.

For the command line, copy the target revision from the first command into `revision`. Use the recovery point's exact `run_vm` name.

```bash
airgap-engine oci targets
airgap-engine oci restore 20261215-000000_demo lab recovery-demo "$revision" --confirm 'RESTORE recovery-demo TO lab'
airgap-engine oci status lab recovery-demo
```

Airgap authenticates the selected manifest, checks the staged disk against its ordered chunk hashes, inspects the guest, and compares the QCOW2 with the staged raw disk. After upload it reads the specific staged object back with its ETag and compares SHA-256 before import. A completed action records the available custom image, running instance, and verified private VNIC. Check guest boot and applications through the recovery network or serial console before connecting the workload to any other network. [OCI image import command](https://docs.oracle.com/en-us/iaas/tools/oci-cli/latest/oci_cli_docs/cmdref/compute/image/import/from-object.html) [OCI instance launch command](https://docs.oracle.com/en-us/iaas/tools/oci-cli/latest/oci_cli_docs/cmdref/compute/instance/launch.html)

An error about source compatibility means the point failed the single-disk BIOS Linux checks. Choose another eligible point or prepare a compatible guest and capture a fresh backup. For a partial operation, rerun with the same target, point and destination. Airgap reconciles resources with its saved identity and tags. If OCI accepted a request and the resource is still missing, check the provider work requests or audit history before starting a different restore.

The operation record is in the engine's private `oci-restores` state directory. With `remove_staging_object` enabled, successful instance verification allows deletion of the one staging object whose verified ETag still matches. Retained custom images and running instances remain under operator control.
