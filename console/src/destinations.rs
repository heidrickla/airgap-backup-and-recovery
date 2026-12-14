//! Root-owned cloud archive profiles and primary destination selection.

mod cache;
pub(crate) mod capacity;
pub(crate) mod recovery;

pub use capacity::Operation as CapacityOperation;

use crate::{
    cloud::{self, Connection, Profile, Registry},
    paths::{ENGINE_BIN, GROUP, RESTORE, adapter_engine},
    repository, site, sys, timers, validate,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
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
        self.check(&State::read()?)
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
        self.check(&state)?;
        match self {
            Self::Add {
                name,
                connection,
                prefix,
                ..
            } => {
                let added = new_profile(&state, name, connection, prefix)?;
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
            Self::Remove { .. } => {
                timers::remove(&timer_id(id))?;
                state.registry.profiles.remove(id);
                save(&mut state.registry)?;
                Ok("Removed the archive profile. Existing cloud data stays in place.".into())
            }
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

fn lock(resource: &str) -> Res<File> {
    cache_dir()?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(0o400000)
        .open(Path::new(CACHE_DIR).join(resource))
        .map_err(|_| "Cannot open archive operation lock.")?;
    file.try_lock()
        .map_err(|_| "A storage operation is already using this configuration.")?;
    Ok(file)
}

fn settings_lock() -> Res<File> {
    lock("settings.lock")
}

fn profile_lock(id: &str) -> Res<File> {
    if !profile_id(id) {
        return Err("Invalid archive profile ID.".into());
    }
    lock(&format!("{id}.lock"))
}

fn switch_primary(state: &mut State, id: &str) -> Res<String> {
    let directory =
        File::open(cloud::DIR).map_err(|_| "Cannot coordinate the primary backup destination.")?;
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
    let root = Path::new(RESTORE);
    let mount =
        fs::read_to_string("/proc/self/mountinfo").map_err(|_| "Cannot check recovery storage.")?;
    if !crate::engine::is_mount_point(&mount, crate::paths::BACKUP_DISK)
        || !fs::symlink_metadata(root)
            .is_ok_and(|m| m.is_dir() && m.uid() == 0 && m.mode() & 0o077 == 0)
        || sys::df(RESTORE).is_none()
    {
        return Err("Mount the backup disk and prepare its private stage directory first.".into());
    }
    let destination = root.join(request);
    if !matches!(fs::symlink_metadata(&destination), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    {
        return Err("The archive stage destination already exists or is unavailable.".into());
    }
    Ok(destination)
}

fn engine_process(program: &str, args: &[&str], action: &str) -> Res<Vec<u8>> {
    const MAX_REPLY: u64 = 2 * 1024 * 1024;
    // GNU timeout accepts a single duration. Leave ten minutes for the six-hour unit to finish.
    let mut child = sys::cmd("/usr/bin/timeout")?
        .args(["--kill-after=10s", "350m", program])
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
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
        let _ = state.bound(id)?;
        if state.primary() == id || state.timer(id)?["enabled"] != true {
            return Err("Scheduled archive is paused or this profile is primary.".into());
        }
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
