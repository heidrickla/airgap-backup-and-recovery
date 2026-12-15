//! Site bindings shared by the OCI restore command and console request validator.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};

pub(crate) const KEY: &str = "engine.oci_restore";
pub(crate) const MAX_IMAGE: u64 = 400_000_000_000;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Site {
    pub version: u32,
    pub targets: BTreeMap<String, Target>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Target {
    pub label: String,
    pub auth_home: String,
    pub profile: String,
    pub tenancy: String,
    pub compartment: String,
    pub region: String,
    pub availability_domain: String,
    pub namespace: String,
    pub bucket: String,
    pub vcn: String,
    pub subnet: String,
    pub shape: String,
    pub ocpus: u16,
    pub memory_gib: u16,
    pub max_image_bytes: u64,
    pub name_prefix: String,
    pub approved_vms: Vec<String>,
    #[serde(default)]
    pub remove_staging_object: bool,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Choice {
    pub id: String,
    pub label: String,
    pub region: String,
    pub revision: String,
    pub name_prefix: String,
    pub approved_vms: Vec<String>,
}

impl Site {
    pub fn from_value(value: serde_json::Value) -> Result<Self, String> {
        let site: Self = serde_json::from_value(value)
            .map_err(|_| "Invalid versioned OCI restore site configuration")?;
        if site.version != 1 || site.targets.len() > 32 {
            return Err("Unsupported OCI restore configuration version or size".into());
        }
        for (id, target) in &site.targets {
            if !token(id, 48, b"_-") || !target.valid() {
                return Err("Invalid OCI restore target configuration".into());
            }
        }
        Ok(site)
    }

    pub fn choices(&self) -> Vec<Choice> {
        self.targets
            .iter()
            .map(|(id, t)| Choice {
                id: id.clone(),
                label: t.label.clone(),
                region: t.region.clone(),
                revision: t.revision(),
                name_prefix: t.name_prefix.clone(),
                approved_vms: t.approved_vms.clone(),
            })
            .collect()
    }

    pub fn select(
        &self,
        key: &str,
        vm: &str,
        name: &str,
        revision: &str,
        confirmation: &str,
    ) -> Result<&Target, String> {
        let target = self
            .targets
            .get(key)
            .ok_or("OCI restore target is not enabled")?;
        if target.revision() != revision {
            return Err("The OCI restore target changed. Review the current configuration.".into());
        }
        if !target.approved_vms.iter().any(|allowed| allowed == vm) {
            return Err("This VM is not approved for transfer to the OCI target".into());
        }
        if !name_ok(name, 63)
            || !name
                .strip_prefix(&target.name_prefix)
                .is_some_and(|suffix| suffix.starts_with('-'))
            || name.eq_ignore_ascii_case(vm)
        {
            return Err(
                "Choose a distinct OCI instance name with the configured recovery prefix".into(),
            );
        }
        if confirmation != format!("RESTORE {name} TO {key}") {
            return Err("Type the OCI restore confirmation for this destination".into());
        }
        Ok(target)
    }
}

impl Target {
    pub fn revision(&self) -> String {
        let bytes = serde_json::to_vec(self).expect("typed OCI configuration is serializable");
        digest(&bytes)
    }

    fn valid(&self) -> bool {
        const FLEX: &[&str] = &[
            "VM.Standard.E3.Flex",
            "VM.Standard.E4.Flex",
            "VM.Standard.E5.Flex",
            "VM.Standard.E6.Flex",
        ];
        !self.label.is_empty()
            && self.label.len() <= 96
            && self.label.trim() == self.label
            && !self.label.chars().any(char::is_control)
            && valid_home(&self.auth_home)
            && token(&self.profile, 64, b"_.-")
            && ocid(&self.tenancy, "tenancy")
            && ocid(&self.compartment, "compartment")
            && name_ok(&self.region, 36)
            && self.region.matches('-').count() >= 2
            && token(&self.availability_domain, 64, b":-")
            && token(&self.namespace, 64, b"_-")
            && token(&self.bucket, 128, b"_.-")
            && ocid(&self.vcn, "vcn")
            && ocid(&self.subnet, "subnet")
            && FLEX.contains(&self.shape.as_str())
            && (1..=32).contains(&self.ocpus)
            && (1..=256).contains(&self.memory_gib)
            && self.memory_gib >= self.ocpus
            && self.memory_gib <= self.ocpus.saturating_mul(64)
            && (1_000_000_000..=MAX_IMAGE).contains(&self.max_image_bytes)
            && name_ok(&self.name_prefix, 32)
            && !self.approved_vms.is_empty()
            && self.approved_vms.len() <= 256
            && self.approved_vms.iter().all(|vm| token(vm, 64, b"_.-"))
            && self.approved_vms.iter().collect::<BTreeSet<_>>().len() == self.approved_vms.len()
    }
}

pub(crate) fn digest(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|n| format!("{n:02x}"))
        .collect()
}

pub(crate) fn ocid(id: &str, kind: &str) -> bool {
    let Some(rest) = id.strip_prefix("ocid1.") else {
        return false;
    };
    let Some((actual, rest)) = rest.split_once('.') else {
        return false;
    };
    let Some(rest) = rest.strip_prefix("oc1.") else {
        return false;
    };
    let Some((region, unique)) = rest.split_once('.') else {
        return false;
    };
    actual == kind
        && id.len() <= 256
        && (region.is_empty() || token(region, 36, b"-"))
        && (16..=128).contains(&unique.len())
        && unique
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

fn token(value: &str, max: usize, extra: &[u8]) -> bool {
    value.len() <= max
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
}

fn name_ok(value: &str, max: usize) -> bool {
    token(value, max, b"-")
        && value
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value.bytes().all(|b| !b.is_ascii_uppercase())
}

fn valid_home(path: &str) -> bool {
    path.len() <= 256
        && path != "/"
        && Path::new(path).is_absolute()
        && Path::new(path)
            .components()
            .all(|component| match component {
                Component::RootDir => true,
                Component::Normal(s) => s.to_str().is_some_and(|s| token(s, 128, b"_.-")),
                _ => false,
            })
}
