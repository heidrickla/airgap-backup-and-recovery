//! Root-owned cloud archive profiles and primary destination selection.

mod cache;
pub(crate) mod capacity;
pub(crate) mod recovery;

pub use capacity::Operation as CapacityOperation;

use crate::operation_lock::OperationLock;
use crate::{
    cloud::{self, Connection, Profile, Registry},
    copies::Attempt,
    paths::{ENGINE_BIN, GROUP, adapter_engine},
    repository, site, sys, timers, validate,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{ExitCode, Stdio},
};

type Res<T> = Result<T, String>;
pub(crate) const MAX_PROFILES: usize = 24;
const CACHE_DIR: &str = "/var/lib/airgap-console/archive-state";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Task {
    Add {
        revision: String,
        name: String,
        connection: String,
        prefix: String,
    },
    Test {
        revision: String,
        id: String,
    },
    Primary {
        revision: String,
        id: String,
        confirm: String,
    },
    Capacity {
        revision: String,
        capacity_revision: String,
        id: String,
        operation: CapacityOperation,
        reserve_gib: u32,
        confirm: String,
    },
    Schedule {
        revision: String,
        id: String,
        schedule: Option<timers::Schedule>,
        enabled: bool,
    },
    Copy {
        revision: String,
        id: String,
    },
    List {
        revision: String,
        id: String,
    },
    Status {
        revision: String,
        id: String,
        set: String,
    },
    Rehydrate {
        revision: String,
        id: String,
        set: String,
    },
    Stage {
        revision: String,
        id: String,
        set: String,
    },
    Remove {
        revision: String,
        id: String,
        confirm: String,
    },
}

impl Task {
    pub fn summary(&self) -> String {
        match self {
            Self::Add { name, .. } => format!("add archive profile {name}"),
            Self::Capacity {
                operation: CapacityOperation::Add,
                id,
                reserve_gib,
                ..
            } => format!("add repository capacity {id} with a {reserve_gib} GiB reserve"),
            _ => format!("{} {}", self.label(), self.id().unwrap_or("destination")),
        }
    }

    pub fn stages_restore(&self) -> bool {
        matches!(self, Self::Stage { .. })
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Add { .. } => "add archive profile",
            Self::Test { .. } => "test destination",
            Self::Primary { .. } => "switch primary destination",
            Self::Capacity { operation, .. } => operation.label(),
            Self::Schedule { .. } => "edit archive schedule",
            Self::Copy { .. } => "copy archive",
            Self::List { .. } => "list archive sets",
            Self::Status { .. } => "check archive status",
            Self::Rehydrate { .. } => "rehydrate archive set",
            Self::Stage { .. } => "stage archive set",
            Self::Remove { .. } => "remove archive profile",
        }
    }

    fn id(&self) -> Option<&str> {
        match self {
            Self::Add { .. } => None,
            Self::Test { id, .. }
            | Self::Primary { id, .. }
            | Self::Capacity { id, .. }
            | Self::Schedule { id, .. }
            | Self::Copy { id, .. }
            | Self::List { id, .. }
            | Self::Status { id, .. }
            | Self::Rehydrate { id, .. }
            | Self::Stage { id, .. }
            | Self::Remove { id, .. } => Some(id),
        }
    }

    fn revision(&self) -> &str {
        match self {
            Self::Add { revision, .. }
            | Self::Test { revision, .. }
            | Self::Primary { revision, .. }
            | Self::Capacity { revision, .. }
            | Self::Schedule { revision, .. }
            | Self::Copy { revision, .. }
            | Self::List { revision, .. }
            | Self::Status { revision, .. }
            | Self::Rehydrate { revision, .. }
            | Self::Stage { revision, .. }
            | Self::Remove { revision, .. } => revision,
        }
    }

    fn archive_op(&self) -> Option<(&str, Option<&str>)> {
        match self {
            Self::Test { .. } => Some(("test", None)),
            Self::Copy { .. } => Some(("copy", None)),
            Self::List { .. } => Some(("list", None)),
            Self::Status { set, .. } => Some(("status", Some(set))),
            Self::Rehydrate { set, .. } => Some(("rehydrate", Some(set))),
            Self::Stage { set, .. } => Some(("stage", Some(set))),
            _ => None,
        }
    }

    fn changes_settings(&self) -> bool {
        matches!(
            self,
            Self::Add { .. }
                | Self::Primary { .. }
                | Self::Capacity { .. }
                | Self::Schedule { .. }
                | Self::Remove { .. }
        )
    }

    pub fn validate(&self) -> Res<()> {
        self.check_live(&State::read()?)
    }

    fn check_live(&self, state: &State) -> Res<()> {
        self.check(state)?;
        if let Self::Remove { id, .. } = self {
            let profile = state.profile(id)?;
            if archive_of(&profile.connection).as_ref() == Some(id) {
                return Err(format!(
                    "Remove {} from the list of destinations instead, so that its keys go too.",
                    profile.name
                ));
            }
            crate::jobs::destination_free(id)?;
        }
        Ok(())
    }

    fn check(&self, state: &State) -> Res<()> {
        if state.revision != self.revision() {
            return Err(
                "Storage settings changed. Reload the storage view before continuing.".into(),
            );
        }
        let id = self.id().unwrap_or_default();
        match self {
            Self::Add {
                name,
                connection,
                prefix,
                ..
            } => new_profile(state, name, connection, prefix).map(|_| ()),
            Self::Test { .. } if state.network_target(id).is_some() => Ok(()),
            Self::Capacity {
                operation,
                capacity_revision,
                reserve_gib,
                confirm,
                ..
            } => capacity::check(
                &state.network,
                *operation,
                id,
                confirm,
                capacity_revision,
                *reserve_gib,
            ),
            Self::Primary { confirm, .. } => {
                if confirm != id {
                    return Err("Confirm the exact primary destination.".into());
                }
                if state.primary() == id {
                    return Err("This destination is already primary.".into());
                }
                if let Some(target) = state.network_target(id) {
                    if target["available"] != true {
                        return Err("The selected working storage is unavailable.".into());
                    }
                    if id != state.working() {
                        capacity::check_working_switch(&state.network)?;
                    }
                    return Ok(());
                }
                if !state.bound(id)?.is_b2() {
                    return Err("Only local, mounted network storage or B2 can be primary.".into());
                }
                Ok(())
            }
            Self::Schedule {
                schedule, enabled, ..
            } => {
                state.bound(id)?;
                if state.primary() == id {
                    return Err("The B2 primary follows the engine backup schedule.".into());
                }
                if *enabled && schedule.is_none() {
                    return Err("Choose a calendar before enabling the archive schedule.".into());
                }
                schedule.as_ref().map(timers::validate).unwrap_or(Ok(()))
            }
            Self::Remove { confirm, .. } => {
                state.profile(id)?;
                let timer = state.timer(id)?;
                if id != confirm
                    || state.primary() == id
                    || timer["enabled"] != false
                    || timer["active"] == true
                {
                    return Err("Pause the archive schedule and confirm a non-primary profile before removing it.".into());
                }
                Ok(())
            }
            _ => {
                let profile = state.bound(id)?;
                if matches!(self, Self::Rehydrate { .. }) && profile.is_b2() {
                    return Err("B2 archive sets require no rehydration.".into());
                }
                if let Self::Status { set, .. } = self {
                    if !lookup_id(set, profile.is_b2()) {
                        return Err("Enter a valid archive set ID for this provider.".into());
                    }
                } else if let Some((_, Some(set))) = self.archive_op() {
                    cache::check_set(id, set)?;
                }
                Ok(())
            }
        }
    }

    pub fn execute(&self, request: &str, receipt: &mut crate::act::ActResult) -> Res<String> {
        if !validate::id_ok(request) {
            return Err("Invalid archive action request ID.".into());
        }
        let _settings = self.changes_settings().then(settings_lock).transpose()?;
        let id = self.id().unwrap_or_default();
        let _profile = profile_id(id).then(|| profile_lock(id)).transpose()?;
        let mut state = State::read()?;
        self.check_live(&state)?;
        let _hold = (state.registry.profiles.get(id)).map(hold).transpose()?;
        match self {
            Self::Add {
                name,
                connection,
                prefix,
                ..
            } => {
                let added = new_profile(&state, name, connection, prefix)?;
                unused_place(&state, &added, bucket)?;
                let id = random_id()?;
                if state.registry.profiles.insert(id, added).is_some() {
                    return Err("Archive profile ID collision. Try again.".into());
                }
                save(&mut state.registry)?;
                Ok(format!("Added archive profile {name}."))
            }
            Self::Primary { .. } => switch_primary(&mut state, id),
            Self::Capacity {
                operation,
                capacity_revision,
                reserve_gib,
                ..
            } => capacity::execute(ENGINE_BIN, *operation, id, capacity_revision, *reserve_gib),
            Self::Schedule {
                schedule, enabled, ..
            } => {
                let timer = timer_id(id);
                if let Some(schedule) = schedule {
                    timers::apply(&timer, Some(schedule), *enabled)?;
                } else {
                    timers::remove(&timer)?;
                }
                Ok(if *enabled {
                    "Archive schedule enabled."
                } else {
                    "Archive schedule paused or manual."
                }
                .into())
            }
            // No job can be saved with it until it is gone.
            Self::Remove { .. } => crate::jobs::without_destination(id, || {
                timers::remove(&timer_id(id))?;
                state.registry.profiles.remove(id);
                save(&mut state.registry)?;
                Ok("Removed the archive profile. Existing cloud data stays in place.".into())
            }),
            Self::Test { .. } if state.network_target(id).is_some() => {
                invoke(
                    adapter_engine(),
                    &["primary", "test", id, state.working()],
                    "network storage test",
                )?;
                Ok("Network storage test passed.".into())
            }
            _ => {
                let (op, set) = self.archive_op().ok_or("Unknown archive operation.")?;
                let destination = self
                    .stages_restore()
                    .then(|| stage_path(request))
                    .transpose()?;
                let result = archive(id, op, set, destination.as_deref(), adapter_engine())?;
                if let Self::Stage { set, .. } = self {
                    let profile = state.bound(id)?;
                    receipt.stage = Some(request.to_string());
                    receipt.archive = Some(recovery::Archive {
                        profile: id.into(),
                        name: profile.name.clone(),
                        provider: if profile.is_b2() { "b2" } else { "azure" }.into(),
                        set: set.clone(),
                    });
                }
                Ok(result)
            }
        }
    }
}

/// The archive profile that holds the copies for a destination a job names. A cloud connected in
/// the Console has one of its own, under an id made from the connection's. None for a working
/// store, whose id has another form.
pub(crate) fn archive_of(destination: &str) -> Option<String> {
    if profile_id(destination) {
        return Some(destination.into());
    }
    let hex = destination
        .strip_prefix("dst-")
        .filter(|_| crate::credentials::id_ok(destination))?;
    Some(format!("{hex}{hex}"))
}

/// Gives a cloud that was just connected the archive its copies go to.
pub(crate) fn add_archive(connection: &str, name: &str, prefix: &str) -> Res<()> {
    let _settings = settings_lock()?;
    let mut state = State::read()?;
    let profile = new_profile(&state, name, connection, prefix)?;
    unused_place(&state, &profile, bucket)?;
    let id = archive_of(connection).ok_or("Invalid cloud connection.")?;
    if state.registry.profiles.insert(id, profile).is_some() {
        return Err("Archive profile ID collision. Try again.".into());
    }
    save(&mut state.registry)
}

pub(crate) fn has_archive(connection: &str) -> Res<bool> {
    let id = archive_of(connection).ok_or("Invalid cloud connection.")?;
    Ok(Registry::load()?.profiles.contains_key(&id))
}

/// Whether the archives of a connected cloud can go: none is the primary destination, copies on
/// a schedule of its own or was added by hand.
pub(crate) fn can_remove_archive(connection: &str) -> Res<()> {
    removable_archive(&State::read()?, connection)
}

fn removable_archive(state: &State, connection: &str) -> Res<()> {
    let own = archive_of(connection);
    for (id, profile) in &state.registry.profiles {
        if profile.connection != connection {
            continue;
        }
        if own.as_ref() != Some(id) {
            return Err(format!(
                "The archive {} uses this destination. Remove that archive first.",
                profile.name
            ));
        }
        let timer = state.timer(id)?;
        if state.primary() == id || timer["enabled"] != false || timer["active"] == true {
            return Err(format!(
                "{} still gets copies of the whole backup store. Choose another primary destination and pause its archive schedule first.",
                profile.name
            ));
        }
    }
    Ok(())
}

/// Forgets the archive of a connected cloud. What it holds stays there. Repeating it is no error.
pub(crate) fn remove_archive(connection: &str) -> Res<()> {
    let id = archive_of(connection).ok_or("Invalid cloud connection.")?;
    let _settings = settings_lock()?;
    let _profile = profile_lock(&id)?;
    let mut state = State::read()?;
    removable_archive(&state, connection)?;
    if state.registry.profiles.remove(&id).is_some() {
        timers::remove(&timer_id(&id))?;
        save(&mut state.registry)?;
    }
    Ok(())
}

/// The archives that only take a copy of the whole store, on their own schedule. The engine can
/// copy the points of one job to B2 only.
pub(crate) fn whole_store_only(registry: &Registry) -> BTreeSet<String> {
    let profiles = registry.profiles.iter();
    profiles
        .filter(|(_, profile)| !profile.is_b2())
        .map(|(id, _)| id.clone())
        .collect()
}

/// Every id a job may name as a destination: a working store or share of this server, an archive
/// that takes copies of single jobs, and what a person connected in the Console.
pub(crate) fn ids() -> Res<BTreeSet<String>> {
    let enrolled = crate::connect::registry::read()?;
    let mut going = BTreeSet::new();
    for id in &enrolled.removing {
        going.extend(names(id)?);
    }
    let choices = repository::choices()?;
    let mut ids = offered(&choices, Registry::load()?, enrolled);
    ids.retain(|id| !going.contains(id));
    Ok(ids)
}

fn offered(
    choices: &Value,
    registry: Registry,
    enrolled: crate::enrolled::Enrolled,
) -> BTreeSet<String> {
    let whole_only = whole_store_only(&registry);
    let targets = choices["targets"].as_array().into_iter().flatten();
    let mut ids: BTreeSet<_> = targets
        .filter_map(|target| target["id"].as_str().map(String::from))
        .chain(registry.profiles.into_keys())
        .chain(enrolled.clouds.into_keys())
        .chain(enrolled.mounts.into_keys())
        .collect();
    ids.retain(|id| !whole_only.contains(id));
    ids
}

/// Every name under which a job may know a connected destination.
pub(crate) fn names(id: &str) -> Res<Vec<String>> {
    let mut names = vec![id.to_string()];
    names.extend(archive_of(id).filter(|archive| archive != id));
    if let Some(saved) = crate::connect::registry::read()?.mounts.get(id) {
        names.extend(
            repository::find_at(&saved.path, repository::Purpose::ExistingPrimary)
                .ok()
                .map(|t| t.id),
        );
    }
    Ok(names)
}

/// Keeps the connected destination of an archive from being removed during its use.
fn hold(profile: &Profile) -> Res<Option<crate::operation_lock::OperationLock>> {
    let id = &profile.connection;
    (id.starts_with("dst-"))
        .then(|| crate::connect::retire::hold(id))
        .transpose()
}

struct State {
    registry: Registry,
    connections: BTreeMap<String, Connection>,
    network: Value,
    timers: BTreeMap<String, Value>,
    revision: String,
}

impl State {
    fn read() -> Res<Self> {
        Self::read_with_network(repository::choices)
    }

    fn read_with_network(network: impl FnOnce() -> Res<Value>) -> Res<Self> {
        let registry = Registry::load()?;
        if registry.profiles.len() > MAX_PROFILES
            || registry.profiles.keys().any(|id| !profile_id(id))
        {
            return Err(
                "The archive registry contains unsupported profile IDs or too many profiles."
                    .into(),
            );
        }
        let connections = cloud::connections(&site::value("console")?)?;
        let network = network()?;
        let timers: BTreeMap<_, _> = registry
            .profiles
            .keys()
            .map(|id| (id.clone(), timers::view(&timer_id(id))))
            .collect();
        let revision = revision(&registry, &connections, &repository::selection()?, &timers)?;
        let revision = match capacity::revision(&network) {
            Some(capacity_revision) => {
                repository::checksum(format!("{revision}/{capacity_revision}").as_bytes())
            }
            None => revision,
        };
        Ok(Self {
            registry,
            connections,
            network,
            timers,
            revision,
        })
    }

    fn working(&self) -> &str {
        self.network["current"]
            .as_str()
            .unwrap_or(repository::LOCAL_ID)
    }

    fn primary(&self) -> &str {
        self.registry
            .primary
            .as_deref()
            .unwrap_or_else(|| self.working())
    }

    fn profile(&self, id: &str) -> Res<&Profile> {
        self.registry
            .profiles
            .get(id)
            .ok_or_else(|| "Unknown archive profile.".into())
    }

    fn bound(&self, id: &str) -> Res<&Profile> {
        let profile = self.profile(id)?;
        if self.connections.get(&profile.connection) != Some(&profile.binding)
            || !valid_connection(&profile.binding)
        {
            return Err("The archive connection changed. Restore the bound server connection or add a new profile.".into());
        }
        Ok(profile)
    }

    fn network_target(&self, id: &str) -> Option<&Value> {
        self.network["targets"]
            .as_array()?
            .iter()
            .find(|target| target["id"] == id)
    }

    fn timer(&self, id: &str) -> Res<&Value> {
        self.timers
            .get(id)
            .ok_or_else(|| "Unknown archive timer.".into())
    }
}

fn revision(
    registry: &Registry,
    connections: &BTreeMap<String, Connection>,
    selection: &Option<repository::Selection>,
    timers: &BTreeMap<String, Value>,
) -> Res<String> {
    let configured: BTreeMap<_, _> = timers
        .iter()
        .map(|(id, timer)| {
            (
                id,
                [&timer["installed"], &timer["enabled"], &timer["schedule"]],
            )
        })
        .collect();
    serde_json::to_vec(&(registry, connections, selection, configured))
        .map(|data| repository::checksum(&data))
        .map_err(|_| "Cannot encode archive revision.".into())
}

fn primary_receipt(profile: &str, bytes: &[u8]) -> Option<Value> {
    let v: Value = serde_json::from_slice(bytes).ok()?;
    (v["profile"] == profile && v["time"].as_u64()? > 0).then_some(())?;
    Some(json!({"time":v["time"].as_u64()?, "ok":v["ok"].as_bool()?,
        "committed":v["committed"].as_bool()?}))
}

pub fn view(network: Res<Value>) -> Value {
    let state = match State::read_with_network(|| network) {
        Ok(state) => state,
        Err(error) => return json!({"error":error,"primary":null,"connections":[],"profiles":[]}),
    };
    let connections: Vec<_> = state
        .connections
        .iter()
        .filter_map(|(id, connection)| {
            if !connection_id(id) || !valid_connection(connection) {
                return None;
            }
            let mut entry = public_connection(connection);
            entry["id"] = json!(id);
            entry["label"] = json!(if id == "b2" {
                "Backblaze B2".to_string()
            } else {
                id.clone()
            });
            Some(entry)
        })
        .collect();
    let profiles: Vec<_> = state
        .registry
        .profiles
        .iter()
        .map(|(id, profile)| {
            let observed = cache::read(id).unwrap_or_default();
            let mut entry = public_connection(&profile.binding);
            entry["id"] = json!(id);
            entry["name"] = json!(profile.name);
            entry["connection"] = json!(profile.connection);
            entry["prefix"] = json!(profile.prefix);
            entry["timer"] = state.timers[id].clone();
            entry["sets"] = json!(
                observed
                    .sets
                    .iter()
                    .chain(&observed.lookup)
                    .collect::<Vec<_>>()
            );
            entry["truncated"] = json!(observed.truncated);
            entry["last_copy"] = json!(observed.last_copy);
            entry["last"] = if let Err(message) = state.bound(id) {
                json!({"time":0,"ok":false,"message":message})
            } else {
                json!(observed.last)
            };
            entry
        })
        .collect();
    json!({
        "revision":state.revision,"primary":state.registry.primary,"network":state.network,
        "primary_receipt":state.registry.primary.as_deref().and_then(|id|
            primary_receipt(id,&fs::read(Path::new(cloud::DIR).join("primary-receipt.json")).ok()?)),
        "connections":connections,"profiles":profiles,
    })
}

fn public_connection(binding: &Connection) -> Value {
    match binding {
        Connection::B2 { .. } => json!({"provider":"b2"}),
        Connection::Azure {
            account, container, ..
        } => json!({"provider":"azure","account":account,"container":container}),
    }
}

pub(crate) fn valid_connection(binding: &Connection) -> bool {
    let cred_ok = |name: &str| {
        !name.is_empty()
            && name.len() <= 64
            && name.as_bytes()[0].is_ascii_uppercase()
            && name
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    };
    match binding {
        Connection::B2 { credential } => cred_ok(credential),
        Connection::Azure {
            credential,
            account,
            container,
        } => {
            let ascii = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
            cred_ok(credential)
                && (3..=24).contains(&account.len())
                && account.bytes().all(ascii)
                && (3..=63).contains(&container.len())
                && !container.contains("--")
                && container.as_bytes().first().copied().is_some_and(ascii)
                && container.as_bytes().last().copied().is_some_and(ascii)
                && container.bytes().all(|b| ascii(b) || b == b'-')
        }
    }
}

pub(crate) fn connection_id(id: &str) -> bool {
    validate::name_ok(id, 64)
}

fn new_profile(state: &State, name: &str, connection: &str, prefix: &str) -> Res<Profile> {
    if !connection_id(connection)
        || name.trim() != name
        || name.is_empty()
        || name.len() > 80
        || name.chars().any(char::is_control)
        || !valid_prefix(prefix)
    {
        return Err(
            "Enter a profile name, configured connection and separate archive prefix.".into(),
        );
    }
    if state.registry.profiles.len() >= MAX_PROFILES {
        return Err("The archive profile limit has been reached.".into());
    }
    let binding = state
        .connections
        .get(connection)
        .filter(|binding| valid_connection(binding))
        .ok_or("The server has no valid binding for that cloud connection.")?
        .clone();
    let prefix = format!("{}/", prefix.trim_end_matches('/'));
    if state.registry.profiles.values().any(|profile| {
        profile.name.eq_ignore_ascii_case(name)
            || profile.binding == binding
                && (profile.prefix.starts_with(&prefix) || prefix.starts_with(&profile.prefix))
    }) {
        return Err("Choose a unique profile name and a nonoverlapping archive prefix.".into());
    }
    Ok(Profile {
        connection: connection.into(),
        name: name.into(),
        prefix,
        binding,
    })
}

/// The bucket that a B2 login is for. Only root can read it.
fn bucket(binding: &Connection) -> Res<Option<String>> {
    match binding {
        Connection::B2 { credential } => sys::credential(&format!("{credential}_BUCKET")),
        Connection::Azure { .. } => Ok(None),
    }
}

/// Refuses a folder of a bucket that another archive uses, whatever key each of them has.
fn unused_place(
    state: &State,
    new: &Profile,
    bucket: impl Fn(&Connection) -> Res<Option<String>>,
) -> Res<()> {
    let Some(place) = bucket(&new.binding)? else {
        return Ok(());
    };
    for old in state.registry.profiles.values() {
        let inside = |a: &str, b: &str| a.starts_with(b) || b.starts_with(a);
        if inside(&old.prefix, &new.prefix)
            && bucket(&old.binding)?.is_some_and(|name| name.eq_ignore_ascii_case(&place))
        {
            return Err(format!(
                "This folder of the bucket {place} is already connected as {}. Use that destination, or choose another bucket or folder.",
                old.name
            ));
        }
    }
    Ok(())
}

pub(crate) fn valid_prefix(prefix: &str) -> bool {
    let prefix = prefix.strip_suffix('/').unwrap_or(prefix);
    !prefix.is_empty()
        && prefix.len() <= 240
        && !matches!(prefix, "airgap-store" | "airgap_store")
        && !prefix.starts_with("airgap-store/")
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/-._".contains(&b))
        && prefix
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
}

fn timer_id(id: &str) -> String {
    format!("airgap-archive@{id}")
}

fn lookup_id(id: &str, b2: bool) -> bool {
    if b2 {
        return validate::name_ok(id, 96);
    }
    id.split_once('-').is_some_and(|(seconds, nonce)| {
        seconds.len() == 10
            && seconds.bytes().all(|b| b.is_ascii_digit())
            && seconds != "0000000000"
            && nonce.len() == 32
            && nonce
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

pub(crate) fn profile_id(id: &str) -> bool {
    id.len() == 16
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn random_id() -> Res<String> {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 8];
    ring::rand::SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "Cannot create an archive ID.")?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn save(registry: &mut Registry) -> Res<()> {
    registry.revision = random_id()?;
    let bytes = serde_json::to_vec(registry).map_err(|_| "Cannot encode archive profiles.")?;
    sys::write_atomic(cloud::CONFIG, &bytes, 0o640, sys::gid_of(GROUP))
}

fn cache_dir() -> Res<()> {
    sys::ensure_dir(CACHE_DIR, 0o750, 0, sys::gid_of(GROUP))
}

fn lock(resource: &str) -> Res<OperationLock> {
    cache_dir()?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(0o400000)
        .open(Path::new(CACHE_DIR).join(resource))
        .map_err(|_| "Cannot open archive operation lock.")?;
    let file = OperationLock::of(file);
    file.try_lock()
        .map_err(|_| "A storage operation is already using this configuration.")?;
    Ok(file)
}

fn settings_lock() -> Res<OperationLock> {
    lock("settings.lock")
}

fn profile_lock(id: &str) -> Res<OperationLock> {
    if !profile_id(id) {
        return Err("Invalid archive profile ID.".into());
    }
    lock(&format!("{id}.lock"))
}

fn switch_primary(state: &mut State, id: &str) -> Res<String> {
    let directory =
        File::open(cloud::DIR).map_err(|_| "Cannot coordinate the primary backup destination.")?;
    let directory = OperationLock::of(directory);
    directory
        .try_lock()
        .map_err(|_| "A backup is using the primary destination. Try again after it finishes.")?;
    let current = state.working().to_owned();
    let targets = invoke(
        ENGINE_BIN,
        &["primary", "targets"],
        "primary engine preflight",
    )?;
    if targets["current"] != current {
        return Err("The engine and Console disagree about the current working storage.".into());
    }
    if state.network_target(id).is_some() {
        if current != id {
            let receipt = invoke(
                ENGINE_BIN,
                &["primary", "activate", id, &current],
                "primary repository activation",
            )?;
            if receipt["verified"] != true || receipt["current"] != id {
                return Err(
                    "The engine did not confirm a verified primary repository activation.".into(),
                );
            }
        } else {
            engine_process(ENGINE_BIN, &["verify"], "working repository verification")?;
        }
        state.registry.primary = None;
        save(&mut state.registry).map_err(|e| format!("The working repository was verified. The cloud primary selection could not be saved. {e}"))?;
        return Ok(
            "Primary changed to the verified working repository. The other copies were retained."
                .into(),
        );
    }
    let timer = state.timer(id)?;
    let pause = timer["enabled"] == true || timer["active"] == true;
    if timer["error"].is_string() || (pause && timer["enabled"] != true) {
        return Err("Resolve the archive timer state before making this profile primary.".into());
    }
    let set = cloud_command(ENGINE_BIN, id, "copy", None, None)?;
    cache::verify_copy(&set)?;
    if set["status"] != "online" {
        return Err("B2 did not confirm an online primary commit.".into());
    }
    if pause {
        timers::apply(&timer_id(id), None, false)?;
    }
    state.registry.primary = Some(id.into());
    if let Err(error) = save(&mut state.registry) {
        if pause {
            timers::apply(&timer_id(id), None, true)
                .map_err(|rollback| format!("Could not save the primary selection or restore its archive timer. {error}. {rollback}"))?;
        }
        return Err(error);
    }
    if let Err(error) = cache::record(id, "copy", None, None, Ok(set)) {
        return Ok(format!(
            "B2 primary verified and saved. Its archive history could not be recorded. {error}"
        ));
    }
    Ok("Verified the B2 primary commit and kept the existing working copy.".into())
}

fn stage_path(request: &str) -> Res<PathBuf> {
    let root = crate::staging::open()?.restore();
    let destination = root.join(request);
    if !matches!(fs::symlink_metadata(&destination), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    {
        return Err("The archive stage destination already exists or is unavailable.".into());
    }
    Ok(destination)
}

fn engine_process(program: &str, args: &[&str], action: &str) -> Res<Vec<u8>> {
    engine_output(program, args, action, Stdio::null())
}

fn engine_output(program: &str, args: &[&str], action: &str, stderr: Stdio) -> Res<Vec<u8>> {
    const MAX_REPLY: u64 = 2 * 1024 * 1024;
    // GNU timeout accepts a single duration. Leave ten minutes for the six-hour unit to finish.
    let mut child = sys::cmd("/usr/bin/timeout")?
        .args(["--kill-after=10s", "350m", program])
        .args(args)
        .stdin(Stdio::null())
        .stderr(stderr)
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| format!("Cannot start the {action}."))?;
    // Drain an oversized response so a running copy can finish. Never buffer it all.
    let output = (|| -> io::Result<Vec<u8>> {
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("No engine pipe"))?;
        let mut bytes = Vec::new();
        stdout
            .by_ref()
            .take(MAX_REPLY + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_REPLY {
            io::copy(&mut stdout, &mut io::sink())?;
            return Err(io::Error::other("Engine response exceeds the 2 MiB limit"));
        }
        Ok(bytes)
    })();
    if !child.wait().is_ok_and(|status| status.success()) {
        return Err(format!(
            "The {action} did not return a verified result. Check the engine, storage access and provider setup."
        ));
    }
    output.map_err(|_| format!("The {action} response could not be read within the 2 MiB limit."))
}

fn invoke(program: &str, args: &[&str], action: &str) -> Res<Value> {
    let bytes = engine_process(program, args, action)?;
    parse_reply(&bytes)
}

fn parse_reply(bytes: &[u8]) -> Res<Value> {
    let row = bytes
        .rsplit(|b| *b == b'\n')
        .find(|line| !line.iter().all(u8::is_ascii_whitespace))
        .ok_or("Missing engine result.")?;
    let result: Value = serde_json::from_slice(row).map_err(|_| "Malformed engine result.")?;
    if !result.is_object() {
        return Err("Malformed engine result.".into());
    }
    Ok(result)
}

fn cloud_command(
    program: &str,
    id: &str,
    op: &str,
    set: Option<&str>,
    destination: Option<&Path>,
) -> Res<Value> {
    let command = if op == "list" { "recent" } else { op };
    let mut args = vec!["archive", command, id];
    args.extend(set);
    if let Some(destination) = destination {
        args.push(
            destination
                .to_str()
                .ok_or("Invalid recovery destination.")?,
        );
    }
    invoke(program, &args, "archive operation")
}

/// Copies some of a job's points to one destination and lists the new set with its archives.
/// The engine's reasons go to the copy unit's journal.
pub(crate) fn copy_points(destination: &str, attempt: &Attempt) -> Res<Value> {
    if let Some(saved) = crate::enrolled::Enrolled::load()?.mounts.get(destination) {
        return copy_to_mount(destination, &saved.name, attempt);
    }
    let id = &archive_of(destination).ok_or("This destination takes no copies.")?;
    let _hold = (Registry::load()?.profiles.get(id)).map(hold).transpose()?;
    let mut args = vec!["archive", "copy-points", id, &attempt.id];
    args.extend(attempt.points.iter().map(String::as_str));
    let reply = engine_output(adapter_engine(), &args, "copy", Stdio::inherit())
        .and_then(|bytes| parse_reply(&bytes))
        .map_err(|_| "Check this server's internet connection. The log of its copy service says what went wrong.".to_string())?;
    // A listing that is busy now shows the set at its next refresh.
    if reply["id"].is_string()
        && let Ok(_lock) = profile_lock(id)
        && let Err(error) = cache::record(id, "copy-points", None, None, Ok(reply.clone()))
    {
        eprintln!("Archive list not updated: {error}");
    }
    Ok(reply)
}

fn copy_to_mount(destination: &str, name: &str, attempt: &Attempt) -> Res<Value> {
    let mut args = vec!["primary", "copy-points", destination, &attempt.id];
    args.extend(attempt.points.iter().map(String::as_str));
    engine_output(adapter_engine(), &args, "copy", Stdio::inherit())
        .and_then(|bytes| parse_reply(&bytes))
        .map_err(|_| {
            format!("Check that {name} is switched on and connected, and has free space. The log of its copy service says what went wrong.")
        })
}

fn archive(
    id: &str,
    op: &str,
    set: Option<&str>,
    destination: Option<&Path>,
    program: &str,
) -> Res<String> {
    cache::record(
        id,
        op,
        set,
        destination,
        cloud_command(program, id, op, set, destination),
    )
}

pub fn run(id: &str) -> ExitCode {
    let result = (|| {
        let _lock = profile_lock(id)?;
        let state = State::read()?;
        let _hold = hold(state.bound(id)?)?;
        if state.primary() == id || state.timer(id)?["enabled"] != true {
            return Err("Scheduled archive is paused or this profile is primary.".into());
        }
        crate::reconnect::store()?;
        archive(id, "copy", None, None, adapter_engine())
    })();
    match result {
        Ok(message) => {
            println!("{message}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests;
