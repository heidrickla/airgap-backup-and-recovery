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
/// The site file's connections and those enrolled in the Console. The site file wins on a clash.
pub fn connections(config: &Value) -> Result<BTreeMap<String, Connection>, String> {
    merged(config, crate::enrolled::Enrolled::load()?)
}

fn merged(
    config: &Value,
    enrolled: crate::enrolled::Enrolled,
) -> Result<BTreeMap<String, Connection>, String> {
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
    for (id, cloud) in enrolled.clouds {
        map.entry(id).or_insert(cloud.binding);
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::enrolled::{Cloud, Enrolled};

    #[test]
    fn the_site_file_wins_over_an_enrolled_destination() {
        let b2 = |credential: &str| Connection::B2 {
            credential: credential.into(),
        };
        let mut enrolled = Enrolled::default();
        let before = merged(&json!({}), enrolled.clone()).unwrap();
        assert_eq!(before, BTreeMap::from([("b2".into(), b2("B2_AIRGAP"))]));
        for id in ["dst-00000001", "dst-00000002"] {
            enrolled.clouds.insert(
                id.into(),
                Cloud {
                    name: id.into(),
                    binding: b2("ENROLLED"),
                },
            );
        }
        let site =
            json!({"cloud_connections": {"dst-00000001": {"provider":"b2","credential":"SITE"}}});
        let after = merged(&site, enrolled).unwrap();
        assert_eq!(after["dst-00000001"], b2("SITE"));
        assert_eq!(after["dst-00000002"], b2("ENROLLED"));
        assert_eq!(after.len(), 3);
    }
}
