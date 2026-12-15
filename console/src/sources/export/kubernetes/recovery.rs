use super::{Evidence, Volume};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Plan {
    volume_data_copied: bool,
    original_cluster_and_namespace_required: bool,
    live_snapshot_recheck_required: bool,
    workload_draft: Value,
    pvc_drafts: Vec<Value>,
}

impl Plan {
    pub(super) fn new(evidence: &Evidence) -> Self {
        let w = &evidence.workload;
        let containers: Vec<_> = w
            .containers
            .iter()
            .map(|c| {
                let mounts: Vec<_> = c
                    .mounts
                    .iter()
                    .map(|m| json!({"name": m.volume, "mountPath": m.mount_path, "readOnly": m.read_only}))
                    .collect();
                json!({"name": c.name, "image": c.image, "volumeMounts": mounts})
            })
            .collect();
        let volumes: Vec<_> = w
            .volumes
            .iter()
            .map(|v| json!({"name": v.name, "persistentVolumeClaim": {"claimName": v.claim}}))
            .collect();
        let mut spec = json!({
            "replicas": 0,
            "selector": {"matchLabels": w.selector},
            "template": {
                "metadata": {"labels": w.selector},
                "spec": {"automountServiceAccountToken": false, "containers": containers, "volumes": volumes}
            }
        });
        if let Some(state) = &w.stateful {
            spec["serviceName"] = json!(state.service_name);
            spec["ordinals"] = json!({"start": state.ordinal_start});
            spec["volumeClaimTemplates"] = json!(
                state
                    .templates
                    .iter()
                    .map(|t| json!({
                        "metadata": {"name": t.name},
                        "spec": {
                            "accessModes": t.access_modes,
                            "storageClassName": t.storage_class,
                            "volumeMode": "Filesystem",
                            "resources": {"requests": {"storage": t.size_bytes.to_string()}}
                        }
                    }))
                    .collect::<Vec<_>>()
            );
        }
        let workload_draft = json!({
            "apiVersion": "apps/v1",
            "kind": w.kind,
            "metadata": {"name": w.name, "namespace": evidence.namespace},
            "spec": spec
        });
        Self {
            volume_data_copied: false,
            original_cluster_and_namespace_required: true,
            live_snapshot_recheck_required: true,
            workload_draft,
            pvc_drafts: evidence
                .claims
                .iter()
                .map(|v| pvc_draft(&evidence.namespace, v))
                .collect(),
        }
    }
}

fn pvc_draft(namespace: &str, volume: &Volume) -> Value {
    let c = &volume.claim;
    let s = &volume.snapshot;
    json!({
        "apiVersion": "v1",
        "kind": "PersistentVolumeClaim",
        "metadata": {"name": c.name, "namespace": namespace},
        "spec": {
            "dataSource": {"name": s.name, "kind": "VolumeSnapshot", "apiGroup": "snapshot.storage.k8s.io"},
            "accessModes": c.access_modes,
            "storageClassName": c.storage_class,
            "volumeMode": "Filesystem",
            "resources": {"requests": {"storage": c.size_bytes.max(s.restore_size_bytes).to_string()}}
        }
    })
}
