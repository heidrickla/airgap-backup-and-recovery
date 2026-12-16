use ring::{digest, signature};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;

pub(crate) type Result<T> = std::result::Result<T, String>;
const DAY: u64 = 86_400;
const FRESH: u64 = 3_600;
pub(crate) const MAX_DOCUMENT: u64 = 512 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Plan {
    pub schema: u32,
    pub id: String,
    pub issued_at: u64,
    pub expires_at: u64,
    pub forest: Forest,
    pub scope: Scope,
    pub isolation: Isolation,
    pub targets: Vec<Target>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Forest {
    pub dns_name: String,
    pub directory_guid: String,
    pub observed_at: u64,
    pub complete: bool,
    pub tombstone_days: u16,
    pub domains: BTreeMap<String, Domain>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Domain {
    pub directory_guid: String,
    pub parent: Option<String>,
    pub controllers: BTreeMap<String, Controller>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Controller {
    pub guid: String,
    pub read_only: bool,
    pub created_at: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum Scope {
    Controller { domain: String },
    Domain { domain: String },
    PartialForest { domains: BTreeSet<String> },
    Forest,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Isolation {
    pub id: String,
    pub reviewed_at: u64,
    pub network: Ipv4Addr,
    pub prefix: u8,
    pub peers: BTreeMap<String, Ipv4Addr>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Hardware {
    Physical,
    Virtual,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Target {
    pub id: String,
    pub domain: String,
    pub computer_name: String,
    pub machine_uuid: String,
    pub mac: String,
    pub ipv4: Ipv4Addr,
    pub hardware: Hardware,
    #[serde(default)]
    pub empty_disks: BTreeSet<String>,
    pub dependencies: BTreeSet<String>,
    pub method: Method,
}

impl Target {
    pub(crate) fn controller_name(&self) -> String {
        match &self.method {
            Method::Replica { .. } => {
                format!("{}.{}", self.computer_name.to_lowercase(), self.domain)
            }
            Method::Seed { point } => point.controller.clone(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum Method {
    Replica {
        source: String,
        source_guid: Option<String>,
    },
    Seed {
        point: Point,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Point {
    pub controller: String,
    pub controller_guid: String,
    pub captured_at: u64,
    pub verified_at: u64,
    pub format: PointFormat,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum PointFormat {
    BareMetal {
        version: String,
        machine: String,
        volume: String,
        files: BTreeMap<String, Blob>,
    },
    AirgapNative {
        snapshot: String,
        lineage_identity: String,
        bundle: Blob,
    },
    AirgapArchive {
        stage: String,
        snapshot: String,
        index: usize,
        bundle: Blob,
    },
    VmImage {
        reference: String,
        bundle: Blob,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Blob {
    pub bytes: u64,
    pub sha256: String,
}

pub(crate) fn authenticate<T: DeserializeOwned>(body: &[u8], sig: &str, key: &str) -> Result<T> {
    if body.len() as u64 > MAX_DOCUMENT {
        return Err("Recovery document exceeds its size limit".into());
    }
    let key = decode::<32>(key.trim())?;
    let sig = decode::<64>(sig.trim())?;
    signature::UnparsedPublicKey::new(&signature::ED25519, key)
        .verify(body, &sig)
        .map_err(|_| "Recovery document signature did not verify")?;
    serde_json::from_slice(body).map_err(|_| "Invalid signed recovery document".into())
}

impl Plan {
    pub(crate) fn validate(&self, now: u64) -> Result<()> {
        if self.schema != 1
            || !token(&self.id, 64)
            || !token(&self.isolation.id, 64)
            || self.issued_at > now
            || now >= self.expires_at
            || self.expires_at.saturating_sub(self.issued_at) > DAY
            || !fresh(now, self.forest.observed_at, DAY)
            || !fresh(now, self.isolation.reviewed_at, DAY)
            || !self.forest.complete
            || !dns(&self.forest.dns_name)
            || !guid(&self.forest.directory_guid)
            || self.forest.tombstone_days == 0
            || self.forest.tombstone_days > 3650
        {
            return Err(
                "Recovery plan, inventory or isolation review is expired or invalid".into(),
            );
        }
        self.isolation.validate()?;
        let root = self
            .forest
            .domains
            .get(&self.forest.dns_name)
            .ok_or("Forest root domain is missing")?;
        if root.parent.is_some() || root.directory_guid != self.forest.directory_guid {
            return Err("Forest root identity disagrees with its domain record".into());
        }
        if self.forest.domains.len() > 64 || self.targets.is_empty() || self.targets.len() > 128 {
            return Err("Recovery plan exceeds the supported domain or target count".into());
        }
        let mut domain_ids = BTreeSet::new();
        let mut dc_names = BTreeSet::new();
        let mut dc_ids = BTreeSet::new();
        for (name, domain) in &self.forest.domains {
            if !dns(name)
                || !guid(&domain.directory_guid)
                || !domain_ids.insert(&domain.directory_guid)
                || domain.controllers.iter().any(|(host, c)| {
                    !dns(host)
                        || !guid(&c.guid)
                        || c.created_at > now
                        || !dc_names.insert(host)
                        || !dc_ids.insert(&c.guid)
                })
            {
                return Err("Invalid forest inventory identity".into());
            }
            let mut ancestor = name;
            let mut seen = BTreeSet::new();
            while ancestor != &self.forest.dns_name {
                if !seen.insert(ancestor) {
                    return Err("Domain inventory contains a parent cycle".into());
                }
                ancestor = self
                    .forest
                    .domains
                    .get(ancestor)
                    .and_then(|d| d.parent.as_ref())
                    .ok_or("Domain parent is missing from forest inventory")?;
            }
        }
        let domains = self.selected_domains()?;
        let mut selected = BTreeSet::new();
        let mut replicas = BTreeSet::new();
        let mut earlier = BTreeSet::new();
        let mut seeds = BTreeSet::new();
        let mut machines = BTreeSet::new();
        let mut adapters = BTreeSet::new();
        let mut addresses = BTreeSet::new();
        let mut controllers = BTreeSet::new();
        for target in &self.targets {
            if !domains.contains(&target.domain)
                || !token(&target.id, 64)
                || !computer(&target.computer_name)
                || !guid(&target.machine_uuid)
                || !hex(&target.mac, 12)
                || !self.isolation.contains(target.ipv4)
                || !machines.insert(&target.machine_uuid)
                || !adapters.insert(&target.mac)
                || !addresses.insert(target.ipv4)
                || !controllers.insert(target.controller_name())
                || !target.dependencies.iter().all(|id| earlier.contains(id))
                || !earlier.insert(target.id.clone())
            {
                return Err("Recovery target is repeated, outside the selection, or out of dependency order".into());
            }
            selected.insert(target.domain.clone());
            let domain = &self.forest.domains[&target.domain];
            match &target.method {
                Method::Replica {
                    source,
                    source_guid,
                } => {
                    replicas.insert(target.domain.clone());
                    if source == &target.controller_name()
                        || !dns(source)
                        || !self.isolation.peers.contains_key(source)
                        || self.isolation.peers.get(source) == Some(&target.ipv4)
                        || dc_names.contains(&target.controller_name())
                    {
                        return Err(
                            "Replica source or new controller name is outside the signed selection"
                                .into(),
                        );
                    }
                    if let Some(guid) = source_guid {
                        if !domain
                            .controllers
                            .get(source)
                            .is_some_and(|dc| dc.guid == *guid && !dc.read_only)
                        {
                            return Err(
                                "Replica source is not the selected writable controller".into()
                            );
                        }
                    } else if !self.targets.iter().any(|prior| {
                        target.dependencies.contains(&prior.id)
                            && prior.domain == target.domain
                            && prior.controller_name() == *source
                            && self.isolation.peers.get(source) == Some(&prior.ipv4)
                            && matches!(prior.method, Method::Seed { .. })
                    }) {
                        return Err(
                            "Replica source has no selected recovered seed dependency".into()
                        );
                    }
                }
                Method::Seed { point } => {
                    if matches!(self.scope, Scope::Controller { .. })
                        || !seeds.insert(target.domain.clone())
                    {
                        return Err("This scope permits no first-DC restore or already has a seed for the domain".into());
                    }
                    let dc = domain
                        .controllers
                        .get(&point.controller)
                        .ok_or("Backup point controller is absent from inventory")?;
                    if dc.guid != point.controller_guid
                        || dc.read_only
                        || point.captured_at < dc.created_at
                        || !fresh(
                            now,
                            point.captured_at,
                            u64::from(self.forest.tombstone_days) * DAY,
                        )
                        || !fresh(now, point.verified_at, DAY)
                        || point.verified_at < point.captured_at
                    {
                        return Err(
                            "Backup point is stale or belongs to a different controller generation"
                                .into(),
                        );
                    }
                    point.format.validate()?;
                    if matches!(point.format, PointFormat::BareMetal { .. })
                        && (target.empty_disks.is_empty()
                            || target.empty_disks.len() > 32
                            || target.empty_disks.iter().any(|id| !token(id, 128)))
                    {
                        return Err(
                            "Bare-metal recovery requires the identities of its empty target disks"
                                .into(),
                        );
                    }
                    if let Some(parent) = &domain.parent
                        && domains.contains(parent)
                        && !self.targets.iter().any(|prior| {
                            prior.domain == *parent
                                && target.dependencies.contains(&prior.id)
                                && matches!(prior.method, Method::Seed { .. })
                        })
                    {
                        return Err(
                            "A recovered parent domain must precede its child domain seed".into(),
                        );
                    }
                }
            }
        }
        if selected != domains
            || replicas != domains
            || matches!(self.scope, Scope::Controller { .. }) && self.targets.len() != 1
            || matches!(self.scope, Scope::Forest) && seeds != domains
        {
            return Err("Recovery plan does not cover the exact selected scope".into());
        }
        Ok(())
    }

    pub(crate) fn selected_domains(&self) -> Result<BTreeSet<String>> {
        let selected = match &self.scope {
            Scope::Controller { domain } | Scope::Domain { domain } => {
                BTreeSet::from([domain.clone()])
            }
            Scope::PartialForest { domains }
                if domains.len() > 1 && domains.len() < self.forest.domains.len() =>
            {
                domains.clone()
            }
            Scope::PartialForest { .. } => {
                return Err(
                    "Partial forest selection must identify a proper set of multiple domains"
                        .into(),
                );
            }
            Scope::Forest => self.forest.domains.keys().cloned().collect(),
        };
        if selected.is_empty()
            || selected
                .iter()
                .any(|name| !self.forest.domains.contains_key(name))
        {
            return Err("Recovery scope contains an unknown domain".into());
        }
        Ok(selected)
    }

    pub(crate) fn target(&self, id: &str) -> Result<&Target> {
        self.targets
            .iter()
            .find(|t| t.id == id)
            .ok_or_else(|| "Recovery target was not selected by the signed plan".into())
    }
}

impl Isolation {
    fn validate(&self) -> Result<()> {
        if !(16..=30).contains(&self.prefix)
            || !self.network.is_private()
            || u32::from(self.network) & !self.mask() != 0
            || self.peers.len() > 128
            || self
                .peers
                .iter()
                .any(|(name, addr)| !dns(name) || !self.contains(*addr))
        {
            return Err(
                "Isolation review must identify a private subnet and its expected peers".into(),
            );
        }
        Ok(())
    }

    fn mask(&self) -> u32 {
        u32::MAX << (32 - self.prefix)
    }

    pub(crate) fn contains(&self, addr: Ipv4Addr) -> bool {
        let bits = u32::from(addr);
        let host = bits & !self.mask();
        addr.is_private()
            && bits & self.mask() == u32::from(self.network)
            && host != 0
            && host != !self.mask()
    }
}

impl PointFormat {
    fn validate(&self) -> Result<()> {
        match self {
            Self::BareMetal {
                version,
                machine,
                volume,
                files,
            } => {
                if !computer(machine)
                    || volume.len() != 2
                    || !volume.as_bytes()[0].is_ascii_uppercase()
                    || !volume.ends_with(':')
                    || files.is_empty()
                    || files.len() > 2048
                    || !backup_version(version)
                    || files
                        .iter()
                        .any(|(name, blob)| !relative(name) || !blob.valid())
                    || !files
                        .keys()
                        .all(|name| name.starts_with("WindowsImageBackup/"))
                {
                    return Err("Bare-metal point must identify its Windows Server Backup catalog and protected files".into());
                }
            }
            Self::AirgapNative {
                snapshot,
                lineage_identity,
                bundle,
            } if token(snapshot, 160)
                && !lineage_identity.is_empty()
                && lineage_identity.len() <= 512
                && !lineage_identity.chars().any(char::is_control)
                && bundle.valid() => {}
            Self::AirgapArchive {
                stage,
                snapshot,
                bundle,
                ..
            } if token(stage, 64) && token(snapshot, 160) && bundle.valid() => (),
            Self::VmImage { reference, bundle } if token(reference, 160) && bundle.valid() => (),
            _ => {
                return Err(
                    "Airgap point is missing an exact identifier or verified artifact digest"
                        .into(),
                );
            }
        }
        Ok(())
    }
}

impl Blob {
    fn valid(&self) -> bool {
        self.bytes > 0 && hex(&self.sha256, 64)
    }
}

pub(crate) fn fresh(now: u64, observed: u64, maximum_age: u64) -> bool {
    observed > 0 && observed <= now && now - observed < maximum_age
}

pub(crate) fn fresh_observation(now: u64, observed: u64) -> bool {
    fresh(now, observed, FRESH)
}

pub(crate) fn token(value: &str, maximum: usize) -> bool {
    !value.is_empty()
        && value.len() <= maximum
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

fn computer(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 15
        && value.as_bytes()[0].is_ascii_alphabetic()
        && value.as_bytes()[value.len() - 1].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn dns(value: &str) -> bool {
    value.contains('.')
        && value.len() <= 253
        && value.split('.').all(|label| {
            let b = label.as_bytes();
            !b.is_empty()
                && b.len() <= 63
                && b[0].is_ascii_alphanumeric()
                && b[b.len() - 1].is_ascii_alphanumeric()
                && b.iter()
                    .all(|v| v.is_ascii_lowercase() || v.is_ascii_digit() || *v == b'-')
        })
}

pub(crate) fn guid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit() && !b.is_ascii_uppercase()
            }
        })
        && value.bytes().any(|b| b != b'0' && b != b'-')
}

fn hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn decode<const N: usize>(value: &str) -> Result<[u8; N]> {
    if !hex(value, N * 2) {
        return Err("Invalid recovery signature or public key encoding".into());
    }
    let mut bytes = [0; N];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = u8::from_str_radix(&value[i * 2..i * 2 + 2], 16)
            .map_err(|_| "Invalid recovery signature encoding")?;
    }
    Ok(bytes)
}

pub(crate) fn sha256(bytes: &[u8]) -> String {
    hex_digest(digest::digest(&digest::SHA256, bytes))
}

pub(crate) fn hex_digest(bytes: digest::Digest) -> String {
    bytes.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn relative(value: &str) -> bool {
    value.len() <= 512
        && value.split('/').all(|segment| {
            !segment.is_empty()
                && segment.len() <= 128
                && !segment.starts_with([' ', '.'])
                && !segment.ends_with([' ', '.'])
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_. {}".contains(&b))
                && !matches!(
                    segment
                        .split('.')
                        .next()
                        .unwrap_or_default()
                        .to_ascii_uppercase()
                        .as_str(),
                    "CON"
                        | "PRN"
                        | "AUX"
                        | "NUL"
                        | "COM1"
                        | "COM2"
                        | "COM3"
                        | "COM4"
                        | "COM5"
                        | "COM6"
                        | "COM7"
                        | "COM8"
                        | "COM9"
                        | "LPT1"
                        | "LPT2"
                        | "LPT3"
                        | "LPT4"
                        | "LPT5"
                        | "LPT6"
                        | "LPT7"
                        | "LPT8"
                        | "LPT9"
                )
        })
}

fn backup_version(value: &str) -> bool {
    value.len() == 16
        && value.bytes().enumerate().all(|(i, b)| match i {
            2 | 5 => b == b'/',
            10 => b == b'-',
            13 => b == b':',
            _ => b.is_ascii_digit(),
        })
}
