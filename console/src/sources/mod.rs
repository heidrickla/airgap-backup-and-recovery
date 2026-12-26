//! Inventory of connected infrastructure. Recovery points keep their separate inventory.
//! Only the root action and timer may change this catalog or contact a connection.
pub(crate) mod access;
mod cloud;
pub(crate) mod collect;
pub(crate) mod connected;
mod export;
pub(crate) use export::{KUBERNETES_POINT_FORMAT, command as register_export};
pub(crate) mod membership;
pub(crate) mod native;
mod platforms;
pub(crate) mod portable;
mod privileges;
mod removed;
pub(crate) mod replicas;
pub(crate) mod service_recovery;
pub(crate) mod storage;
pub(crate) mod systems;
mod vmware;

use crate::{
    act::Log,
    paths::*,
    sys,
    timefmt::now,
    validate::{self, Action},
};
pub(crate) use removed::{is_system, removed_vms};
use removed::{notice, readable_name};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::Path};

type Res<T> = Result<T, String>;
pub(crate) const CATALOG: &str = "/var/lib/airgap-console/sources.json";
const RESCAN: i64 = 900;
const SOURCE_FRESH_SECONDS: i64 = 3_600;
const MAX_SOURCES: usize = 128;
const MAX_OBJECTS: usize = 25_000;

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Vcenter,
    Esxi,
    Server,
    Docker,
    Proxmox,
    Hyperv,
    Storage,
    Cloud,
    Export,
    Tenant,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Object {
    pub id: String,
    pub parent: Option<String>,
    pub kind: String,
    pub name: String,
    pub state: Option<String>,
    pub os: Option<String>,
    pub address: Option<String>,
    pub cpu: Option<u64>,
    pub memory_bytes: Option<u64>,
    pub disk_bytes: Option<u64>,
    pub identity: Option<String>,
    /// The id its firmware shows, by which a VM and the server inside it are known to be one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registered_export_captured_at: Option<i64>,
    /// Why this machine cannot be backed up over a connection made in the Console, as far as
    /// the last scan could tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<connected::Blocked>,
}

/// The id a machine's firmware shows, in one spelling. The standard stores its first three
/// groups with the low byte first. VMware shows them as stored to the guests of older virtual
/// hardware and turned round to those of newer, so both orders are the same id here.
pub(crate) fn hardware_id(text: &str) -> Option<String> {
    let id = text.trim().to_ascii_lowercase();
    let groups: Vec<_> = id.split('-').collect();
    let whole = groups.iter().map(|g| g.len()).eq([8, 4, 4, 4, 12])
        && groups
            .iter()
            .all(|g| g.bytes().all(|b| b.is_ascii_hexdigit()));
    // Firmware without an id of its own shows one of these.
    let blank = |digit| id.bytes().all(|b| b == b'-' || b == digit);
    if !whole || blank(b'0') || blank(b'f') {
        return None;
    }
    let turned = |group: &str| -> String {
        let bytes = group.as_bytes().rchunks(2);
        bytes.flatten().map(|b| char::from(*b)).collect()
    };
    let other = format!(
        "{}-{}-{}-{}-{}",
        turned(groups[0]),
        turned(groups[1]),
        turned(groups[2]),
        groups[3],
        groups[4]
    );
    Some(id.min(other))
}

// A site administrator binds each credential and backup job to a specific endpoint.
// The browser sees only a non-secret choice, never an executable or credential name.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    platform: Platform,
    address: String,
    #[serde(default)]
    credential: Option<String>,
    #[serde(default)]
    ca_bundle: Option<String>,
    #[serde(default)]
    ssh: Option<String>,
    #[serde(default)]
    jobs: BTreeMap<String, String>,
    #[serde(default)]
    native: Option<native::Settings>,
    /// The files of a hypervisor connected in the Console: the one certificate it is known by,
    /// and Airgap's key for its nodes.
    #[serde(default)]
    folder: Option<String>,
    #[serde(skip)]
    report: Option<String>,
    #[serde(skip)]
    primary: bool,
    #[serde(skip)]
    storage: Option<storage::Target>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Source {
    id: String,
    connection: String,
    platform: Platform,
    address: String,
    label: String,
    instance: Option<String>,
    scanned: i64,
    attempted: i64,
    error: Option<String>,
    objects: Vec<Object>,
    #[serde(default)]
    access: BTreeMap<String, access::Record>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    previous_slots: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    membership: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rule_inventory: Option<membership::Inventory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    storage: Option<storage::Target>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    removed: BTreeMap<String, removed::Removed>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Catalog {
    sources: Vec<Source>,
    #[serde(default)]
    storage_owners: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    service_recovery: BTreeMap<service_recovery::Service, service_recovery::Pin>,
}

fn key(s: &str) -> bool {
    validate::name_ok(s, 64)
}

fn bounded(s: &str, n: usize) -> bool {
    !s.trim().is_empty() && s.len() <= n && !s.chars().any(char::is_control)
}

fn endpoint(address: &str) -> bool {
    if !bounded(address, 255) {
        return false;
    }
    let valid_name = |host: &str| {
        host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
    };
    let (host, port) = if let Some(ip) = address.strip_prefix('[') {
        let Some((ip, rest)) = ip.split_once(']') else {
            return false;
        };
        if ip.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
        if rest.is_empty() {
            return true;
        }
        let Some(port) = rest.strip_prefix(':') else {
            return false;
        };
        ("ip", Some(port))
    } else if let Some((host, port)) = address.split_once(':') {
        (host, Some(port))
    } else {
        (address, None)
    };
    valid_name(host)
        && port.is_none_or(|s| {
            s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u16>().is_ok_and(|v| v > 0)
        })
}

/// A host name or IP address with an optional port, and never an option for a tool.
pub(crate) fn address_ok(address: &str) -> bool {
    endpoint(address)
}

/// Whether a connection enrolled in the Console has the form of one in the site file.
pub(crate) fn check_connection(value: &Value) -> Res<()> {
    profile(value)?.check()
}

/// The inventory entries, id and label, that came from a connection.
pub(crate) fn using(connection: &str) -> Res<Vec<(String, String)>> {
    let catalog = load(Path::new(CATALOG))?;
    let of = catalog
        .sources
        .iter()
        .filter(|s| s.connection == connection);
    Ok(of.map(|s| (s.id.clone(), s.label.clone())).collect())
}

/// What a person said about a computer they connected, and what Airgap then put on it. Neither
/// changes how the computer is read, so the rest of the inventory never sees them.
fn marks_ok(marks: &serde_json::Map<String, Value>) -> bool {
    marks.iter().all(|(name, value)| match name.as_str() {
        "often_off" => value.is_boolean(),
        _ => value["destination"].is_string(),
    })
}

fn profile(value: &Value) -> Res<Profile> {
    const UNSUPPORTED: &str = "Unsupported connection settings.";
    let mut value = value.clone();
    let mut marks = serde_json::Map::new();
    if let Some(all) = value.as_object_mut() {
        for name in ["often_off", "program"] {
            marks.extend(all.remove_entry(name));
        }
    }
    let profile = Profile::deserialize(value).map_err(|_| UNSUPPORTED)?;
    if !marks_ok(&marks) || (!marks.is_empty() && profile.platform != Platform::Server) {
        return Err(UNSUPPORTED.into());
    }
    Ok(profile)
}

fn object_id(s: &str) -> bool {
    bounded(s, 160)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
}

fn validate_objects(rows: &mut [Object]) -> Res<()> {
    if rows.len() > MAX_OBJECTS {
        return Err("Too many objects in this source".into());
    }
    let mut parents = BTreeMap::new();
    for r in rows.iter() {
        if !object_id(&r.id)
            || !bounded(&r.name, 512)
            || !matches!(
                r.kind.as_str(),
                "datacenter"
                    | "cluster"
                    | "host"
                    | "node"
                    | "vm"
                    | "template"
                    | "container"
                    | "server"
                    | "volume"
                    | "database"
                    | "application"
                    | "share"
            )
            || [&r.identity, &r.hardware, &r.state, &r.os, &r.address]
                .into_iter()
                .flatten()
                .any(|x| !bounded(x, 512))
            || parents.insert(&r.id, r.parent.as_ref()).is_some()
        {
            return Err("Invalid or duplicate object in inventory response".into());
        }
    }
    for r in rows.iter() {
        let mut p = r.parent.as_ref();
        for _ in 0..8 {
            let Some(id) = p else { break };
            p = *parents.get(id).ok_or("Missing inventory parent")?;
        }
        if p.is_some() {
            return Err("Invalid inventory hierarchy".into());
        }
    }
    rows.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
    Ok(())
}

impl Profile {
    fn matches(&self, s: &Source) -> bool {
        self.platform == s.platform && self.address == s.address
    }

    fn check(&self) -> Res<()> {
        if self.platform == Platform::Storage {
            return self
                .storage
                .as_ref()
                .ok_or("Use Add storage for native snapshots".to_string())?
                .validate();
        }
        let vmware = matches!(
            self.platform,
            Platform::Vcenter | Platform::Esxi | Platform::Tenant
        );
        let managed = matches!(
            self.platform,
            Platform::Cloud | Platform::Export | Platform::Tenant
        );
        let connected = self.folder.is_some();
        let interface = connected && self.platform == Platform::Proxmox;
        if !endpoint(&self.address)
            || (managed && (self.native.is_none() || self.ssh.is_some() || !self.jobs.is_empty()))
            || self
                .ca_bundle
                .as_ref()
                .is_some_and(|s| !Path::new(s).is_absolute() || !bounded(s, 1024))
            || self
                .folder
                .as_ref()
                .is_some_and(|s| !Path::new(s).is_absolute() || !bounded(s, 1024))
            || (connected
                && (!matches!(
                    self.platform,
                    Platform::Vcenter | Platform::Esxi | Platform::Proxmox
                ) || self.primary
                    || self.credential.is_none()
                    || self.ca_bundle.is_some()
                    || self.ssh.is_some()
                    || !self.jobs.is_empty()))
            || self.ssh.as_deref().is_some_and(|s| !key(s))
            || self.credential.as_deref().is_some_and(|c| {
                !key(c)
                    || !c
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            })
            || self.jobs.iter().any(|(id, unit)| {
                !object_id(id) || !unit.starts_with("airgap-inventory-") || !key(unit)
            })
            || (vmware && (self.ssh.is_some() || (!self.primary && self.credential.is_none())))
            || (!vmware
                && !interface
                && (self.credential.is_some()
                    || self.ca_bundle.is_some()
                    || (!managed && self.ssh.is_none() && self.report.is_none())))
        {
            return Err(
                "Invalid inventory connection. Check platform, endpoint and credential binding."
                    .into(),
            );
        }
        if let Some(native) = &self.native {
            native.check(self.platform)?;
        }
        Ok(())
    }
}

type Profiles = BTreeMap<String, Profile>;

fn connections(c: &Catalog) -> Res<Profiles> {
    let mut p = profiles()?;
    for s in &c.sources {
        if let Some(target) = &s.storage {
            let profile = target.profile();
            if !profile.matches(s) || s.connection != format!("storage-{}", s.id) {
                return Err("Inconsistent storage source".into());
            }
            p.insert(s.connection.clone(), profile);
        }
    }
    Ok(p)
}

/// The site file's connections and those a person made in the Console. The site file wins.
fn profiles() -> Res<Profiles> {
    merge(site_profiles()?, crate::connect::registry::read()?)
}

fn merge(mut profiles: Profiles, enrolled: crate::enrolled::Enrolled) -> Res<Profiles> {
    for (id, system) in enrolled.sources {
        let enrolled = profile(&system.profile)?;
        profiles.entry(id).or_insert(enrolled);
    }
    Ok(profiles)
}

/// Whether the site file itself reaches a system by this SSH alias.
fn site_alias(alias: &str) -> bool {
    site_profiles().is_ok_and(|profiles| {
        profiles.values().any(|p| {
            let native = p.native.iter();
            let native = native.flat_map(|n| n.ssh.iter().chain(n.nodes.values()));
            p.ssh.iter().chain(native).any(|name| name == alias)
        })
    })
}

fn site_profiles() -> Res<Profiles> {
    let site = crate::site::value("console")?;
    let mut profiles: Profiles = match site.get("inventory_connections") {
        Some(c) => serde_json::from_value(c.clone())
            .map_err(|_| "Check console.inventory_connections in the site file")?,
        None => Profiles::new(),
    };
    if profiles.keys().any(|id| {
        !key(id) || id == "primary" || id.starts_with("report-") || id.starts_with("storage-")
    }) {
        return Err("Invalid or reserved inventory connection name".into());
    }
    if let Ok(address) = crate::site::string("vcenter_fqdn") {
        profiles.insert(
            "primary".into(),
            Profile {
                platform: Platform::Vcenter,
                address,
                primary: true,
                storage: None,
                credential: None,
                folder: None,
                ssh: None,
                report: None,
                jobs: BTreeMap::new(),
                native: None,
                ca_bundle: site["ca_bundle"].as_str().map(String::from),
            },
        );
    }
    let config = fs::read(CONSOLE_CONFIG)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    if let Some(reports) = config
        .as_ref()
        .and_then(|v| v["backup_progress_hosts"].as_object())
    {
        for (host, label) in reports {
            let id = format!("report-{host}");
            if key(&id)
                && !host.is_empty()
                && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && let Some(label) = label.as_str().filter(|s| bounded(s, 128))
            {
                profiles.insert(
                    id,
                    Profile {
                        platform: Platform::Server,
                        address: host.clone(),
                        primary: false,
                        storage: None,
                        credential: None,
                        folder: None,
                        ssh: None,
                        ca_bundle: None,
                        report: Some(label.into()),
                        jobs: BTreeMap::new(),
                        native: None,
                    },
                );
            }
        }
    }
    Ok(profiles)
}

fn load(path: &Path) -> Res<Catalog> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|_| "Cannot parse the infrastructure inventory".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Catalog::default()),
        Err(_) => Err("Cannot read the infrastructure inventory".into()),
    }
}

fn save(c: &Catalog) -> Res<()> {
    let bytes = serde_json::to_vec(c).map_err(|e| e.to_string())?;
    sys::write_atomic(CATALOG, &bytes, 0o640, sys::gid_of(GROUP))
}

fn lock() -> Res<crate::operation_lock::OperationLock> {
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(format!("{STATE_DIR}/sources.lock"))
        .map_err(|e| e.to_string())?;
    let f = crate::operation_lock::OperationLock::of(f);
    f.try_lock()
        .map_err(|_| "An inventory update is in progress. Try again when it finishes.")?;
    Ok(f)
}

impl Catalog {
    fn get(&self, id: &str) -> Res<&Source> {
        self.sources
            .iter()
            .find(|s| s.id == id)
            .ok_or_else(|| "Source no longer in inventory".into())
    }

    fn add(
        &mut self,
        id: &str,
        connection: &str,
        label: &str,
        p: &Profile,
        fetch: impl FnOnce() -> Res<collect::Scan>,
    ) -> Res<String> {
        if !validate::id_ok(id) || !key(connection) || !bounded(label, 96) || label.trim() != label
        {
            return Err("Invalid inventory source or label".into());
        }
        if self.sources.len() >= MAX_SOURCES {
            return Err("Inventory source limit reached".into());
        }
        if self.sources.iter().any(|s| {
            s.connection == connection
                || s.id == id
                || (s.platform == p.platform
                    && s.address.eq_ignore_ascii_case(&p.address)
                    && !matches!(
                        p.platform,
                        Platform::Cloud | Platform::Export | Platform::Tenant
                    ))
        }) {
            return Err("This server is already in inventory".into());
        }
        let mut s = Source::new(id, connection, label, p);
        let message = s.scan(fetch())?;
        if s.instance.is_some()
            && self
                .sources
                .iter()
                .any(|other| other.platform == s.platform && other.instance == s.instance)
        {
            return Err("That system is already registered at another address".into());
        }
        self.sources.push(s);
        Ok(message)
    }
}

impl Source {
    fn new(id: &str, connection: &str, label: &str, p: &Profile) -> Self {
        Self {
            id: id.into(),
            connection: connection.into(),
            platform: p.platform,
            address: p.address.clone(),
            label: label.into(),
            instance: None,
            scanned: 0,
            attempted: 0,
            error: None,
            objects: Vec::new(),
            access: BTreeMap::new(),
            previous_slots: vec![],
            membership: None,
            rule_inventory: None,
            storage: p.storage.clone(),
            removed: BTreeMap::new(),
        }
    }

    fn scan(&mut self, result: Res<collect::Scan>) -> Res<String> {
        self.attempted = now();
        let result = result.and_then(|mut scan| {
            if self.instance.is_some() && self.instance != scan.instance {
                return Err(if self.storage.is_some() {
                    "Volume identity changed. Open Inventory and choose Replace source to inspect the replacement."
                } else {
                    "Endpoint identity changed. Check the connection before adding it again."
                }.into());
            }
            if self.storage.is_some()
                && let Some(row) = scan.objects.first_mut()
            {
                row.name = self.label.clone()
            }
            let scan = scan.validated()?;
            self.instance = scan.instance;
            self.objects = scan.objects;
            self.prune_removed();
            self.rule_inventory = scan.rule_inventory;
            self.scanned = self.attempted;
            Ok(format!(
                "{} imported {} objects",
                self.label,
                self.objects.len()
            ))
        });
        self.error = result.as_ref().err().cloned();
        result
    }

    fn profile<'a>(&self, profiles: &'a Profiles) -> Res<&'a Profile> {
        if self.scanned == 0 && !profiles.contains_key(&self.connection) {
            return Err(
                "Waiting for a matching site connection. No inventory has been imported yet."
                    .into(),
            );
        }
        profiles
            .get(&self.connection)
            .filter(|p| p.matches(self) && p.check().is_ok())
            .ok_or_else(|| "The connection was removed or changed. Check its site settings.".into())
    }
}

// Bind an action to the object that was actually displayed, including its provider
// identity. A reused name or a reconfigured job requires a new selection.
fn token(s: &Source, o: &Object, job: &str) -> String {
    let data = json!([
        s.id,
        s.instance,
        s.connection,
        s.address,
        o.id,
        o.identity,
        o.name,
        o.kind,
        job
    ]);
    let d = ring::digest::digest(&ring::digest::SHA256, data.to_string().as_bytes());
    d.as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn primary_vm(p: &Profile, o: &Object, counts: &BTreeMap<&str, usize>) -> bool {
    p.primary
        && o.kind == "vm"
        && o.identity.is_some()
        && key(&o.name)
        && !o.name.starts_with("zz-")
        && !o.name.starts_with("airgap-proxy-")
        && counts.get(o.name.as_str()) == Some(&1)
}

fn counts(s: &Source) -> BTreeMap<&str, usize> {
    let mut n = BTreeMap::new();
    for o in &s.objects {
        if matches!(o.kind.as_str(), "vm" | "template") {
            *n.entry(o.name.as_str()).or_default() += 1;
        }
    }
    n
}

fn current(s: &Source, t: i64) -> bool {
    s.scanned > 0
        && s.error.is_none()
        && (0..=SOURCE_FRESH_SECONDS).contains(&t.saturating_sub(s.scanned))
}

#[derive(Debug, Default, Serialize, PartialEq)]
struct Coverage {
    workloads: usize,
    bound: usize,
    available: usize,
}

fn protection_coverage(rows: &[Value]) -> Coverage {
    let mut coverage = Coverage::default();
    for row in rows {
        let bound = row["job_type"].is_string();
        if !bound
            && !matches!(
                row["kind"].as_str(),
                Some(
                    "vm" | "container" | "server" | "volume" | "database" | "application" | "share"
                )
            )
        {
            continue;
        }
        coverage.workloads += 1;
        coverage.bound += usize::from(bound);
        coverage.available += usize::from(row["job_available"] == true);
    }
    coverage
}

fn source_view(s: &Source, profiles: &Profiles, t: i64) -> Value {
    let p = s.profile(profiles);
    let mut doc = json!(s);
    if let Some(obj) = doc.as_object_mut() {
        obj.remove("access");
        obj.remove("rule_inventory");
        obj.remove("removed");
    }
    if let Err(e) = &p {
        doc["error"] = json!(e);
    }
    let active = p.is_ok() && current(s, t);
    doc["current"] = json!(active);
    doc["valid_until"] = json!(active.then(|| s.scanned.saturating_add(SOURCE_FRESH_SECONDS)));
    doc["available"] = json!(p.is_ok());
    if let Some(warning) = connected::expiry(&s.connection) {
        doc["warning"] = json!(warning);
    }
    if s.platform == Platform::Vcenter {
        doc["rule_targets"] = json!(membership::targets(s));
    }
    if let Ok(p) = p {
        doc["report"] = json!(p.report);
        if p.report.is_some() {
            doc["status"] = crate::progress::host_status(&p.address, t);
            doc["control"] = json!(control_alias(p).is_ok());
        }
        doc["primary"] = json!(p.primary);
        let n = counts(s);
        for (i, o) in s.objects.iter().enumerate() {
            let engine = primary_vm(p, o, &n);
            let row = &mut doc["objects"][i];
            if engine {
                row["engine_vm"] = json!(o.name);
            }
            access::decorate(row, s, o, profiles, p, engine, active);
            if s.platform == Platform::Vcenter
                && s.instance.is_some()
                && let Some(target) = membership::vm_target(s, o)
            {
                row["membership_exclusion"] = json!(target);
            }
        }
    }
    // The rows above are matched by position, so the removed systems leave the list last.
    if let Some(rows) = doc["objects"].as_array_mut() {
        let mut objects = s.objects.iter();
        rows.retain_mut(|row| {
            let o = objects.next().expect("one row for each object");
            if removed::is_system(&o.kind) {
                row["remove_token"] = json!(token(s, o, "remove"));
                let name = readable_name(o);
                if name != o.name {
                    row["display_name"] = json!(name);
                }
                if let Some(text) = notice(s, o) {
                    row["notice"] = json!(text);
                }
            }
            !s.is_removed(o)
        });
        if rows.len() != s.objects.len() {
            doc["removed"] = json!(s.removed_view());
        }
    }
    doc["coverage"] = json!(protection_coverage(
        doc["objects"].as_array().map_or(&[], Vec::as_slice)
    ));
    doc
}

fn enrollment_hint(p: &Profile) -> &'static str {
    if p.check().is_err() {
        "Check the connection settings on the backup server before importing."
    } else if p.primary {
        "Supported virtual machines can use the primary vCenter backup engine."
    } else if p.report.is_some() {
        "Backup requires an enrolled workstation control channel."
    } else if p.platform == Platform::Tenant {
        "Check tenant ownership against the cloud management service before capturing the enrolled vSphere guests. Restores remain disconnected."
    } else if p.platform == Platform::Cloud {
        "Select workloads for provider snapshots. Encrypted receipts reference data held in the cloud account."
    } else if p.platform == Platform::Export {
        "Capture enrolled PostgreSQL databases, complete vendor exports or protected file trees into the encrypted repository."
    } else if p.native.is_some() {
        "Test native backup access on an eligible workload after import."
    } else if p.jobs.is_empty() {
        "Register a backup service for each workload you want to protect."
    } else {
        "Backup uses a service registered for each eligible workload. Check its access after import."
    }
}

fn document(catalog: &Catalog, profiles: &Profiles, t: i64) -> Value {
    let choices:Vec<_>=profiles.iter().filter(|(id,_)| !catalog.sources.iter().any(|s| &s.connection==*id))
        .map(|(id,p)| {
            let scope = p.native.as_ref().and_then(|n|
                n.cloud.as_ref().map(cloud::Config::scope)
                    .or_else(|| n.export.as_ref().map(export::Config::scope))
                    .or_else(|| n.tenant.as_ref().map(native::tenant::Config::scope)));
            json!({"id":id,"platform":p.platform,"address":p.address,"label":p.report.as_ref().unwrap_or(&p.address),
                "scope":scope,"protection_hint":enrollment_hint(p)})
        }).collect();
    json!({"choices":choices,"sources":catalog.sources.iter().map(|s|source_view(s,profiles,t)).collect::<Vec<_>>()})
}

pub fn view() -> Value {
    let c = load(Path::new(CATALOG));
    let p = c.as_ref().map_err(Clone::clone).and_then(connections);
    match (c, p) {
        (Ok(c), Ok(p)) => {
            let mut v = document(&c, &p, now());
            v["native_points"] = json!(native::history(&c, &p));
            v["replication"] = replicas::view(&c, &p);
            v
        }
        (Ok(c), Err(e)) => {
            let mut v = document(&c, &Profiles::new(), now());
            v["native_points"] = json!(native::history(&c, &Profiles::new()));
            v["replication"] = replicas::view(&c, &Profiles::new());
            v["error"] = json!(e);
            v
        }
        (Err(e), _) => json!({"error":e,"choices":[],"sources":[]}),
    }
}

fn validate_request(a: &Action, c: &Catalog, profiles: &Profiles) -> Res<()> {
    match a {
        Action::InventoryRegister {
            connection,
            platform,
            address,
            label,
        } => {
            if !endpoint(address)
                || !key(connection)
                || connection == "primary"
                || connection.starts_with("report-")
                || connection.starts_with("storage-")
                || matches!(
                    platform,
                    Platform::Storage | Platform::Cloud | Platform::Export | Platform::Tenant
                )
                || !bounded(label, 96)
                || label.trim() != label
            {
                return Err("Provide a valid hostname or IP, connection ID and label".into());
            }
            if c.sources.len() >= MAX_SOURCES {
                return Err("Inventory source limit reached".into());
            }
            if profiles.contains_key(connection)
                || profiles
                    .values()
                    .any(|p| p.platform == *platform && p.address.eq_ignore_ascii_case(address))
            {
                return Err("A connection already exists. Select it from the server list.".into());
            }
            if c.sources.iter().any(|s| {
                &s.connection == connection
                    || (s.platform == *platform && s.address.eq_ignore_ascii_case(address))
            }) {
                return Err("That connection or server is already in inventory".into());
            }
        }
        Action::InventoryAdd { connection, label } => {
            if !key(connection)
                || profiles.get(connection).is_none_or(|p| p.check().is_err())
                || !bounded(label, 96)
                || label.trim() != label
            {
                return Err(
                    "Select a configured connection and give the server a short name".into(),
                );
            }
            if c.sources.iter().any(|s| s.connection == *connection) {
                return Err("Server already registered".into());
            }
        }
        Action::InventoryRescan { source } => {
            c.get(source)?.profile(profiles)?;
        }
        Action::InventoryRemove { source, confirm } => {
            if c.get(source)?.label != *confirm {
                return Err("Type the exact server label to remove it from inventory".into());
            }
        }
        Action::InventoryHide {
            source,
            object,
            selection,
            job: _,
        } => removed::check(c, source, object, selection)?,
        Action::InventoryUnhide { source, object } => {
            removed::find(c, source, object)?;
        }
        Action::InventoryBackup {
            source,
            object,
            selection,
            options,
        } => {
            options.validate()?;
            let s = c.get(source)?;
            let route = access::manual(s, object, selection, profiles)?;
            if !matches!(route, access::Route::Engine)
                && options != &validate::BackupOptions::default()
            {
                return Err("This job uses its configured backup options".into());
            }
        }
        _ => return Err("Not an inventory action".into()),
    }
    Ok(())
}

/// These edit the saved list. They must keep working while a connection is broken.
fn changes_list_only(a: &Action) -> bool {
    matches!(
        a,
        Action::InventoryRemove { .. }
            | Action::InventoryHide { .. }
            | Action::InventoryUnhide { .. }
    )
}

pub fn validate(a: &Action) -> Res<()> {
    if let Action::InventoryProbe { connection } = a {
        return probe_profile(connection, &profiles()?).map(|_| ());
    }
    let c = load(Path::new(CATALOG))?;
    if changes_list_only(a) {
        return validate_request(a, &c, &Profiles::new());
    }
    validate_request(a, &c, &connections(&c)?)
}

pub fn execute(id: &str, a: &Action, log: &mut Log) -> Res<String> {
    if let Action::InventoryProbe { connection } = a {
        return probe_preview(connection, &profiles()?, collect::enroll);
    }
    let guard = lock()?;
    let mut c = load(Path::new(CATALOG))?;
    let profiles = if changes_list_only(a) {
        Profiles::new()
    } else {
        connections(&c)?
    };
    validate_request(a, &c, &profiles)?;
    let msg = match a {
        Action::InventoryRegister {
            connection,
            platform,
            address,
            label,
        } => {
            if c.sources.iter().any(|s| s.id == id) {
                return Err("Duplicate registration".into());
            }
            c.sources.push(Source {
                id: id.into(),
                connection: connection.clone(),
                platform: *platform,
                address: address.clone(),
                label: label.clone(),
                instance: None,
                scanned: 0,
                attempted: 0,
                error: None,
                objects: Vec::new(),
                access: BTreeMap::new(),
                previous_slots: vec![],
                membership: None,
                rule_inventory: None,
                storage: None,
                removed: BTreeMap::new(),
            });
            format!(
                "Saved {label}. Configure connection {connection} on the backup server to start discovery."
            )
        }
        Action::InventoryAdd { connection, label } => {
            let p = &profiles[connection];
            c.add(id, connection, label, p, || collect::enroll(p))?
        }
        Action::InventoryRemove { source, confirm } => {
            c.sources.retain(|s| s.id != *source);
            crate::jobs::without_source(source, || save(&c))?;
            return Ok(format!(
                "Removed {confirm} from inventory. Backups and schedules are unchanged."
            ));
        }
        Action::InventoryHide {
            source,
            object,
            job,
            ..
        } => {
            let name = readable_name(removed::find(&c, source, object)?.1);
            let before = c.clone();
            let said = removed::remove(&mut c, source, object, now())?;
            let gone = crate::jobs::without_system(
                (source, object),
                &name,
                job.as_deref(),
                || save(&c),
                || save(&before),
            )?;
            return Ok(said + &gone);
        }
        Action::InventoryUnhide { source, object } => removed::restore(&mut c, source, object)?,
        Action::InventoryRescan { source } | Action::InventoryBackup { source, .. } => {
            let s = c
                .sources
                .iter_mut()
                .find(|s| s.id == *source)
                .ok_or("Unknown source")?;
            let p = s.profile(&profiles)?;
            let msg = s.scan(collect::scan(p));
            save(&c)?;
            let mut msg = msg?;
            if let Some(warning) = connected::expiry(&c.get(source)?.connection) {
                msg = format!("{msg} {}", warning.text);
            }
            if let Action::InventoryBackup {
                object,
                options,
                selection,
                ..
            } = a
            {
                validate_request(a, &c, &profiles)?;
                let source = c.get(source)?;
                let name = &source
                    .objects
                    .iter()
                    .find(|o| &o.id == object)
                    .ok_or("Missing backup target")?
                    .name;
                log.line(&format!("Confirmed {name} on {}", source.label));
                let route = access::manual(source, object, selection, &profiles)?;
                if matches!(route, access::Route::Service(_)) {
                    access::verify_service_target(source, object, &profiles)?;
                }
                drop(guard);
                if route.uses_store() {
                    crate::reconnect::store()?;
                }
                return route.start(id, name, options, log);
            }
            return Ok(msg);
        }
        _ => return Err("Not an inventory action".into()),
    };
    save(&c)?;
    Ok(msg)
}

// The existing root inventory timer refreshes imports, never the web process.
// A busy collector defers to the next tick instead of blocking a backup.
pub fn refresh() -> Res<()> {
    if !Path::new(CATALOG).try_exists().map_err(|e| e.to_string())? {
        return Ok(());
    }
    let _guard = lock()?;
    let mut c = load(Path::new(CATALOG))?;
    let p = connections(&c)?;
    let start = now();
    c.sources.sort_by_key(|s| s.attempted);
    let mut dirty = false;
    for s in &mut c.sources {
        if now() - start > 180 {
            break;
        }
        if start - s.attempted < RESCAN || (s.scanned == 0 && s.profile(&p).is_err()) {
            continue;
        }
        let result = s.profile(&p).and_then(collect::scan);
        if let Err(e) = s.scan(result) {
            eprintln!("inventory {}: {e}", s.label)
        }
        dirty = true;
    }
    if dirty {
        save(&c)?
    }
    Ok(())
}

fn control_alias(p: &Profile) -> Res<String> {
    if p.report.is_none() {
        return Err("This host is not an enrolled workstation".into());
    }
    crate::site::value("console.workstation_controls")
        .ok()
        .and_then(|v| {
            v.get(&p.address)
                .and_then(Value::as_str)
                .filter(|s| key(s))
                .map(str::to_owned)
        })
        .ok_or_else(|| "No workstation control channel is configured".into())
}

pub fn workstation(source: &str, task: &crate::workstation_ops::Task) -> Res<String> {
    task.validate()?;
    let c = load(Path::new(CATALOG))?;
    let s = c.get(source)?;
    let profiles = profiles()?;
    let p = s.profile(&profiles)?;
    let alias = control_alias(p)?;
    let status = crate::progress::host_status(&p.address, now());
    workstation_report_ok(task, &status)?;
    Ok(alias)
}

fn workstation_report_ok(
    task: &crate::workstation_ops::Task,
    status: &serde_json::Value,
) -> Res<()> {
    if status["fresh"] != true || status["busy"] != false {
        return Err("Wait for a current, idle workstation report".into());
    }
    use crate::workstation_ops::Task;
    if matches!(task, Task::Rollup { .. }) && status["rollup_requests"] != true {
        return Err(
            "Upgrade this workstation's receiver and engine before requesting a roll-up".into(),
        );
    }
    if let Task::Restore { run, .. } | Task::Rollup { run, .. } = task
        && !status["points"]
            .as_array()
            .is_some_and(|points| points.iter().any(|pt| pt["run"].as_str() == Some(run)))
    {
        return Err("This workstation did not report that recovery point".into());
    }
    if let Task::Full { after, .. } = task {
        if status["full_requests"] != true {
            return Err(
                "Upgrade this workstation's receiver before requesting an independent backup"
                    .into(),
            );
        }
        if status["full_after"].as_str() != Some(after) {
            return Err("The workstation's latest committed point changed. Review it again before starting an independent backup".into());
        }
    }
    Ok(())
}

fn probe_profile<'a>(id: &str, profiles: &'a Profiles) -> Res<&'a Profile> {
    let p = profiles
        .get(id)
        .filter(|_| key(id))
        .ok_or("Unknown inventory connection")?;
    p.check()?;
    Ok(p)
}

fn probe_preview(
    id: &str,
    profiles: &Profiles,
    fetch: impl FnOnce(&Profile) -> Res<collect::Scan>,
) -> Res<String> {
    let p = probe_profile(id, profiles)?;
    let mut candidate = Source::new("", id, &p.address, p);
    candidate.scan(fetch(p))?;
    let rows = source_view(&candidate, profiles, now());
    let coverage = protection_coverage(rows["objects"].as_array().map_or(&[], Vec::as_slice));
    Ok(format!(
        "Read {} inventory objects. Backup routes cover {} of {} systems, with current job eligibility for {}. Import and test backup access before scheduling.",
        candidate.objects.len(),
        coverage.bound,
        coverage.workloads,
        coverage.available
    ))
}

pub fn probe(id: &str) -> Res<String> {
    let profiles = profiles()?;
    let p = probe_profile(id, &profiles)?;
    let scan = collect::enroll(p)?.validated()?;
    let mut counts = BTreeMap::new();
    for o in scan.objects {
        *counts.entry(o.kind).or_insert(0usize) += 1;
    }
    Ok(json!(counts).to_string())
}

#[cfg(test)]
#[test]
fn documented_site_profiles_pass_the_enrollment_checks() {
    for doc in [
        include_str!("../../../docs/EXPORTS.md"),
        include_str!("../../../docs/POSTGRESQL.md"),
        include_str!("../../../docs/KUBERNETES.md"),
        include_str!("../../../docs/TENANT-BACKUPS.md"),
    ] {
        let sample = doc
            .split_once("```json\n")
            .unwrap()
            .1
            .split_once("\n```")
            .unwrap()
            .0;
        let profile: Profile = serde_json::from_str(sample).unwrap();
        profile.check().unwrap();
    }
}

#[cfg(test)]
#[test]
fn independent_backup_requires_current_idle_capability_and_exact_committed_head() {
    use crate::workstation_ops::Task;
    let after = "20261214-013000-0123abcd";
    let task = Task::Full {
        after: after.into(),
        confirmation: after.into(),
    };
    let status =
        serde_json::json!({"fresh":true,"busy":false,"full_requests":true,"full_after":after});
    workstation_report_ok(&task, &status).unwrap();
    for (field, value) in [
        ("fresh", serde_json::json!(false)),
        ("busy", serde_json::json!(true)),
        ("full_requests", serde_json::Value::Null),
        ("full_after", serde_json::json!("20261214-023000-1234abcd")),
    ] {
        let mut changed = status.clone();
        changed[field] = value;
        assert!(workstation_report_ok(&task, &changed).is_err());
    }
    assert!(
        workstation_report_ok(
            &Task::Backup {},
            &serde_json::json!({"fresh":true,"busy":false})
        )
        .is_ok()
    );
}

#[cfg(test)]
#[test]
fn rollup_requires_current_idle_capability_and_the_confirmed_reported_point() {
    use crate::workstation_ops::Task;
    let run = "20261214-013000-0123abcd";
    let task = Task::Rollup {
        run: run.into(),
        days: 90,
        confirmation: run.into(),
    };
    let status = serde_json::json!({
        "fresh": true, "busy": false, "rollup_requests": true,
        "points": [{"run":"20261214-023000-1234abcd"}, {"run":run}],
    });
    workstation_report_ok(&task, &status).unwrap();
    for (field, value) in [
        ("fresh", serde_json::json!(false)),
        ("busy", serde_json::json!(true)),
        ("rollup_requests", serde_json::Value::Null),
        (
            "points",
            serde_json::json!([{"run":"20261214-023000-1234abcd"}]),
        ),
    ] {
        let mut changed = status.clone();
        changed[field] = value;
        assert!(workstation_report_ok(&task, &changed).is_err(), "{field}");
    }
}

#[cfg(test)]
mod tests;
