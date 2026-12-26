//! Cross-site replica plans and their durable transition receipts.
use super::{
    native::{
        self, Target,
        proxmox::{
            self,
            replica::{Command, State},
        },
        vmware::{self, replica as vmware_replica},
    },
    *,
};
use crate::native_point::{Lineage, Point};
use crate::operation_lock::OperationLock;
use std::{collections::BTreeSet, io::Write, os::unix::fs::OpenOptionsExt, path::PathBuf};

pub(crate) mod cleanroom;

fn state_file() -> String {
    format!("{STATE_DIR}/replicas.json")
}

fn operation_lock() -> Res<OperationLock> {
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(PathBuf::from(STATE_DIR).join("replicas.lock"))
        .map_err(|_| "Cannot open the replica plan lock")?;
    OperationLock::acquire(lock, "Another replica or cleanroom operation is active")
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Side {
    Origin,
    Recovery,
}

impl Side {
    fn other(self) -> Self {
        match self {
            Self::Origin => Self::Recovery,
            Self::Recovery => Self::Origin,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Site {
    source: String,
    instance: String,
    node: String,
    revision: String,
    label: String,
    #[serde(default = "proxmox_platform")]
    platform: Platform,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vmware: Option<vmware_replica::SitePin>,
}

impl Site {
    fn selection(&self, guest: Option<(&str, &str)>) -> String {
        let uid = guest.map(|(_, uid)| uid);
        let mut selected = json!([self.source, self.instance, self.node, self.revision, uid]);
        if is_vmware(self.platform) {
            selected = json!([selected, self.platform, guest.map(|(object, _)| object)]);
        }
        crate::repository::checksum(selected.to_string().as_bytes())
    }

    fn same_instance(&self, other: &Self) -> bool {
        self.instance.eq_ignore_ascii_case(&other.instance)
            || self
                .vmware
                .as_ref()
                .zip(other.vmware.as_ref())
                .is_some_and(|(a, b)| a.host_uuid == b.host_uuid)
    }

    fn replica_site(&self) -> Res<&vmware_replica::SitePin> {
        self.vmware
            .as_ref()
            .ok_or("Missing verified VMware site placement".into())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Guest {
    vmid: String,
    uid: String,
    owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vmware: Option<vmware_replica::GuestPin>,
}

impl Guest {
    fn pin(&self) -> Res<&vmware_replica::GuestPin> {
        self.vmware
            .as_ref()
            .ok_or("Missing verified VMware guest identity".into())
    }

    fn owner(&self) -> Res<String> {
        self.owner
            .clone()
            .ok_or("Missing replica ownership receipt".into())
    }

    fn inspect(&self) -> Command {
        Command::Inspect {
            owner: self.owner.clone(),
        }
    }

    fn fence(&self) -> Command {
        Command::Fence {
            owner: self.owner.clone(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Location {
    side: Side,
    guest: Guest,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Copy {
    operation: String,
    point: Point,
    location: Location,
    created: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Drill {
    copy: Copy,
    running: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Plan {
    id: String,
    revision: String,
    label: String,
    origin: Site,
    recovery: Site,
    active: Location,
    copies: Vec<Copy>,
    drills: Vec<Drill>,
    fenced: Vec<Location>,
    pending: Option<Pending>,
}

impl Plan {
    fn site(&self, side: Side) -> &Site {
        match side {
            Side::Origin => &self.origin,
            Side::Recovery => &self.recovery,
        }
    }

    fn slots(&self) -> BTreeSet<String> {
        let copies = self.copies.iter().map(|c| &c.point.workload.lineage);
        let drills = self.drills.iter().map(|d| &d.copy.point.workload.lineage);
        let taken = self.pending.iter().filter_map(|p| p.point.as_ref());
        let taken = taken.map(|p| &p.workload.lineage);
        let made = copies.chain(drills).chain(taken);
        let made = made.filter_map(|l| l.slot().ok());
        let next = lineage(self.site(self.active.side), &self.active.guest);
        made.chain(next.slot().ok()).collect()
    }

    fn replica(&self, operation: &str) -> Res<&Copy> {
        let copy = self
            .copies
            .last()
            .filter(|copy| copy.operation == operation && copy.location.side == Side::Recovery)
            .ok_or("Choose the latest prepared recovery replica")?;
        if self.active.side != Side::Origin
            || copy.point.workload.lineage != lineage(&self.origin, &self.active.guest)
        {
            return Err(
                "This replica was prepared from a previous serving VM. Prepare a new point.".into(),
            );
        }
        Ok(copy)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Step {
    Replicate {
        vmid: String,
        snapshot: Option<String>,
    },
    Drill {
        vmid: String,
        replica: String,
    },
    StopDrill {
        drill: String,
    },
    Cutover {
        replica: String,
    },
    Return {
        vmid: String,
    },
}

impl Step {
    fn label(&self) -> &'static str {
        match self {
            Self::Replicate { .. } => "prepare replica",
            Self::Drill { .. } => "start isolated drill",
            Self::StopDrill { .. } => "stop isolated drill",
            Self::Cutover { .. } => "cut over to recovery site",
            Self::Return { .. } => "return to origin site with changes",
        }
    }

    fn valid(&self, destination: impl Fn(&str) -> bool) -> bool {
        match self {
            Self::Replicate { vmid, snapshot } => {
                destination(vmid) && snapshot.as_deref().is_none_or(validate::snapshot_ok)
            }
            Self::Drill { vmid, replica } => destination(vmid) && validate::id_ok(replica),
            Self::StopDrill { drill } => validate::id_ok(drill),
            Self::Cutover { replica } => validate::id_ok(replica),
            Self::Return { vmid } => destination(vmid),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Pending {
    id: String,
    step: Step,
    point: Option<Point>,
    materialized: Option<Location>,
    activation_authorized: bool,
    error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Task {
    Create {
        label: String,
        origin: String,
        object: String,
        recovery: String,
        origin_selection: String,
        recovery_selection: String,
    },
    Run {
        plan: String,
        revision: String,
        step: Step,
    },
    Resume {
        plan: String,
        revision: String,
        vmid: Option<String>,
    },
}

impl Task {
    pub fn summary(&self) -> String {
        match self {
            Self::Create { label, .. } => format!("create replica plan {label}"),
            Self::Run { plan, step, .. } => format!("{} for replica plan {plan}", step.label()),
            Self::Resume { plan, .. } => format!("resume replica plan {plan}"),
        }
    }

    pub fn confirmation(&self) -> Option<String> {
        match self {
            Self::Run {
                plan,
                step: Step::Cutover { .. },
                ..
            } => Some(format!("CUTOVER {plan}")),
            Self::Run {
                plan,
                step: Step::Return { .. },
                ..
            } => Some(format!("RETURN {plan}")),
            Self::Resume { plan, .. } => Some(format!("RESUME {plan}")),
            _ => None,
        }
    }

    pub fn validate(&self) -> Res<()> {
        let valid = match self {
            Self::Create {
                label,
                origin,
                object,
                recovery,
                origin_selection,
                recovery_selection,
            } => {
                bounded(label, 96)
                    && label.trim() == label
                    && validate::id_ok(origin)
                    && validate::id_ok(recovery)
                    && origin != recovery
                    && [origin_selection, recovery_selection]
                        .into_iter()
                        .all(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()))
                    && (object
                        .strip_prefix("qemu:")
                        .is_some_and(proxmox::valid_destination)
                        || vmware::object_ref(object))
            }
            Self::Run {
                plan,
                revision,
                step,
            } => {
                validate::id_ok(plan)
                    && validate::id_ok(revision)
                    && step.valid(vmware::valid_destination)
            }
            Self::Resume {
                plan,
                revision,
                vmid,
            } => {
                validate::id_ok(plan)
                    && validate::id_ok(revision)
                    && vmid.as_deref().is_none_or(vmware::valid_destination)
            }
        };
        if !valid {
            return Err(
                "Choose a valid replica plan, site, exact recovery point and destination".into(),
            );
        }
        Ok(())
    }

    pub fn execute(&self, id: &str, log: &mut Log) -> Res<String> {
        self.validate()?;
        let _lock = operation_lock()?;
        let mut plans = read_plans()?;
        let catalog = load(Path::new(CATALOG))?;
        let profiles = connections(&catalog)?;
        let mut backend = Provider {
            catalog: &catalog,
            profiles: &profiles,
            log,
        };
        if let Self::Create {
            label,
            origin,
            object,
            recovery,
            origin_selection,
            recovery_selection,
        } = self
        {
            let mut plan = new_plan(
                id,
                label,
                catalog.get(origin)?,
                object,
                catalog.get(recovery)?,
                &profiles,
            )?;
            if &plan
                .origin
                .selection(Some((object, &plan.active.guest.uid)))
                != origin_selection
                || &plan.recovery.selection(None) != recovery_selection
            {
                return Err(
                    "A selected replica site or VM identity changed. Open the plan form again."
                        .into(),
                );
            }
            backend.enroll(&mut plan, object)?;
            if plans.values().any(|old| {
                std::iter::once(&old.active)
                    .chain(&old.fenced)
                    .chain(old.copies.iter().map(|copy| &copy.location))
                    .chain(old.drills.iter().map(|drill| &drill.copy.location))
                    .any(|loc| {
                        old.site(loc.side).same_instance(&plan.origin)
                            && loc.guest.uid.eq_ignore_ascii_case(&plan.active.guest.uid)
                    })
            }) {
                return Err("This VM already belongs to a replica plan".into());
            }
            if backend
                .control(
                    &plan.origin,
                    &plan.active.guest,
                    plan.active.guest.inspect(),
                )?
                .fenced
            {
                return Err("The original VM already has a replica fence".into());
            }
            plans.insert(id.into(), plan);
            save_plans(&plans)?;
            return Ok(format!(
                "Saved replica plan {label} with two verified site identities"
            ));
        }
        let (Self::Run { plan, revision, .. } | Self::Resume { plan, revision, .. }) = self else {
            unreachable!();
        };
        let mut current = plans
            .get(plan)
            .cloned()
            .ok_or("The replica plan no longer exists")?;
        if &current.revision != revision {
            return Err(
                "The replica plan changed. Open it again before submitting an action.".into(),
            );
        }
        let mut save = |plan: &Plan| {
            plans.insert(plan.id.clone(), plan.clone());
            save_plans(&plans)
        };
        if let Self::Run { step, .. } = self {
            begin(&mut current, id, step.clone(), &mut save)?;
        } else if let Self::Resume { vmid, .. } = self {
            let pending = current
                .pending
                .as_mut()
                .ok_or("This replica plan has no pending operation")?;
            if let Some(vmid) = vmid {
                if !valid_destination(current.origin.platform, vmid) {
                    return Err("Enter a valid destination for this replica provider".into());
                }
                reassign(pending, vmid)?;
                current.revision = id.into();
                save(&current)?;
            }
        }
        run(&mut current, &mut backend, &mut save)
    }
}

fn read_plans() -> Res<BTreeMap<String, Plan>> {
    match fs::read(state_file()) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map_err(|_| "Cannot parse saved replica plans".into())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(_) => Err("Cannot read saved replica plans".into()),
    }
}

/// What the store calls the backups each plan made or makes, by the plan's name.
pub(crate) fn slots() -> Res<Vec<(String, BTreeSet<String>)>> {
    Ok(read_plans()?
        .into_values()
        .map(|plan| (plan.label.clone(), plan.slots()))
        .collect())
}

fn save_plans(plans: &BTreeMap<String, Plan>) -> Res<()> {
    let data = serde_json::to_vec(plans).map_err(|_| "Cannot encode replica plans")?;
    let target = state_file();
    let temporary = format!("{target}.{}", crate::serve::api::new_id(now()));
    let result = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o640)
            .open(&temporary)?;
        if let Some(group) = sys::gid_of(GROUP) {
            std::os::unix::fs::chown(&temporary, Some(0), Some(group))?;
        }
        file.write_all(&data)?;
        file.sync_all()?;
        fs::rename(&temporary, target)?;
        fs::File::open(STATE_DIR)?.sync_all()
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temporary);
        return Err(format!("Cannot durably save replica plan: {error}"));
    }
    Ok(())
}

fn proxmox_platform() -> Platform {
    Platform::Proxmox
}

fn is_vmware(platform: Platform) -> bool {
    matches!(platform, Platform::Vcenter | Platform::Esxi)
}

fn valid_destination(platform: Platform, value: &str) -> bool {
    match platform {
        Platform::Proxmox => proxmox::valid_destination(value),
        Platform::Vcenter | Platform::Esxi => vmware::valid_destination(value),
        _ => false,
    }
}

fn site(source: &Source, profiles: &Profiles) -> Res<Site> {
    let node = native::replica_node(source, profiles)?;
    let uid = if is_vmware(source.platform) {
        "00000000-0000-0000-0000-000000000000"
    } else {
        "00000000000000000000"
    };
    let target = native::replica_target(source, profiles, &node, "100", uid, None)?;
    Ok(Site {
        source: source.id.clone(),
        instance: source
            .instance
            .clone()
            .ok_or("Missing provider instance identity")?,
        node,
        revision: target.fingerprint(),
        label: source.label.clone(),
        platform: source.platform,
        vmware: None,
    })
}

fn eligible_vm(site: &Site, source: &Source, row: &Object) -> bool {
    if row.kind != "vm" {
        return false;
    }
    let vmware = is_vmware(site.platform);
    let (id_valid, node_kind, node_name) = if vmware {
        (
            vmware::object_ref(&row.id) && row.identity.as_deref().is_some_and(vmware::valid_uuid),
            "host",
            site.node.rsplit('/').next().unwrap_or_default(),
        )
    } else {
        (
            row.id
                .strip_prefix("qemu:")
                .is_some_and(proxmox::valid_destination)
                && row.identity.as_deref().is_some_and(proxmox::valid_uid),
            "node",
            site.node.as_str(),
        )
    };
    id_valid
        && source.objects.iter().any(|node| {
            node.kind == node_kind
                && Some(node.id.as_str()) == row.parent.as_deref()
                && (node.name == node_name || (vmware && node.name.eq_ignore_ascii_case(node_name)))
        })
}

fn new_plan(
    id: &str,
    label: &str,
    src: &Source,
    object: &str,
    dst: &Source,
    profiles: &Profiles,
) -> Res<Plan> {
    let origin = site(src, profiles)?;
    let recovery = site(dst, profiles)?;
    if is_vmware(origin.platform) != is_vmware(recovery.platform)
        || origin.instance.eq_ignore_ascii_case(&recovery.instance)
    {
        return Err("Choose two distinct instances of the same replica provider family".into());
    }
    let row = src
        .objects
        .iter()
        .find(|row| row.id == object && eligible_vm(&origin, src, row))
        .ok_or("Refresh inventory and choose a VM on the enrolled origin host")?;
    let original = Guest {
        vmid: if is_vmware(origin.platform) {
            row.name.clone()
        } else {
            object
                .strip_prefix("qemu:")
                .ok_or("Choose a QEMU VM")?
                .into()
        },
        uid: row.identity.clone().ok_or("Missing original VM identity")?,
        owner: None,
        vmware: None,
    };
    Ok(Plan {
        id: id.into(),
        revision: id.into(),
        label: label.into(),
        origin,
        recovery,
        active: Location {
            side: Side::Origin,
            guest: original,
        },
        copies: Vec::new(),
        drills: Vec::new(),
        fenced: Vec::new(),
        pending: None,
    })
}

fn lineage(site: &Site, guest: &Guest) -> Lineage {
    let (platform, object) = match site.platform {
        Platform::Vcenter | Platform::Esxi => (
            if site.platform == Platform::Vcenter {
                "vcenter"
            } else {
                "esxi"
            },
            guest
                .vmware
                .as_ref()
                .map(|pin| pin.object.clone())
                .unwrap_or_default(),
        ),
        _ => ("proxmox", format!("qemu:{}", guest.vmid)),
    };
    Lineage {
        platform: platform.into(),
        source: site.source.clone(),
        instance: Some(site.instance.clone()),
        object,
        identity: guest.uid.clone(),
    }
}

struct Materialized {
    state: State,
    vmware: Option<vmware_replica::GuestPin>,
}

impl From<State> for Materialized {
    fn from(state: State) -> Self {
        Self {
            state,
            vmware: None,
        }
    }
}

impl From<(State, vmware_replica::GuestPin)> for Materialized {
    fn from((state, pin): (State, vmware_replica::GuestPin)) -> Self {
        Self {
            state,
            vmware: Some(pin),
        }
    }
}

trait Backend {
    fn verify_site(&mut self, site: &Site, guest: &Guest) -> Res<()>;
    fn control(&mut self, site: &Site, guest: &Guest, command: Command) -> Res<State>;
    fn existing(&mut self, site: &Site, guest: &Guest, owner: &str) -> Res<Option<Materialized>>;
    fn import(
        &mut self,
        site: &Site,
        guest: &Guest,
        point: &Point,
        owner: &str,
    ) -> Res<Materialized>;
    fn capture(&mut self, site: &Site, guest: &Guest, stopped: bool) -> Res<Point>;
    fn exact(&mut self, snapshot: &str) -> Res<Point>;
}

struct Provider<'a> {
    catalog: &'a Catalog,
    profiles: &'a Profiles,
    log: &'a mut Log,
}

impl Provider<'_> {
    fn target_for(&self, site: &Site, guest: &Guest, object: Option<&str>) -> Res<Target> {
        let source = self.catalog.get(&site.source)?;
        let target = native::replica_target(
            source,
            self.profiles,
            &site.node,
            &guest.vmid,
            &guest.uid,
            object,
        )?;
        if source.platform != site.platform
            || source.instance.as_deref() != Some(&site.instance)
            || target.fingerprint() != site.revision
        {
            return Err(format!(
                "The provider identity or replica profile changed for {}",
                site.label
            ));
        }
        Ok(target)
    }

    fn target(&self, site: &Site, guest: &Guest) -> Res<Target> {
        self.target_for(
            site,
            guest,
            guest.vmware.as_ref().map(|pin| pin.object.as_str()),
        )
    }

    fn enroll(&mut self, plan: &mut Plan, object: &str) -> Res<()> {
        let guest = &mut plan.active.guest;
        if is_vmware(plan.origin.platform) {
            let source = self.target_for(&plan.origin, guest, Some(object))?;
            let origin = vmware_replica::site(&source)?;
            let recovery = vmware_replica::site(&self.target(&plan.recovery, guest)?)?;
            if origin.host_uuid == recovery.host_uuid {
                return Err("Choose two VMware sites with distinct physical hosts".into());
            }
            guest.vmware = Some(vmware_replica::pin_original(&source, &origin)?);
            plan.origin.vmware = Some(origin);
            plan.recovery.vmware = Some(recovery);
        } else {
            self.verify_site(&plan.origin, guest)?;
            self.verify_site(&plan.recovery, guest)?;
        }
        Ok(())
    }
}

impl Backend for Provider<'_> {
    fn verify_site(&mut self, site: &Site, guest: &Guest) -> Res<()> {
        let target = self.target_for(site, guest, None)?;
        if is_vmware(site.platform) {
            return vmware_replica::verify_site(&target, site.replica_site()?);
        }
        target.replica(Command::Site).map(|_| ())
    }

    fn control(&mut self, site: &Site, guest: &Guest, command: Command) -> Res<State> {
        let target = self.target(site, guest)?;
        if is_vmware(site.platform) {
            return vmware_replica::control(
                &target,
                site.replica_site()?,
                guest.pin()?,
                guest.owner.as_deref(),
                command,
            );
        }
        target
            .replica(command)?
            .ok_or("Missing Proxmox replica state".into())
    }

    fn existing(&mut self, site: &Site, guest: &Guest, owner: &str) -> Res<Option<Materialized>> {
        let target = self.target_for(site, guest, None)?;
        if is_vmware(site.platform) {
            return vmware_replica::existing(&target, site.replica_site()?, &guest.vmid, owner)
                .map(|found| found.map(Into::into));
        }
        target
            .replica(Command::Find {
                owner: owner.into(),
            })
            .map(|found| found.map(Into::into))
    }

    fn import(
        &mut self,
        site: &Site,
        guest: &Guest,
        point: &Point,
        owner: &str,
    ) -> Res<Materialized> {
        self.log.line(&format!(
            "Stream verified {} to {} VM {}",
            point.snapshot, site.label, guest.vmid
        ));
        let target = self.target_for(site, guest, None)?;
        if is_vmware(site.platform) {
            return native::with_verified_bundle(point, |bundle| {
                vmware_replica::import(
                    &target,
                    site.replica_site()?,
                    point,
                    bundle,
                    &guest.vmid,
                    owner,
                )
                .map(Into::into)
            });
        }
        target.import_replica(point, owner).map(Into::into)
    }

    fn capture(&mut self, site: &Site, guest: &Guest, stopped: bool) -> Res<Point> {
        let target = self.target(site, guest)?;
        let owner = if stopped { Some(guest.owner()?) } else { None };
        if is_vmware(site.platform) {
            return target.capture_checked(self.log, owner.as_deref(), || {
                let state = vmware_replica::control(
                    &target,
                    site.replica_site()?,
                    guest.pin()?,
                    guest.owner.as_deref(),
                    guest.inspect(),
                )?;
                if stopped {
                    require_fenced(state)
                } else if state.fenced {
                    Err("The VMware serving VM is fenced".into())
                } else {
                    Ok(())
                }
            });
        }
        target.capture(self.log, owner.as_deref())
    }

    fn exact(&mut self, snapshot: &str) -> Res<Point> {
        native::points()
            .into_iter()
            .find(|p| p.snapshot == snapshot)
            .ok_or("The exact native point is no longer in the working repository".into())
    }
}

fn begin(
    plan: &mut Plan,
    id: &str,
    step: Step,
    save: &mut impl FnMut(&Plan) -> Res<()>,
) -> Res<()> {
    if plan.pending.is_some() {
        return Err("Resume the pending replica operation before starting another".into());
    }
    if !step.valid(|value| valid_destination(plan.origin.platform, value)) {
        return Err("Enter a valid destination for this replica provider".into());
    }
    match &step {
        Step::Replicate { .. } if plan.active.side == Side::Origin => {}
        Step::Drill { replica, .. } | Step::Cutover { replica } => {
            plan.replica(replica)?;
        }
        Step::StopDrill { drill }
            if plan
                .drills
                .iter()
                .any(|d| &d.copy.operation == drill && d.running) => {}
        Step::Return { .. } if plan.active.side == Side::Recovery => {}
        _ => {
            return Err(
                "The requested action does not match the plan's current serving site".into(),
            );
        }
    }
    plan.revision = id.into();
    plan.pending = Some(Pending {
        id: id.into(),
        step,
        error: None,
        point: None,
        materialized: None,
        activation_authorized: false,
    });
    save(plan)
}

fn reassign(pending: &mut Pending, replacement: &str) -> Res<()> {
    if pending.materialized.is_some() || pending.activation_authorized {
        return Err("Resume the already verified VMID for this operation".into());
    }
    match &mut pending.step {
        Step::Replicate { vmid, .. } | Step::Drill { vmid, .. } | Step::Return { vmid } => {
            *vmid = replacement.into();
            Ok(())
        }
        _ => Err("This pending operation has no new replica VMID".into()),
    }
}

fn save_pending(
    plan: &mut Plan,
    pending: &Pending,
    save: &mut impl FnMut(&Plan) -> Res<()>,
) -> Res<()> {
    plan.pending = Some(pending.clone());
    save(plan)
}

fn run(
    plan: &mut Plan,
    backend: &mut impl Backend,
    save: &mut impl FnMut(&Plan) -> Res<()>,
) -> Res<String> {
    let mut pending = plan
        .pending
        .clone()
        .ok_or("Missing pending replica operation")?;
    pending.error = None;
    match advance(plan, &mut pending, backend, save) {
        Ok(message) => {
            plan.pending = None;
            save(plan)?;
            Ok(message)
        }
        Err(error) => {
            pending.error = Some(error.clone());
            save_pending(plan, &pending, save)?;
            Err(error)
        }
    }
}

fn inspect(plan: &Plan, backend: &mut impl Backend, loc: &Location) -> Res<State> {
    backend.control(plan.site(loc.side), &loc.guest, loc.guest.inspect())
}

fn passive(state: &State) -> bool {
    !state.running && state.isolated && !state.fenced
}

fn require_fenced(state: State) -> Res<()> {
    if state.running || !state.fenced || !state.isolated {
        return Err(
            "The serving site's stopped VM fence is not verifiable. Activation is blocked.".into(),
        );
    }
    Ok(())
}

fn warm_copy(
    plan: &mut Plan,
    pending: &mut Pending,
    backend: &mut impl Backend,
    save: &mut impl FnMut(&Plan) -> Res<()>,
    vmid: &str,
) -> Res<Location> {
    if let Some(loc) = &pending.materialized {
        return Ok(loc.clone());
    }
    let point = pending
        .point
        .as_ref()
        .ok_or("Missing verified replica point")?;
    let side = plan.active.side.other();
    let site = plan.site(side);
    let mut guest = Guest {
        vmid: vmid.into(),
        uid: point.workload.lineage.identity.clone(),
        owner: Some(pending.id.clone()),
        vmware: None,
    };
    let Materialized { state, vmware } = match backend.existing(site, &guest, &pending.id)? {
        Some(receipt) => receipt,
        None => backend.import(site, &guest, point, &pending.id)?,
    };
    if !passive(&state) || state.identity.eq_ignore_ascii_case(&guest.uid) {
        return Err("The prepared copy has no distinct, stopped and isolated identity".into());
    }
    if let Some(mut pin) = vmware {
        if pin.same_mac(plan.active.guest.pin()?) {
            return Err("The VMware replica reused the serving VM's MAC address".into());
        }
        pin.drill = matches!(pending.step, Step::Drill { .. });
        guest.vmware = Some(pin);
    } else if is_vmware(site.platform) {
        return Err("Missing verified VMware import placement and guest identity".into());
    }
    guest.uid = state.identity;
    let loc = Location { side, guest };
    pending.materialized = Some(loc.clone());
    save_pending(plan, pending, save)?;
    Ok(loc)
}

fn verified_point(
    plan: &mut Plan,
    pending: &mut Pending,
    backend: &mut impl Backend,
    save: &mut impl FnMut(&Plan) -> Res<()>,
    snapshot: Option<&str>,
    stopped: bool,
) -> Res<Point> {
    if let Some(point) = &pending.point {
        return Ok(point.clone());
    }
    let active = &plan.active;
    let site = plan.site(active.side);
    let point = match snapshot {
        Some(snapshot) => backend.exact(snapshot)?,
        None => backend.capture(site, &active.guest, stopped)?,
    };
    if point.workload.lineage != lineage(site, &active.guest)
        || (stopped
            && point.workload.consistency != Some(crate::native_point::Consistency::PoweredOff))
    {
        return Err(
            "The recovery point does not match the exact serving VM and power state".into(),
        );
    }
    pending.point = Some(point.clone());
    save_pending(plan, pending, save)?;
    Ok(point)
}

fn activate(
    plan: &mut Plan,
    pending: &mut Pending,
    backend: &mut impl Backend,
    save: &mut impl FnMut(&Plan) -> Res<()>,
    target: Location,
) -> Res<()> {
    let current = plan.active.clone();
    for loc in &plan.fenced {
        require_fenced(inspect(plan, backend, loc)?)?;
    }
    if !pending.activation_authorized {
        if !passive(&inspect(plan, backend, &target)?) {
            return Err("Activation requires an owned, stopped and isolated target".into());
        }
        let state = inspect(plan, backend, &current)?;
        if state.running {
            return Err("Shut down the serving VM gracefully before activating the replica".into());
        }
        require_fenced(backend.control(
            plan.site(current.side),
            &current.guest,
            current.guest.fence(),
        )?)?;
        pending.activation_authorized = true;
        save_pending(plan, pending, save)?;
    }
    require_fenced(inspect(plan, backend, &current)?)?;
    let after = backend.control(
        plan.site(target.side),
        &target.guest,
        Command::Promote {
            owner: target.guest.owner()?,
        },
    )?;
    if !after.running || after.isolated || after.fenced {
        return Err(
            "The provider did not observe the target running with its service link up".into(),
        );
    }
    require_fenced(inspect(plan, backend, &current)?)?;
    plan.fenced.push(current);
    plan.active = target;
    Ok(())
}

fn advance(
    plan: &mut Plan,
    pending: &mut Pending,
    backend: &mut impl Backend,
    save: &mut impl FnMut(&Plan) -> Res<()>,
) -> Res<String> {
    let active = plan.active.clone();
    backend.verify_site(&plan.origin, &active.guest)?;
    backend.verify_site(&plan.recovery, &active.guest)?;
    match pending.step.clone() {
        Step::Replicate { vmid, snapshot } => {
            let state = inspect(plan, backend, &active)?;
            if state.fenced {
                return Err("The serving VM is fenced".into());
            }
            if pending.point.is_none() {
                let mut destination = active.guest.clone();
                destination.vmid = vmid.clone();
                backend.existing(&plan.recovery, &destination, &pending.id)?;
            }
            let point = verified_point(plan, pending, backend, save, snapshot.as_deref(), false)?;
            let loc = warm_copy(plan, pending, backend, save, &vmid)?;
            if !passive(&inspect(plan, backend, &loc)?) {
                return Err("The prepared copy is no longer stopped and isolated".into());
            }
            plan.copies.push(Copy {
                operation: pending.id.clone(),
                point,
                location: loc,
                created: now(),
            });
            Ok(format!(
                "Replica VM {vmid} is verified, stopped and isolated"
            ))
        }
        Step::Drill { vmid, replica } => {
            let point = plan.replica(&replica)?.point.clone();
            pending.point = Some(point.clone());
            let loc = warm_copy(plan, pending, backend, save, &vmid)?;
            let state = backend.control(
                plan.site(loc.side),
                &loc.guest,
                Command::Drill {
                    owner: loc.guest.owner()?,
                },
            )?;
            if !state.running || !state.isolated || state.fenced {
                return Err("The provider did not observe an isolated drill boot".into());
            }
            plan.drills.push(Drill {
                copy: Copy {
                    operation: pending.id.clone(),
                    point,
                    location: loc,
                    created: now(),
                },
                running: true,
            });
            Ok(format!(
                "Drill VM {vmid} is running with no network adapter"
            ))
        }
        Step::StopDrill { drill } => {
            let row = plan
                .drills
                .iter()
                .position(|d| d.copy.operation == drill)
                .ok_or("Drill not found")?;
            let loc = plan.drills[row].copy.location.clone();
            let state = backend.control(
                plan.site(loc.side),
                &loc.guest,
                Command::Stop {
                    owner: loc.guest.owner()?,
                },
            )?;
            if !passive(&state) {
                return Err("The drill did not stop and remain isolated".into());
            }
            plan.drills[row].running = false;
            Ok(format!(
                "Drill VM {} is stopped and retained",
                loc.guest.vmid
            ))
        }
        Step::Cutover { replica } => {
            let loc = plan.replica(&replica)?.location.clone();
            let vmid = loc.guest.vmid.clone();
            activate(plan, pending, backend, save, loc)?;
            Ok(format!(
                "Recovery VM {vmid} is serving. The original VM is stopped and fenced."
            ))
        }
        Step::Return { vmid } => {
            for loc in &plan.fenced {
                require_fenced(inspect(plan, backend, loc)?)?;
            }
            if pending.point.is_none() {
                let mut destination = active.guest.clone();
                destination.vmid = vmid.clone();
                backend.existing(&plan.origin, &destination, &pending.id)?;
                let site = plan.site(active.side);
                if is_vmware(site.platform) {
                    require_fenced(backend.control(site, &active.guest, active.guest.fence())?)?;
                } else {
                    let stopped = backend.control(
                        site,
                        &active.guest,
                        Command::Stop {
                            owner: active.guest.owner()?,
                        },
                    )?;
                    if !passive(&stopped) {
                        return Err("The recovery VM did not stop and remain isolated".into());
                    }
                }
            }
            let point = verified_point(plan, pending, backend, save, None, true)?;
            let origin_label = plan.origin.label.clone();
            let state = inspect(plan, backend, &active)?;
            if state.running || !state.isolated {
                return Err(
                    "The recovery VM changed after its final point. Activation is blocked.".into(),
                );
            }
            // The VMware return point was captured behind a fence. If it
            // disappeared, the prior capture is no longer safe to activate.
            if is_vmware(plan.site(active.side).platform)
                || pending.activation_authorized
                || state.fenced
            {
                require_fenced(state)?;
            } else {
                require_fenced(backend.control(
                    plan.site(active.side),
                    &active.guest,
                    active.guest.fence(),
                )?)?;
            }
            let loc = warm_copy(plan, pending, backend, save, &vmid)?;
            activate(plan, pending, backend, save, loc.clone())?;
            plan.copies.push(Copy {
                operation: pending.id.clone(),
                point,
                location: loc,
                created: now(),
            });
            Ok(format!(
                "Origin VM {vmid} is serving the final recovery point at {origin_label}. Previous VMs remain fenced."
            ))
        }
    }
}

pub(super) fn view(catalog: &Catalog, profiles: &Profiles) -> Value {
    let sites: Vec<_> = catalog
        .sources
        .iter()
        .filter_map(|source| {
            let pinned = site(source, profiles).ok()?;
            let vms: Vec<_> = source
                .objects
                .iter()
                .filter_map(|vm| {
                    if !eligible_vm(&pinned, source, vm) {
                        return None;
                    }
                    let uid = vm.identity.as_deref()?;
                    Some(json!({
                        "id": vm.id,
                        "name": vm.name,
                        "selection": pinned.selection(Some((&vm.id, uid)))
                    }))
                })
                .collect();
            Some(json!({
                "id": source.id,
                "label": source.label,
                "platform": source.platform,
                "selection": pinned.selection(None),
                "vms": vms
            }))
        })
        .collect();
    match read_plans() {
        Ok(plans) => json!({"sites":sites,"plans":plans.into_values().collect::<Vec<_>>()}),
        Err(error) => json!({"sites":sites,"error":error,"plans":[]}),
    }
}

#[cfg(test)]
mod tests;
