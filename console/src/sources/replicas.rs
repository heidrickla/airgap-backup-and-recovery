//! Cross-site replica plans and their durable transition receipts.
use super::{
    native::{
        self, Target,
        proxmox::{
            self,
            replica::{Command, State},
        },
    },
    *,
};
use crate::native_point::{Lineage, Point};
use std::{io::Write, os::unix::fs::OpenOptionsExt, path::PathBuf};

fn state_file() -> String {
    format!("{STATE_DIR}/replicas.json")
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
}

impl Site {
    fn selection(&self, vm_uid: Option<&str>) -> String {
        crate::repository::checksum(
            json!([self.source, self.instance, self.node, self.revision, vm_uid])
                .to_string()
                .as_bytes(),
        )
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Guest {
    vmid: String,
    uid: String,
    owner: Option<String>,
}

impl Guest {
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

    fn valid(&self) -> bool {
        match self {
            Self::Replicate { vmid, snapshot } => {
                proxmox::valid_destination(vmid)
                    && snapshot.as_deref().is_none_or(validate::snapshot_ok)
            }
            Self::Drill { vmid, replica } => {
                proxmox::valid_destination(vmid) && validate::id_ok(replica)
            }
            Self::StopDrill { drill } => validate::id_ok(drill),
            Self::Cutover { replica } => validate::id_ok(replica),
            Self::Return { vmid } => proxmox::valid_destination(vmid),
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
                    && object
                        .strip_prefix("qemu:")
                        .is_some_and(proxmox::valid_destination)
            }
            Self::Run {
                plan,
                revision,
                step,
            } => validate::id_ok(plan) && validate::id_ok(revision) && step.valid(),
            Self::Resume {
                plan,
                revision,
                vmid,
            } => {
                validate::id_ok(plan)
                    && validate::id_ok(revision)
                    && vmid.as_deref().is_none_or(proxmox::valid_destination)
            }
        };
        if !valid {
            return Err("Choose a valid replica plan, site, exact recovery point and VMID".into());
        }
        Ok(())
    }

    pub fn execute(&self, id: &str, log: &mut Log) -> Res<String> {
        self.validate()?;
        let lock = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(PathBuf::from(STATE_DIR).join("replicas.lock"))
            .map_err(|_| "Cannot open the replica plan lock")?;
        lock.try_lock()
            .map_err(|_| "Another replica action is running")?;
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
            let plan = new_plan(
                id,
                label,
                catalog.get(origin)?,
                object,
                catalog.get(recovery)?,
                &profiles,
            )?;
            if &plan.origin.selection(Some(&plan.active.guest.uid)) != origin_selection
                || &plan.recovery.selection(None) != recovery_selection
            {
                return Err(
                    "A selected replica site or VM identity changed. Open the plan form again."
                        .into(),
                );
            }
            if plans.values().any(|old| {
                std::iter::once(&old.active).chain(&old.fenced).any(|loc| {
                    old.site(loc.side).instance == plan.origin.instance
                        && loc.guest.uid == plan.active.guest.uid
                })
            }) {
                return Err("This Proxmox VM already belongs to a replica plan".into());
            }
            backend.verify_site(&plan.origin, &plan.active.guest)?;
            backend.verify_site(&plan.recovery, &plan.active.guest)?;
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
                "Saved replica plan {label} with two verified Proxmox site identities"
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

fn site(source: &Source, guest: &Guest, profiles: &Profiles) -> Res<Site> {
    let profile = source.profile(profiles)?;
    let node = profile
        .native
        .as_ref()
        .and_then(|p| p.restore_node.as_deref())
        .ok_or("Configure a replica restore node for each site")?;
    let target = native::replica_target(source, profiles, node, &guest.vmid, &guest.uid)?;
    Ok(Site {
        source: source.id.clone(),
        instance: source
            .instance
            .clone()
            .ok_or("A Proxmox site has no provider instance identity")?,
        node: node.into(),
        revision: target.fingerprint(),
        label: source.label.clone(),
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
    let row = src
        .objects
        .iter()
        .find(|row| row.id == object && row.kind == "vm")
        .ok_or("Refresh inventory and choose an original Proxmox VM")?;
    let source_node = src
        .objects
        .iter()
        .find(|candidate| {
            Some(candidate.id.as_str()) == row.parent.as_deref() && candidate.kind == "node"
        })
        .ok_or("The original VM's node is unknown")?;
    let original = Guest {
        vmid: object.strip_prefix("qemu:").ok_or("Not a QEMU VM")?.into(),
        uid: row
            .identity
            .clone()
            .ok_or("Original Proxmox VM UID is unknown")?,
        owner: None,
    };
    let origin = site(src, &original, profiles)?;
    let recovery = site(dst, &original, profiles)?;
    if source_node.name != origin.node || origin.instance == recovery.instance {
        return Err(
            "Use two distinct Proxmox instances and the original VM's enrolled node".into(),
        );
    }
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
    Lineage {
        platform: "proxmox".into(),
        source: site.source.clone(),
        instance: Some(site.instance.clone()),
        object: format!("qemu:{}", guest.vmid),
        identity: guest.uid.clone(),
    }
}

trait Backend {
    fn verify_site(&mut self, site: &Site, guest: &Guest) -> Res<()>;
    fn control(&mut self, site: &Site, guest: &Guest, command: Command) -> Res<State>;
    fn existing(&mut self, site: &Site, guest: &Guest, owner: &str) -> Res<Option<State>>;
    fn import(&mut self, site: &Site, guest: &Guest, point: &Point, owner: &str) -> Res<State>;
    fn capture(&mut self, site: &Site, guest: &Guest, stopped: bool) -> Res<Point>;
    fn exact(&mut self, snapshot: &str) -> Res<Point>;
}

struct Provider<'a> {
    catalog: &'a Catalog,
    profiles: &'a Profiles,
    log: &'a mut Log,
}

impl Provider<'_> {
    fn target(&self, site: &Site, guest: &Guest) -> Res<Target> {
        let source = self.catalog.get(&site.source)?;
        let target =
            native::replica_target(source, self.profiles, &site.node, &guest.vmid, &guest.uid)?;
        if source.instance.as_deref() != Some(&site.instance)
            || target.fingerprint() != site.revision
        {
            return Err(format!(
                "The Proxmox identity or replica profile changed for {}",
                site.label
            ));
        }
        Ok(target)
    }
}

impl Backend for Provider<'_> {
    fn verify_site(&mut self, site: &Site, guest: &Guest) -> Res<()> {
        self.target(site, guest)?.replica(Command::Site).map(|_| ())
    }

    fn control(&mut self, site: &Site, guest: &Guest, command: Command) -> Res<State> {
        self.target(site, guest)?
            .replica(command)?
            .ok_or("Missing Proxmox replica state".into())
    }

    fn existing(&mut self, site: &Site, guest: &Guest, owner: &str) -> Res<Option<State>> {
        self.target(site, guest)?.replica(Command::Find {
            owner: owner.into(),
        })
    }

    fn import(&mut self, site: &Site, guest: &Guest, point: &Point, owner: &str) -> Res<State> {
        self.log.line(&format!(
            "Stream verified {} to {} VM {}",
            point.snapshot, site.label, guest.vmid
        ));
        self.target(site, guest)?.import_replica(point, owner)
    }

    fn capture(&mut self, site: &Site, guest: &Guest, stopped: bool) -> Res<Point> {
        let target = self.target(site, guest)?;
        let owner = if stopped { Some(guest.owner()?) } else { None };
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
    };
    let state = match backend.existing(site, &guest, &pending.id)? {
        Some(state) => state,
        None => backend.import(site, &guest, point, &pending.id)?,
    };
    if !passive(&state) || state.identity == guest.uid {
        return Err("The prepared copy has no distinct, stopped and isolated identity".into());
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
            return Err("Shut down the serving VM in Proxmox before activating the replica".into());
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
        return Err("Proxmox did not observe the target running with its service link up".into());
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
                return Err("Proxmox did not observe an isolated drill boot".into());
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
                let stopped = backend.control(
                    plan.site(active.side),
                    &active.guest,
                    Command::Stop {
                        owner: active.guest.owner()?,
                    },
                )?;
                if !passive(&stopped) {
                    return Err("The recovery VM did not stop and remain isolated".into());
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
            if pending.activation_authorized || state.fenced {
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
    let probe = Guest {
        vmid: "100".into(),
        uid: "0".repeat(20),
        owner: None,
    };
    let sites: Vec<_> = catalog.sources.iter().filter_map(|source| {
        let pinned = site(source, &probe, profiles).ok()?;
        let node = source.objects.iter().find(|row| row.kind == "node" && row.name == pinned.node);
        let vms: Vec<_> = source.objects.iter().filter_map(|vm| {
            let uid = vm.identity.as_deref().filter(|uid| proxmox::valid_uid(uid))?;
            if vm.kind != "vm" || !vm.id.strip_prefix("qemu:").is_some_and(proxmox::valid_destination)
                || !node.is_some_and(|node| Some(node.id.as_str()) == vm.parent.as_deref())
            {
                return None;
            }
            Some(json!({"id":vm.id,"name":vm.name,"selection":pinned.selection(Some(uid))}))
        }).collect();
        Some(json!({"id":source.id,"label":source.label,"selection":pinned.selection(None),"vms":vms}))
    }).collect();
    match read_plans() {
        Ok(plans) => json!({"sites":sites,"plans":plans.into_values().collect::<Vec<_>>()}),
        Err(error) => json!({"sites":sites,"error":error,"plans":[]}),
    }
}

#[cfg(test)]
mod tests;
