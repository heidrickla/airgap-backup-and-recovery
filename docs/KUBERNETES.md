# Protect Kubernetes and OpenShift workload configuration

Airgap can encrypt and stage selected deployment configuration and the matching CSI snapshot evidence for an enrolled Kubernetes Deployment or StatefulSet. The point records the original cluster, namespace, workload, PVC, PV, VolumeSnapshot and VolumeSnapshotContent identities. The CSI provider stores the volume data. Airgap stores no persistent volume bytes in this format.

Kubernetes and OpenShift use the same `snapshot.storage.k8s.io/v1` API for this path. A matching, ready snapshot can supply data for a new PVC while it remains available to the CSI driver. Airgap does not test that availability or application recovery. The snapshot can be crash-consistent even when Kubernetes reports it ready. [Kubernetes volume snapshots](https://kubernetes.io/docs/concepts/storage/volume-snapshots/) · [OpenShift CSI storage](https://docs.redhat.com/en/documentation/openshift_container_platform/4.18/html-single/storage/index#csi-volume-snapshots_using-container-storage-interface-csi)

## Enroll one namespace

Use the normal [export connection](EXPORTS.md#register-a-producer) with private spool and recovery directories. Set `provider` to `kubernetes` or `openshift`. The example uses `kube-payments` as the Inventory connection ID. Each connection selects one namespace and uses a private spool. Enroll applications separately so a missing point for one workload does not replace another workload's evidence.

```json
{
  "platform": "export",
  "address": "cluster.example.test",
  "native": {
    "export": {
      "provider": "kubernetes",
      "installation": "west-1",
      "tenant": "finance",
      "project": "ledger",
      "namespace": "payments",
      "spool": "/srv/airgap/kube/incoming",
      "recovery": "/srv/airgap/kube/recovered",
      "max_age_seconds": 86400,
      "workloads": [{
        "id": "ledger",
        "identity": "75f6566c-d61e-412f-8fd2-000000000003",
        "name": "Ledger",
        "format": "k8s-config-csi-v1",
        "kubernetes": {
          "cluster_uid": "75f6566c-d61e-412f-8fd2-000000000001",
          "namespace_uid": "75f6566c-d61e-412f-8fd2-000000000002",
          "kind": "Deployment",
          "name": "ledger"
        }
      }]
    }
  }
}
```

Pin the cluster with an independently recorded immutable identity. For example, use the UID of that cluster's `kube-system` Namespace or, on OpenShift, the cluster ID. Record which anchor the producer reads and use the same anchor every time. Pin the protected namespace and controller by their original Kubernetes UIDs. A replacement with the same name needs a new enrollment. The connection address is a catalog label for this workflow. The Console does not use it to contact Kubernetes or OpenShift. [Kubernetes object identity](https://kubernetes.io/docs/concepts/overview/working-with-objects/names/)

## Submit a trusted projection

Have a trusted producer prepare one JSON file per enrolled workload. The producer confirms the API server identity through its own trust configuration and has only the access needed to read the enrolled workload, its namespace, and associated storage evidence. Airgap opens the closed projection file from local disk. Keep kubeconfigs, Secrets, credentials, tokens, raw CSI handles and unfiltered API output outside this exchange.

The projection covers the controller's name, type, UID, resource version, replica count, equality selector, main container names and digest-pinned images, filesystem PVC mounts, and StatefulSet service name, ordinal start and claim templates. Supply fully qualified image references such as `registry.example.test/ledger@sha256:<digest>`. Where a controller has features outside this projection, keep the original deployment definitions in their normal source repository. Examples include Services, Routes, NetworkPolicies, ConfigMaps, environment, commands, init containers, security settings, image pull credentials and Helm release state.

The JSON has these top-level fields.

| Field | Required content |
| --- | --- |
| `schema` | The number `1`. |
| `scope` | `<provider>/<installation>/<tenant>/<project>/<namespace>` from the connection. |
| `cluster_uid`, `namespace`, `namespace_uid` | The independently observed values pinned above. |
| `collection` | Numeric `started` and `finished` in UTC Unix seconds, plus `complete: true` after every required read succeeds. |
| `workload` | The projected `apps/v1` controller. |
| `claims` | One complete record per distinct PVC in the projected workloads. Use an empty array for a controller with no persistent claims. |

The workload object has `api_version` (`apps/v1`), `kind`, `name`, `uid`, `generation`, `resource_version_sha256`, `rechecked_resource_version_sha256`, `replicas`, `selector` (the equality-label map), and `containers`. Each container has `name`, `image` and an optional `mounts` array of `volume`, `mount_path` and `read_only`. Map named mounts to PVCs with an optional `volumes` array of `name` and `claim`. For a StatefulSet add `stateful` with `service_name`, `ordinal_start` and `templates` containing `name`, `storage_class`, `size_bytes` and `access_modes`. Airgap expects a snapshot for every template claim for the captured replica range. Claims retained from earlier scale-downs are outside the range. [StatefulSet claim templates and pod identity](https://kubernetes.io/docs/concepts/workloads/controllers/statefulset/)

Each claims entry contains `rechecked` and these four objects.

| Object | Projected fields |
| --- | --- |
| `claim` | `name`, `uid`, `created` from PVC creation time, `pv_name` from its binding, `storage_class`, `size_bytes`, `access_modes`, and `bound` from the PVC phase. |
| `pv` | `name`, `uid`, `claim_name`, `claim_namespace`, `claim_uid` from the PV claimRef, `driver`, `volume_handle_sha256` from the CSI source handle, and `filesystem` from its effective volume mode. |
| `snapshot` | `name`, `uid`, `source_claim` from the dynamic namespaced `VolumeSnapshot`, `bound_content`, `created` from snapshot status, `restore_size_bytes`, and `ready` from `status.readyToUse`. |
| `content` | `name`, `uid`, `snapshot_name`, `snapshot_namespace`, `snapshot_uid` from the content's VolumeSnapshot reference, `driver`, `source_volume_handle_sha256` from the dynamic CSI source handle, `snapshot_handle_sha256` from the nonempty CSI snapshot handle in status, `deletion_policy` (`Retain` or `Delete`), and `ready` from `status.readyToUse`. |

Provide times as integer UTC Unix seconds and quantities as integer bytes. Hash opaque handles and resource versions using SHA-256 on the exact original UTF-8 value, with lowercase hexadecimal output. After collecting the storage records, confirm that the cluster and namespace are still the enrolled identities, re-read the workload resource version, and confirm each claim, PV and snapshot binding remains identical and ready. Set `rechecked` only after those reads, with no deleting objects or snapshot errors. Leave the projection incomplete if a stateless or persistent workload's in-scope configuration could not be projected faithfully.

Use the earliest of `collection.started` and all `snapshot.created` values as the capture time. An old CSI snapshot therefore makes the point old even if the configuration was collected today. The supported format is restricted, with limits on input size and on the number of claims. A failed registration never publishes a partial replacement.

```sh
airgap-console register-export kube-payments ledger 2026-12-15T12:00:00Z /srv/producer/ledger.json
```

Use a fresh export before each job. With a valid registration, import the connection in Inventory and run Backup now or enroll the member in a job. The job writes and reads back the configuration and CSI evidence in the encrypted engine repository. Generic opaque registrations under the Kubernetes and OpenShift labels need migration before taking new points. Existing opaque points remain eligible for their original staging procedure under the matching legacy enrollment.

[Workload protection](WORKLOAD-PROTECTION.md) reports missing and overdue bundles and shows the original capture time of stored bundles. A current bundle leaves full workload coverage and volume retention unknown. Verify those objectives with the CSI provider. An automatic catch-up requires a registered bundle within the job's age objective. Keep the producer on its own schedule so a job can find a fresh bundle.

## Stage a recovery

Select a verified point for the original enrollment and choose a fresh staging name in Restore. Airgap stages one private `.json` file with the original evidence, a zero-replica controller draft, and PVC drafts that reference the source snapshots. Each draft preserves names from the enrolled namespace. The point also preserves the original replica count for review.

Before asking a Kubernetes operator to use a draft, recheck the original cluster and namespace UIDs, the live snapshot UID, its bound content UID, CSI driver, readiness and continued storage availability. Use the provider's supported procedure to create distinct recovery PVCs from those snapshots. Reconstruct excluded dependencies from their original authoritative sources, resolve any existing object names explicitly, and rehearse before enabling replicas. Airgap stages files only. It does not apply manifests, refresh Kubernetes credentials, or start a workload.

These drafts depend on the original namespace and available provider snapshots. Cross-cluster data recovery, application quiescing, block volumes, retained PVCs outside the observed replica range, backups of Secrets and full namespace restoration are outside this format. A provider-managed data mover or another verified data copy is required when recovery must survive loss of the original CSI snapshots. [OpenShift OADP data mover](https://docs.redhat.com/en/documentation/openshift_container_platform/4.18/html/backup_and_restore/oadp-application-backup-and-restore)
