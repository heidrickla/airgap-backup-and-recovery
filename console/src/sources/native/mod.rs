//! Native workload protection uses a provisioned provider and the encrypted engine store.
mod docker;
pub(super) mod hyperv;
mod managed;
pub(crate) use managed::{ProviderCheck, provider_check};
pub(super) mod proxmox;
pub(super) mod server;
pub(super) mod tenant;
pub(super) mod vmware;
mod wire;

use super::*;
use crate::act::ActResult;
use crate::native_point::{BUNDLE, Consistency, CoordinatedStorage, Lineage, Point, Workload};
use std::{path::PathBuf, process::ExitCode};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Settings {
    pub(super) ssh: Option<String>,
    pub(super) nodes: BTreeMap<String, String>,
    pub(super) restore_node: Option<String>,
    pub(super) restore_storage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) replica_bridge: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    coordinated_storage: bool,
    vmware: Option<vmware::Settings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) hyperv: Option<hyperv::Settings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) cloud: Option<cloud::Config>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) export: Option<export::Config>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) tenant: Option<tenant::Config>,
}

impl Settings {
    pub(super) fn check(&self, platform: Platform) -> Res<()> {
        if self.hyperv.is_some() != (platform == Platform::Hyperv)
            || self.cloud.is_some() != (platform == Platform::Cloud)
            || self.export.is_some() != (platform == Platform::Export)
            || self.tenant.is_some() != (platform == Platform::Tenant)
            || self.nodes.len() > MAX_SOURCES
            || self
                .nodes
                .iter()
                .any(|(node, alias)| !key(node) || !key(alias))
            || self.ssh.as_deref().is_some_and(|v| !key(v))
            || self.restore_storage.as_deref().is_some_and(|v| !key(v))
            || self.replica_bridge.as_deref().is_some_and(|v| {
                !key(v) || self.restore_node.is_none() || platform != Platform::Proxmox
            })
        {
            return Err("Invalid native provider connection settings".into());
        }
        let node_settings = self.restore_node.is_none() && self.restore_storage.is_none();
        let ready = match platform {
            Platform::Cloud | Platform::Export => {
                if let Some(config) = &self.cloud {
                    config.check()?;
                }
                if let Some(config) = &self.export {
                    config.check()?;
                }
                self.ssh.is_none()
                    && self.nodes.is_empty()
                    && node_settings
                    && !self.coordinated_storage
                    && self.vmware.is_none()
            }
            Platform::Proxmox => {
                self.ssh.is_none()
                    && self.vmware.is_none()
                    && !self.nodes.is_empty()
                    && match (&self.restore_node, &self.restore_storage) {
                        (Some(node), Some(_)) => self.nodes.contains_key(node),
                        (None, None) => true,
                        _ => false,
                    }
            }
            Platform::Docker | Platform::Hyperv | Platform::Server => {
                self.ssh.is_some()
                    && self.nodes.is_empty()
                    && node_settings
                    && !self.coordinated_storage
                    && self.vmware.is_none()
            }
            Platform::Vcenter | Platform::Esxi | Platform::Tenant => {
                if let Some(config) = &self.tenant {
                    config.check()?;
                    if self
                        .vmware
                        .as_ref()
                        .is_some_and(|v| v.replica_network.is_some())
                    {
                        return Err("Tenant recovery requires isolated placement".into());
                    }
                }
                self.ssh.is_none()
                    && self.nodes.is_empty()
                    && node_settings
                    && !self.coordinated_storage
                    && self.vmware.as_ref().is_some_and(vmware::Settings::check)
            }
            _ => false,
        };
        if ready {
            Ok(())
        } else {
            Err("Native connection settings do not match this provider".into())
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Target {
    profile: Profile,
    source: String,
    instance: Option<String>,
    object: String,
    identity: String,
    kind: String,
    name: String,
    node: Option<String>,
    label: String,
}

impl Target {
    pub(super) fn new(s: &Source, object: &Object, profile: &Profile) -> Option<Self> {
        let settings = profile.native.as_ref()?;
        let node = object
            .parent
            .as_deref()
            .and_then(|parent| {
                s.objects
                    .iter()
                    .find(|row| row.id == parent && row.kind == "node")
            })
            .map(|row| row.name.clone());
        let identity = match s.platform {
            Platform::Tenant => {
                let config = settings.tenant.as_ref()?;
                config
                    .member(&object.id, object.identity.as_deref()?)
                    .ok()?;
                if Some(config.scope()) != s.instance || object.kind != "vm" {
                    return None;
                }
                object.identity.clone()?
            }
            Platform::Cloud | Platform::Export if s.instance.is_some() => {
                let scope = settings
                    .cloud
                    .as_ref()
                    .map(cloud::Config::scope)
                    .or_else(|| settings.export.as_ref().map(export::Config::scope))?;
                if Some(scope) != s.instance {
                    return None;
                }
                object.identity.clone()?
            }
            Platform::Docker
                if object.kind == "container"
                    && docker::container_id(&object.id)
                    && s.instance.is_some() =>
            {
                object.id.clone()
            }
            Platform::Server if object.kind == "server" && s.instance == object.identity => {
                object.identity.clone()?
            }
            Platform::Hyperv
                if object.kind == "vm"
                    && s.instance.as_deref().is_some_and(hyperv::guid)
                    && object.identity.as_deref() == Some(&object.id)
                    && hyperv::guid(&object.id) =>
            {
                object.id.clone()
            }
            Platform::Proxmox
                if matches!(object.kind.as_str(), "vm" | "container")
                    && s.instance.is_some()
                    && node
                        .as_ref()
                        .is_some_and(|n| settings.nodes.contains_key(n)) =>
            {
                object
                    .identity
                    .as_ref()
                    .filter(|v| proxmox::valid_uid(v))?
                    .clone()
            }
            Platform::Vcenter | Platform::Esxi
                if !profile.primary && object.kind == "vm" && s.instance.is_some() =>
            {
                object
                    .identity
                    .as_ref()
                    .filter(|v| vmware::valid_uuid(v))?
                    .clone()
            }
            _ => return None,
        };
        Some(Self {
            profile: profile.clone(),
            source: s.id.clone(),
            instance: s.instance.clone(),
            object: object.id.clone(),
            kind: object.kind.clone(),
            identity,
            name: object.name.clone(),
            label: s.label.clone(),
            node,
        })
    }

    pub(super) fn fingerprint(&self) -> String {
        // Retest when the provisioned connection changes. Moving a Proxmox guest
        // among already enrolled nodes keeps its scheduled job binding.
        let p = &self.profile;
        let data = json!([p.address, p.credential, p.ca_bundle, p.ssh, p.native]);
        crate::repository::checksum(data.to_string().as_bytes())
    }

    pub(super) fn platform_label(&self) -> &'static str {
        match self.profile.platform {
            Platform::Cloud if self.records_existing() => "Record provider recovery point",
            Platform::Cloud => "Cloud provider snapshot",
            Platform::Tenant => "Tenant-scoped vSphere backup",
            Platform::Export if self.logical_postgresql() => "Encrypted PostgreSQL logical backup",
            Platform::Export if self.kubernetes_projection() => "Kubernetes configuration backup",
            Platform::Export if self.ovirt_appliance() => "Encrypted oVirt appliance backup",
            Platform::Export => "Encrypted export backup",
            Platform::Proxmox if self.coordinated_storage() => {
                "Proxmox VE coordinated storage backup"
            }
            Platform::Proxmox => "Proxmox VE native backup",
            Platform::Docker => "Docker native backup",
            Platform::Vcenter | Platform::Esxi => "VMware native backup",
            Platform::Hyperv => "Hyper-V native backup",
            Platform::Server => "All files, read over SSH",
            _ => "Native workload backup",
        }
    }

    pub(super) fn records_existing(&self) -> bool {
        self.profile.platform == Platform::Cloud
            && self
                .cloud()
                .is_ok_and(|cfg| cfg.records_existing(&self.subject()))
    }

    pub(super) fn logical_postgresql(&self) -> bool {
        self.export()
            .is_ok_and(|cfg| cfg.logical_postgresql(&self.subject()))
    }

    pub(super) fn kubernetes_projection(&self) -> bool {
        self.export()
            .is_ok_and(|cfg| cfg.kubernetes_projection(&self.subject()))
    }

    pub(super) fn ovirt_appliance(&self) -> bool {
        self.export()
            .is_ok_and(|cfg| cfg.ovirt_appliance(&self.subject()))
    }

    pub(super) fn coordinated_storage(&self) -> bool {
        self.object.starts_with("qemu:")
            && self.profile.platform == Platform::Proxmox
            && self
                .profile
                .native
                .as_ref()
                .is_some_and(|settings| settings.coordinated_storage)
    }

    fn workload(&self) -> Workload {
        let platform = serde_json::to_value(self.profile.platform).expect("platform serializes");
        Workload {
            lineage: Lineage {
                platform: platform.as_str().expect("platform string").into(),
                source: self.source.clone(),
                instance: self.instance.clone(),
                object: self.object.clone(),
                identity: self.identity.clone(),
            },
            name: self.name.clone(),
            label: self.label.clone(),
            consistency: None,
            coordinated_storage: None,
            origin: None,
            server: None,
        }
    }

    pub(super) fn preflight(&self) -> Res<()> {
        match self.profile.platform {
            Platform::Cloud => self.cloud()?.preflight(&self.subject()),
            Platform::Tenant => {
                tenant::confirm(self)?;
                vmware::preflight(self)
            }
            Platform::Export => self.export()?.preflight(&self.subject()),
            Platform::Proxmox => proxmox::preflight(self),
            Platform::Docker => docker::preflight(self),
            Platform::Vcenter | Platform::Esxi => vmware::preflight(self),
            Platform::Hyperv => hyperv::preflight(self),
            Platform::Server => server::preflight(self),
            _ => Err("No native adapter is available for this platform".into()),
        }
    }

    pub(crate) fn capture_point(
        &self,
        log: &mut Log,
        request: &str,
        earliest_capture: Option<i64>,
    ) -> Res<Point> {
        if matches!(self.profile.platform, Platform::Cloud | Platform::Export) {
            return self.capture_managed(log, request, earliest_capture);
        }
        if self.profile.platform == Platform::Server {
            return server::capture(self, log);
        }
        self.capture(log, None)
    }

    pub(super) fn capture(&self, log: &mut Log, stopped: Option<&str>) -> Res<Point> {
        self.capture_checked(log, stopped, || Ok(()))
    }

    pub(super) fn capture_checked(
        &self,
        log: &mut Log,
        stopped: Option<&str>,
        check: impl Fn() -> Res<()>,
    ) -> Res<Point> {
        let (_lock, stage) = local_stage()?;
        let bundle = stage.path().join(BUNDLE);
        check()?;
        log.line(&format!("Collect {} from {}", self.name, self.label));
        let (consistency, coordinated_storage) = match self.profile.platform {
            Platform::Tenant => {
                tenant::confirm(self)?;
                let result = vmware::capture(self, &bundle, false)?;
                tenant::confirm(self)?;
                (result, None)
            }
            Platform::Proxmox => proxmox::capture(self, &bundle, stopped)?,
            Platform::Docker => {
                docker::capture(self, &bundle)?;
                (Consistency::PoweredOff, None)
            }
            Platform::Hyperv => {
                hyperv::capture(self, &bundle)?;
                (Consistency::ProviderSnapshot, None)
            }
            Platform::Vcenter | Platform::Esxi => {
                (vmware::capture(self, &bundle, stopped.is_some())?, None)
            }
            _ => return Err("No native adapter is available for this platform".into()),
        };
        check()?;
        let mut workload = self.workload();
        workload.consistency = Some(consistency);
        workload.coordinated_storage = coordinated_storage;
        Self::seal(&stage, workload, log)
    }

    fn seal(stage: &wire::Stage, workload: Workload, log: &mut Log) -> Res<Point> {
        let bundle = stage.path().join(BUNDLE);
        let descriptor = stage.path().join("workload.json");
        fs::write(
            &descriptor,
            serde_json::to_vec(&workload).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        log.line("Write to the encrypted repository and read back every byte");
        let point = engine(&["native-backup"], &[&descriptor, &bundle])?;
        if point.workload != workload {
            return Err("Repository returned a different native workload".into());
        }
        Ok(point)
    }
}

/// One native bundle at a time, in a private folder that goes with the value. Keep the lock as
/// long as the folder: without it the folder counts as abandoned.
fn local_stage() -> Res<(crate::operation_lock::OperationLock, wire::Stage)> {
    let place = crate::staging::open()?;
    let root = place.restore();
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join(crate::staging::LOCK))
        .map_err(|_| "Cannot open the backup disk staging lock")?;
    let lock = crate::operation_lock::OperationLock::of(lock);
    lock.try_lock()
        .map_err(|_| "The backup disk is staging another operation")?;
    // A folder that cannot go is no reason to miss this backup. The inventory reports it too.
    if let Err(e) = crate::staging::clear_abandoned(&root, &lock) {
        eprintln!("airgap native: {e}");
    }
    let stage = wire::Stage::new(&root)?;
    Ok((lock, stage))
}

/// The engine's own reason, which it writes last. It names no secret.
fn last_words(errors: &str) -> Option<String> {
    let line = errors.lines().rev().find(|l| !l.trim().is_empty())?;
    Some(
        line.trim_start_matches("airgap-engine: ")
            .chars()
            .filter(|c| !c.is_control())
            .take(400)
            .collect(),
    )
}

fn engine(args: &[&str], paths: &[&Path]) -> Res<Point> {
    let mut command = sys::cmd(adapter_engine())?;
    command.args(args).args(paths);
    crate::jobs::owes_copies(&mut command)?;
    let output = command
        .output()
        .map_err(|_| "Cannot start the repository adapter")?;
    if !output.status.success() {
        return Err(last_words(&String::from_utf8_lossy(&output.stderr)).unwrap_or_else(|| {
            "The repository rejected, could not verify, or could not replicate this native workload point".into()
        }));
    }
    let mut points = output
        .stdout
        .split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice::<Point>(line).ok());
    let point = points
        .next()
        .filter(valid_point)
        .ok_or("No verified native workload receipt")?;
    if points.next().is_some() {
        return Err("The repository returned more than one native point".into());
    }
    Ok(point)
}

fn valid_point(point: &Point) -> bool {
    point.bytes > 0
        && point.workload.valid_capture()
        && crate::engine::split_snapshot(&point.snapshot).is_some_and(|(run, vm)| {
            point.workload.lineage.slot().as_deref() == Ok(vm)
                && crate::timefmt::parse_stamp(run).is_some_and(|time| {
                    crate::timefmt::stamp(time) == run
                        && crate::timefmt::iso(time) == point.time
                        && point
                            .workload
                            .origin
                            .as_ref()
                            .is_none_or(|o| o.captured <= time)
                })
        })
}

fn points_at(state: &Path) -> Vec<Point> {
    let points = fs::read(state)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    points
        .as_ref()
        .and_then(|state| state["native"].as_array())
        .into_iter()
        .flatten()
        .filter_map(decode_point)
        .collect()
}

pub(crate) fn decode_point(value: &Value) -> Option<Point> {
    serde_json::from_value::<Point>(value.clone())
        .ok()
        .filter(valid_point)
}

pub(super) fn points() -> Vec<Point> {
    points_at(&Path::new(ENGINE_STATE).join("backups.json"))
}

pub(super) fn history(catalog: &Catalog, profiles: &Profiles) -> Vec<Value> {
    points()
        .into_iter()
        .map(|point| {
            let lineage = &point.workload.lineage;
            let current = catalog.get(&lineage.source).ok();
            let offer = current
                .ok_or_else(|| "The point's original native source is not enrolled".to_string())
                .and_then(|source| historic(&point, source, profiles))
                .and_then(|target| {
                    let label = point_restore_label(&target, &point)?;
                    Ok(json!({"label":label,"revision":target.fingerprint()}))
                });
            let offer = if point.workload.server.is_some() {
                Ok(json!({"label":server::RESTORES_TO,"revision":server::LOCAL}))
            } else {
                offer
            };
            let (restore, restore_error) = match offer {
                Ok(offer) => (Some(offer), None),
                Err(error) if lineage.platform == "export" => (None, Some(error)),
                Err(_) => (None, None),
            };
            json!({
                "snapshot":point.snapshot,"time":point.workload.origin.as_ref().map(|o|crate::timefmt::iso(o.captured)).unwrap_or_else(||point.time.clone()),"bytes":point.bytes,
                "origin":point.workload.origin,"committed":point.time,"provider_check":managed::observation(&point),
                "name":point.workload.name,"source":lineage.source,"object":lineage.object,
                "identity":lineage.identity,"instance":lineage.instance,
                "source_label":current.map_or(&point.workload.label, |s| &s.label),
                "platform":lineage.platform,"consistency":point.workload.consistency,
                "coordinated_storage":point.workload.coordinated_storage,"restore":restore,
                "restore_error":restore_error,"server":point.workload.server
            })
        })
        .collect()
}

fn historic(point: &Point, source: &Source, profiles: &Profiles) -> Res<Target> {
    let lineage = &point.workload.lineage;
    let profile = source.profile(profiles)?;
    if profile.native.is_none()
        || source.instance != lineage.instance
        || source.id != lineage.source
    {
        return Err("The point's original native source is not enrolled".into());
    }
    let target = Target {
        profile: profile.clone(),
        source: source.id.clone(),
        instance: source.instance.clone(),
        object: lineage.object.clone(),
        kind: point
            .workload
            .origin
            .as_ref()
            .map(|o| o.kind.clone())
            .unwrap_or_default(),
        identity: lineage.identity.clone(),
        name: point.workload.name.clone(),
        node: None,
        label: source.label.clone(),
    };
    if target.workload().lineage != *lineage {
        return Err("The point does not belong to this native source".into());
    }
    Ok(target)
}

fn point_restore_label(target: &Target, point: &Point) -> Res<String> {
    if target.profile.platform == Platform::Export {
        return target
            .export()?
            .restore_label(&target.subject(), point.workload.origin.as_ref());
    }
    restore_label(target).ok_or_else(|| {
        "Choose a new destination and check the original source's restore settings".into()
    })
}

fn restore_label(target: &Target) -> Option<String> {
    let settings = target.profile.native.as_ref()?;
    match target.profile.platform {
        Platform::Cloud => target.cloud().ok()?.restore_label(&target.subject()),
        Platform::Proxmox => Some(format!(
            "{} on {}",
            settings.restore_storage.as_ref()?,
            settings.restore_node.as_ref()?
        )),
        Platform::Docker => Some(target.label.clone()),
        Platform::Vcenter | Platform::Esxi => vmware::restore_label(target),
        Platform::Tenant => {
            let scope = tenant::enrolled(target).ok()?.scope();
            Some(format!("{} · {}", scope, vmware::restore_label(target)?))
        }
        Platform::Hyperv if settings.hyperv.as_ref().is_some_and(|s| s.restore) => {
            Some(target.label.clone())
        }
        _ => None,
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Task {
    Verify {
        snapshot: String,
    },
    Restore {
        snapshot: String,
        destination: String,
        revision: String,
    },
    /// One folder of a backed-up server.
    Browse {
        snapshot: String,
        path: String,
    },
    /// One file of a backed-up server, for the person's own computer.
    Fetch {
        snapshot: String,
        path: String,
    },
}

impl Task {
    pub fn confirmation(&self) -> Option<String> {
        match self {
            Self::Restore { destination, .. } => Some(destination.clone()),
            _ => None,
        }
    }

    pub fn summary(&self) -> String {
        match self {
            Self::Verify { snapshot } => format!("verify native workload point {snapshot}"),
            Self::Restore {
                snapshot,
                destination,
                ..
            } => format!("restore native workload point {snapshot} as {destination}"),
            Self::Browse { snapshot, path } => format!("open {path} in {snapshot}"),
            Self::Fetch { snapshot, path } => format!("download {path} from {snapshot}"),
        }
    }

    /// The point whose files are looked at.
    pub fn files_of(&self) -> Option<&str> {
        match self {
            Self::Browse { snapshot, .. } | Self::Fetch { snapshot, .. } => Some(snapshot),
            _ => None,
        }
    }

    fn point(&self) -> Res<Point> {
        let (Self::Verify { snapshot }
        | Self::Restore { snapshot, .. }
        | Self::Browse { snapshot, .. }
        | Self::Fetch { snapshot, .. }) = self;
        if !validate::snapshot_ok(snapshot) {
            return Err("Choose an exact native recovery point".into());
        }
        points()
            .into_iter()
            .find(|p| p.snapshot == *snapshot)
            .ok_or_else(|| "Native recovery point is not in the working repository".into())
    }

    fn destination(&self, point: &Point) -> Res<Option<(Target, String, String)>> {
        let Self::Restore {
            destination,
            revision,
            ..
        } = self
        else {
            return Ok(None);
        };
        let catalog = load(Path::new(CATALOG))?;
        let profiles = connections(&catalog)?;
        let source = catalog.get(&point.workload.lineage.source)?;
        let target = historic(point, source, &profiles)?;
        if target.fingerprint() != *revision {
            return Err(
                "The native restore destination changed. Reopen the recovery point.".into(),
            );
        }
        let valid = match target.profile.platform {
            Platform::Cloud => {
                cloud::valid_destination(destination)
                    && !destination.eq_ignore_ascii_case(&target.name)
            }
            Platform::Export => key(destination) && !destination.eq_ignore_ascii_case(&target.name),
            Platform::Proxmox => {
                proxmox::valid_destination(destination)
                    && !target.object.ends_with(&format!(":{destination}"))
            }
            Platform::Docker => docker::valid_destination(destination),
            Platform::Vcenter | Platform::Esxi | Platform::Tenant => {
                vmware::valid_destination(destination)
            }
            Platform::Hyperv => hyperv::valid_destination(destination, &target.name),
            _ => false,
        };
        if !valid {
            return Err(
                "Choose a new destination and check the original source's restore settings".into(),
            );
        }
        let label = point_restore_label(&target, point)?;
        Ok(Some((target, destination.clone(), label)))
    }

    pub fn validate(&self) -> Res<()> {
        let point = self.point()?;
        if server::handles(self, &point)? {
            return Ok(());
        }
        self.destination(&point).map(|_| ())
    }

    pub fn execute(&self, id: &str, log: &mut Log, res: &mut ActResult) -> Res<String> {
        let point = self.point()?;
        if server::handles(self, &point)? {
            return server::recover(self, &point, id, log, res);
        }
        let destination = self.destination(&point)?;
        log.line(&format!(
            "Read and verify the exact point for {}",
            point.workload.name
        ));
        let Some((target, destination, label)) = destination else {
            if point.workload.lineage.platform == "cloud" {
                return managed::verify_provider(&point);
            }
            if point.workload.lineage.platform == "export" {
                let proof = match point.workload.origin.as_ref().map(|o| o.format.as_str()) {
                    Some(export::POSTGRES_FORMAT) => {
                        with_verified_bundle(&point, export::verify_postgres)?;
                        Some("decoded the PostgreSQL archive")
                    }
                    Some(export::OVIRT_FORMAT) => {
                        with_verified_bundle(&point, |bundle| {
                            export::verify_ovirt(bundle, &point.workload.lineage.identity)
                        })?;
                        Some("checked the oVirt appliance")
                    }
                    _ => None,
                };
                if let Some(proof) = proof {
                    return Ok(format!(
                        "Verified {} bytes and {proof} for {}",
                        point.bytes, point.workload.name
                    ));
                }
            }
            verify_point(&point)?;
            return Ok(format!(
                "Verified {} bytes for {}",
                point.bytes, point.workload.name
            ));
        };
        log.line(&format!("Restore a new copy to {label}"));
        with_verified_bundle(&point, |bundle| match target.profile.platform {
            Platform::Cloud => {
                target
                    .cloud()?
                    .restore(&target.subject(), &managed::receipt(bundle)?, &destination)
            }
            Platform::Export => target.export()?.restore(
                &target.subject(),
                bundle,
                &destination,
                point.workload.origin.as_ref(),
            ),
            Platform::Proxmox => proxmox::restore(&target, bundle, &destination),
            Platform::Docker => docker::restore(&target, bundle, &destination),
            Platform::Vcenter | Platform::Esxi | Platform::Tenant => {
                vmware::restore(&target, bundle, &destination)
            }
            Platform::Hyperv => hyperv::restore(&target, bundle, &destination),
            _ => Err("No native restore adapter is available for this platform".into()),
        })
    }
}

pub(crate) fn verify_point(point: &Point) -> Res<()> {
    if engine(&["native-read", &point.snapshot], &[])? != *point {
        return Err("Repository returned a different native workload".into());
    }
    Ok(())
}

pub(super) fn replica_node(source: &Source, profiles: &Profiles) -> Res<String> {
    let profile = source.profile(profiles)?;
    let settings = profile
        .native
        .as_ref()
        .ok_or("Configure native replica access at both sites")?;
    let node = match source.platform {
        Platform::Proxmox if settings.replica_bridge.is_some() => settings.restore_node.as_deref(),
        Platform::Vcenter | Platform::Esxi if !profile.primary => settings
            .vmware
            .as_ref()
            .and_then(vmware::replica::configured_host),
        _ => None,
    };
    node.map(str::to_owned)
        .ok_or("Configure a replica-enabled restore location for each site".into())
}

pub(super) fn replica_target(
    source: &Source,
    profiles: &Profiles,
    node: &str,
    vmid: &str,
    uid: &str,
    vmware_object: Option<&str>,
) -> Res<Target> {
    let profile = source.profile(profiles)?;
    if replica_node(source, profiles)? != node || source.instance.is_none() {
        return Err("The replica site identity or configured placement is unavailable".into());
    }
    let (object, name) = match source.platform {
        Platform::Proxmox if proxmox::valid_destination(vmid) && proxmox::valid_uid(uid) => {
            (format!("qemu:{vmid}"), format!("VM {vmid}"))
        }
        Platform::Vcenter | Platform::Esxi
            if source.instance.as_deref().is_some_and(vmware::valid_uuid)
                && vmware::valid_uuid(uid)
                && vmware_object.is_none_or(vmware::object_ref) =>
        {
            (vmware_object.unwrap_or_default().into(), vmid.into())
        }
        _ => return Err("The replica requires a supported and pinned VM identity".into()),
    };
    Ok(Target {
        profile: profile.clone(),
        source: source.id.clone(),
        instance: source.instance.clone(),
        object,
        identity: uid.into(),
        kind: "vm".into(),
        name,
        node: Some(node.into()),
        label: source.label.clone(),
    })
}

impl Target {
    pub(super) fn replica(
        &self,
        command: proxmox::replica::Command,
    ) -> Res<Option<proxmox::replica::State>> {
        let (alias, subject) = proxmox::source(self)?;
        wire::replica(alias, subject, self.replica_settings()?, command, None)
    }

    fn replica_settings(&self) -> Res<&Settings> {
        self.profile
            .native
            .as_ref()
            .ok_or("Missing Proxmox replica settings".into())
    }

    pub(super) fn import_replica(
        &self,
        point: &Point,
        owner: &str,
    ) -> Res<proxmox::replica::State> {
        self.replica_with_bundle(
            point,
            proxmox::replica::Command::Import {
                owner: owner.into(),
                bytes: point.bytes,
            },
        )?
        .ok_or("Proxmox did not return a replica identity".into())
    }

    pub(super) fn check_replica_import(&self, point: &Point, owner: &str) -> Res<()> {
        self.replica_with_bundle(
            point,
            proxmox::replica::Command::CheckImport {
                owner: owner.into(),
                bytes: point.bytes,
            },
        )
        .map(drop)
    }

    fn replica_with_bundle(
        &self,
        point: &Point,
        command: proxmox::replica::Command,
    ) -> Res<Option<proxmox::replica::State>> {
        let (alias, subject) = proxmox::source(self)?;
        let settings = self.replica_settings()?;
        with_verified_bundle(point, |bundle| {
            wire::replica(alias, subject, settings, command, Some(bundle))
        })
    }
}

pub(super) fn with_verified_bundle<T>(point: &Point, run: impl FnOnce(&Path) -> Res<T>) -> Res<T> {
    let (_lock, stage) = local_stage()?;
    stage.require(point.bytes)?;
    let bundle = stage.path().join(BUNDLE);
    if engine(&["native-read", &point.snapshot], &[&bundle])? != *point {
        return Err("Repository returned a different native workload".into());
    }
    run(&bundle)
}

pub(crate) fn thaw(args: &[String]) -> ExitCode {
    match proxmox::thaw(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("airgap native freeze watchdog: {message}");
            ExitCode::FAILURE
        }
    }
}

pub(crate) fn receive(args: &[String]) -> ExitCode {
    let status = (|| {
        let [provider, spool, extra @ ..] = args else {
            return Err("Invalid native provider arguments".into());
        };
        let spool = PathBuf::from(spool);
        wire::receive(provider, &spool, extra)
    })();
    match status {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("airgap native: {message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point() -> Res<Point> {
        let lineage = Lineage {
            platform: "proxmox".into(),
            source: "east-pve".into(),
            instance: Some("pve-east".into()),
            object: "qemu:310".into(),
            identity: "a1b2c3d4e5f6a7b8c9d0".into(),
        };
        Ok(Point {
            snapshot: format!("20280229-235959_{}", lineage.slot()?),
            time: "2028-02-29T23:59:59Z".into(),
            bytes: 1,
            workload: Workload {
                lineage,
                label: "East PVE".into(),
                name: "Ledger".into(),
                coordinated_storage: None,
                origin: None,
                server: None,
                consistency: Some(Consistency::PoweredOff),
            },
        })
    }

    #[test]
    fn a_refusal_of_the_engine_is_told_in_its_own_words() {
        let said = last_words("reading\nairgap-engine: The backups\u{1b} are missing.\n\n");
        assert_eq!(said.unwrap(), "The backups are missing.");
        assert_eq!(last_words("\n"), None);
    }

    #[test]
    fn native_points_require_positive_bytes_exact_lineage_and_canonical_time() -> Res<()> {
        let point = point()?;
        assert!(valid_point(&point));

        for invalid in [
            Point {
                bytes: 0,
                ..point.clone()
            },
            Point {
                snapshot: point.snapshot.replace("20280229", "20270229"),
                time: "2027-02-29T23:59:59Z".into(),
                ..point.clone()
            },
            Point {
                snapshot: point.snapshot.replace("20280229", "20270229"),
                time: "2027-03-01T23:59:59Z".into(),
                ..point.clone()
            },
            Point {
                snapshot: point.snapshot.replace("235959", "245959"),
                ..point.clone()
            },
            Point {
                snapshot: point.snapshot.replace("20280229", "2028-229"),
                ..point.clone()
            },
            Point {
                time: "2028-02-29T23:59:58Z".into(),
                ..point.clone()
            },
            Point {
                time: "2028-02-29T23:59:59Zextra".into(),
                ..point.clone()
            },
            Point {
                time: "2028-02-29T23:59:éZ".into(),
                ..point.clone()
            },
            Point {
                snapshot: format!("{}_suffix", point.snapshot),
                ..point.clone()
            },
        ] {
            assert!(!valid_point(&invalid), "{invalid:?}");
        }

        let mut wrong_instance = point.clone();
        wrong_instance.workload.lineage.instance = Some("replaced-cluster".into());
        assert!(!valid_point(&wrong_instance));
        let mut wrong_uid = point.clone();
        wrong_uid.workload.lineage.identity = "00000000000000000000".into();
        assert!(!valid_point(&wrong_uid));
        let mut wrong_platform = point;
        wrong_platform.workload.lineage.platform = "physical".into();
        assert!(!valid_point(&wrong_platform));
        Ok(())
    }

    #[test]
    fn native_history_ignores_invalid_receipts_without_hiding_valid_ones() -> Res<()> {
        let point = point()?;
        let invalid = Point {
            bytes: 0,
            ..point.clone()
        };
        let dir = crate::testdir::TempDir::new("native-invalid-points");
        let state = dir.join("state.json");
        let rows = json!({"native":[invalid, {"snapshot":"incomplete"}, point]});
        fs::write(&state, rows.to_string()).map_err(|e| e.to_string())?;
        assert_eq!(points_at(&state), [point]);
        Ok(())
    }

    #[test]
    fn export_restore_offer_requires_the_original_enrolled_format() -> Res<()> {
        let profile: Profile = serde_json::from_value(json!({
            "platform":"export", "address":"database.example.test",
            "native":{"export":{
                "provider":"sql-server", "installation":"west", "tenant":"finance",
                "project":"ledger", "spool":"/srv/airgap/ledger/incoming",
                "recovery":"/srv/airgap/ledger/recovered", "max_age_seconds":3600,
                "workloads":[{"id":"ledger","identity":"db-1","name":"Ledger","format":"mssql-bak"}]
            }}
        }))
        .unwrap();
        let target = Target {
            profile,
            source: "finance".into(),
            instance: Some("sql-server/west/finance/ledger".into()),
            object: "ledger".into(),
            kind: "database".into(),
            identity: "db-1".into(),
            name: "Ledger".into(),
            node: None,
            label: "Finance".into(),
        };
        let mut point = point()?;
        point.workload = target.workload();
        point.snapshot = format!("20280229-235959_{}", point.workload.lineage.slot()?);
        point.workload.origin = Some(crate::native_point::Origin {
            kind: "database".into(),
            captured: 1_830_000_000,
            format: "mssql-bak".into(),
        });
        assert!(valid_point(&point));
        assert!(point_restore_label(&target, &point)?.contains("Private export recovery"));
        point.workload.origin.as_mut().unwrap().format = "legacy-export".into();
        assert!(valid_point(&point));
        assert!(
            point_restore_label(&target, &point)
                .unwrap_err()
                .contains("Check the original enrollment")
        );
        Ok(())
    }
}
