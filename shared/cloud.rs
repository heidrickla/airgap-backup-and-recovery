//! Public names of server-managed connections only. Never store SAS strings,
//! application keys or arbitrary endpoint URLs in this registry.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, io::ErrorKind};

pub const DIR: &str = "/var/lib/airgap-console";
pub const CONFIG: &str = "/var/lib/airgap-console/destinations.json";
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "provider", rename_all = "lowercase", deny_unknown_fields)]
pub enum Connection {
    B2 {
        credential: String,
    },
    Azure {
        credential: String,
        account: String,
        container: String,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub connection: String,
    pub name: String,
    pub prefix: String,
    pub binding: Connection,
}
impl Profile {
    pub fn is_b2(&self) -> bool {
        matches!(self.binding, Connection::B2 { .. })
    }
}
#[derive(Default, Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registry {
    pub primary: Option<String>,
    pub profiles: BTreeMap<String, Profile>,
    pub revision: String,
}
impl Registry {
    pub fn load() -> Result<Self, String> {
        let raw = match fs::read(CONFIG) {
            Ok(v) => v,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("Cannot read storage selection: {e}")),
        };
        let r: Self =
            serde_json::from_slice(&raw).map_err(|_| "Invalid cloud destination registry")?;
        if let Some(id) = &r.primary
            && !r.profiles.get(id).is_some_and(Profile::is_b2)
        {
            return Err(
                "No matching B2 primary profile. Repair the storage selection before backing up."
                    .into(),
            );
        }
        Ok(r)
    }
}
pub fn connections(config: &Value) -> Result<BTreeMap<String, Connection>, String> {
    let mut map: BTreeMap<String, Connection> = serde_json::from_value(
        config
            .get("cloud_connections")
            .cloned()
            .unwrap_or_else(|| json!({})),
    )
    .map_err(|_| "Invalid console.cloud_connections setting")?;
    map.entry("b2".into()).or_insert_with(|| Connection::B2 {
        credential: "B2_AIRGAP".into(),
    });
    Ok(map)
}
