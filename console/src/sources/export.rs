//! A vendor export is a data-bearing recovery point. Keep the account, workload,
//! export format and original capture time bound to the encrypted bundle.
//! The importing operator is trusted to produce a complete, consistent export.
mod kubernetes;
mod ovirt;
mod postgres;
mod publish;
#[cfg(test)]
mod tests;

use super::{Object, Res, bounded, collect::Scan, key, now};
use crate::native_point::{Consistency, Origin};
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
};

pub(super) const POSTGRES_FORMAT: &str = "PostgreSQL custom archive";
pub(super) const OVIRT_FORMAT: &str = "oVirt VM appliance";
pub(crate) use kubernetes::POINT_FORMAT as KUBERNETES_POINT_FORMAT;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    provider: String,
    installation: String,
    tenant: String,
    project: String,
    #[serde(default)]
    namespace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spool: Option<PathBuf>,
    #[serde(default)]
    recovery: Option<PathBuf>,
    max_age_seconds: i64,
    workloads: Vec<Asset>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Asset {
    id: String,
    identity: String,
    name: String,
    format: String,
    #[serde(default)]
    mount: Option<Mount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    postgresql: Option<postgres::Database>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kubernetes: Option<kubernetes::Enrollment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ovirt_ova: Option<ovirt::Appliance>,
}

impl Asset {
    fn lineage_identity(&self) -> String {
        if let Some(kube) = &self.kubernetes {
            return kube.identity(&self.identity);
        }
        self.postgresql
            .as_ref()
            .map_or_else(|| self.identity.clone(), |p| p.identity(&self.identity))
    }

    fn point_format(&self) -> PointFormat<'_> {
        if self.postgresql.is_some() {
            PointFormat::Postgres
        } else if self.kubernetes.is_some() {
            PointFormat::Kubernetes
        } else if self.ovirt_ova.is_some() {
            PointFormat::Ovirt
        } else {
            PointFormat::Registered(&self.format)
        }
    }
}

enum PointFormat<'a> {
    Postgres,
    Kubernetes,
    Ovirt,
    Registered(&'a str),
}

impl PointFormat<'_> {
    fn name(&self) -> &str {
        match self {
            Self::Postgres => POSTGRES_FORMAT,
            Self::Kubernetes => kubernetes::POINT_FORMAT,
            Self::Ovirt => OVIRT_FORMAT,
            Self::Registered(format) => format,
        }
    }

    fn restore_label(&self) -> &'static str {
        match self {
            Self::Postgres => "PostgreSQL archive staging",
            Self::Kubernetes => "Kubernetes configuration and CSI reference staging",
            Self::Ovirt => "oVirt appliance staging",
            Self::Registered(_) => "export recovery",
        }
    }

    fn check_origin<'a>(&self, kind: &str, origin: Option<&'a Origin>) -> Res<&'a Origin> {
        origin
            .filter(|origin| {
                origin.kind == kind && origin.format == self.name() && origin.captured > 0
            })
            .ok_or_else(|| {
                "The recovery point kind or format does not match its enrolled export. Check the original enrollment."
                    .into()
            })
    }
}

fn registered_extension(provider: &str, format: &str) -> &'static str {
    match (provider, format) {
        ("sql-server", "mssql-bak") => "bak",
        ("smb" | "nfs" | "nas" | "file-server", "posix-tar") => "tar",
        ("postgresql" | "rds" | "azure-postgresql", "pg-custom") => "dump",
        ("xcp-ng" | "xenserver", "xva") => "xva",
        ("aix", "mksysb") => "mksysb",
        ("aix", "savevg") => "savevg",
        ("solaris", "flash-archive") => "flar",
        ("solaris", "unified-archive") => "uar",
        ("solaris", "zfs-send") => "zfs",
        _ => "bundle",
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Mount {
    directory: PathBuf,
    remote: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema: u8,
    scope: String,
    id: String,
    identity: String,
    format: String,
    captured: i64,
    sha256: String,
    bytes: u64,
}

fn location(p: &Path) -> bool {
    p.is_absolute()
        && p.parent().is_some()
        && p.components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
        && p.to_str().is_some_and(|s| bounded(s, 1024))
}

const EXPORT_FAMILIES: &[(&str, &[&str])] = &[
    (
        "vm",
        &[
            "vcloud-director",
            "vcf-automation",
            "morpheus-enterprise",
            "morpheus-vme",
            "vsphere",
            "hyper-v",
            "azure-local",
            "nutanix-ahv",
            "ovirt",
            "rhv",
            "oracle-linux-virtualization",
            "platform9-pcd",
            "proxmox",
            "openshift-virtualization",
            "openstack",
            "sangfor-asv",
            "scale-hypercore",
            "vergeos",
            "virtuozzo",
            "xcp-ng",
            "xenserver",
            "ec2",
            "azure-vm",
            "gce",
            "oci-vm",
        ],
    ),
    (
        "server",
        &["aix", "linux", "macos", "windows", "solaris", "bsd"],
    ),
    (
        "share",
        &[
            "smb",
            "nfs",
            "nas",
            "s3",
            "azure-blob",
            "file-server",
            "object-storage",
        ],
    ),
    (
        "database",
        &[
            "oracle-rman",
            "sap-hana",
            "sap-oracle",
            "sap-maxdb",
            "sql-server",
            "db2",
            "mongodb",
            "postgresql",
            "mysql",
            "rds",
            "azure-postgresql",
            "azure-sql",
            "cloud-sql",
        ],
    ),
    (
        "application",
        &[
            "epic",
            "exchange",
            "sharepoint",
            "active-directory",
            "entra-id",
            "microsoft-365",
            "dynamics-365",
            "salesforce",
            "kubernetes",
            "openshift",
        ],
    ),
    ("container", &["docker"]),
    (
        "volume",
        &["ebs", "azure-disk", "persistent-disk", "block-device"],
    ),
];

fn category(provider: &str) -> Option<&'static str> {
    EXPORT_FAMILIES
        .iter()
        .find_map(|(kind, labels)| labels.contains(&provider).then_some(*kind))
}

fn private(path: &Path) -> Res<()> {
    if !location(path) {
        return Err("Invalid export root".into());
    }
    crate::staging::check_root(path, 0o077)
}

fn source(path: &Path) -> Res<(File, u64)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .map_err(|_| "Cannot read workload export")?;
    let md = file
        .metadata()
        .map_err(|_| "Cannot inspect workload export")?;
    if !md.is_file() || md.len() == 0 || md.nlink() != 1 || md.mode() & 0o022 != 0 {
        return Err("Expected a complete, regular, single-link export file".into());
    }
    Ok((file, md.len()))
}

fn new_file(path: &Path) -> Res<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|_| "Cannot create private export staging file".into())
}

fn hash_copy(mut from: impl Read, mut to: impl Write, limit: u64) -> Res<(u64, String)> {
    let mut context = Context::new(&SHA256);
    let mut buf = vec![0u8; 1024 * 1024];
    let mut bytes = 0u64;
    loop {
        let n = from
            .read(&mut buf)
            .map_err(|_| "Cannot read workload data")?;
        if n == 0 {
            break;
        }
        bytes = bytes
            .checked_add(n as u64)
            .filter(|b| *b <= limit)
            .ok_or("Workload is larger than the declared capacity")?;
        to.write_all(&buf[..n])
            .map_err(|_| "Cannot write workload data")?;
        context.update(&buf[..n]);
    }
    if bytes == 0 {
        return Err("Empty workload export".into());
    }
    let hash = context
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok((bytes, hash))
}

impl Config {
    pub(super) fn check(&self) -> Res<()> {
        category(&self.provider).ok_or("Unsupported export family")?;
        let segment = |s: &str| crate::validate::name_ok(s, 96);
        if ![&self.installation, &self.tenant, &self.project]
            .into_iter()
            .all(|s| segment(s))
            || self.namespace.as_ref().is_some_and(|s| !segment(s))
            || (self.provider == "vcf-automation" && self.namespace.is_none())
            || self.spool.as_ref().is_some_and(|p| !location(p))
            || (self.spool.is_none() && self.workloads.iter().any(|a| a.postgresql.is_none()))
            || self.recovery.as_ref().is_some_and(|p| {
                !location(p)
                    || self
                        .spool
                        .as_ref()
                        .is_some_and(|s| p.starts_with(s) || s.starts_with(p))
            })
            || !(1..=31_536_000).contains(&self.max_age_seconds)
            || self.workloads.is_empty()
            || self.workloads.len() > super::MAX_OBJECTS
        {
            return Err("Set a provider, installation, tenant, project, private directories and export age policy".into());
        }
        let mut names = BTreeSet::new();
        let mut identities = BTreeSet::new();
        for a in &self.workloads {
            if !key(&a.id)
                || !bounded(&a.identity, 512)
                || !bounded(&a.name, 512)
                || !key(&a.format)
                || !names.insert(&a.id)
                || !identities.insert(&a.identity)
                || a.mount.as_ref().is_some_and(|m| {
                    a.format != "posix-tar"
                        || !location(&m.directory)
                        || !m.valid_remote(&self.provider)
                        || self.spool.as_ref().is_some_and(|s| {
                            s.starts_with(&m.directory) || m.directory.starts_with(s)
                        })
                })
            {
                return Err("Invalid or duplicate export member, format or read-only share".into());
            }
            if let Some(pg) = &a.postgresql {
                if !matches!(
                    self.provider.as_str(),
                    "postgresql" | "rds" | "azure-postgresql"
                ) || a.mount.is_some()
                    || a.format != "pg-custom"
                {
                    return Err("PostgreSQL capture requires a PostgreSQL export source".into());
                }
                pg.check(&a.identity)?;
            }
            if let Some(kube) = &a.kubernetes {
                kube.check(self, a)?;
            } else if a.format == kubernetes::FORMAT {
                return Err("The Kubernetes projection format requires a pinned enrollment".into());
            }
            if let Some(ova) = &a.ovirt_ova {
                if !matches!(
                    self.provider.as_str(),
                    "ovirt" | "rhv" | "oracle-linux-virtualization"
                ) || a.format != "ovirt-ova"
                {
                    return Err("Use ovirt-ova on an oVirt-family export connection".into());
                }
                ova.check(&a.identity)?;
            } else if a.format == "ovirt-ova" {
                return Err("Set the expected disk UUIDs for this oVirt appliance".into());
            }
        }
        Ok(())
    }

    pub(super) fn scope(&self) -> String {
        let mut s = format!(
            "{}/{}/{}/{}",
            self.provider, self.installation, self.tenant, self.project
        );
        if let Some(namespace) = &self.namespace {
            s.push('/');
            s.push_str(namespace);
        }
        s
    }

    fn asset(&self, o: &Object) -> Res<&Asset> {
        self.check()?;
        self.workloads
            .iter()
            .find(|a| {
                a.id == o.id
                    && o.identity.as_deref() == Some(a.lineage_identity().as_str())
                    && Some(o.kind.as_str()) == category(&self.provider)
            })
            .ok_or_else(|| "The enrolled workload has changed".into())
    }

    fn spool(&self) -> Res<&Path> {
        self.spool
            .as_deref()
            .ok_or_else(|| "This export source has no file spool".into())
    }

    fn manifest(&self, a: &Asset, t: i64) -> Res<(Manifest, File)> {
        let (f, size) = source(&self.spool()?.join(format!("{}.json", a.id)))?;
        if size > 8192 {
            return Err("Oversized export manifest".into());
        }
        let m: Manifest =
            serde_json::from_reader(f.take(8193)).map_err(|_| "Invalid export manifest")?;
        if m.schema != 1
            || m.scope != self.scope()
            || m.id != a.id
            || m.identity != a.lineage_identity()
            || m.format != a.format
            || m.captured <= 0
            || m.captured > t
            || t.saturating_sub(m.captured) > self.max_age_seconds
            || m.sha256.len() != 64
            || !m.sha256.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("Export is stale or belongs to another workload, tenant or format".into());
        }
        let (data, n) = source(&self.spool()?.join(m.filename()))?;
        if n != m.bytes {
            return Err("Export size changed".into());
        }
        Ok((m, data))
    }

    fn registered(&self, asset: &Asset) -> Res<(Manifest, File)> {
        self.registered_for_capture(asset, None)
    }

    fn registered_for_capture(
        &self,
        asset: &Asset,
        earliest_capture: Option<i64>,
    ) -> Res<(Manifest, File)> {
        let (manifest, mut input) = self.manifest(asset, now())?;
        if earliest_capture.is_some_and(|earliest| manifest.captured < earliest) {
            return Err("The registered export is older than the coverage objective".into());
        }
        if let Some(ova) = &asset.ovirt_ova {
            ova.verify(&asset.identity, &mut input)?;
        }
        Ok((manifest, input))
    }

    pub(super) fn scan(&self) -> Res<Scan> {
        self.check()?;
        let root_ok = self.spool().and_then(private).is_ok();
        let t = now();
        let kind = category(&self.provider)
            .ok_or("Unknown workload family")?
            .to_string();
        let objects = self
            .workloads
            .iter()
            .map(|a| {
                let result = if a.postgresql.is_some() {
                    Ok((None, None))
                } else if !root_ok || self.requires_kubernetes_pin(a) {
                    Err("Projection or spool unavailable".to_owned())
                } else if let Some(m) = &a.mount {
                    m.check(&self.provider).map(|_| (None, None))
                } else {
                    self.manifest(a, t)
                        .map(|(m, _)| (Some(m.bytes), Some(m.captured)))
                };
                let (disk_bytes, registered_export_captured_at) =
                    result.as_ref().map_or((None, None), |&capture| capture);
                Object {
                    id: a.id.clone(),
                    name: a.name.clone(),
                    identity: Some(a.lineage_identity()),
                    kind: kind.clone(),
                    os: Some(if a.kubernetes.is_some() {
                        kubernetes::POINT_FORMAT.into()
                    } else {
                        format!("{} / {}", self.provider, a.format)
                    }),
                    state: Some(
                        if result.is_ok() {
                            "available"
                        } else {
                            "missing"
                        }
                        .into(),
                    ),
                    disk_bytes,
                    registered_export_captured_at,
                    ..Object::default()
                }
            })
            .collect();
        Scan {
            instance: Some(self.scope()),
            objects,
            rule_inventory: None,
        }
        .validated()
    }

    /// An explicit import probes each pinned database. Periodic catalog reads
    /// reuse its registered identities and backup preflight checks live access.
    pub(super) fn enroll(&self) -> Res<Scan> {
        let scan = self.scan()?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        for a in &self.workloads {
            if let Some(pg) = &a.postgresql {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    return Err("PostgreSQL enrollment checks exceeded their time budget".into());
                }
                pg.probe(&a.identity, left)?;
            }
        }
        Ok(scan)
    }

    pub(super) fn logical_postgresql(&self, o: &Object) -> bool {
        self.asset(o).is_ok_and(|asset| asset.postgresql.is_some())
    }

    pub(super) fn kubernetes_projection(&self, o: &Object) -> bool {
        self.asset(o).is_ok_and(|a| a.kubernetes.is_some())
    }

    fn requires_kubernetes_pin(&self, a: &Asset) -> bool {
        kubernetes::family(&self.provider) && a.kubernetes.is_none()
    }

    pub(super) fn ovirt_appliance(&self, o: &Object) -> bool {
        self.asset(o).is_ok_and(|asset| asset.ovirt_ova.is_some())
    }

    pub(super) fn preflight(&self, o: &Object) -> Res<()> {
        let asset = self.asset(o)?;
        if self.requires_kubernetes_pin(asset) {
            return Err("Enroll a Kubernetes projection before backing up this workload".into());
        }
        if let Some(pg) = &asset.postgresql {
            return pg.probe(&asset.identity, std::time::Duration::from_secs(15));
        }
        private(self.spool()?)?;
        if let Some(m) = &asset.mount {
            m.check(&self.provider)
        } else {
            self.registered(asset).map(drop)
        }
    }

    pub(super) fn capture(
        &self,
        o: &Object,
        path: &Path,
        capacity: u64,
        earliest_capture: Option<i64>,
    ) -> Res<(Origin, Option<Consistency>)> {
        let a = self.asset(o)?;
        if self.requires_kubernetes_pin(a) {
            return Err("Enroll a Kubernetes projection before backing up this workload".into());
        }
        let captured = if let Some(pg) = &a.postgresql {
            pg.capture(&a.identity, path, capacity)?
        } else if let Some(m) = &a.mount {
            private(self.spool()?)?;
            let t = now();
            m.capture(&self.provider, path, capacity)?;
            t
        } else {
            private(self.spool()?)?;
            let (m, f) = self.registered_for_capture(a, earliest_capture)?;
            m.copy(f, path, capacity)?;
            if a.kubernetes.is_some() {
                kubernetes::verify(self, a, path, Some(m.captured))?;
            }
            m.captured
        };
        Ok((
            Origin {
                kind: o.kind.clone(),
                format: a.point_format().name().into(),
                captured,
            },
            None,
        ))
    }

    pub(super) fn restore_label(&self, o: &Object, origin: Option<&Origin>) -> Res<String> {
        let asset = self.asset(o)?;
        let format = asset.point_format();
        format.check_origin(&o.kind, origin)?;
        self.recovery
            .as_ref()
            .ok_or("No private recovery directory configured")?;
        let method = format.restore_label();
        Ok(format!("Private {method} for {}", self.scope()))
    }

    pub(super) fn restore(
        &self,
        o: &Object,
        bundle: &Path,
        destination: &str,
        origin: Option<&Origin>,
    ) -> Res<String> {
        let dir = self
            .recovery
            .as_deref()
            .ok_or("No private recovery directory configured")?;
        private(dir)?;
        self.restore_into(dir, o, bundle, destination, origin)
    }

    fn restore_into(
        &self,
        dir: &Path,
        o: &Object,
        bundle: &Path,
        destination: &str,
        origin: Option<&Origin>,
    ) -> Res<String> {
        let asset = self.asset(o)?;
        let format = asset.point_format();
        let origin = format.check_origin(&o.kind, origin)?;
        let (extension, guidance) = match format {
            PointFormat::Postgres => ("dump", postgres::recovery_hint(bundle)?),
            PointFormat::Kubernetes => {
                kubernetes::verify(self, asset, bundle, Some(origin.captured))?;
                (
                    "json",
                    "Recheck original cluster, namespace and live CSI snapshot identities before recovery. Volume data remains with the CSI provider."
                        .into(),
                )
            }
            PointFormat::Ovirt => {
                // The disk set at capture can differ from the current disk enrollment.
                verify_ovirt(bundle, &asset.identity)?;
                (
                    "ova",
                    "Use the target Manager to import a separate VM.".into(),
                )
            }
            PointFormat::Registered(format) => (
                registered_extension(&self.provider, format),
                "Check the export with the producer's recovery tool on an isolated target.".into(),
            ),
        };
        let staged = recover_file(dir, bundle, destination, extension)?;
        Ok(format!("{staged} {guidance}"))
    }
}

impl Manifest {
    fn filename(&self) -> String {
        format!("{}-{}.bundle", self.id, self.sha256)
    }
    fn copy(&self, input: File, path: &Path, capacity: u64) -> Res<()> {
        if self.bytes > capacity {
            return Err("Export exceeds available recovery staging space".into());
        }
        let mut f = new_file(path)?;
        if hash_copy(input, &mut f, self.bytes)? != (self.bytes, self.sha256.clone()) {
            return Err("Export checksum changed. Produce a fresh export.".into());
        }
        f.sync_all()
            .map_err(|_| "Cannot persist staged export".into())
    }
}

fn recover_file(dir: &Path, bundle: &Path, destination: &str, extension: &str) -> Res<String> {
    if !key(destination) {
        return Err("Invalid export recovery name".into());
    }
    let (input, limit) = source(bundle)?;
    let name = format!("{destination}.{extension}");
    let (temp, mut file) = publish::temp(dir)?;
    let expected = hash_copy(input, &mut file, limit)?;
    file.sync_all()
        .map_err(|_| "Cannot persist recovered export")?;
    drop(file);
    if expected.0 != limit || hash_copy(source(&temp.0)?.0, io::sink(), limit)? != expected {
        return Err("Recovered export did not verify".into());
    }
    crate::media::rename_new(&temp.0, &dir.join(&name))
        .map_err(|_| "Cannot publish export. Choose an unused name.")?;
    publish::sync(dir)?;
    Ok(format!(
        "Recovered {name} ({} bytes). SHA-256 {}.",
        expected.0, expected.1
    ))
}

pub(super) use postgres::verify as verify_postgres;
pub(crate) use publish::command;

pub(super) fn verify_ovirt(path: &Path, vm: &str) -> Res<()> {
    ovirt::verify(&mut source(path)?.0, vm, None)
}
