use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const BUNDLE: &str = "workload.bundle";
/// The list of files in a server's bundle, kept beside it so a folder opens without reading
/// the whole bundle. Only the engine writes and reads it.
#[allow(dead_code)]
pub const INDEX: &str = "workload.index";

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
            "vcenter"
                | "esxi"
                | "hyperv"
                | "proxmox"
                | "docker"
                | "cloud"
                | "export"
                | "tenant"
                | "server"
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<ServerCapture>,
}

/// What one capture of a whole server read, filesystem by filesystem.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ServerCapture {
    pub filesystems: Vec<Filesystem>,
    /// Files that changed or vanished while they were read, and the first of their names.
    pub changed: u64,
    pub vanished: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub named: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<LeftOut>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub databases: Vec<String>,
}

/// What the console sends after the last byte of a streamed bundle.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub workload: Workload,
    /// The server's disks and how it starts, one line each, for whoever rebuilds it.
    pub layout: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Filesystem {
    pub mount: String,
    pub kind: String,
    pub read: ReadFrom,
    /// Why no snapshot was used, as the source script codes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    pub changed: u64,
    pub vanished: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ReadFrom {
    Btrfs,
    Zfs,
    Lvm,
    LvmThin,
    Live,
}

/// Something mounted on the server that is not in the backup.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LeftOut {
    pub mount: String,
    pub why: String,
}

/// Whether `path` is how the kernel writes the place of a mount. A restore puts the filesystem
/// there again below the chosen folder, so no part of it may lead anywhere else.
pub fn mount_ok(path: &str) -> bool {
    path == "/"
        || path.strip_prefix('/').is_some_and(|names| {
            names
                .split('/')
                .all(|name| !matches!(name, "" | "." | ".."))
        })
}

impl ServerCapture {
    pub const FILESYSTEMS: usize = 256;
    pub const NAMES: usize = 20;

    fn valid(&self, consistency: Option<Consistency>) -> bool {
        let text = |value: &str, max: usize| {
            !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
        };
        (1..=Self::FILESYSTEMS).contains(&self.filesystems.len())
            && self.filesystems[0].mount == "/"
            && self.filesystems.iter().all(|f| {
                mount_ok(&f.mount)
                    && text(&f.mount, 4096)
                    && text(&f.kind, 64)
                    && f.why.as_ref().is_none_or(|why| text(why, 64))
            })
            && self.named.len() <= Self::NAMES
            && self.named.iter().all(|name| text(name, 1024))
            && self.left_out.len() <= Self::FILESYSTEMS
            && self
                .left_out
                .iter()
                .all(|l| text(&l.mount, 4096) && text(&l.why, 64))
            && self.databases.len() <= 32
            && self.databases.iter().all(|name| text(name, 64))
            && consistency == Some(self.consistency())
    }

    /// The whole server is only as good as its weakest part. The boot partitions are the one
    /// exception: nothing writes there between updates, they are rarely on a volume that can
    /// take a snapshot, and a read of one that saw no change is as good as a snapshot of it.
    pub fn consistency(&self) -> Consistency {
        let still = |f: &Filesystem| {
            f.read != ReadFrom::Live
                || (f.changed == 0
                    && f.vanished == 0
                    && (matches!(f.mount.as_str(), "/boot" | "/efi")
                        || f.mount.starts_with("/boot/")))
        };
        if self.filesystems.iter().all(still) {
            Consistency::CrashConsistent
        } else {
            Consistency::ReadWhileRunning
        }
    }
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
        if self.lineage.platform == "server" {
            if !self
                .server
                .as_ref()
                .is_some_and(|server| server.valid(self.consistency))
            {
                return false;
            }
        } else if self.server.is_some() || self.consistency == Some(Consistency::ReadWhileRunning) {
            return false;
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
    /// No snapshot was possible, so files were read while programs kept writing.
    ReadWhileRunning,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Point {
    pub snapshot: String,
    pub time: String,
    pub bytes: u64,
    pub workload: Workload,
}
