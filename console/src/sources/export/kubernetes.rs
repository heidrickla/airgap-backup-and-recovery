//! A trusted producer projects Kubernetes and CSI fields into this bounded schema.
//! Airgap stages configuration and snapshot references without cluster access.
mod recovery;
#[cfg(test)]
mod tests;

use super::{Asset, Config, Path, Read, Res, publish, source};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, BTreeSet},
    os::unix::fs::MetadataExt,
};

pub(super) const FORMAT: &str = "k8s-config-csi-v1";
pub(crate) const POINT_FORMAT: &str = "Kubernetes configuration and CSI snapshot references";
const MAX_EVIDENCE_BYTES: u64 = 1024 * 1024;
const MAX_BUNDLE_BYTES: u64 = MAX_EVIDENCE_BYTES * 2;
const MAX_CLAIMS: usize = 128;

pub(super) fn family(provider: &str) -> bool {
    matches!(provider, "kubernetes" | "openshift")
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Enrollment {
    cluster_uid: String,
    namespace_uid: String,
    kind: Kind,
    name: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
enum Kind {
    Deployment,
    StatefulSet,
}

impl Enrollment {
    pub(super) fn check(&self, config: &Config, asset: &Asset) -> Res<()> {
        if !family(&config.provider)
            || config
                .namespace
                .as_deref()
                .is_none_or(|name| !dns_label(name))
            || asset.format != FORMAT
            || asset.mount.is_some()
            || asset.postgresql.is_some()
            || !dns_name(&self.name)
            || (self.kind == Kind::StatefulSet && !dns_label(&self.name))
            || !uid(&asset.identity)
            || !uid(&self.cluster_uid)
            || !uid(&self.namespace_uid)
            || self.cluster_uid == self.namespace_uid
            || asset.identity == self.cluster_uid
            || asset.identity == self.namespace_uid
        {
            return Err(
                "Set a Kubernetes namespace, cluster UID, namespace UID and pinned workload".into(),
            );
        }
        Ok(())
    }

    pub(super) fn identity(&self, workload_uid: &str) -> String {
        // This is carried through existing native point lineage and job membership.
        format!("{}/{}/{workload_uid}", self.cluster_uid, self.namespace_uid)
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    schema: u8,
    scope: String,
    cluster_uid: String,
    namespace: String,
    namespace_uid: String,
    collection: Collection,
    workload: Workload,
    claims: Vec<Volume>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Collection {
    started: i64,
    finished: i64,
    complete: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Workload {
    api_version: String,
    kind: Kind,
    name: String,
    uid: String,
    generation: u64,
    resource_version_sha256: String,
    rechecked_resource_version_sha256: String,
    replicas: u32,
    selector: BTreeMap<String, String>,
    containers: Vec<Container>,
    #[serde(default)]
    volumes: Vec<Attachment>,
    #[serde(default)]
    stateful: Option<Stateful>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Container {
    name: String,
    image: String,
    #[serde(default)]
    mounts: Vec<VolumeMount>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct VolumeMount {
    volume: String,
    mount_path: String,
    #[serde(default)]
    read_only: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Attachment {
    name: String,
    claim: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Stateful {
    service_name: String,
    #[serde(default)]
    ordinal_start: u32,
    templates: Vec<ClaimTemplate>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ClaimTemplate {
    name: String,
    storage_class: String,
    size_bytes: u64,
    access_modes: Vec<AccessMode>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
enum AccessMode {
    #[serde(rename = "ReadWriteOnce")]
    SingleNodeWriter,
    #[serde(rename = "ReadOnlyMany")]
    MultiNodeReaders,
    #[serde(rename = "ReadWriteMany")]
    MultiNodeWriters,
    #[serde(rename = "ReadWriteOncePod")]
    SinglePodWriter,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Volume {
    rechecked: bool,
    claim: Claim,
    pv: PersistentVolume,
    snapshot: Snapshot,
    content: SnapshotContent,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    name: String,
    uid: String,
    created: i64,
    pv_name: String,
    storage_class: String,
    size_bytes: u64,
    access_modes: Vec<AccessMode>,
    bound: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PersistentVolume {
    name: String,
    uid: String,
    claim_name: String,
    claim_namespace: String,
    claim_uid: String,
    driver: String,
    volume_handle_sha256: String,
    filesystem: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    name: String,
    uid: String,
    source_claim: String,
    bound_content: String,
    created: i64,
    restore_size_bytes: u64,
    ready: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SnapshotContent {
    name: String,
    uid: String,
    snapshot_name: String,
    snapshot_namespace: String,
    snapshot_uid: String,
    driver: String,
    source_volume_handle_sha256: String,
    snapshot_handle_sha256: String,
    deletion_policy: DeletionPolicy,
    ready: bool,
}

#[derive(Debug, Deserialize, Serialize)]
enum DeletionPolicy {
    Retain,
    Delete,
}

fn lower_hex(b: u8) -> bool {
    b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
}

fn uid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(index, b)| match index {
            8 | 13 | 18 | 23 => b == b'-',
            _ => lower_hex(b),
        })
        && s != "00000000-0000-0000-0000-000000000000"
}

fn digest(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(lower_hex)
}

fn label_char(b: u8) -> bool {
    b.is_ascii_digit() || b.is_ascii_lowercase()
}

fn dns_label(s: &str) -> bool {
    s.len() <= 63
        && s.bytes().next().is_some_and(label_char)
        && s.bytes().last().is_some_and(label_char)
        && s.bytes().all(|b| label_char(b) || b == b'-')
}

fn dns_name(s: &str) -> bool {
    s.len() <= 253 && s.split('.').all(dns_label)
}

fn label_value(s: &str) -> bool {
    s.is_empty()
        || (s.len() <= 63
            && s.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
            && s.bytes().last().is_some_and(|b| b.is_ascii_alphanumeric())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)))
}

fn label_key(s: &str) -> bool {
    let name = match s.split_once('/') {
        Some((prefix, name)) if dns_name(prefix) => name,
        Some(_) => return false,
        None => s,
    };
    !name.is_empty() && label_value(name)
}

fn image(s: &str) -> bool {
    // Store workload image references only. URLs, credentials and inline command
    // arguments are outside the projection.
    let Some((name, sha)) = s.rsplit_once("@sha256:") else {
        return false;
    };
    name.len() <= 253
        && name.contains('/')
        && name.split('/').all(|part| {
            !part.is_empty()
                && part.bytes().next().is_some_and(label_char)
                && part.bytes().all(|b| label_char(b) || b"._:-".contains(&b))
        })
        && digest(sha)
}

fn access_modes(modes: &[AccessMode]) -> bool {
    !modes.is_empty() && modes.iter().collect::<BTreeSet<_>>().len() == modes.len()
}

impl Workload {
    fn claims(&self) -> Res<BTreeSet<String>> {
        if self.api_version != "apps/v1"
            || self.generation == 0
            || !digest(&self.resource_version_sha256)
            || self.resource_version_sha256 != self.rechecked_resource_version_sha256
            || self.replicas > i32::MAX as u32
            || self.selector.is_empty()
            || self.selector.len() > 64
            || !self
                .selector
                .iter()
                .all(|(k, v)| label_key(k) && label_value(v))
            || self.volumes.len() > MAX_CLAIMS
        {
            return Err("Workload projection is incomplete, changed during collection or has invalid configuration".into());
        }
        let mut pod_volumes = BTreeSet::new();
        let mut claims = BTreeSet::new();
        for v in &self.volumes {
            if !dns_label(&v.name) || !pod_volumes.insert(v.name.as_str()) || !dns_name(&v.claim) {
                return Err("Invalid workload persistent volume reference".into());
            }
            claims.insert(v.claim.clone());
        }
        match (self.kind, &self.stateful) {
            (Kind::Deployment, None) => {}
            (Kind::StatefulSet, Some(state)) => {
                if !dns_label(&state.service_name)
                    || state.ordinal_start > i32::MAX as u32
                    || self.replicas > (i32::MAX as u32).saturating_sub(state.ordinal_start)
                    || state.templates.len().saturating_mul(self.replicas as usize) > MAX_CLAIMS
                    || state.templates.len() > MAX_CLAIMS
                {
                    return Err("Invalid StatefulSet claim or ordinal configuration".into());
                }
                for template in &state.templates {
                    if !dns_label(&template.name)
                        || !pod_volumes.insert(template.name.as_str())
                        || !dns_name(&template.storage_class)
                        || template.size_bytes == 0
                        || !access_modes(&template.access_modes)
                    {
                        return Err("Invalid StatefulSet claim template".into());
                    }
                    for ordinal in state.ordinal_start..state.ordinal_start + self.replicas {
                        let name = format!("{}-{}-{ordinal}", template.name, self.name);
                        if !dns_name(&name) || !claims.insert(name) {
                            return Err(
                                "StatefulSet claims overlap with another volume reference".into()
                            );
                        }
                    }
                }
            }
            _ => return Err("Workload controller and StatefulSet configuration disagree".into()),
        }
        if claims.len() > MAX_CLAIMS || self.containers.is_empty() || self.containers.len() > 64 {
            return Err("Workload exceeds the projection limits".into());
        }
        let mut names = BTreeSet::new();
        let mut mounted = BTreeSet::new();
        for container in &self.containers {
            if !dns_label(&container.name)
                || !names.insert(&container.name)
                || !image(&container.image)
            {
                return Err(
                    "Expected distinct containers with digest-pinned image references".into(),
                );
            }
            let mut paths = BTreeSet::new();
            for mount in &container.mounts {
                let path = Path::new(&mount.mount_path);
                if mount.mount_path.len() > 1024
                    || !path.is_absolute()
                    || path.parent().is_none()
                    || mount
                        .mount_path
                        .split('/')
                        .skip(1)
                        .any(|s| matches!(s, "" | "." | ".."))
                    || mount
                        .mount_path
                        .chars()
                        .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
                    || !paths.insert(&mount.mount_path)
                    || !pod_volumes.contains(mount.volume.as_str())
                {
                    return Err("Invalid mount in the workload projection".into());
                }
                mounted.insert(mount.volume.as_str());
            }
        }
        if mounted != pod_volumes {
            return Err("Persistent volume declarations and container mounts disagree".into());
        }
        Ok(claims)
    }
}

impl Volume {
    fn check(&self, namespace: &str, finished: i64) -> Res<()> {
        let Volume {
            rechecked,
            claim,
            pv,
            snapshot,
            content,
        } = self;
        if ![
            &claim.name,
            &pv.name,
            &snapshot.name,
            &content.name,
            &claim.storage_class,
            &pv.driver,
        ]
        .into_iter()
        .all(|v| dns_name(v))
            || ![&claim.uid, &pv.uid, &snapshot.uid, &content.uid]
                .into_iter()
                .all(|s| uid(s))
            || !rechecked
            || !claim.bound
            || !pv.filesystem
            || !snapshot.ready
            || !content.ready
            || claim.size_bytes == 0
            || snapshot.restore_size_bytes == 0
            || !access_modes(&claim.access_modes)
            || claim.created <= 0
            || snapshot.created < claim.created
            || snapshot.created > finished
            || claim.pv_name != pv.name
            || pv.claim_name != claim.name
            || pv.claim_namespace != namespace
            || pv.claim_uid != claim.uid
            || snapshot.source_claim != claim.name
            || snapshot.bound_content != content.name
            || content.snapshot_namespace != namespace
            || content.snapshot_name != snapshot.name
            || content.snapshot_uid != snapshot.uid
            || content.driver != pv.driver
            || !digest(&pv.volume_handle_sha256)
            || pv.volume_handle_sha256 != content.source_volume_handle_sha256
            || !digest(&content.snapshot_handle_sha256)
        {
            return Err("A PVC is unbound, has no ready matching CSI snapshot, or has incomplete recovery evidence".into());
        }
        Ok(())
    }
}

impl Evidence {
    fn check(&self, config: &Config, asset: &Asset) -> Res<i64> {
        let pin = asset
            .kubernetes
            .as_ref()
            .ok_or("Missing Kubernetes enrollment")?;
        pin.check(config, asset)?;
        if self.schema != 1
            || self.scope != config.scope()
            || self.cluster_uid != pin.cluster_uid
            || self.namespace_uid != pin.namespace_uid
            || Some(self.namespace.as_str()) != config.namespace.as_deref()
            || self.workload.kind != pin.kind
            || self.workload.name != pin.name
            || self.workload.uid != asset.identity
        {
            return Err(
                "Kubernetes evidence belongs to a different cluster, namespace or workload".into(),
            );
        }
        let c = &self.collection;
        if !c.complete || c.started <= 0 || c.finished < c.started || c.finished > super::now() {
            return Err(
                "Kubernetes evidence is incomplete or has an invalid observation time".into(),
            );
        }
        let mut required = self.workload.claims()?;
        let mut oldest = c.started;
        let mut uids = BTreeSet::from([&self.cluster_uid, &self.namespace_uid, &self.workload.uid]);
        let (mut pvs, mut snapshots, mut contents, mut handles) = (
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
        );
        for volume in &self.claims {
            if !required.remove(&volume.claim.name) {
                return Err("A claim is duplicated or lies outside the enrolled workload".into());
            }
            volume.check(&self.namespace, c.finished)?;
            if ![
                &volume.claim.uid,
                &volume.pv.uid,
                &volume.snapshot.uid,
                &volume.content.uid,
            ]
            .into_iter()
            .all(|id| uids.insert(id))
                || !pvs.insert(&volume.pv.name)
                || !snapshots.insert(&volume.snapshot.name)
                || !contents.insert(&volume.content.name)
                || !handles.insert(&volume.content.snapshot_handle_sha256)
            {
                return Err("Duplicate volume or snapshot identity in Kubernetes evidence".into());
            }
            oldest = oldest.min(volume.snapshot.created);
        }
        if !required.is_empty() {
            return Err("Kubernetes evidence is missing a workload PVC or its snapshot".into());
        }
        Ok(oldest)
    }
}

fn read<T: DeserializeOwned>(path: &Path, limit: u64) -> Res<T> {
    let (mut input, size) = source(path)?;
    if size > limit {
        return Err("Kubernetes evidence exceeds the input size limit".into());
    }
    let before = input
        .metadata()
        .map_err(|_| "Cannot inspect Kubernetes evidence")?;
    let evidence = serde_json::from_reader((&mut input).take(limit + 1))
        .map_err(|_| "Invalid Kubernetes projection. Supply the supported fields only.")?;
    let after = input
        .metadata()
        .map_err(|_| "Cannot inspect Kubernetes evidence")?;
    if before.ctime() != after.ctime()
        || before.ctime_nsec() != after.ctime_nsec()
        || after.len() != size
    {
        return Err(
            "Kubernetes evidence changed while reading. Supply a closed projection file.".into(),
        );
    }
    Ok(evidence)
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Bundle {
    evidence: Evidence,
    recovery: recovery::Plan,
}

pub(super) fn prepare(
    config: &Config,
    asset: &Asset,
    captured: i64,
    input: &Path,
    spool: &Path,
) -> Res<publish::Temp> {
    let evidence: Evidence = read(input, MAX_EVIDENCE_BYTES)?;
    if evidence.check(config, asset)? != captured {
        return Err(
            "Use the oldest configuration observation or CSI snapshot time as CAPTURED_AT".into(),
        );
    }
    let recovery = recovery::Plan::new(&evidence);
    let (temp, mut file) = publish::temp(spool)?;
    serde_json::to_writer(&mut file, &Bundle { evidence, recovery })
        .map_err(|_| "Cannot write the Kubernetes recovery bundle")?;
    if file
        .metadata()
        .map_err(|_| "Cannot inspect the Kubernetes recovery bundle")?
        .len()
        > MAX_BUNDLE_BYTES
    {
        return Err("Kubernetes recovery bundle exceeds the size limit".into());
    }
    file.sync_all()
        .map_err(|_| "Cannot persist the Kubernetes recovery bundle")?;
    Ok(temp)
}

pub(super) fn verify(
    config: &Config,
    asset: &Asset,
    path: &Path,
    captured: Option<i64>,
) -> Res<()> {
    let bundle: Bundle = read(path, MAX_BUNDLE_BYTES)?;
    let original = bundle.evidence.check(config, asset)?;
    if captured.is_some_and(|time| time != original)
        || bundle.recovery != recovery::Plan::new(&bundle.evidence)
    {
        return Err(
            "Kubernetes recovery plan or capture time does not agree with its evidence".into(),
        );
    }
    Ok(())
}
