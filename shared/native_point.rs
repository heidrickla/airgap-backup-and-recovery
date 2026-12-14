use serde::{Deserialize, Serialize};

pub const BUNDLE: &str = "workload.bundle";

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Lineage {
    pub platform: String,
    pub source: String,
    pub instance: Option<String>,
    pub object: String,
    pub identity: String,
}

impl Lineage {
    pub fn slot(&self) -> Result<String, String> {
        fn field(value: &str, max: usize) -> bool {
            !value.trim().is_empty() && value.len() <= max && !value.chars().any(char::is_control)
        }
        if !matches!(
            self.platform.as_str(),
            "vcenter" | "esxi" | "hyperv" | "proxmox" | "docker"
        ) || !field(&self.source, 64)
            || !field(&self.object, 160)
            || !field(&self.identity, 512)
            || self.instance.as_ref().is_some_and(|v| !field(v, 512))
        {
            return Err("Invalid native workload lineage".into());
        }
        let bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        Ok(format!(
            "native-{}",
            &crate::repository::checksum(&bytes)[..40]
        ))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Workload {
    pub lineage: Lineage,
    pub name: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consistency: Option<Consistency>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Consistency {
    PoweredOff,
    Quiesced,
    CrashConsistent,
    ProviderSnapshot,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Point {
    pub snapshot: String,
    pub time: String,
    pub bytes: u64,
    pub workload: Workload,
}
