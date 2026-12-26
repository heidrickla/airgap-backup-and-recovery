//! Systems and destinations a person connected in the Console, `connections.json`, read by the
//! Console and the engine. Only the Console's root action writes it (`connect::registry`). It
//! holds no secret: a login is in `credentials.d`, under the id used here.
use crate::{cloud::Connection, credentials};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::OpenOptions,
    io::{ErrorKind, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

pub const FILE: &str = "/var/lib/airgap-console/connections.json";
const MAX_FILE: u64 = 1024 * 1024;

/// Keyed by id. People see `name`; an id never appears in the novice flow.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Enrolled {
    /// Empty until the first change, then 32 random hex digits, new at every change.
    pub revision: String,
    pub sources: BTreeMap<String, System>,
    pub clouds: BTreeMap<String, Cloud>,
    pub mounts: BTreeMap<String, Mount>,
    /// Destinations that somebody is removing. Nothing new may start to use them.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub removing: BTreeSet<String>,
}

/// Locked by everything that uses a destination, for as long as it does, and by its removal.
/// Look at `in_use` only after that.
pub fn hold_path(id: &str) -> PathBuf {
    Path::new("/run/airgap-engine").join(format!("{id}.lock"))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct System {
    pub name: String,
    /// The host key or certificate the person accepted. A change stops the connection.
    pub fingerprint: String,
    /// One entry in the form of the site file's `console.inventory_connections`.
    pub profile: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cloud {
    pub name: String,
    /// Its `credential` is `credentials::family` of the id.
    pub binding: Connection,
}

/// A disk or share that Airgap mounts for backups.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mount {
    pub name: String,
    /// Where it is mounted on this server.
    pub path: PathBuf,
    pub from: MountSource,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum MountSource {
    Disk { filesystem: String, uuid: String },
    Smb { address: String, share: String },
    Nfs { address: String, export: String },
}

impl Enrolled {
    pub fn load() -> Result<Self, String> {
        Self::load_from(Path::new(FILE), 0)
    }

    /// None of it is trusted unless `owner` alone can have written it.
    pub fn load_from(path: &Path, owner: u32) -> Result<Self, String> {
        let shown = path.display();
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("Cannot open {shown}: {e}")),
        };
        let m = file
            .metadata()
            .map_err(|e| format!("Cannot inspect {shown}: {e}"))?;
        if !m.is_file() || m.uid() != owner || m.mode() & 0o022 != 0 || m.len() > MAX_FILE {
            return Err(format!(
                "Check {shown}. It must be a regular file that only root can change."
            ));
        }
        let mut bytes = Vec::new();
        file.take(MAX_FILE)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("Cannot read {shown}: {e}"))?;
        let enrolled: Self = serde_json::from_slice(&bytes).map_err(|_| {
            format!("Cannot understand {shown}. Restore it from a backup of this server.")
        })?;
        enrolled.check()?;
        Ok(enrolled)
    }

    /// Refuses a destination that is being removed.
    pub fn in_use(&self, id: &str) -> Result<(), String> {
        if !self.removing.contains(id) {
            return Ok(());
        }
        let name = (self.mounts.get(id).map(|m| &m.name))
            .or_else(|| self.clouds.get(id).map(|c| &c.name))
            .map_or("This destination", String::as_str);
        Err(format!(
            "{name} is being removed, so nothing new goes there. If its removal stopped, remove it again."
        ))
    }

    pub fn check(&self) -> Result<(), String> {
        let ids = |kind: &str, ids: Vec<&String>| {
            ids.into_iter()
                .all(|id| id.starts_with(kind) && credentials::id_ok(id))
        };
        if !ids("sys-", self.sources.keys().collect())
            || !ids("dst-", self.clouds.keys().collect())
            || !ids("dst-", self.mounts.keys().collect())
            || self.mounts.keys().any(|id| self.clouds.contains_key(id))
        {
            return Err("The saved connections contain an invalid identifier.".into());
        }
        if self.mounts.values().any(|m| !m.path.is_absolute()) {
            return Err("The saved connections contain an invalid folder.".into());
        }
        Ok(())
    }
}
