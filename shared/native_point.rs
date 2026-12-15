use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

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
            "vcenter" | "esxi" | "hyperv" | "proxmox" | "docker" | "cloud" | "export" | "tenant"
        ) || !field(&self.source, 64)
            || (matches!(self.platform.as_str(), "cloud" | "export" | "tenant")
                && self.instance.is_none())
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinated_storage: Option<CoordinatedStorage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
}

/// Time of the source point. A later receipt or import must not refresh an SLA.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    pub kind: String,
    pub captured: i64,
    pub format: String,
}

impl Workload {
    pub fn valid_capture(&self) -> bool {
        match (&self.origin, self.lineage.platform.as_str()) {
            (Some(o), "cloud" | "export")
                if o.captured > 0
                    && matches!(
                        o.kind.as_str(),
                        "vm" | "volume"
                            | "database"
                            | "application"
                            | "server"
                            | "share"
                            | "container"
                    )
                    && !o.format.is_empty()
                    && o.format.len() <= 96
                    && !o.format.chars().any(char::is_control) => {}
            (None, "cloud" | "export") | (Some(_), _) => return false,
            _ => {}
        }
        self.coordinated_storage.as_ref().is_none_or(|capture| {
            self.lineage.platform == "proxmox"
                && self.lineage.object.starts_with("qemu:")
                && matches!(
                    self.consistency,
                    Some(Consistency::PoweredOff | Consistency::Quiesced)
                )
                && capture.valid()
        })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CoordinatedStorage {
    pub disks: usize,
    pub drivers: BTreeSet<StorageDriver>,
}

impl CoordinatedStorage {
    pub fn valid(&self) -> bool {
        (1..=128).contains(&self.disks)
            && !self.drivers.is_empty()
            && self.drivers.len() <= self.disks
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
pub enum StorageDriver {
    CephRbd,
    LvmThin,
    Zfs,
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
