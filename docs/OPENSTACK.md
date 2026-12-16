# OpenStack volume backup and recovery

Airgap protects individual Cinder block volumes from Red Hat OpenStack Services on OpenShift 18 and Virtuozzo Infrastructure. Each registration pins a project and a volume UUID. Restores create a new detached volume in that project. Native captures of active volumes are crash-consistent. Quiesce applications inside the guest before capture when you need application consistency. RHOSO can also capture a detached volume after shutdown. VM hardware, boot checks and network recovery are separate operations.

## Register a volume

An administrator adds `openstack_volumes` to the root-owned Airgap site JSON. Use the exact public HTTPS origins of the cloud's Keystone, Cinder and, for RHOSO, Glance services. Include a nondefault port when the catalog publishes one. Enter origins without trailing slashes or API paths. Airgap verifies the Keystone token's project and the advertised service origins before sending that token to a service. The project needs direct access to the selected volume and permission to create the backup and restore objects in its own project.

```json
{
  "openstack_volumes": {
    "rhoso-data": {
      "label": "RHOSO data volume",
      "driver": "rhoso-rbd",
      "project": "0123456789abcdef0123456789abcdef",
      "volume": "aaaaaaaa-1111-2222-3333-aaaaaaaaaaaa",
      "keystone": "https://keystone.rhoso.example",
      "cinder": "https://cinder.rhoso.example",
      "glance": "https://glance.rhoso.example",
      "credential": "OS_RHOSO_DATA",
      "restore_type": "ceph",
      "rbd": {
        "cluster": "cccccccc-1111-2222-3333-cccccccccccc",
        "pool": "volumes",
        "pool_id": 4,
        "image_id": "a0b1c2d3"
      }
    },
    "vhi-data": {
      "label": "Virtuozzo data volume",
      "driver": "virtuozzo",
      "project": "fedcba9876543210fedcba9876543210",
      "volume": "bbbbbbbb-1111-2222-3333-bbbbbbbbbbbb",
      "keystone": "https://compute.vhi.example:5000",
      "cinder": "https://compute.vhi.example:8776",
      "credential": "OS_VHI_DATA",
      "restore_type": "default",
      "incremental": false
    }
  }
}
```

Give the root Airgap process a Keystone application credential with minimum project access. A registration's `credential` is a prefix. For `OS_RHOSO_DATA` the root process reads `OS_RHOSO_DATA_APPLICATION_CREDENTIAL_ID` and `OS_RHOSO_DATA_APPLICATION_CREDENTIAL_SECRET` from the existing credential delivery. Use a different prefix when the cloud or project needs a different credential. The Console exposes the volume's registration ID and display label. Operations accept a registration and an exact point, and their credential values remain in the root process and its selected engine child. TLS uses trusted host certificates. Provider requests use Cinder API v3 microversion 3.18.

## Red Hat OpenStack on OpenShift 18

Use an unencrypted Cinder RBD backend with the default RBD namespace and backend object names `volume-<volume UUID>` and `snapshot-<snapshot UUID>`. Configure the existing local Ceph client `client.airgap` with access to this cluster and pool, and permit read-only kernel RBD mapping on the engine host. Obtain the cluster FSID, pool ID and image ID from the storage administrator and bind them to the Cinder volume UUID. If Airgap reports an identity mismatch, check `ceph fsid`, `ceph osd lspools --format json` and `rbd info <pool>/volume-<volume UUID> --format json` with the enrolled Ceph configuration and client. Configure `restore_type` to create an unencrypted RBD volume in the same registered pool. The Glance service must accept a private raw upload of the volume's size and report its content hash. [RHOSO 18 persistent storage](https://docs.redhat.com/en/documentation/red_hat_openstack_services_on_openshift/18.0/html-single/configuring_persistent_storage/configuring_persistent_storage) · [Cinder backend naming options](https://docs.openstack.org/cinder/latest/configuration/block-storage/config-options.html) · [Ceph RBD commands](https://docs.ceph.com/en/squid/man/8/rbd/)

Backup takes a Cinder snapshot and verifies its project scope, volume UUID and size. Airgap opens the corresponding RBD snapshot read-only. It reuses unchanged blocks from an enrolled sealed point when Ceph proves an exact ordered snapshot pair with matching geometry and emits a valid diff. Airgap reads discarded extents from the new snapshot. If it cannot prove the baseline or diff, it reads the full new snapshot. Airgap authenticates every block in the reconstructed disk before publishing a recovery point. Keep the latest successful Cinder snapshot in the registered project for the next incremental capture. Removing the provider baseline causes the next capture to read the full new snapshot. Manage provider snapshots through Cinder.

Restore uploads authenticated bytes from the chosen Airgap point into a private Glance raw image. Airgap checks the uploaded size, owner, privacy and hash before asking Cinder to allocate a new volume from it. Airgap checks Cinder's image provenance, takes a Cinder readback snapshot of the new detached volume, and compares the digest of the mapped bytes with the point. The receipt records the new volume, staging image, readback snapshot and verified byte count. The separately allocated objects remain available for investigation after failures or use after success. Manage their lifecycle in Cinder and Glance. [Cinder block storage API](https://docs.openstack.org/api-ref/block-storage/v3/) · [Glance image API](https://docs.openstack.org/api-ref/image/v2/)

## Virtuozzo Infrastructure 7.3 and later

Use the `virtuozzo` driver for the cloud's managed volume backup service. Airgap requests and checks a Cinder backup for the registered volume, then restores an available backup into a new detached volume using the registered storage policy. The provider keeps the data and manages the storage backend. The action receipt reports the backup UUID or the new volume UUID and the provider-reported state. An `available` backup receipt carries provider evidence only. [Virtuozzo 7.3 managed backups](https://docs.virtuozzo.com/virtuozzo_infrastructure_7_3_self_service_guide/managing-backups.html) · [Virtuozzo 7.3 backup restore API](https://www.virtuozzo.com/infrastructure-docs/7.3/api-guide-compute-restoring-backups/)

Set `incremental` to `true` when the Virtuozzo cluster has licensed and enabled managed incremental backup. Airgap requests incremental capture when it sees an available backup for the exact volume in the same project. It requests a full backup when it cannot find such a base. The provider reports the actual mode when exposed by its API. Provider backup chain health, storage availability and retention determine recoverability. Manually created Virtuozzo backups require provider retention management. [Virtuozzo 7.3 manual backups](https://docs.virtuozzo.com/virtuozzo_infrastructure_7_3_admins_guide/creating-and-deleting-backups-manually.html)

### Native Virtuozzo changed block tracking

Use `virtuozzo-native` for an Airgap-encrypted backup of an active single-volume VM. This driver calls the Virtuozzo Infrastructure Nova 2.53 export extension and verifies support through its live export-status action. The request and response shapes were checked against Nova 17.1.24 in Virtuozzo's published Infrastructure 7.3.1-70 release. The Nova service and Glance must appear in the registered Keystone project catalog. [Virtuozzo Infrastructure release repository](https://repo.virtuozzo.com/hci/releases/hci-7.3.1-70/x86_64/os/) · [Virtuozzo Nova operations used by Veeam](https://helpcenter.veeam.com/docs/vbr/userguide/vtz_permissions.html) · [Virtuozzo CBT behavior](https://helpcenter.veeam.com/docs/vbr/userguide/vtz_changed_block_tracking.html)

```json
{
  "openstack_volumes": {
    "vhi-native-data": {
      "label": "Virtuozzo data with CBT",
      "driver": "virtuozzo-native",
      "project": "fedcba9876543210fedcba9876543210",
      "volume": "bbbbbbbb-1111-2222-3333-bbbbbbbbbbbb",
      "keystone": "https://compute.vhi.example:5000",
      "cinder": "https://compute.vhi.example:8776",
      "glance": "https://compute.vhi.example:9292",
      "credential": "OS_VHI_DATA",
      "restore_type": "default",
      "native": {
        "nova": "https://compute.vhi.example:8774",
        "server": "eeeeeeee-1111-2222-3333-eeeeeeeeeeee",
        "ssh_alias": "airgap-vhi-backup",
        "backup_hosts": ["192.0.2.90", "192.0.2.91"],
        "exclusive_checkpoints": true
      }
    }
  }
}
```

Configure the SSH alias and its host-key trust for the root engine process. The SSH host needs access to the private VM backups network and must allow TCP forwarding to the registered compute IPs on ports 49300–65535. The engine sends only the exact IP and port attested by Nova. SSH encrypts the connection from Airgap to the SSH host. The final NBD hop uses the private Virtuozzo backup network. Place the SSH host in that network or configure its transport encryption. [Virtuozzo VM backup network](https://docs.virtuozzo.com/virtuozzo_infrastructure_7_3_admins_guide/traffic-types.html)

Virtuozzo can remove all older per-VM checkpoints when it finishes a successful backup. Set `exclusive_checkpoints` only for a VM dedicated to this Airgap registration. Airgap requires one Cinder attachment, refuses existing exports or unrecognized checkpoints, and checks Nova's VM, snapshot, disk and endpoint before and after reading. It switches to a full read of the same frozen export when Nova reports no retained checkpoint or NBD cannot prove the exact bitmap. Airgap reads changed extents from that frozen disk, including extents cleared by discard. If Nova creates a checkpoint, Airgap retains it after authenticating the complete local point. A stopped VM or unavailable export extension prevents native capture. The managed Cinder driver can be used independently for volumes outside this native workflow. [QEMU NBD bitmap protocol](https://www.qemu.org/docs/master/interop/nbd.html)

Keep the latest Airgap recovery point while Nova retains its checkpoint. If Airgap reports an unrecognized checkpoint or an active export, inspect that VM with Nova's `getExportingInfo` action at microversion 2.53. Reconcile the identified checkpoint or task with its owner before retrying. When a backup fails during export preparation, Airgap cancels only its own task and checks that Nova has cleared it and preserved the previous checkpoints. A later attempt can run once Nova reports those conditions. [Virtuozzo backup lifecycle](https://docs.virtuozzo.com/libvirt-docs-5.6.0/html/formatvzbackups.html)

Native restore uses the encrypted Airgap point, creates a private raw Glance image, and allocates a new detached Cinder volume in the registered project. Choose an unencrypted storage policy for `restore_type` so the provider can create and export the readback snapshot. Airgap reads back that snapshot as a private Glance QCOW2 image, checks its transport hash, and compares the logical disk's SHA-256 with the stored disk. The engine needs `qemu-img` and `qemu-nbd` and free filesystem space for private readback staging in its temporary directory. Airgap removes the local staging file when the operation exits. Provider volume, image and snapshot quotas still apply. The driver accepts source volumes up to 500 GiB. [Virtuozzo snapshot to image API](https://docs.virtuozzo.com/virtuozzo_infrastructure_7_3_compute_api_reference/performing-actions-on-volumes.html) · [Virtuozzo image formats and limits](https://docs.virtuozzo.com/virtuozzo_infrastructure_7_3_admins_guide/uploading-images.html)

## Run and verify

In the Console, open Operations, choose OpenStack and select the registered volume. For Red Hat OpenStack and native Virtuozzo, choose an Airgap recovery point listed for that volume. For managed Virtuozzo, enter the backup UUID from the backup action log or provider UI. Restore requires typing the registration ID. Check the action log for the outcome and resource IDs.

Run each backup separately. Copy the Airgap snapshot ID or Cinder backup UUID from its receipt into the corresponding shell variable. Check status before requesting a restore. Each restore creates a separate destination.

```sh
airgap-engine openstack-volume backup rhoso-data
airgap-engine openstack-volume status rhoso-data "${rhoso_point:?Set rhoso_point to the Airgap snapshot ID}"
airgap-engine openstack-volume restore rhoso-data "${rhoso_point:?Set rhoso_point to the Airgap snapshot ID}"

airgap-engine openstack-volume backup vhi-data
airgap-engine openstack-volume status vhi-data "${vhi_backup:?Set vhi_backup to the Cinder backup UUID}"
airgap-engine openstack-volume restore vhi-data "${vhi_backup:?Set vhi_backup to the Cinder backup UUID}"

airgap-engine openstack-volume backup vhi-native-data
airgap-engine openstack-volume status vhi-native-data "${vhi_native_point:?Set vhi_native_point to the Airgap snapshot ID}"
airgap-engine openstack-volume restore vhi-native-data "${vhi_native_point:?Set vhi_native_point to the Airgap snapshot ID}"
```

Use `status` to look up the selected point and its capture statistics. For native points, `read_bytes` and `reused_bytes` show how much of the source Airgap read or retained. Full native captures record a BLAKE3 from the source bytes. `airgap-engine check-restore <airgap-snapshot>` checks stored chunks and compares the restored disk against that digest when present. Older points and CBT captures can carry per-chunk evidence alone. The command returns status 1 when the whole-disk comparison is unavailable. The native Cinder restore action verifies the new detached volume from independent provider readback for either capture mode.

If a provider write times out or loses its acknowledgment, check the logged resource UUID or find the timestamped Airgap operation in the registered project. A verified local point can exist even when Nova checkpoint finalization cannot be confirmed. Use the point ID in the error to locate it, and inspect the exact Nova task and checkpoint before starting another export. Provider writes are submitted once per action. Airgap keeps the reported IDs in the action log for inspection.
