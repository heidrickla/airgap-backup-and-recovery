use super::{PENDING_NAME, Res};
use ring::{digest, signature};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io::{Read, Write};

pub(super) const PACKAGE: &str = "airgap-backup-and-recovery";
pub(super) const MAX_POLICY: u64 = 16 * 1024;
const MAX_ARTIFACT: u64 = 256 * 1024 * 1024;
const MAX_LIFETIME: u64 = 31 * 24 * 60 * 60;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Role {
    Server,
    Worker,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Slot {
    Package,
    RollbackPackage,
    PackageSignature,
    RollbackPackageSignature,
    EngineAdapters,
    Console,
}

impl Slot {
    pub(super) fn binary(self) -> Option<&'static str> {
        match self {
            Self::EngineAdapters => Some("engine-adapters"),
            Self::Console => Some("airgap-console"),
            Self::Package
            | Self::RollbackPackage
            | Self::PackageSignature
            | Self::RollbackPackageSignature => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Platform {
    Debian,
    Arch,
    Linux,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    pub(super) role: Role,
    pub(super) target: String,
    pub(super) public_key: String,
    #[serde(default)]
    pub(super) os_updates: bool,
    #[serde(default)]
    pub(super) worker_url: Option<String>,
    #[serde(default)]
    pub(super) worker_slots: BTreeSet<Slot>,
    #[serde(default)]
    pub(super) extra_jobs: BTreeSet<String>,
}

impl Config {
    pub(super) fn validate(&self) -> Res<()> {
        component(&self.target, 64, "target")?;
        decode_hex::<32>(&self.public_key)?;
        let valid = match self.role {
            Role::Server => self.worker_url.is_none() && self.worker_slots.is_empty(),
            Role::Worker => {
                !self.os_updates
                    && !self.worker_slots.is_empty()
                    && self.worker_slots.iter().all(|s| s.binary().is_some())
            }
        };
        if !valid {
            return Err("Update settings do not match the enrolled role".into());
        }
        if let Some(url) = &self.worker_url {
            let parsed: ureq::http::Uri = url.parse().map_err(|_| "Invalid worker update URL")?;
            if parsed.scheme_str() != Some("https")
                || parsed.authority().is_none_or(|a| a.as_str().contains('@'))
                || parsed.query().is_some()
                || url.contains('#')
                || url.len() > 1024
            {
                return Err(
                    "Worker update URL must be an HTTPS base URL without credentials or a query"
                        .into(),
                );
            }
        }
        if self.extra_jobs.len() > 32 {
            return Err("Too many extra update jobs".into());
        }
        for unit in &self.extra_jobs {
            let base = unit
                .strip_suffix(".service")
                .ok_or("Extra update job must name a service")?;
            component(base, 96, "extra update job")?;
            if matches!(
                unit.as_str(),
                "airgap-updates.service" | "airgap-console.service"
            ) {
                return Err("Updater and console services cannot be extra jobs".into());
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Artifact {
    pub(super) slot: Slot,
    pub(super) name: String,
    pub(super) version: String,
    pub(super) bytes: u64,
    pub(super) sha256: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Release {
    pub(super) schema: u32,
    pub(super) target: String,
    pub(super) role: Role,
    pub(super) platform: Platform,
    pub(super) arch: String,
    pub(super) sequence: u64,
    pub(super) issued_at: u64,
    pub(super) expires_at: u64,
    pub(super) artifacts: Vec<Artifact>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Attempt {
    pub(super) sequence: u64,
    pub(super) sha256: String,
}

pub(super) fn authenticate(
    config: &Config,
    platform: Platform,
    arch: &str,
    now: u64,
    manifest: &[u8],
    sig: &str,
) -> Res<(Release, Attempt)> {
    if manifest.len() as u64 > MAX_POLICY {
        return Err("Update manifest is too large".into());
    }
    let key = decode_hex::<32>(&config.public_key)?;
    let signature = decode_hex::<64>(sig.trim())?;
    signature::UnparsedPublicKey::new(&signature::ED25519, key)
        .verify(manifest, &signature)
        .map_err(|_| "Update manifest signature did not verify")?;
    let release: Release =
        serde_json::from_slice(manifest).map_err(|_| "Invalid signed update manifest")?;
    if release.schema != 1
        || release.target != config.target
        || release.role != config.role
        || release.platform != platform
        || release.arch != arch
        || release.sequence == 0
    {
        return Err("Update manifest does not match this enrollment or platform".into());
    }
    if release.issued_at > now
        || now >= release.expires_at
        || release.expires_at.saturating_sub(release.issued_at) > MAX_LIFETIME
    {
        return Err("Update manifest is outside its validity period".into());
    }

    let mut slots = BTreeSet::new();
    let mut names = BTreeSet::new();
    for a in &release.artifacts {
        component(&a.name, 128, "artifact name")?;
        if matches!(
            a.name.as_str(),
            "manifest.json" | "manifest.sig" | PENDING_NAME
        ) || !names.insert(&a.name)
        {
            return Err("Duplicate or reserved update artifact name".into());
        }
        if a.version.len() > 96
            || a.version.is_empty()
            || !a.version.bytes().next().is_some_and(|v| v.is_ascii_digit())
            || !a
                .version
                .bytes()
                .all(|v| v.is_ascii_alphanumeric() || b".+:~-_".contains(&v))
        {
            return Err("Invalid signed update version".into());
        }
        if !(1..=MAX_ARTIFACT).contains(&a.bytes) || !slots.insert(a.slot) {
            return Err("Invalid length or duplicate update artifact slot".into());
        }
        decode_hex::<32>(&a.sha256)?;
        match a.slot {
            Slot::Package | Slot::RollbackPackage
                if platform == Platform::Debian && a.name.ends_with(".deb") => {}
            Slot::Package | Slot::RollbackPackage
                if platform == Platform::Arch && a.name.ends_with(".pkg.tar.zst") => {}
            Slot::PackageSignature | Slot::RollbackPackageSignature
                if platform == Platform::Arch
                    && a.name.ends_with(".pkg.tar.zst.sig")
                    && a.bytes <= 16 * 1024 => {}
            s if s.binary().is_some() && config.worker_slots.contains(&s) => (),
            _ => {
                return Err(
                    "Update artifact is outside the enrolled slots or package format".into(),
                );
            }
        }
    }
    let signature_slots = [
        (Slot::PackageSignature, Slot::Package),
        (Slot::RollbackPackageSignature, Slot::RollbackPackage),
    ];
    for (sig_slot, pkg_slot) in signature_slots {
        if let Some(sig) = release.artifacts.iter().find(|a| a.slot == sig_slot) {
            let pkg = release
                .artifacts
                .iter()
                .find(|a| a.slot == pkg_slot)
                .ok_or("Native signature has no enrolled package")?;
            if sig.name != format!("{}.sig", pkg.name) || sig.version != pkg.version {
                return Err("Native package signature does not match its enrolled package".into());
            }
            slots.remove(&sig_slot);
        }
    }
    let expected = match config.role {
        Role::Server => BTreeSet::from([Slot::Package, Slot::RollbackPackage]),
        Role::Worker => config.worker_slots.clone(),
    };
    if slots != expected {
        return Err("Signed release must cover exactly the enrolled artifact slots".into());
    }
    let attempt = Attempt {
        sequence: release.sequence,
        sha256: sha256(manifest),
    };
    Ok((release, attempt))
}

pub(super) fn fresh(attempt: &Attempt, previous: Option<&Attempt>) -> Res<bool> {
    match previous {
        Some(old) if attempt == old => Ok(false),
        Some(old) if attempt.sequence <= old.sequence => {
            Err("Signed update sequence was already superseded or reused".into())
        }
        _ => Ok(true),
    }
}

pub(super) fn copy_verified(
    mut read: impl Read,
    mut write: impl Write,
    artifact: &Artifact,
) -> Res<()> {
    let mut hash = digest::Context::new(&digest::SHA256);
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let n = read
            .read(&mut buffer)
            .map_err(|e| format!("Cannot read release artifact: {e}"))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > artifact.bytes {
            return Err("Update artifact exceeds its signed length".into());
        }
        hash.update(&buffer[..n]);
        write
            .write_all(&buffer[..n])
            .map_err(|e| format!("Cannot stage release artifact: {e}"))?;
    }
    let expected = decode_hex::<32>(&artifact.sha256)?;
    if total != artifact.bytes || hash.finish().as_ref() != expected {
        return Err("Update artifact failed its signed length or SHA-256 check".into());
    }
    Ok(())
}

fn component(value: &str, max: usize, name: &str) -> Res<()> {
    if value.is_empty()
        || value.len() > max
        || !value
            .bytes()
            .next()
            .is_some_and(|v| v.is_ascii_alphanumeric())
        || !value
            .bytes()
            .all(|v| v.is_ascii_alphanumeric() || b".-_".contains(&v))
    {
        Err(format!("Invalid update {name}"))
    } else {
        Ok(())
    }
}

fn decode_hex<const N: usize>(value: &str) -> Res<[u8; N]> {
    let mut output = [0; N];
    if value.len() != 2 * N || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid update key, signature or digest encoding".into());
    }
    for (i, octet) in output.iter_mut().enumerate() {
        *octet =
            u8::from_str_radix(&value[i * 2..i * 2 + 2], 16).map_err(|_| "Invalid update hex")?;
    }
    Ok(output)
}

pub(super) fn sha256(data: &[u8]) -> String {
    digest::digest(&digest::SHA256, data)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
