//! The inventory file `airgap-console inventory` writes and `serve` reads.

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct Inventory {
    pub generated: i64,
    /// Installed and previously seen sources, even during a read failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitored: Option<Monitored>,
    pub b2: B2,
    pub mirrors: Mirrors,
    pub ha: HaConfig,
    pub ca: Vec<CaBackup>,
    pub disk: Disk,
    pub runs: Vec<JobRuns>,
    pub vm_runs: Vec<VmRun>,
    /// The last journal lines of each job whose service is in the failed state.
    pub failed_tail: std::collections::BTreeMap<String, Vec<String>>,
    /// Each job's newest invocation: its log lines, for the run history's detail box. The
    /// web process may not read the journal; the inventory pass, as root, does.
    #[serde(default)]
    pub run_logs: std::collections::BTreeMap<String, RunLog>,
    /// Sources that could not be read this run; each one is shown on the page.
    pub errors: Vec<String>,
    /// The engine's store as root sees it; absent from inventories written before the engine.
    #[serde(default)]
    pub engine: EngineInv,
    /// Whether creds.env holds a forge write token (`FORGE_TOKEN_RW`), so Push to forge can run;
    /// only its presence is recorded.
    #[serde(default)]
    pub forge_write_token: bool,
    /// When the CA backup folder was last read; a failed read keeps the last list and time.
    #[serde(default)]
    pub ca_listed_at: Option<i64>,
}

#[derive(Serialize, Deserialize, Default, Clone, Copy, Debug, PartialEq)]
#[serde(default)]
pub struct Monitored {
    pub exports: bool,
    pub vcenter: bool,
    pub mirrors: bool,
    pub ha: bool,
    pub ca: bool,
    pub history: bool,
    pub store: bool,
    pub local_disk: bool,
    pub scratch: bool,
}

/// The newest invocation of a job's unit and the last lines it logged.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct RunLog {
    pub active: String,
    pub lines: Vec<String>,
}

/// What the inventory saw of the engine's store, for checking engine actions against.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct EngineInv {
    /// The store's snapshot directory was read this run.
    pub listed: bool,
    /// `<run>_<vm>` of every snapshot in the store.
    pub snapshots: Vec<String>,
    /// Disk parts (`disk0`, ...) per snapshot, from backups.json.
    pub disks: std::collections::BTreeMap<String, Vec<String>>,
    /// Remote hash workers named in workers.json.
    pub workers: Vec<String>,
    /// Snapshots mounted when the inventory ran (mounts.json).
    pub mounted: Vec<String>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct B2 {
    pub listed: bool,
    /// When the listing shown was made; on a failed pass, the earlier listing's time.
    #[serde(default)]
    pub listed_at: Option<i64>,
    pub vms: Vec<VmAsset>,
    pub vcenter: Vec<VcArchive>,
    pub other: Vec<String>,
    /// Decrypted sizes of files outside the dated VM and vCenter exports.
    #[serde(default)]
    pub folders: Vec<ArchiveFolder>,
    /// Record the bucket alongside the listing so a target change cannot relabel it.
    #[serde(default)]
    pub bucket: Option<String>,
    pub total_bytes: u64,
    pub points: usize,
    /// Summed over points with a measured pair only.
    pub ratio_raw_bytes: u64,
    pub ratio_stored_bytes: u64,
    pub ratio: Option<f64>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct ArchiveFolder {
    pub name: String,
    pub files: usize,
    pub bytes: Option<u64>,
    pub oldest: Option<i64>,
    pub newest: Option<i64>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct VmAsset {
    pub name: String,
    pub points: Vec<VmPoint>,
}

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExportStatus {
    Uploading,
    AwaitingListing,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct VmPoint {
    /// A live observation, never a persisted substitute for listing evidence.
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub export_status: Option<ExportStatus>,
    pub stamp: String,
    pub time: i64,
    pub bytes: u64,
    pub files: usize,
    /// The imager's completeness rule; None when B2 could not be read for it.
    pub complete: Option<bool>,
    /// vCenter `summary.storage.committed` when the point was first seen.
    pub used_bytes: Option<u64>,
    /// committed + uncommitted.
    pub provisioned_bytes: Option<u64>,
    pub measured_at: Option<i64>,
    pub ratio: Option<f64>,
    pub saved_bytes: Option<i64>,
    pub ratio_note: String,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct VcArchive {
    pub name: String,
    pub version: String,
    pub time: i64,
    pub bytes: u64,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct Mirrors {
    /// When /srv/git-mirrors was last read; a failed read keeps the last list and time.
    #[serde(default)]
    pub listed_at: Option<i64>,
    pub groups: Vec<MirrorGroup>,
    /// Pack and loose bytes of every mirror; None when any mirror's size is unknown.
    #[serde(default)]
    pub pack_bytes: Option<u64>,
    pub raw_bytes: u64,
    pub ratio: Option<f64>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct MirrorGroup {
    /// Folder under /srv/git-mirrors, e.g. `gitea/example`.
    pub key: String,
    pub source: String,
    pub repos: Vec<Mirror>,
    /// Newest FETCH_HEAD in the group: the last time the job brought any of them up to date.
    pub newest_fetch: Option<i64>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct Mirror {
    /// Path under /srv/git-mirrors, e.g. `gitea/example/config.git`.
    pub path: String,
    pub name: String,
    pub last_change: Option<String>,
    pub fetched: Option<i64>,
    /// Pack and loose object bytes (git count-objects); None when that failed.
    #[serde(default)]
    pub stored_bytes: Option<u64>,
    /// Sum of the uncompressed object sizes, from `git cat-file --batch-all-objects`.
    pub raw_bytes: Option<u64>,
    pub ratio: Option<f64>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct HaConfig {
    /// The newest 400 versions, for the page's list.
    pub commits: Vec<HaCommit>,
    /// From one scan of the whole history at `at`: the count, the first and last version, and
    /// every version's time within 31 days of the scan, so a 30-day window can be cut later.
    /// `at` is None in an inventory written before the scan existed.
    pub count: usize,
    #[serde(default)]
    pub at: Option<i64>,
    #[serde(default)]
    pub oldest: Option<i64>,
    #[serde(default)]
    pub newest: Option<i64>,
    #[serde(default)]
    pub recent: Vec<i64>,
    pub tree_bytes: Option<u64>,
    pub git_bytes: Option<u64>,
    pub ratio: Option<f64>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct HaCommit {
    pub rev: String,
    pub time: i64,
    pub subject: String,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct CaBackup {
    pub file: String,
    pub time: i64,
    /// None when the file's size could not be read.
    pub bytes: Option<u64>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct Disk {
    /// `/`, the backup disk at /var/backups/vmimages and the instant scratch disk.
    pub filesystems: Vec<Filesystem>,
    pub mirrors_bytes: u64,
    pub ca_bytes: u64,
    pub restore_bytes: u64,
    pub stages: Vec<Stage>,
    /// The folder of the staged copies, when it is not on the backup disk at
    /// /var/backups/vmimages.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub restore: String,
    /// The working store's filesystem, when it is not the backup disk at /var/backups/vmimages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<StoreSpace>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct StoreSpace {
    pub path: String,
    /// How warnings name it.
    pub label: String,
    pub total: u64,
    pub avail: u64,
    /// What backups leave free there.
    pub reserve: u64,
    /// Why there is no reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct Filesystem {
    pub mount: String,
    pub total: u64,
    pub avail: u64,
    /// false when the path is not a mount point of its own (the store or scratch disk);
    /// absent in inventories that did not check.
    #[serde(default)]
    pub mounted: Option<bool>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct Stage {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<crate::destinations::recovery::Archive>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_image: Option<crate::staged_vm::VmImage>,
    pub bytes: u64,
    pub time: i64,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct JobRuns {
    pub job: String,
    /// `history` (runs.jsonl) or `journal` (systemd's start and finish records).
    pub source: String,
    pub runs: Vec<Run>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Run {
    pub started: i64,
    pub duration_s: Option<i64>,
    pub result: String,
    pub exit: String,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct VmRun {
    pub vm: String,
    pub run_epoch: i64,
    pub outcome: String,
    pub detail: String,
}

/// One row of the protected assets table.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Asset {
    pub name: String,
    pub kind: String,
    pub last_good: Option<i64>,
    pub points: usize,
    pub target: String,
    pub objective_s: Option<i64>,
    /// ok, warn, bad or off.
    pub state: String,
    pub note: String,
    pub compression: String,
    pub compression_note: String,
    /// Where a connected system is reached, as the second line under its name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Alert {
    pub level: String,
    pub title: String,
    pub detail: String,
    pub time: Option<i64>,
    /// What makes it the same alert from one pass to the next, for the alert mail: its subject
    /// (a job, an asset, a VM, a run), not wording that changes while the failure stays.
    #[serde(skip)]
    pub key: String,
}
