//! The connection used for backup belongs to the target, not the signed-in admin.
//! Resolve that binding at the same boundary for a manual run and a scheduled run.
use super::*;
use crate::workstation_ops;
use std::collections::BTreeSet;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Member {
    pub source: String,
    pub object: String,
    pub selection: String,
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Record {
    selection: String,
    assigned: String,
    revision: String,
    checked: i64,
    tested: String,
    status: String,
    message: String,
    checks: Vec<Value>,
}

impl Record {
    pub(super) fn discard_evidence(&mut self) {
        self.checked = 0;
        self.tested.clear();
        self.status = "untested".into();
        self.message = "Test this binding before relying on it.".into();
        self.checks.clear();
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Route {
    Engine,
    Service(String),
    Workstation(String, String),
    Volume(storage::Target, String),
    Native(Box<native::Target>),
}
impl Route {
    /// Whether its backups go into this server's working store. Other machines keep the rest.
    pub(crate) fn uses_store(&self) -> bool {
        matches!(self, Self::Engine | Self::Volume(..) | Self::Native(_))
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Engine => "engine",
            Self::Service(_) => "job",
            Self::Workstation(..) => "workstation",
            Self::Volume(..) => "storage",
            Self::Native(_) => "native",
        }
    }

    pub(crate) fn start(
        &self,
        id: &str,
        name: &str,
        options: &validate::BackupOptions,
        log: &mut Log,
    ) -> Res<String> {
        match self {
            Self::Engine => {
                crate::act::stream_redacted(
                    &mut options.command(name)?,
                    log,
                    &sys::cred_values()?,
                )?;
                Ok(format!("Engine backup of {name} finished"))
            }
            Self::Service(unit) => crate::maintenance::submit(unit, name),
            Self::Volume(target, identity) => target.capture(identity, log),
            Self::Native(target) => {
                let point = target.capture_point(log, id, None)?;
                Ok(format!(
                    "Verified native backup of {name} ({})",
                    point.snapshot
                ))
            }
            Self::Workstation(alias, _) => {
                workstation_ops::send(alias, id, &workstation_ops::Task::Backup {})
            }
        }
    }
}

pub(super) struct Choice {
    pub(super) id: String,
    label: String,
    detail: String,
    pub(super) route: Route,
    fingerprint: String,
}
impl Choice {
    fn new(profile: &str, label: &str, detail: &str, route: Route, binding: &str) -> Self {
        Self {
            id: profile.into(),
            label: label.into(),
            detail: detail.into(),
            fingerprint: format!("{profile}|{binding}"),
            route,
        }
    }
}
pub(super) struct Access<'a> {
    selection: String,
    choices: Vec<Choice>,
    record: Option<&'a Record>,
}
impl<'a> Access<'a> {
    pub(super) fn new(
        s: &'a Source,
        o: &Object,
        p: &Profile,
        profiles: &Profiles,
        engine: bool,
    ) -> Self {
        let mut choices = vec![];
        let selection = s
            .membership
            .clone()
            .unwrap_or_else(|| token(s, o, "system"));
        let record = s.access.get(&o.id).filter(|r| r.selection == selection);
        // Multiple provisioned jobs may serve one target. Never treat a credential
        // from a different endpoint as interchangeable, even for identical names.
        for (id, a) in profiles {
            if a.matches(s)
                && !needs_guest_identity(s, o)
                && a.check().is_ok()
                && let Some(unit) = a.jobs.get(&o.id)
            {
                let c = Choice::new(
                    &format!("job.{id}"),
                    id,
                    "Requires a loaded, idle one-shot service. The service account owns the data path.",
                    Route::Service(unit.clone()),
                    unit,
                );
                if id == &s.connection {
                    choices.insert(0, c)
                } else {
                    choices.push(c)
                }
            }
        }
        if engine {
            choices.push(Choice::new("engine","vCenter backup account","The primary engine uses the installed vCenter backup identity. Test its effective VM and datastore privileges.",Route::Engine,"engine"));
        }
        if let Ok(alias) = control_alias(p) {
            choices.push(Choice::new("workstation","Workstation backup service","Restricted SSH command on the reporting server. Backup credentials stay on that server.",Route::Workstation(alias.clone(),p.address.clone()),&alias));
        }
        if let (Some(target), Some(identity)) = (&p.storage, &o.identity) {
            choices.push(Choice::new(
                "storage",
                "Native storage service",
                "The backup host uses the local storage driver and its configured access.",
                Route::Volume(target.clone(), identity.clone()),
                identity,
            ));
        }
        if let Some(target) = native::Target::new(s, o, p) {
            let label = target.platform_label();
            let fingerprint = target.fingerprint();
            choices.push(Choice::new(
                "native", label,
                match s.platform {
                    Platform::Tenant => "Check that both the provider and vCenter agree on the enrolled tenant VM before and after capture. Restore an isolated, powered-off VM.",
                    Platform::Cloud if target.records_existing() => "Record the original time of an existing provider recovery point. The provider manages backups and retention.",
                    Platform::Cloud => "Store an encrypted receipt and check the provider snapshot. The cloud account retains the data and controls its lifetime.",
                    Platform::Export if target.logical_postgresql() => "Read a database snapshot into an encrypted PostgreSQL archive. Recover the archive to private staging.",
                    Platform::Export if target.kubernetes_projection() => "Encrypt workload configuration and CSI snapshot references. Volume data stays with the CSI provider.",
                    Platform::Export if target.ovirt_appliance() => "Check the VM identity and disk list, then store its native OVA. Recover a verified appliance to private staging.",
                    Platform::Export => "Read the selected export into encrypted storage. Recover a verified copy to a new location.",
                    _ => "Capture provider configuration and data together in the encrypted repository. Restore to a new stopped workload.",
                },
                Route::Native(Box::new(target)), &fingerprint,
            ));
        }
        Self {
            selection,
            choices,
            record,
        }
    }
    pub(super) fn choices(&self) -> &[Choice] {
        &self.choices
    }
    pub(super) fn selection(&self) -> &str {
        &self.selection
    }
    /// The last access check passed for exactly this choice as it is now.
    pub(super) fn checked(&self, choice: &Choice) -> bool {
        self.record.is_some_and(|r| {
            matches!(r.status.as_str(), "ready" | "limited") && r.tested == choice.fingerprint
        })
    }
    pub(super) fn selected(&self) -> Option<&Choice> {
        match self.record {
            Some(r) if !r.assigned.is_empty() => self.choices.iter().find(|c| c.id == r.assigned),
            _ => self.choices.first(),
        }
    }
    pub(super) fn revision(&self) -> &str {
        self.record.map_or("", |r| r.revision.as_str())
    }
    fn choose(&self, revision: &str, profile: Option<&str>) -> Res<&Choice> {
        if self.revision() != revision {
            return Err(
                "This system's backup access changed. Refresh the details and try again.".into(),
            );
        }
        match profile {
            Some(id) => self.choices.iter().find(|c| c.id == id),
            None => self.selected(),
        }
        .ok_or_else(|| "No matching backup service is registered for this system".into())
    }
    fn describe(&self) -> Value {
        let selected = self.selected();
        let choices: Vec<_> = self
            .choices
            .iter()
            .map(|c| json!({"id":c.id,"label":c.label,"detail":c.detail}))
            .collect();
        let mut doc = json!({"choices":choices,"revision":self.revision(),"assigned":selected.map(|c|&c.id),"status":"untested","checks":[],"message":"Test this binding before relying on it."});
        if selected.is_none() {
            doc["status"] = json!("blocked");
            doc["message"] = json!(
                "No active backup binding. Configure a site backup service for this object or enroll the workstation control channel."
            );
        } else if let Some(r) = self.record {
            doc["checked"] = json!(r.checked);
            doc["checks"] = json!(r.checks);
            doc["status"] = json!(r.status);
            doc["message"] = json!(r.message);
            if r.status != "failed" && selected.is_none_or(|c| c.fingerprint != r.tested) {
                doc["status"] = json!("untested");
                doc["message"] = json!("The service binding has changed. Test it again.");
                doc["checks"] = json!([]);
            }
        }
        doc
    }
}
fn needs_guest_identity(s: &Source, o: &Object) -> bool {
    s.platform == Platform::Proxmox
        && matches!(o.kind.as_str(), "vm" | "container")
        && o.identity.is_none()
}

pub(crate) fn service_ready(unit: &str) -> Res<()> {
    if !unit.starts_with("airgap-inventory-") || !key(unit) {
        return Err("Invalid registered backup service".into());
    }
    let info = sys::output(sys::cmd("systemctl")?.args([
        "show",
        "--no-pager",
        "--property=Type,LoadState,ActiveState",
        &format!("{unit}.service"),
    ]))?;
    service_status(&info)
}

fn service_status(info: &str) -> Res<()> {
    let field = |key| {
        info.lines()
            .filter_map(|line| line.split_once('='))
            .find_map(|(name, value)| (name == key).then_some(value))
    };
    if field("Type") != Some("oneshot") || field("LoadState") != Some("loaded") {
        return Err("The mapped backup requires a loaded one-shot service".into());
    }
    if !matches!(field("ActiveState"), Some("inactive" | "failed")) {
        return Err("The mapped service is busy".into());
    }
    Ok(())
}

pub(super) fn decorate(
    row: &mut Value,
    s: &Source,
    o: &Object,
    profiles: &Profiles,
    p: &Profile,
    engine: bool,
    active: bool,
) {
    let access = Access::new(s, o, p, profiles, engine);
    if access.choices.is_empty()
        && !matches!(
            o.kind.as_str(),
            "vm" | "container"
                | "server"
                | "host"
                | "volume"
                | "database"
                | "share"
                | "application"
        )
    {
        return;
    }
    row["access"] = access.describe();
    if needs_guest_identity(s, o) {
        row["access"]["message"] = json!(
            "Proxmox did not report a guest UID. This guest is visible in inventory. Backup requires a stable identity because Proxmox can reuse a VMID."
        );
    } else if access.choices.is_empty() && p.primary && o.kind == "vm" {
        row["access"]["message"] = json!(
            "The primary engine requires a supported VM name and a unique inventory identity. A registered backup service can protect other workloads."
        );
    }
    row["selection"] = json!(access.selection);
    if let Some(t) = &p.storage {
        row["storage_slot"] = json!(t.slot());
        row["volume_revision"] = json!(token(s, o, "volume"));
    }
    if let Some(c) = access.selected() {
        row["job_type"] = json!(c.route.kind());
        if matches!(&c.route, Route::Native(target) if target.records_existing()) {
            row["records_existing"] = json!(true);
        }
        row["job_available"] = json!(active && available(s, o));
        if active && available(s, o) && !matches!(c.route, Route::Workstation(..)) {
            row["backup_token"] = json!(token(s, o, &c.fingerprint));
            row["backup_type"] = row["job_type"].clone();
        }
    }
}

pub(super) fn available(s: &Source, o: &Object) -> bool {
    fn offline(o: &Object) -> bool {
        matches!(
            o.state.as_deref(),
            Some(
                "disconnected"
                    | "notResponding"
                    | "inaccessible"
                    | "orphaned"
                    | "invalid"
                    | "offline"
                    | "unavailable"
                    | "missing"
            )
        )
    }
    !offline(o)
        && !o.parent.as_deref().is_some_and(|id| {
            s.objects
                .iter()
                .any(|parent| parent.id == id && offline(parent))
        })
}

fn find<'a>(s: &'a Source, id: &str, profiles: &Profiles) -> Res<(&'a Object, Access<'a>)> {
    let o = s
        .objects
        .iter()
        .find(|o| o.id == id)
        .ok_or("System is missing from inventory")?;
    let p = s.profile(profiles)?;
    Ok((
        o,
        Access::new(s, o, p, profiles, primary_vm(p, o, &counts(s))),
    ))
}

pub(super) fn manual(s: &Source, id: &str, selection: &str, profiles: &Profiles) -> Res<Route> {
    let (o, access) = find(s, id, profiles)?;
    let choice = access.selected().ok_or("No backup binding")?;
    if !current(s, now()) || !available(s, o) || token(s, o, &choice.fingerprint) != selection {
        return Err("Rescan the source and select a current backup target".into());
    }
    Ok(choice.route.clone())
}

pub(crate) enum Resolution<'a> {
    Run,
    Save(&'a [Member]),
}

fn member(s: &Source, m: &Member, p: &Profiles, mode: &Resolution<'_>) -> Res<Route> {
    let (o, access) = find(s, &m.object, p)?;
    // An unchanged member can survive a schedule edit during an outage. Its
    // original identity and binding must still resolve, including on the next run.
    let retained = matches!(mode, Resolution::Save(previous) if previous.contains(m));
    if !retained && !current(s, now()) {
        return Err(s
            .error
            .clone()
            .unwrap_or_else(|| "Refresh inventory before using this system".into()));
    }
    if matches!(mode, Resolution::Save(_)) && !retained && s.is_removed(o) {
        return Err(format!(
            "{} is off the list. Choose Show removed systems in Inventory to bring it back first.",
            super::readable_name(o)
        ));
    }
    if !retained && !available(s, o) {
        return Err("The system or its host is offline".into());
    }
    if s.id != m.source || m.selection != access.selection || o.name != m.name {
        return Err("Inventory identity changed. Re-select the intended system.".into());
    }
    let choice = access
        .selected()
        .ok_or("No backup binding for this system")?;
    Ok(choice.route.clone())
}

/// Rules and routes use one inventory generation. Execution refreshes each source once.
pub(crate) struct Snapshot {
    catalog: Catalog,
    profiles: Profiles,
}

impl Snapshot {
    pub(super) fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    pub(super) fn profiles(&self) -> &Profiles {
        &self.profiles
    }

    #[cfg(test)]
    pub(crate) fn membership_fixture(mut document: Value) -> Self {
        let now = now();
        let mut profiles = Profiles::new();
        for s in document["sources"].as_array_mut().unwrap() {
            let connection = s["connection"].as_str().unwrap().to_owned();
            let profile = Profile {
                platform: Platform::Vcenter,
                primary: connection == "primary",
                address: s["address"].as_str().unwrap().into(),
                credential: (connection != "primary").then(|| "TEST_CONNECTION".into()),
                ca_bundle: None,
                folder: None,
                ssh: None,
                jobs: BTreeMap::new(),
                report: None,
                storage: None,
                native: None,
            };
            profiles.insert(connection, profile);
            s["scanned"] = json!(now - s["age_seconds"].as_i64().unwrap_or_default());
            s["attempted"] = s["scanned"].clone();
        }
        let catalog = serde_json::from_value(document).unwrap();
        Self { catalog, profiles }
    }

    #[cfg(test)]
    pub(crate) fn membership_targets(&self, source: &str) -> Vec<membership::Target> {
        membership::targets(self.catalog.get(source).unwrap())
    }

    pub(crate) fn read() -> Res<Self> {
        let catalog = load(Path::new(CATALOG))?;
        let profiles = connections(&catalog)?;
        Ok(Self { catalog, profiles })
    }

    pub(crate) fn coverage_inventory(&self) -> Value {
        document(&self.catalog, &self.profiles, now())
    }

    pub(crate) fn test_automatic_controller(&self, selected: &Member) -> Res<()> {
        let source = self.catalog.get(&selected.source)?;
        let (object, _) = find(source, &selected.object, &self.profiles)?;
        if source.platform != Platform::Vcenter || object.state.as_deref() != Some("poweredOn") {
            return Err("Automatic controller backup requires a running VMware VM.".into());
        }
        match self.route(selected, &Resolution::Run)? {
            Route::Engine => super::privileges::permissions(
                source.profile(&self.profiles)?,
                object,
                &mut Vec::new(),
                true,
            ),
            Route::Native(target) => target.preflight(),
            _ => Err("The domain controller has no authorized VMware backup route.".into()),
        }
    }

    pub(crate) fn vmware_identity(
        &self,
        member: &Member,
    ) -> Option<crate::vmware_identity::VmwareIdentity> {
        let source = self.catalog.get(&member.source).ok()?;
        let object = source
            .objects
            .iter()
            .find(|object| object.id == member.object)?;
        if source.platform != Platform::Vcenter
            || token(source, object, "system") != member.selection
        {
            return None;
        }
        crate::vmware_identity::VmwareIdentity::new(
            source.instance.as_deref()?,
            &object.id,
            object.identity.as_deref()?,
        )
    }

    pub(crate) fn refresh(sources: &BTreeSet<&str>) -> Res<Self> {
        let _guard = lock()?;
        let mut snapshot = Self::read()?;
        for s in &mut snapshot.catalog.sources {
            if sources.contains(s.id.as_str()) {
                let scan = s.profile(&snapshot.profiles).and_then(collect::scan);
                let _ = s.scan(scan);
            }
        }
        save(&snapshot.catalog)?;
        Ok(snapshot)
    }

    pub(crate) fn matches(
        &self,
        source: &str,
        target: &membership::Target,
        exclude: bool,
    ) -> Res<BTreeSet<String>> {
        let s = self.catalog.get(source)?;
        s.profile(&self.profiles)?;
        membership::resolve(s, target, exclude, now())
    }

    pub(crate) fn rule_members(
        &self,
        source: &str,
        ids: &BTreeSet<String>,
    ) -> Res<Vec<(Member, bool)>> {
        let s = self.catalog.get(source)?;
        Ok(s.objects
            .iter()
            .filter(|o| o.kind == "vm" && ids.contains(&o.id) && !s.is_removed(o))
            .map(|o| {
                let verified = o.identity.is_some();
                (
                    Member {
                        source: source.into(),
                        object: o.id.clone(),
                        selection: if verified {
                            token(s, o, "system")
                        } else {
                            String::new()
                        },
                        name: o.name.clone(),
                    },
                    verified,
                )
            })
            .collect())
    }

    pub(crate) fn same_identity(&self, previous: &Member, current: &Member) -> bool {
        if previous.source != current.source || previous.object != current.object {
            return false;
        }
        if previous.selection == current.selection {
            return true;
        }
        let Ok(source) = self.catalog.get(&current.source) else {
            return false;
        };
        if source.platform != Platform::Vcenter || previous.name == current.name {
            return false;
        }
        source
            .objects
            .iter()
            .find(|object| object.id == current.object)
            .is_some_and(|object| {
                let mut renamed = object.clone();
                renamed.name.clone_from(&previous.name);
                current.selection == token(source, object, "system")
                    && previous.selection == token(source, &renamed, "system")
            })
    }

    pub(crate) fn label<'a>(&'a self, source: &'a str) -> &'a str {
        self.catalog
            .get(source)
            .map_or(source, |s| s.label.as_str())
    }

    pub(crate) fn route(&self, m: &Member, mode: &Resolution<'_>) -> Res<Route> {
        let s = self.catalog.get(&m.source)?;
        member(s, m, &self.profiles, mode)
    }

    pub(crate) fn routes(&self, members: &[Member], mode: &Resolution<'_>) -> Vec<Res<Route>> {
        members
            .iter()
            .map(|m| {
                let route = self.route(m, mode)?;
                if matches!(mode, Resolution::Run) {
                    match &route {
                        Route::Workstation(..) => {
                            workstation(&m.source, &workstation_ops::Task::Backup {})?;
                        }
                        Route::Service(_) => {
                            verify_service_target(
                                self.catalog.get(&m.source)?,
                                &m.object,
                                &self.profiles,
                            )?;
                        }
                        _ => {}
                    }
                }
                Ok(route)
            })
            .collect()
    }
}

pub(crate) fn resolve(members: &[Member], mode: Resolution<'_>) -> Res<Vec<Res<Route>>> {
    let snapshot = if matches!(mode, Resolution::Run) {
        Snapshot::refresh(&members.iter().map(|m| m.source.as_str()).collect())?
    } else {
        Snapshot::read()?
    };
    Ok(snapshot.routes(members, &mode))
}

pub(super) fn verify_service_target(s: &Source, id: &str, profiles: &Profiles) -> Res<()> {
    let (o, a) = find(s, id, profiles)?;
    let alt = a
        .selected()
        .and_then(|v| v.id.strip_prefix("job."))
        .ok_or("Missing mapped service")?;
    if alt == s.connection {
        return Ok(());
    }
    let fresh = collect::scan(profiles.get(alt).ok_or("Missing service profile")?)?.validated()?;
    if fresh.instance != s.instance
        || !fresh.objects.iter().any(|r| {
            r.id == o.id && r.kind == o.kind && r.name == o.name && r.identity == o.identity
        })
    {
        return Err("The service profile reported a different system".into());
    }
    Ok(())
}

pub(crate) fn validate_binding(
    source: &str,
    object: &str,
    selection: &str,
    revision: &str,
    profile: Option<&str>,
) -> Res<()> {
    let c = load(Path::new(CATALOG))?;
    let s = c.get(source)?;
    let p = connections(&c)?;
    let (_, a) = find(s, object, &p)?;
    if a.selection != selection {
        return Err("This system changed. Select it again.".into());
    }
    a.choose(revision, profile)?;
    Ok(())
}

/// A check that passed and is not saved yet. Nobody else changes the inventory until it is.
#[must_use = "the backup access changes only when this is saved"]
pub(crate) struct Tested {
    _guard: crate::operation_lock::OperationLock,
    catalog: Catalog,
    source: String,
    object: String,
    record: Record,
    message: String,
}

impl Tested {
    /// Saves the way to read the system together with what `rest` saves, or neither.
    pub(crate) fn save_with<T>(mut self, rest: impl FnOnce() -> Res<T>) -> Res<T> {
        together(
            &mut self.catalog,
            (&self.source, &self.object),
            self.record,
            save,
            rest,
        )
    }
}

/// Puts the record of before back when `rest` fails, so the next run of a job that was there
/// reads its system as it did.
fn together<T>(
    c: &mut Catalog,
    (source, object): (&str, &str),
    record: Record,
    save: impl Fn(&Catalog) -> Res<()>,
    rest: impl FnOnce() -> Res<T>,
) -> Res<T> {
    let before = put(c, source, object, Some(record))?;
    save(c)?;
    rest().or_else(|why| {
        put(c, source, object, before)?;
        match save(c) {
            Ok(()) => Err(why),
            Err(e) => Err(format!(
                "{why} The way Airgap reads this system could not be put back either. {e} Open Inventory and test its backup access."
            )),
        }
    })
}

fn put(c: &mut Catalog, source: &str, object: &str, record: Option<Record>) -> Res<Option<Record>> {
    let s = c
        .sources
        .iter_mut()
        .find(|s| s.id == source)
        .ok_or("Source was removed")?;
    Ok(match record {
        Some(record) => s.access.insert(object.into(), record),
        None => s.access.remove(object),
    })
}

pub(crate) fn test(
    id: &str,
    source: &str,
    object: &str,
    selection: &str,
    revision: &str,
    profile: Option<&str>,
) -> Res<String> {
    let tested = probe(id, source, object, selection, revision, profile)?;
    let message = tested.message.clone();
    tested.save_with(|| Ok(message))
}

/// Tries a way to read the system. A failure is noted beside the way that was in use, which stays.
pub(crate) fn probe(
    id: &str,
    source: &str,
    object: &str,
    selection: &str,
    revision: &str,
    profile: Option<&str>,
) -> Res<Tested> {
    let guard = lock()?;
    let mut c = load(Path::new(CATALOG))?;
    let profiles = connections(&c)?;
    let s = c.get(source)?;
    let (o, a) = find(s, object, &profiles)?;
    if a.selection != selection {
        return Err("System identity changed. Refresh inventory.".into());
    }
    let choice = a.choose(revision, profile)?;
    let mut checks = vec![];
    let result = check(s, o, choice, &profiles, id, &mut checks);
    let (status, message) = match &result {
        Ok(message) => (
            if checks.iter().any(|v| v["ok"] != true) {
                "limited"
            } else {
                "ready"
            },
            message.clone(),
        ),
        Err(e) => (
            "failed",
            format!(
                "{} failed. {e} The previous binding was kept.",
                choice.label
            ),
        ),
    };
    let assigned = if result.is_ok() && profile.is_some() {
        choice.id.clone()
    } else {
        a.record.map(|r| r.assigned.clone()).unwrap_or_default()
    };
    let record = Record {
        assigned,
        selection: selection.into(),
        revision: id.into(),
        checked: now(),
        tested: choice.fingerprint.clone(),
        status: status.into(),
        message,
        checks,
    };
    match result {
        Ok(message) => Ok(Tested {
            _guard: guard,
            catalog: c,
            source: source.into(),
            object: object.into(),
            record,
            message,
        }),
        Err(why) => {
            put(&mut c, source, object, Some(record))?;
            save(&c)?;
            Err(why)
        }
    }
}

fn check(
    s: &Source,
    o: &Object,
    b: &Choice,
    p: &Profiles,
    id: &str,
    checks: &mut Vec<Value>,
) -> Res<String> {
    let profile = p
        .get(b.id.strip_prefix("job.").unwrap_or(&s.connection))
        .ok_or("Missing connection")?;
    let scan = collect::scan(profile)?.validated()?;
    if s.instance != scan.instance
        || !scan.objects.iter().any(|r| {
            r.id == o.id
                && r.kind == o.kind
                && (r.name == o.name || s.storage.is_some())
                && r.identity == o.identity
        })
    {
        return Err("The connection returned a different target.".into());
    }
    checks.push(json!({"name":"Target identity","ok":true,"message":"Matched the selected inventory object."}));
    match &b.route {
        Route::Engine => super::privileges::permissions(profile, o, checks, false)?,
        Route::Workstation(alias, _) => {
            let status = crate::progress::host_status(&s.address, now());
            if status["fresh"] != true {
                return Err("Waiting for a fresh workstation report.".into());
            }
            let msg = workstation_ops::send(alias, id, &workstation_ops::Task::Check {})?;
            checks.push(json!({"name":"Workstation service","ok":true,"message":msg}));
        }
        Route::Service(unit) => {
            service_ready(unit)?;
            checks.push(json!({"name":"Backup service","ok":true,"message":"The registered one-shot service is loaded and available to start."}));
            checks.push(json!({"name":"Provider permissions","ok":null,"message":"This service has its own credentials. Confirm its backup result separately."}));
        }
        Route::Volume(..) => {
            checks.push(json!({"name":"Source metadata","ok":true,"message":"The native driver opened the registered storage object."}));
            checks.push(json!({"name":"Snapshot creation","ok":null,"message":"A backup run is required to verify snapshot creation and cleanup."}));
        }
        Route::Native(target) => {
            target.preflight()?;
            checks.push(json!({"name":"Native provider","ok":true,"message":"The native adapter matched the selected workload."}));
            checks.push(json!({"name":"Capture and readback","ok":null,"message":"A backup run checks provider capture and repository readback."}));
        }
    }
    Ok(format!(
        "Checked {} for {}. No backup was started.",
        b.label, o.name
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_service_must_be_loaded_oneshot_and_idle() {
        let valid = "LoadState=loaded\nType=oneshot\nActiveState=inactive";
        assert!(service_status(valid).is_ok());
        assert!(service_status(&valid.replace("inactive", "failed")).is_ok());
        for invalid in [
            valid.replace("oneshot", "simple"),
            valid.replace("loaded", "not-found"),
            valid.replace("inactive", "active"),
            valid.replace("inactive", "activating"),
            "LoadState=loaded\nType=oneshot".into(),
        ] {
            assert!(service_status(&invalid).is_err(), "{invalid}");
        }
        assert!(service_ready("other-backup").is_err());
    }
    #[test]
    fn a_way_to_read_a_system_is_saved_with_its_job_or_not_at_all() {
        let (mut catalog, mut profiles) = super::super::tests::fixture();
        let other = Profile {
            primary: false,
            credential: Some("OTHER".into()),
            jobs: BTreeMap::from([("vm-9".into(), "airgap-inventory-mail".into())]),
            ..profiles["primary"].clone()
        };
        profiles.insert("other".into(), other);
        let s = &mut catalog.sources[0];
        let (id, vm) = (s.id.clone(), s.objects[0].clone());
        let selection = token(s, &vm, "system");
        let old = |assigned: &str| Record {
            assigned: assigned.into(),
            selection: selection.clone(),
            revision: "old".into(),
            checked: 1,
            tested: "engine|engine".into(),
            status: "ready".into(),
            message: "Fine.".into(),
            checks: vec![],
        };
        s.access.insert(vm.id.clone(), old("engine"));
        let member = Member {
            source: id.clone(),
            object: vm.id.clone(),
            name: vm.name.clone(),
            selection: selection.clone(),
        };
        let disk = std::cell::RefCell::new(catalog.clone());
        let next_run = || {
            let c = disk.borrow();
            super::member(c.get(&id).unwrap(), &member, &profiles, &Resolution::Run)
                .unwrap()
                .kind()
        };
        assert_eq!(next_run(), "engine");
        let new = || Record {
            revision: "new".into(),
            ..old("job.other")
        };
        let keep = |c: &Catalog| {
            *disk.borrow_mut() = c.clone();
            Ok(())
        };
        let failed: Res<()> = together(&mut catalog, (&id, &vm.id), new(), keep, || {
            assert_eq!(next_run(), "job", "the job is saved over the tested way");
            Err("No space left".into())
        });
        assert_eq!(failed.unwrap_err(), "No space left");
        assert_eq!(next_run(), "engine");
        assert_eq!(disk.borrow().sources[0].access[&vm.id].revision, "old");
        // A system that had no answer yet has none again.
        catalog.sources[0].access.clear();
        let failed: Res<()> =
            together(&mut catalog, (&id, &vm.id), new(), keep, || Err("x".into()));
        assert!(failed.is_err() && disk.borrow().sources[0].access.is_empty());
        together(&mut catalog, (&id, &vm.id), new(), keep, || Ok(())).unwrap();
        assert_eq!(next_run(), "job");
        // Without the tested way on disk, no job is saved for it.
        let full = |_: &Catalog| Err("No space left".to_string());
        let failed = together(
            &mut catalog,
            (&id, &vm.id),
            old("engine"),
            full,
            || -> Res<()> { panic!("the job was saved") },
        );
        assert!(failed.is_err());
    }

    #[test]
    fn a_job_cannot_be_given_a_system_that_is_off_the_list() {
        let (mut catalog, profiles) = super::super::tests::fixture();
        let (id, vm) = (
            catalog.sources[0].id.clone(),
            catalog.sources[0].objects[0].clone(),
        );
        let member = Member {
            source: id.clone(),
            object: vm.id.clone(),
            name: vm.name.clone(),
            selection: token(&catalog.sources[0], &vm, "system"),
        };
        let add = |c: &Catalog| {
            super::member(&c.sources[0], &member, &profiles, &Resolution::Save(&[])).map(|_| ())
        };
        add(&catalog).unwrap();
        super::super::removed::remove(&mut catalog, &id, &vm.id, now()).unwrap();
        assert!(add(&catalog).unwrap_err().contains("is off the list"));
    }

    #[test]
    fn offline_schedule_edits_can_only_keep_the_same_system() {
        let (mut catalog, profiles) = super::super::tests::fixture();
        let s = &mut catalog.sources[0];
        let vm = &mut s.objects[0];
        vm.state = Some("disconnected".into());
        let vm = &s.objects[0];
        let saved = Member {
            source: s.id.clone(),
            object: vm.id.clone(),
            name: vm.name.clone(),
            selection: token(s, vm, "system"),
        };
        let keep = Resolution::Save(std::slice::from_ref(&saved));
        assert!(matches!(
            member(s, &saved, &profiles, &keep),
            Ok(Route::Engine)
        ));
        assert!(member(s, &saved, &profiles, &Resolution::Save(&[])).is_err());
        assert!(member(s, &saved, &profiles, &Resolution::Run).is_err());
        s.objects[0].state = None;
        s.error = Some("Source is offline".into());
        assert!(member(s, &saved, &profiles, &keep).is_ok());
        assert!(member(s, &saved, &profiles, &Resolution::Run).is_err());
        s.error = None;
        s.objects[0].identity = Some("replacement".into());
        assert!(member(s, &saved, &profiles, &keep).is_err());
    }
}
