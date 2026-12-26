//! Action requests and their validation. `serve` checks a request before writing it, and `act`
//! checks it again as root, against the inventory, before doing anything: the request file is
//! written by the less privileged process, so nothing in it is trusted.

use crate::model::Inventory;
use serde::{Deserialize, Serialize};

/// Optional manual backup overrides. The normal defaults match a scheduled engine run.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct BackupOptions {
    transport: Option<String>,
    read: Option<String>,
    verify_full: bool,
}

impl BackupOptions {
    pub fn validate(&self) -> Result<(), String> {
        let transport = self.transport.as_deref().unwrap_or("auto");
        let read = self.read.as_deref().unwrap_or("auto");
        if !matches!(transport, "auto" | "vadp" | "clone")
            || !matches!(read, "auto" | "hotadd" | "nbdssl" | "http")
            || (transport == "clone" && (read != "auto" || self.verify_full))
        {
            return Err("Choose a supported VM backup transport and read method".into());
        }
        Ok(())
    }

    pub fn command(&self, vm: &str) -> Result<std::process::Command, String> {
        self.command_for(&[vm])
    }
    pub fn command_for(&self, names: &[&str]) -> Result<std::process::Command, String> {
        self.validate()?;
        if names.is_empty() || names.iter().any(|vm| !name_ok(vm, 64)) {
            return Err("Invalid backup target".into());
        }
        let mut cmd = crate::sys::cmd(crate::paths::ENGINE_BIN)?;
        cmd.args(["backup", "--vms", &names.join(",")]);
        if let Some(t) = &self.transport {
            cmd.args(["--transport", t]);
        }
        if let Some(r) = &self.read {
            cmd.args(["--read", r]);
        }
        if self.verify_full {
            cmd.arg("--verify-full");
        }
        Ok(cmd)
    }
}

/// Jobs the console may start. The enabled backup timers' services, as the README lists them.
pub const RUNNABLE_JOBS: &[&str] = &[
    "git-mirror-backup",
    "vm-image-backup",
    "vcsa-offsite",
    "ucm-backup-pull",
    "ha-config-sync",
    "backup-history",
    "heartbeat",
    "job-retry",
    "cert-expiry-check",
    "daily-report",
    "zabbix-ingest-check",
];

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Action {
    ApprovalDecision {
        request: String,
        digest: String,
        decision: crate::approvals::Decision,
    },
    RepositorySetup {
        target: String,
        prepare: bool,
        review: Option<String>,
    },
    ApplicationRecovery {
        task: crate::application::Task,
    },
    ArchiveRecovery {
        stage: String,
        task: crate::destinations::recovery::Task,
    },
    Destination {
        task: crate::destinations::Task,
    },
    Protection {
        task: crate::jobs::Task,
    },
    ReportSchedule {
        task: crate::reports::ScheduleTask,
    },
    StorageChange {
        change: crate::sources::storage::Change,
    },
    StorageAdd {
        target: crate::sources::storage::Target,
    },
    Connect {
        task: crate::connect::Task,
    },
    Replica {
        task: crate::sources::replicas::Task,
        #[serde(default)]
        confirm: String,
    },
    Cleanroom {
        task: crate::cleanroom::Task,
        #[serde(default)]
        confirm: String,
    },
    NativeRecovery {
        task: crate::sources::native::Task,
        #[serde(default)]
        confirm: String,
    },
    Maintenance {
        task: crate::maintenance::Task,
        #[serde(default)]
        confirm: String,
    },
    Media {
        task: crate::media::Task,
        #[serde(default)]
        confirm: String,
    },
    Workstation {
        source: String,
        task: crate::workstation_ops::Task,
    },
    InventoryRegister {
        connection: String,
        platform: crate::sources::Platform,
        address: String,
        label: String,
    },
    InventoryProbe {
        connection: String,
    },
    InventoryAdd {
        connection: String,
        label: String,
    },
    InventoryRescan {
        source: String,
    },
    /// Old backups nobody needs any more, here and in B2.
    Cleanup {
        task: crate::cleanup_plan::Task,
    },
    InventoryRemove {
        source: String,
        confirm: String,
    },
    /// Take one system off the Inventory list.
    InventoryHide {
        source: String,
        object: String,
        selection: String,
        /// The job Back up made for this system alone, which the person agreed to delete too.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        job: Option<String>,
    },
    InventoryUnhide {
        source: String,
        object: String,
    },
    /// Back up one system to one destination, now and on a schedule.
    Protect(crate::jobs::protect::Protect),
    InventoryBackup {
        source: String,
        object: String,
        selection: String,
        #[serde(default)]
        options: BackupOptions,
    },
    Run {
        job: String,
    },
    VerifyVm {
        vm: String,
        point: String,
    },
    VerifyVcenter {
        archive: String,
    },
    VerifyMirror {
        mirror: String,
    },
    StageVm {
        vm: String,
        point: String,
    },
    StageVcenter {
        archive: String,
    },
    Discard {
        stage: String,
    },
    DeployVm {
        vm: String,
        point: String,
        confirm: String,
    },
    Bundle {
        mirror: String,
    },
    /// Pushes a mirror's branches and tags to a new forge repository `<name>-restored-<date>`.
    PushForge {
        mirror: String,
        #[serde(default)]
        confirm: String,
    },
    CaDownload {
        file: String,
    },
    HaDiff {
        rev: String,
        path: String,
    },
    HaRollback {
        rev: String,
        path: String,
        confirm: String,
    },
    /// `airgap-engine backup --vms <vm>`.
    EngineBackup {
        vm: String,
        #[serde(default)]
        options: BackupOptions,
    },
    /// Verify and hold a stored VMware recovery map from its original capture.
    EngineRollup {
        snapshot: String,
        days: u16,
        #[serde(default)]
        confirm: String,
    },
    /// `airgap-engine check-restore <snapshot>`: every file restored to a hash and compared.
    EngineVerify {
        snapshot: String,
    },
    /// Mounts the snapshot and its guest file system (read-only) as needed, then lists `path`.
    EngineBrowse {
        snapshot: String,
        disk: String,
        path: String,
    },
    /// Copies one regular guest file out for download.
    EngineFetch {
        snapshot: String,
        disk: String,
        path: String,
    },
    StagedVmBrowse {
        stage: String,
        vm: String,
        point: String,
        disk: String,
        path: String,
    },
    StagedVmFetch {
        stage: String,
        vm: String,
        point: String,
        disk: String,
        path: String,
    },
    EngineMount {
        snapshot: String,
    },
    EngineUnmount {
        snapshot: String,
    },
    /// `airgap-engine bootcheck --vms <vm>`: restore onto airgap-isolated, wait for a heartbeat.
    EngineBootcheck {
        vm: String,
    },
    /// A manual check of exactly one stored snapshot, independent of the scheduled check.
    EngineBootcheckPoint {
        snapshot: String,
    },
    /// `airgap-engine restore-vm <snapshot>`: a new powered-off VM `<vm>-restored-<stamp>`.
    EngineRestore {
        snapshot: String,
    },
    EngineRestoreOci {
        snapshot: String,
        target: String,
        name: String,
        revision: String,
        confirm: String,
    },
    /// `airgap-engine instant <vm> <run>`: run the VM from the snapshot over NFS, isolated.
    EngineInstant {
        snapshot: String,
        #[serde(default)]
        host: Option<String>,
    },
    /// `airgap-engine instant-finish <vm>`: keep the instant VM, moved onto a host datastore.
    EngineInstantKeep {
        vm: String,
    },
    /// `airgap-engine instant-teardown <vm>`: destroy the instant VM, release NFS.
    EngineInstantStop {
        vm: String,
    },
    /// `airgap-engine readiness --vms <vm>`: read the newest snapshot for a KVM move; writes nothing.
    EngineReadiness {
        vm: String,
    },
    /// `airgap-engine ready-fix <vm> [--confirm <vm>]`: fix readiness in the running guest under
    /// a vCenter snapshot. A VM the site file lists needs its name typed.
    EngineReadyFix {
        vm: String,
        #[serde(default)]
        confirm: String,
    },
    /// `airgap-engine ready-mark <vm> convert|none`: mark for virt-v2v-in-place at restore, or clear.
    EngineReadyMark {
        vm: String,
        mark: String,
    },
    /// `airgap-engine worker-test <worker|all>`.
    WorkerTest {
        worker: String,
    },
    /// `airgap-engine cbt-enable <vm>`: changed block tracking on, primed with a snapshot.
    EnableCbt {
        vm: String,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Request {
    pub id: String,
    pub requested_by: String,
    pub requested_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    pub action: Action,
}

/// The exact recovery point addressed by an action, using the Restore view's keys.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "kind", content = "key", rename_all = "kebab-case")]
pub enum RecoveryPoint {
    Vm(String),
    Vcenter(String),
    Repo(String),
    Ha(String),
    Ca(String),
    Engine(String),
    Media(String),
    Tree(String),
    Native(String),
}

impl Request {
    pub fn validate_current(
        &self,
        inv: &mut Inventory,
        ha_repo: &std::path::Path,
    ) -> Result<Option<RecoveryPoint>, String> {
        crate::ha_history::include_action(ha_repo, &self.action, inv)?;
        self.validated_recovery_point(inv)
    }

    pub fn validated_recovery_point(
        &self,
        inv: &Inventory,
    ) -> Result<Option<RecoveryPoint>, String> {
        validate(self, inv)?;
        Ok(self.action.recovery_point())
    }
}

impl Action {
    fn recovery_point(&self) -> Option<RecoveryPoint> {
        let point = match self {
            Self::ApplicationRecovery { task } => return task.point(),
            Self::NativeRecovery { task, .. } => RecoveryPoint::Native(task.files_of()?.into()),
            Self::VerifyVm { vm, point }
            | Self::StageVm { vm, point }
            | Self::DeployVm { vm, point, .. }
            | Self::StagedVmBrowse { vm, point, .. }
            | Self::StagedVmFetch { vm, point, .. } => RecoveryPoint::Vm(format!("{vm}|{point}")),
            Self::VerifyVcenter { archive } | Self::StageVcenter { archive } => {
                RecoveryPoint::Vcenter(archive.clone())
            }
            Self::VerifyMirror { mirror }
            | Self::Bundle { mirror }
            | Self::PushForge { mirror, .. } => RecoveryPoint::Repo(mirror.clone()),
            Self::HaDiff { rev, .. } | Self::HaRollback { rev, .. } => {
                RecoveryPoint::Ha(rev.clone())
            }
            Self::CaDownload { file } => RecoveryPoint::Ca(file.clone()),
            Self::Workstation {
                source,
                task: crate::workstation_ops::Task::Restore { run, .. },
            } => RecoveryPoint::Tree(format!("{source}|{run}")),
            Self::EngineVerify { snapshot }
            | Self::EngineRollup { snapshot, .. }
            | Self::EngineBootcheckPoint { snapshot }
            | Self::EngineBrowse { snapshot, .. }
            | Self::EngineFetch { snapshot, .. }
            | Self::EngineMount { snapshot }
            | Self::EngineUnmount { snapshot }
            | Self::EngineRestore { snapshot }
            | Self::EngineRestoreOci { snapshot, .. }
            | Self::EngineInstant { snapshot, .. }
            | Self::Media {
                task:
                    crate::media::Task::Restore { snapshot, .. }
                    | crate::media::Task::RestoreKvm { snapshot },
                ..
            } => {
                if crate::media::non_vm_snapshot(snapshot) {
                    RecoveryPoint::Media(snapshot.clone())
                } else {
                    RecoveryPoint::Engine(snapshot.clone())
                }
            }
            _ => return None,
        };
        Some(point)
    }

    /// Whether it reads or writes this server's working store, or the restore folder beside it.
    /// What only looks at other machines works while the store is away.
    pub fn uses_store(&self) -> bool {
        use crate::{
            application, cleanroom, cleanup_plan, destinations, maintenance, media,
            sources::replicas,
        };
        match self {
            Action::ArchiveRecovery { .. }
            | Action::NativeRecovery { .. }
            | Action::StageVm { .. }
            | Action::StageVcenter { .. }
            | Action::Discard { .. }
            | Action::StagedVmBrowse { .. }
            | Action::StagedVmFetch { .. }
            | Action::EngineBackup { .. }
            | Action::EngineRollup { .. }
            | Action::EngineVerify { .. }
            | Action::EngineBrowse { .. }
            | Action::EngineFetch { .. }
            | Action::EngineMount { .. }
            | Action::EngineBootcheck { .. }
            | Action::EngineBootcheckPoint { .. }
            | Action::EngineRestore { .. }
            | Action::EngineRestoreOci { .. }
            | Action::EngineInstant { .. }
            | Action::EngineReadiness { .. }
            | Action::EngineReadyFix { .. } => true,
            // Stopping, and withdrawing a rule or a key, must work while the store is away.
            Action::Cleanup { task } => !matches!(
                task,
                cleanup_plan::Task::Cancel { .. }
                    | cleanup_plan::Task::Unrule { .. }
                    | cleanup_plan::Task::ForgetKey { .. }
            ),
            Action::Media { task, .. } => !matches!(task, media::Task::OpenstackStatus { .. }),
            Action::ApplicationRecovery { task } => {
                matches!(task, application::Task::Stage { .. })
            }
            Action::Destination { task } => matches!(
                task,
                destinations::Task::Primary { .. }
                    | destinations::Task::Copy { .. }
                    | destinations::Task::Stage { .. }
            ),
            Action::Replica { task, .. } => !matches!(task, replicas::Task::Create { .. }),
            Action::Cleanroom { task, .. } => matches!(
                task,
                cleanroom::Task::Execute { .. } | cleanroom::Task::Resume { .. }
            ),
            Action::Maintenance { task, .. } => matches!(
                task,
                maintenance::Task::StoreList {}
                    | maintenance::Task::StoreVerify {}
                    | maintenance::Task::StoreGc {}
            ),
            // A backup of one system and a job ask once they know where the system's backups go.
            Action::InventoryBackup { .. }
            | Action::Protect(_)
            | Action::Protection { .. }
            | Action::Run { .. } => false,
            Action::ApprovalDecision { .. }
            | Action::RepositorySetup { .. }
            | Action::ReportSchedule { .. }
            | Action::StorageChange { .. }
            | Action::StorageAdd { .. }
            | Action::Connect { .. }
            | Action::Workstation { .. }
            | Action::InventoryRegister { .. }
            | Action::InventoryProbe { .. }
            | Action::InventoryAdd { .. }
            | Action::InventoryRescan { .. }
            | Action::InventoryRemove { .. }
            | Action::InventoryHide { .. }
            | Action::InventoryUnhide { .. }
            | Action::VerifyVm { .. }
            | Action::VerifyVcenter { .. }
            | Action::VerifyMirror { .. }
            | Action::DeployVm { .. }
            | Action::Bundle { .. }
            | Action::PushForge { .. }
            | Action::CaDownload { .. }
            | Action::HaDiff { .. }
            | Action::HaRollback { .. }
            | Action::EngineUnmount { .. }
            | Action::EngineInstantKeep { .. }
            | Action::EngineInstantStop { .. }
            | Action::EngineReadyMark { .. }
            | Action::WorkerTest { .. }
            | Action::EnableCbt { .. } => false,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Action::ApprovalDecision { .. } => "approval-decision",
            Action::RepositorySetup { .. } => "repository-setup",
            Action::ApplicationRecovery { .. } => "application-recovery",
            Action::ArchiveRecovery { .. } => "archive-recovery",
            Action::Cleanup { .. } => "cleanup",
            Action::Destination { .. } => "destination",
            Action::Protection { .. } => "protection",
            Action::ReportSchedule { .. } => "report-schedule",
            Action::StorageChange { .. } => "storage-change",
            Action::StorageAdd { .. } => "storage-add",
            Action::Connect { .. } => "connect",
            Action::NativeRecovery { .. } => "native-recovery",
            Action::Replica { .. } => "replica",
            Action::Cleanroom { .. } => "cleanroom",
            Action::Maintenance {
                task: crate::maintenance::Task::TestAlertDelivery {},
                ..
            } => "test-alert-delivery",
            Action::Maintenance { .. } => "maintenance",
            Action::Media { .. } => "media",
            Action::Workstation { .. } => "workstation",
            Action::InventoryRegister { .. } => "inventory-register",
            Action::InventoryProbe { .. } => "inventory-probe",
            Action::InventoryAdd { .. } => "inventory-add",
            Action::InventoryRescan { .. } => "inventory-rescan",
            Action::InventoryRemove { .. } => "inventory-remove",
            Action::InventoryHide { .. } => "inventory-hide",
            Action::InventoryUnhide { .. } => "inventory-unhide",
            Action::Protect(_) => "protect",
            Action::InventoryBackup { .. } => "inventory-backup",
            Action::Run { .. } => "run",
            Action::VerifyVm { .. } => "verify-vm",
            Action::VerifyVcenter { .. } => "verify-vcenter",
            Action::VerifyMirror { .. } => "verify-mirror",
            Action::StageVm { .. } => "stage-vm",
            Action::StageVcenter { .. } => "stage-vcenter",
            Action::Discard { .. } => "discard",
            Action::DeployVm { .. } => "deploy-vm",
            Action::Bundle { .. } => "bundle",
            Action::PushForge { .. } => "push-forge",
            Action::CaDownload { .. } => "ca-download",
            Action::HaDiff { .. } => "ha-diff",
            Action::HaRollback { .. } => "ha-rollback",
            Action::EngineBackup { .. } => "engine-backup",
            Action::EngineVerify { .. } => "engine-verify",
            Action::EngineRollup { .. } => "engine-rollup",
            Action::EngineBrowse { .. } => "engine-browse",
            Action::EngineFetch { .. } => "engine-fetch",
            Action::StagedVmBrowse { .. } => "staged-vm-browse",
            Action::StagedVmFetch { .. } => "staged-vm-fetch",
            Action::EngineMount { .. } => "engine-mount",
            Action::EngineUnmount { .. } => "engine-unmount",
            Action::EngineBootcheck { .. } => "engine-bootcheck",
            Action::EngineBootcheckPoint { .. } => "engine-bootcheck-point",
            Action::EngineReadiness { .. } => "engine-readiness",
            Action::EngineReadyFix { .. } => "engine-ready-fix",
            Action::EngineReadyMark { .. } => "engine-ready-mark",
            Action::EngineRestore { .. } => "engine-restore",
            Action::EngineRestoreOci { .. } => "engine-restore-oci",
            Action::EngineInstant { .. } => "engine-instant",
            Action::EngineInstantKeep { .. } => "engine-instant-keep",
            Action::EngineInstantStop { .. } => "engine-instant-stop",
            Action::WorkerTest { .. } => "worker-test",
            Action::EnableCbt { .. } => "enable-cbt",
        }
    }

    pub fn archive_operation(&self) -> Option<crate::destinations::recovery::Operation> {
        match self {
            Action::ArchiveRecovery { stage, task } => task.operation(stage),
            _ => None,
        }
    }

    /// A short line for the action log.
    pub fn summary(&self) -> String {
        match self {
            Action::ApprovalDecision {
                request, decision, ..
            } => format!("{decision:?} request {request}"),
            Action::RepositorySetup {
                target, prepare, ..
            } => {
                format!(
                    "{} isolated repository on {target}",
                    if *prepare { "prepare" } else { "inspect" }
                )
            }
            Action::ApplicationRecovery { task } => task.summary().into(),
            Action::ArchiveRecovery { stage, task } => task.summary(stage),
            Action::Cleanup { task } => crate::cleanup::summary(task),
            Action::Destination { task } => task.summary(),
            Action::Protection { task } => task.summary(),
            Action::ReportSchedule { task } => task.summary().into(),
            Action::StorageChange { change } => change.summary(),
            Action::StorageAdd { target } => format!("add storage volume {}", target.name),
            Action::Connect { task } => task.summary(),
            Action::Replica { task, .. } => task.summary(),
            Action::Cleanroom { task, .. } => task.summary(),
            Action::NativeRecovery { task, .. } => task.summary(),
            Action::Maintenance { task, .. } => task.summary(),
            Action::Media { task, .. } => task.summary(),
            Action::Workstation { source, task } => {
                use crate::workstation_ops::Task;
                let op = match task {
                    Task::Backup { .. } => "backup",
                    Task::Full { after, .. } => {
                        return format!(
                            "request independent workstation backup for {source} after {after}"
                        );
                    }
                    Task::Check { .. } => "check",
                    Task::Scrub { .. } => "scrub",
                    Task::Restore { .. } => "restore",
                    Task::Rollup { run, days, .. } => {
                        return format!(
                            "request workstation roll-up for {source} point {run} with {days} days from capture"
                        );
                    }
                };
                format!("request workstation {op} for {source}")
            }
            Action::InventoryRegister { label, .. } => {
                format!("register {label} for connection setup")
            }
            Action::InventoryProbe { connection } => {
                format!("check inventory connection {connection}")
            }
            Action::InventoryAdd { label, .. } => format!("import {label}"),
            Action::InventoryRescan { source } => format!("rescan {source}"),
            Action::InventoryRemove { confirm, .. } => format!("remove {confirm} from inventory"),
            Action::InventoryHide { object, .. } => format!("take {object} off the inventory list"),
            Action::InventoryUnhide { object, .. } => {
                format!("put {object} back on the inventory list")
            }
            Action::Protect(task) => task.summary(),
            Action::InventoryBackup { object, .. } => format!("back up inventory object {object}"),
            Action::Run { job } => format!("run {job}"),
            Action::VerifyVm { vm, point } | Action::StageVm { vm, point } => {
                format!("{} {vm} {point}", self.kind())
            }
            Action::DeployVm { vm, point, .. } => {
                format!("deploy {vm} {point} as {}", restored_name(vm, point))
            }
            Action::VerifyVcenter { archive } | Action::StageVcenter { archive } => {
                format!("{} {archive}", self.kind())
            }
            Action::VerifyMirror { mirror } | Action::Bundle { mirror } => {
                format!("{} {mirror}", self.kind())
            }
            Action::PushForge { mirror, .. } => {
                format!(
                    "push {mirror} to the forge as {}-restored-<date>",
                    repo_name(mirror)
                )
            }
            Action::Discard { stage } => format!("discard staged {stage}"),
            Action::CaDownload { file } => format!("download {file}"),
            Action::HaDiff { rev, path } => format!("diff {path} at {}", short(rev)),
            Action::HaRollback { rev, path, .. } => format!("roll back {path} to {}", short(rev)),
            Action::EngineBackup { vm, .. } => format!("engine backup of {vm}"),
            Action::EngineVerify { snapshot } => format!("verify engine snapshot {snapshot}"),
            Action::EngineRollup { snapshot, days, .. } => {
                format!("roll up {snapshot} for {days} days from capture")
            }
            Action::EngineBrowse {
                snapshot,
                disk,
                path,
            } => format!("browse {snapshot} {disk}:{path}"),
            Action::EngineFetch {
                snapshot,
                disk,
                path,
            } => format!("copy out {snapshot} {disk}:{path}"),
            Action::StagedVmBrowse {
                vm,
                point,
                disk,
                path,
                ..
            } => {
                format!("browse staged {vm} {point} {disk}:{path}")
            }
            Action::StagedVmFetch {
                vm,
                point,
                disk,
                path,
                ..
            } => {
                format!("copy out from staged {vm} {point} {disk}:{path}")
            }
            Action::EngineMount { snapshot } => format!("mount {snapshot} read-only"),
            Action::EngineUnmount { snapshot } => format!("unmount {snapshot}"),
            Action::EngineBootcheck { vm } => format!("boot check of {vm}"),
            Action::EngineBootcheckPoint { snapshot } => {
                format!("boot check of snapshot {snapshot}")
            }
            Action::EngineReadiness { vm } => format!("readiness of {vm}"),
            Action::EngineReadyFix { vm, .. } => format!("live readiness fix of {vm}"),
            Action::EngineReadyMark { vm, mark } if mark == "convert" => {
                format!("mark {vm} for conversion at restore")
            }
            Action::EngineReadyMark { vm, .. } => format!("clear {vm}'s conversion mark"),
            Action::EngineRestore { snapshot } => format!("restore {snapshot} as a new VM"),
            Action::EngineRestoreOci {
                snapshot,
                target,
                name,
                ..
            } => {
                format!("restore {snapshot} to OCI target {target} as {name}")
            }
            Action::EngineInstant { snapshot, .. } => format!("instant recovery of {snapshot}"),
            Action::EngineInstantKeep { vm } => format!("keep the instant VM of {vm}"),
            Action::EngineInstantStop { vm } => format!("stop the instant VM of {vm}"),
            Action::WorkerTest { worker } => format!("self-test of hash worker {worker}"),
            Action::EnableCbt { vm } => format!("enable CBT on {vm}"),
        }
    }
}

fn short(rev: &str) -> &str {
    &rev[..rev.len().min(8)]
}

/// Why Push to forge is off when the inventory found no forge write token.
pub const FORGE_PUSH_DISABLED: &str =
    "needs a forge write token (creds.env holds only FORGE_TOKEN_RO)";

/// A mirror's repository name: `gitea/example/tool-pxe.git` is `tool-pxe`.
pub fn repo_name(mirror: &str) -> String {
    mirror
        .trim_end_matches(".git")
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string()
}

pub fn forge_target(mirror: &str, at: i64) -> String {
    format!(
        "{}-restored-{}",
        repo_name(mirror),
        &crate::timefmt::stamp(at)[..8]
    )
}

/// The name a deployed copy gets: never the original's.
pub fn restored_name(vm: &str, point: &str) -> String {
    format!("{vm}-restored-{point}")
}

/// Whether a live readiness fix of `vm` needs the VM's name typed: the VMs in the site file's
/// `confirm_fix_vms`. When the file or key cannot be read, every VM does, the stricter
/// answer. The engine checks its own list and refuses on its own without `--confirm`.
pub fn fix_needs_confirm(vm: &str) -> bool {
    crate::site::string_list("confirm_fix_vms").map_or(true, |l| l.iter().any(|v| v == vm))
}

/// What the person must type to confirm, for actions that need it.
#[cfg(test)]
pub fn expected_confirmation(a: &Action) -> Option<String> {
    expected_confirmation_at(a, crate::timefmt::now())
}

pub fn expected_confirmation_at(a: &Action, at: i64) -> Option<String> {
    match a {
        Action::Maintenance { task, .. } => task.confirmation(),
        Action::EngineRollup { snapshot, .. } => Some(snapshot.clone()),
        Action::Media { task, .. } => task.confirmation(),
        Action::Replica { task, .. } => task.confirmation(),
        Action::Cleanroom { task, .. } => task.confirmation(),
        Action::NativeRecovery { task, .. } => task.confirmation(),
        Action::DeployVm { vm, point, .. } => Some(restored_name(vm, point)),
        Action::HaRollback { path, .. } => Some(path.clone()),
        Action::PushForge { mirror, .. } => Some(forge_target(mirror, at)),
        Action::EngineReadyFix { vm, .. } if fix_needs_confirm(vm) => Some(vm.clone()),
        _ => None,
    }
}

#[cfg(test)]
pub fn confirmation_ok(a: &Action) -> bool {
    confirmation_ok_at(a, crate::timefmt::now())
}

fn confirmation_ok_at(a: &Action, at: i64) -> bool {
    let given = match a {
        Action::Maintenance { confirm, .. }
        | Action::EngineRollup { confirm, .. }
        | Action::Media { confirm, .. }
        | Action::Replica { confirm, .. }
        | Action::Cleanroom { confirm, .. }
        | Action::NativeRecovery { confirm, .. }
        | Action::DeployVm { confirm, .. }
        | Action::HaRollback { confirm, .. }
        | Action::PushForge { confirm, .. }
        | Action::EngineReadyFix { confirm, .. } => Some(confirm.as_str()),
        _ => None,
    };
    match (expected_confirmation_at(a, at), given) {
        (None, _) => true,
        (Some(want), Some(got)) => want == got,
        (Some(_), None) => false,
    }
}

/// `20261115T231500-a1b2c3`: also the systemd instance name, so the charset is closed.
pub fn id_ok(id: &str) -> bool {
    let b = id.as_bytes();
    b.len() == 22
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[8] == b'T'
        && b[9..15].iter().all(u8::is_ascii_digit)
        && b[15] == b'-'
        && b[16..]
            .iter()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
}

pub(crate) fn name_ok(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

/// A relative path of plain components: no `..`, no `.`, no empty or hidden-root parts.
fn rel_path_ok(p: &str, max: usize) -> bool {
    !p.is_empty()
        && p.len() <= max
        && !p.starts_with('/')
        && p.split('/').all(|c| {
            !c.is_empty()
                && c != "."
                && c != ".."
                && c.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-+@ ".contains(&b))
        })
}

/// A Home Assistant config path the rollback may touch: relative to /homeassistant, plain
/// components, and not inside the rollback copies themselves.
pub fn ha_path_ok(p: &str) -> bool {
    rel_path_ok(p, 255)
        && !p.starts_with(".airgap-rollback")
        && !p.ends_with(' ')
        && !p.starts_with(' ')
}

pub fn rev_ok(r: &str) -> bool {
    r.len() == 40
        && r.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn mirror_ok(m: &str) -> bool {
    rel_path_ok(m, 200) && m.ends_with(".git") && !m.contains(' ') && m.split('/').count() <= 4
}

pub fn ca_file_ok(f: &str) -> bool {
    crate::parse::ucm_backup_time(f).is_some() && name_ok(f, 64)
}

/// `disk0` .. `disk99`: a snapshot's disk part.
pub fn disk_ok(d: &str) -> bool {
    d.strip_prefix("disk")
        .is_some_and(|n| (1..=2).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Match the engine writer's slot grammar without relaxing unrelated input fields.
/// Native media and VM names can contain a leading underscore.
pub(crate) fn snapshot_slot_ok(vm: &str) -> bool {
    !vm.is_empty()
        && vm.len() <= 64
        && !vm.starts_with(['.', '-'])
        && vm
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

/// `<run>_<vm>`: a stamp, then a VM name of the safe shape.
pub fn snapshot_ok(s: &str) -> bool {
    crate::engine::split_snapshot(s).is_some_and(|(_, vm)| snapshot_slot_ok(vm))
}

/// Checks the request's shape and that what it names exists in the inventory.
pub fn validate(r: &Request, inv: &Inventory) -> Result<(), String> {
    if !id_ok(&r.id) {
        return Err("request id is malformed".into());
    }
    if !confirmation_ok_at(&r.action, r.requested_at) {
        return Err(format!(
            "confirmation does not match: type {}",
            expected_confirmation_at(&r.action, r.requested_at).unwrap_or_default()
        ));
    }
    let vm_point = |vm: &str, point: &str, need_complete: bool| -> Result<(), String> {
        if !name_ok(vm, 64) || !crate::parse::is_stamp(point) {
            return Err("VM name or point is malformed".into());
        }
        let asset = inv
            .b2
            .vms
            .iter()
            .find(|v| v.name == vm)
            .ok_or(format!("no VM {vm} in the B2 listing"))?;
        let p = asset
            .points
            .iter()
            .find(|p| p.stamp == point)
            .ok_or(format!("no point {point} for {vm}"))?;
        if p.export_status.is_some() {
            return Err(format!("{vm} {point} is awaiting publication in inventory"));
        }
        if need_complete && p.complete != Some(true) {
            return Err(format!("{vm} {point} is not a complete export"));
        }
        Ok(())
    };
    let archive = |a: &str| -> Result<(), String> {
        if crate::parse::vcsa_archive(a).is_none() || !name_ok(a, 80) {
            return Err("archive name is malformed".into());
        }
        if !inv.b2.vcenter.iter().any(|x| x.name == a) {
            return Err(format!("no archive {a} in B2"));
        }
        Ok(())
    };
    let mirror = |m: &str| -> Result<(), String> {
        if !mirror_ok(m) {
            return Err("mirror path is malformed".into());
        }
        if !inv
            .mirrors
            .groups
            .iter()
            .flat_map(|g| &g.repos)
            .any(|x| x.path == m)
        {
            return Err(format!("no mirror {m}"));
        }
        Ok(())
    };
    let ha = |rev: &str, path: &str| -> Result<(), String> {
        if !rev_ok(rev) {
            return Err("revision must be a full commit hash".into());
        }
        if !ha_path_ok(path) {
            return Err("path must be a plain relative path inside /homeassistant".into());
        }
        if !inv.ha.commits.iter().any(|c| c.rev == rev) {
            return Err("revision is not a listed HA configuration version".into());
        }
        Ok(())
    };
    match &r.action {
        Action::ApprovalDecision {
            request, digest, ..
        } => {
            if !id_ok(request) || !crate::approvals::digest_ok(digest) {
                return Err("Invalid approval target or digest.".into());
            }
            Ok(())
        }
        Action::RepositorySetup {
            target,
            prepare,
            review,
        } => {
            if !crate::repo_setup::valid(target, *prepare, review.as_deref()) {
                return Err("Select a repository target and review it before preparing.".into());
            }
            Ok(())
        }
        Action::ApplicationRecovery { task } => task.validate(inv),
        Action::ArchiveRecovery { stage, task } => task.validate(stage),
        Action::Destination { task } => task.validate(),
        Action::Cleanup { task } => task.check(),
        Action::Protection { task } => task.validate(),
        Action::ReportSchedule { task } => task.validate(),
        Action::StorageChange { change } => change.validate(),
        Action::StorageAdd { target } => target.validate(),
        Action::Connect { task } => task.validate(),
        Action::Replica { task, .. } => task.validate(),
        Action::Cleanroom { task, .. } => task.validate(),
        Action::NativeRecovery { task, .. } => task.validate(),
        Action::Maintenance { task, .. } => task.validate(inv),
        Action::Media { task, .. } => task.validate(inv),
        Action::Workstation { source, task } => {
            crate::sources::workstation(source, task).map(|_| ())
        }
        Action::InventoryRegister { .. }
        | Action::InventoryProbe { .. }
        | Action::InventoryAdd { .. }
        | Action::InventoryRescan { .. }
        | Action::InventoryRemove { .. }
        | Action::InventoryHide { .. }
        | Action::InventoryUnhide { .. }
        | Action::InventoryBackup { .. } => crate::sources::validate(&r.action),
        Action::Protect(task) => task.validate(),
        Action::Run { job } => {
            if RUNNABLE_JOBS.contains(&job.as_str()) {
                Ok(())
            } else {
                Err(format!("{job} is not a job the console runs"))
            }
        }
        Action::VerifyVm { vm, point } => vm_point(vm, point, false),
        Action::StageVm { vm, point } | Action::DeployVm { vm, point, .. } => {
            vm_point(vm, point, true)
        }
        Action::VerifyVcenter { archive: a } | Action::StageVcenter { archive: a } => archive(a),
        Action::VerifyMirror { mirror: m }
        | Action::Bundle { mirror: m }
        | Action::PushForge { mirror: m, .. } => mirror(m),
        Action::Discard { stage } => {
            if id_ok(stage) && inv.disk.stages.iter().any(|s| &s.id == stage) {
                Ok(())
            } else {
                Err("no such staged copy".into())
            }
        }
        Action::CaDownload { file } => {
            if ca_file_ok(file) && inv.ca.iter().any(|c| &c.file == file) {
                Ok(())
            } else {
                Err("no such CA backup".into())
            }
        }
        Action::HaDiff { rev, path } | Action::HaRollback { rev, path, .. } => ha(rev, path),
        Action::EngineBackup { vm, options } => {
            options.validate()?;
            covered_vm(inv, vm)
        }
        Action::EnableCbt { vm } => covered_vm(inv, vm),
        Action::EngineRollup { snapshot, days, .. } => {
            vm_snapshot(inv, snapshot)?;
            let (run, _) = crate::engine::split_snapshot(snapshot).ok_or("Invalid capture")?;
            let captured = crate::timefmt::parse_stamp(run)
                .filter(|t| crate::timefmt::stamp(*t) == run)
                .ok_or("Invalid capture time")?;
            if !matches!(days, 30 | 90 | 365)
                || captured > r.requested_at
                || captured + i64::from(*days) * 86400 <= r.requested_at
            {
                return Err(
                    "Choose a valid 30, 90 or 365 day window from the original capture".into(),
                );
            }
            Ok(())
        }
        Action::EngineVerify { snapshot } | Action::EngineMount { snapshot } => {
            engine_snapshot(inv, snapshot)
        }
        Action::EngineInstant {
            host: Some(host), ..
        } if !crate::maintenance::known_host(inv, host) => {
            Err("Choose a host from the primary vCenter inventory".into())
        }
        Action::EngineRestoreOci {
            snapshot,
            target,
            name,
            revision,
            confirm,
        } => {
            vm_snapshot(inv, snapshot)?;
            let (_, vm) =
                crate::engine::split_snapshot(snapshot).ok_or("Invalid VM recovery-point name")?;
            let site =
                crate::oci_restore::Site::from_value(crate::site::value(crate::oci_restore::KEY)?)?;
            site.select(target, vm, name, revision, confirm).map(|_| ())
        }
        Action::EngineBootcheckPoint { snapshot }
        | Action::EngineRestore { snapshot }
        | Action::EngineInstant { snapshot, .. } => vm_snapshot(inv, snapshot),
        Action::EngineBrowse {
            snapshot,
            disk,
            path,
        } => engine_guest_path(inv, snapshot, disk, path),
        Action::EngineFetch {
            snapshot,
            disk,
            path,
        } => {
            engine_guest_path(inv, snapshot, disk, path)?;
            if path == "/" {
                return Err("name a file to copy out".into());
            }
            Ok(())
        }
        Action::StagedVmBrowse {
            stage,
            vm,
            point,
            disk,
            path,
        }
        | Action::StagedVmFetch {
            stage,
            vm,
            point,
            disk,
            path,
        } => {
            let target = crate::staged_vm::Target {
                stage,
                vm,
                point,
                disk,
                path,
            };
            target.validate(inv, matches!(r.action, Action::StagedVmFetch { .. }))
        }
        Action::EngineUnmount { snapshot } => {
            if !snapshot_ok(snapshot) {
                return Err("snapshot name is malformed".into());
            }
            if inv.engine.snapshots.contains(snapshot) || inv.engine.mounted.contains(snapshot) {
                Ok(())
            } else {
                Err(format!("no engine snapshot {snapshot}"))
            }
        }
        Action::EngineReadyMark { mark, .. } if mark != "convert" && mark != "none" => {
            Err("mark is convert or none".into())
        }
        Action::EngineBootcheck { vm }
        | Action::EngineReadiness { vm }
        | Action::EngineReadyFix { vm, .. }
        | Action::EngineReadyMark { vm, .. }
        | Action::EngineInstantKeep { vm }
        | Action::EngineInstantStop { vm } => {
            if !name_ok(vm, 64) {
                return Err("VM name is malformed".into());
            }
            if inv.engine.snapshots.iter().any(|s| snap_vm(s) == Some(vm)) {
                Ok(())
            } else {
                Err(format!("{vm} has no engine snapshot to read"))
            }
        }
        Action::WorkerTest { worker } => {
            let known = inv.engine.workers.contains(worker)
                || (worker == "all" && !inv.engine.workers.is_empty());
            if name_ok(worker, 64) && known {
                Ok(())
            } else {
                Err(format!("{worker} is not a deployed remote hash worker"))
            }
        }
    }
}

/// A VM the image job covers or one with engine snapshots.
fn covered_vm(inv: &Inventory, vm: &str) -> Result<(), String> {
    if !name_ok(vm, 64) {
        return Err("VM name is malformed".into());
    }
    let known = inv.b2.vms.iter().any(|v| v.name == vm)
        || inv.engine.snapshots.iter().any(|s| snap_vm(s) == Some(vm));
    if known {
        Ok(())
    } else {
        Err(format!("{vm} is not a VM the backups cover"))
    }
}

pub(crate) fn engine_guest_path(
    inv: &Inventory,
    snapshot: &str,
    disk: &str,
    path: &str,
) -> Result<(), String> {
    vm_snapshot(inv, snapshot)?;
    if !disk_ok(disk) {
        return Err("disk must be disk0, disk1, ...".into());
    }
    if let Some(disks) = inv.engine.disks.get(snapshot)
        && !disks.is_empty()
        && !disks.iter().any(|part| part == disk)
    {
        return Err(format!("{snapshot} has no {disk}"));
    }
    if !crate::browse::guest_path_ok(path) {
        return Err("guest path must be absolute, without . or .. parts".into());
    }
    Ok(())
}

fn vm_snapshot(inv: &Inventory, s: &str) -> Result<(), String> {
    engine_snapshot(inv, s)?;
    snap_vm(s).ok_or("Choose a VMware snapshot for this operation")?;
    Ok(())
}

fn snap_vm(s: &str) -> Option<&str> {
    if crate::media::non_vm_snapshot(s) {
        return None;
    }
    crate::engine::split_snapshot(s).map(|(_, vm)| vm)
}

fn engine_snapshot(inv: &Inventory, s: &str) -> Result<(), String> {
    if !snapshot_ok(s) {
        return Err("snapshot name is malformed".into());
    }
    if inv.engine.snapshots.iter().any(|x| x == s) {
        Ok(())
    } else {
        Err(format!("no engine snapshot {s} in the store"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A site file listing `vault` as the VM whose live fix needs its name typed.
    const SITE: &str = r#"{"confirm_fix_vms": ["vault"]}"#;

    /// Without the site file's list, every VM's live fix needs its name typed.
    #[test]
    fn without_the_list_every_live_fix_needs_the_name_typed() {
        let fix = |vm: &str| Action::EngineReadyFix {
            vm: vm.into(),
            confirm: String::new(),
        };
        let _site = crate::site::TestSite::new(None);
        assert_eq!(
            expected_confirmation(&fix("Netbox")).as_deref(),
            Some("Netbox")
        );
        drop(_site);
        let _site = crate::site::TestSite::new(Some(SITE));
        assert_eq!(expected_confirmation(&fix("Netbox")), None);
        assert_eq!(
            expected_confirmation(&fix("vault")).as_deref(),
            Some("vault")
        );
    }
    use crate::model::*;

    const REV: &str = "20e1d36f495f3ebf87a91de49a12fa3da65252fc";

    fn inv() -> Inventory {
        let mut i = Inventory::default();
        i.b2.vms.push(VmAsset {
            name: "CertManager".into(),
            points: vec![
                VmPoint {
                    stamp: "20261115-110005".into(),
                    complete: Some(true),
                    ..Default::default()
                },
                VmPoint {
                    stamp: "20261108-231112".into(),
                    complete: Some(false),
                    ..Default::default()
                },
            ],
        });
        i.mirrors.groups.push(MirrorGroup {
            key: "gitea/example".into(),
            repos: vec![Mirror {
                path: "gitea/example/tool-pxe.git".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        i.ha.commits.push(HaCommit {
            rev: REV.into(),
            time: 0,
            subject: "s".into(),
        });
        i.ca.push(CaBackup {
            file: "ucm_backup_20261114_174646.ucmbkp".into(),
            time: 0,
            bytes: Some(1),
        });
        i.engine.listed = true;
        i.engine.snapshots = vec![
            "20261116-005413_CertManager".into(),
            "20261116-011729_Netbox".into(),
        ];
        i.engine
            .disks
            .insert("20261116-011729_Netbox".into(), vec!["disk0".into()]);
        i.engine.workers = vec!["worker-a".into()];
        i
    }

    fn req(a: Action) -> Request {
        Request {
            id: "20261115T231500-a1b2c3".into(),
            requested_by: "t".into(),
            actor: None,
            requested_at: crate::timefmt::now(),
            action: a,
        }
    }

    #[test]
    fn validated_recovery_points_keep_the_exact_inventory_keys() {
        use serde_json::json;

        let mut inventory = inv();
        let vm = "CertManager";
        let stamp = "20261115-110005";
        let older = "20261108-231112";
        let snapshot = "20261116-005413_CertManager";
        let media = "20261116-005413_cephfs-example";
        let mirror = "gitea/example/tool-pxe.git";
        let file = "ucm_backup_20261114_174646.ucmbkp";
        let archive = "vcsa-8.0.3.00900-20261025-130008.tar.enc";
        inventory.engine.snapshots.push(media.into());
        inventory.b2.vcenter.push(VcArchive {
            name: archive.into(),
            ..Default::default()
        });

        for (action, kind, key) in [
            (
                json!({"kind": "stage-vcenter", "archive": archive}),
                "vcenter",
                archive.into(),
            ),
            (
                json!({"kind": "verify-vm", "vm": vm, "point": older}),
                "vm",
                format!("{vm}|{older}"),
            ),
            (
                json!({"kind": "stage-vm", "vm": vm, "point": stamp}),
                "vm",
                format!("{vm}|{stamp}"),
            ),
            (
                json!({"kind": "engine-bootcheck-point", "snapshot": snapshot}),
                "engine",
                snapshot.into(),
            ),
            (
                json!({"kind": "engine-browse", "snapshot": snapshot, "disk": "disk0", "path": "/"}),
                "engine",
                snapshot.into(),
            ),
            (
                json!({"kind": "media", "task": {"op": "restore-kvm", "snapshot": snapshot}}),
                "engine",
                snapshot.into(),
            ),
            (
                json!({"kind": "engine-verify", "snapshot": media}),
                "media",
                media.into(),
            ),
            (
                json!({"kind": "media", "task": {"op": "restore", "snapshot": media, "file": "tree/item"}}),
                "media",
                media.into(),
            ),
            (
                json!({"kind": "bundle", "mirror": mirror}),
                "repo",
                mirror.into(),
            ),
            (
                json!({"kind": "ha-diff", "rev": REV, "path": "configuration.yaml"}),
                "ha",
                REV.into(),
            ),
            (
                json!({"kind": "ca-download", "file": file}),
                "ca",
                file.into(),
            ),
        ] {
            let request = req(serde_json::from_value(action).unwrap());
            let point = request.validated_recovery_point(&inventory).unwrap();
            assert_eq!(
                serde_json::to_value(point).unwrap(),
                json!({"kind": kind, "key": key})
            );
        }

        for invalid in [media, "20261117-030003_Unknown", "../not-a-point"] {
            let request = req(Action::EngineBootcheckPoint {
                snapshot: invalid.into(),
            });
            assert!(request.validated_recovery_point(&inventory).is_err());
        }
        let implicit = req(Action::EngineBootcheck { vm: vm.into() });
        assert_eq!(implicit.validated_recovery_point(&inventory), Ok(None));
        let invalid = req(Action::StageVm {
            vm: vm.into(),
            point: older.into(),
        });
        assert!(invalid.validated_recovery_point(&inventory).is_err());
        let latest = req(Action::EngineVerify {
            snapshot: "latest".into(),
        });
        assert!(latest.validated_recovery_point(&inventory).is_err());
    }

    #[test]
    fn workstation_recovery_point_contains_the_source_and_run_only() {
        use crate::workstation_ops::Task;

        let source = "example-workstation";
        let run = "20261115-110005-abcdef01";
        let restore = Action::Workstation {
            source: source.into(),
            task: Task::Restore {
                run: run.into(),
                paths: vec!["some/file".into()],
            },
        };
        assert_eq!(
            restore.recovery_point(),
            Some(RecoveryPoint::Tree(format!("{source}|{run}")))
        );
        let check = Action::Workstation {
            source: source.into(),
            task: Task::Check {},
        };
        assert_eq!(check.recovery_point(), None);
    }

    #[test]
    fn forge_confirmation_uses_the_submission_date_after_utc_midnight() {
        let at = crate::timefmt::now().div_euclid(86400) * 86400 - 1;
        let action = Action::PushForge {
            mirror: "gitea/example/tool-pxe.git".into(),
            confirm: forge_target("gitea/example/tool-pxe.git", at),
        };
        let mut request = req(action);
        request.requested_at = at;
        request.id = format!("{}T235959-a1b2c3", &crate::timefmt::stamp(at)[..8]);
        assert!(validate(&request, &inv()).is_ok());
    }

    #[test]
    fn ids() {
        assert!(id_ok("20261115T231500-a1b2c3"));
        for bad in [
            "20261115T231500-A1B2C3",
            "20261115T231500-a1b2c",
            "../../etc/passwd",
            "20261115T231500-a1b2c3x",
            "",
        ] {
            assert!(!id_ok(bad), "{bad}");
        }
    }

    #[test]
    fn ha_paths_refuse_traversal() {
        for good in [
            "automations.yaml",
            "packages/lights.yaml",
            "custom_components/x/manifest.json",
            "airgap-test.txt",
        ] {
            assert!(ha_path_ok(good), "{good}");
        }
        for bad in [
            "../etc/shadow",
            "packages/../../root/.ssh/authorized_keys",
            "/homeassistant/automations.yaml",
            "./automations.yaml",
            "a//b",
            "",
            ".airgap-rollback/x/automations.yaml",
            "a;rm -rf /",
            "$(id)",
            "a\nb",
            "a'b",
            " lead",
        ] {
            assert!(!ha_path_ok(bad), "{bad:?}");
        }
    }

    #[test]
    fn requests_against_inventory() {
        let i = inv();
        let ok = |a: Action| validate(&req(a), &i);
        assert!(
            ok(Action::Run {
                job: "backup-history".into()
            })
            .is_ok()
        );
        assert!(ok(Action::Run { job: "sshd".into() }).is_err());
        assert!(
            ok(Action::StageVm {
                vm: "CertManager".into(),
                point: "20261115-110005".into()
            })
            .is_ok()
        );
        // Only settled points accept verification. An incomplete image can be
        // diagnosed, but a transfer in progress must finish first.
        let mut pending = inv();
        pending.b2.vms[0].points[1].export_status = Some(crate::model::ExportStatus::Uploading);
        assert!(
            validate(
                &req(Action::VerifyVm {
                    vm: "CertManager".into(),
                    point: "20261108-231112".into()
                }),
                &pending
            )
            .is_err()
        );
        // An incomplete export is never staged or deployed, but may be verified.
        assert!(
            ok(Action::StageVm {
                vm: "CertManager".into(),
                point: "20261108-231112".into()
            })
            .is_err()
        );
        assert!(
            ok(Action::VerifyVm {
                vm: "CertManager".into(),
                point: "20261108-231112".into()
            })
            .is_ok()
        );
        assert!(
            ok(Action::StageVm {
                vm: "../CertManager".into(),
                point: "20261115-110005".into()
            })
            .is_err()
        );
        assert!(
            ok(Action::StageVm {
                vm: "zabbix".into(),
                point: "20261115-110005".into()
            })
            .is_err()
        );
        assert!(
            ok(Action::Bundle {
                mirror: "gitea/example/tool-pxe.git".into()
            })
            .is_ok()
        );
        assert!(
            ok(Action::Bundle {
                mirror: "gitea/example/../../../etc.git".into()
            })
            .is_err()
        );
        assert!(
            ok(Action::CaDownload {
                file: "ucm_backup_20261114_174646.ucmbkp".into()
            })
            .is_ok()
        );
        assert!(
            ok(Action::CaDownload {
                file: "../ucm_backup_20261114_174646.ucmbkp".into()
            })
            .is_err()
        );
        assert!(
            ok(Action::HaDiff {
                rev: REV.into(),
                path: "automations.yaml".into()
            })
            .is_ok()
        );
        assert!(
            ok(Action::HaDiff {
                rev: REV.into(),
                path: "../../etc/passwd".into()
            })
            .is_err()
        );
        assert!(
            ok(Action::HaDiff {
                rev: "HEAD".into(),
                path: "automations.yaml".into()
            })
            .is_err()
        );
        assert!(
            ok(Action::Discard {
                stage: "20261115T231500-a1b2c3".into()
            })
            .is_err()
        );
    }

    #[test]
    fn confirmations() {
        let i = inv();
        let deploy = |c: &str| Action::DeployVm {
            vm: "CertManager".into(),
            point: "20261115-110005".into(),
            confirm: c.into(),
        };
        assert!(validate(&req(deploy("CertManager-restored-20261115-110005")), &i).is_ok());
        assert!(validate(&req(deploy("CertManager")), &i).is_err());
        assert!(validate(&req(deploy("")), &i).is_err());
        let rb = |c: &str| Action::HaRollback {
            rev: REV.into(),
            path: "automations.yaml".into(),
            confirm: c.into(),
        };
        assert!(validate(&req(rb("automations.yaml")), &i).is_ok());
        assert!(validate(&req(rb("automations.yml")), &i).is_err());
        // Push to forge: the repository's name typed, and only a listed mirror.
        let push = |m: &str, c: &str| Action::PushForge {
            mirror: m.into(),
            confirm: c.into(),
        };
        assert!(validate(&req(push("gitea/example/tool-pxe.git", "tool-pxe")), &i).is_err());
        let target = format!(
            "tool-pxe-restored-{}",
            &crate::timefmt::stamp(crate::timefmt::now())[..8]
        );
        assert!(validate(&req(push("gitea/example/tool-pxe.git", &target)), &i).is_ok());
        for c in ["", "tool-pxe.git", "Tool-pxe", "gitea/example/tool-pxe.git"] {
            assert!(
                validate(&req(push("gitea/example/tool-pxe.git", c)), &i).is_err(),
                "{c:?}"
            );
        }
        assert!(validate(&req(push("gitea/example/other.git", "other")), &i).is_err());
        let r: Action =
            serde_json::from_str(r#"{"kind":"push-forge","mirror":"gitea/example/tool-pxe.git"}"#)
                .unwrap();
        assert!(validate(&req(r), &i).is_err());
        assert!(confirmation_ok(&Action::Run { job: "x".into() }));
    }

    /// The site file's VMs whose live fix needs the name typed: no confirmation, a wrong one or
    /// one in another case is refused here, and the engine refuses again without `--confirm`.
    #[test]
    fn a_live_fix_of_a_listed_vm_needs_its_name_typed() {
        let _site = crate::site::TestSite::new(Some(SITE));
        let mut i = inv();
        i.engine.snapshots.push("20261116-020000_vault".into());
        let fix = |c: &str| Action::EngineReadyFix {
            vm: "vault".into(),
            confirm: c.into(),
        };
        for c in ["", "Vault", "VAULT", "vault ", "Netbox"] {
            let e = validate(&req(fix(c)), &i).unwrap_err();
            assert!(e.contains("type vault"), "{c:?}: {e}");
        }
        assert!(validate(&req(fix("vault")), &i).is_ok());
        let r: Action =
            serde_json::from_str(r#"{"kind":"engine-ready-fix","vm":"vault"}"#).unwrap();
        assert!(validate(&req(r), &i).is_err());
        // Marking for conversion changes nothing in the guest and needs no typing.
        assert!(
            validate(
                &req(Action::EngineReadyMark {
                    vm: "vault".into(),
                    mark: "convert".into()
                }),
                &i
            )
            .is_ok()
        );
    }

    #[test]
    fn sqlite_engine_stage_requires_a_listed_vm_snapshot_disk_and_guest_file_path() {
        use crate::application::{Guest, Task};

        let mut inventory = inv();
        let snapshot = "20261116-005413_CertManager";
        let missing = "20261116-005230_CertManager";
        let media = "20261116-005413_cephfs-example";
        inventory.engine.snapshots.push(media.into());
        inventory
            .engine
            .disks
            .insert(snapshot.into(), vec!["disk0".into()]);
        let stage = |snapshot: &str, disk: &str, path: &str| {
            validate(
                &req(Action::ApplicationRecovery {
                    task: Task::Stage {
                        guest: Guest::Engine {
                            snapshot: snapshot.into(),
                            disk: disk.into(),
                            path: path.into(),
                        },
                    },
                }),
                &inventory,
            )
        };
        let database = "/var/lib/app/state.sqlite";
        assert!(stage(snapshot, "disk0", database).is_ok());
        assert_eq!(
            stage(missing, "disk0", database).unwrap_err(),
            format!("no engine snapshot {missing} in the store")
        );
        assert_eq!(
            stage(media, "disk0", database).unwrap_err(),
            "Choose a VMware snapshot for this operation"
        );
        assert_eq!(
            stage(snapshot, "disk1", database).unwrap_err(),
            format!("{snapshot} has no disk1")
        );
        assert_eq!(
            stage(snapshot, "disk0/../disk1", database).unwrap_err(),
            "disk must be disk0, disk1, ..."
        );
        for path in [
            "/",
            "var/lib/app/state.sqlite",
            "/var//state.sqlite",
            "/var/../state.sqlite",
            "/var/state.sqlite/",
        ] {
            assert_eq!(
                stage(snapshot, "disk0", path).unwrap_err(),
                "Choose a regular file in the selected guest disk.",
                "{path:?}"
            );
        }
    }

    #[test]
    fn engine_rollup_requires_the_exact_stored_vm_name_and_a_live_window() {
        let mut inventory = inv();
        let snapshot = "20261116-005413_CertManager";
        let media = "20261116-005413_cephfs-demo";
        inventory.engine.snapshots.push(media.into());
        let captured = crate::timefmt::parse_stamp("20261116-005413").unwrap();
        let check = |snapshot: &str, days, confirm: &str, at| {
            let mut r = req(Action::EngineRollup {
                snapshot: snapshot.into(),
                days,
                confirm: confirm.into(),
            });
            r.requested_at = at;
            r.validated_recovery_point(&inventory)
        };
        for days in [30, 90, 365] {
            let until = captured + i64::from(days) * 86400;
            assert_eq!(
                check(snapshot, days, snapshot, until - 1).unwrap(),
                Some(RecoveryPoint::Engine(snapshot.into()))
            );
            assert!(check(snapshot, days, snapshot, until).is_err());
        }
        for bad in ["latest", media, "20261116-005413_Absent"] {
            assert!(check(bad, 90, bad, captured).is_err());
        }
        assert!(check(snapshot, 90, "", captured).is_err());
        assert!(check(snapshot, 14, snapshot, captured).is_err());
        assert!(check(snapshot, 90, snapshot, captured - 1).is_err());
    }

    #[test]
    fn oci_restore_binds_a_local_point_to_the_current_confirmed_site_target() {
        let config = serde_json::json!({"version":1,"targets":{"lab":{
            "label":"OCI recovery lab","auth_home":"/var/lib/airgap/oci",
            "profile":"AIRGAP","tenancy":"ocid1.tenancy.oc1..aaaaaaaaaaaaaaaaaa",
            "compartment":"ocid1.compartment.oc1..aaaaaaaaaaaaaaaaaa","region":"us-ashburn-1",
            "availability_domain":"Abcd:IAD-AD-1","namespace":"labnamespace","bucket":"airgap-staging",
            "vcn":"ocid1.vcn.oc1.iad.aaaaaaaaaaaaaaaaaa","subnet":"ocid1.subnet.oc1.iad.aaaaaaaaaaaaaaaaaa",
            "shape":"VM.Standard.E5.Flex","ocpus":2,"memory_gib":8,"name_prefix":"recovery",
            "max_image_bytes":40000000000u64,"approved_vms":["CertManager"]
        }}});
        let revision = crate::oci_restore::Site::from_value(config.clone())
            .unwrap()
            .choices()[0]
            .revision
            .clone();
        let site_file = serde_json::json!({"engine":{"oci_restore":config}}).to_string();
        let _site = crate::site::TestSite::new(Some(&site_file));
        let snapshot = "20261116-005413_CertManager";
        let action = |point: &str, rev: &str, confirm: &str| Action::EngineRestoreOci {
            snapshot: point.into(),
            target: "lab".into(),
            name: "recovery-demo".into(),
            revision: rev.into(),
            confirm: confirm.into(),
        };
        let i = inv();
        let confirm = "RESTORE recovery-demo TO lab";
        let valid = req(action(snapshot, &revision, confirm));
        assert!(matches!(
            valid.validated_recovery_point(&i).unwrap(),
            Some(RecoveryPoint::Engine(point)) if point == snapshot
        ));
        assert!(
            validate(
                &req(action(snapshot, &revision, "RESTORE different TO lab")),
                &i
            )
            .is_err()
        );
        assert!(validate(&req(action(snapshot, "stale", confirm)), &i).is_err());
        assert!(
            validate(
                &req(action("20261116-005414_CertManager", &revision, confirm)),
                &i
            )
            .is_err()
        );
    }

    #[test]
    fn engine_actions_against_inventory() {
        let _site = crate::site::TestSite::new(Some(SITE));
        let i = inv();
        let ok = |a: Action| validate(&req(a), &i);
        let snap = "20261116-005413_CertManager";
        let browse = |s: &str, d: &str, p: &str| Action::EngineBrowse {
            snapshot: s.into(),
            disk: d.into(),
            path: p.into(),
        };
        let fetch = |s: &str, d: &str, p: &str| Action::EngineFetch {
            snapshot: s.into(),
            disk: d.into(),
            path: p.into(),
        };
        // Backups: a VM the image job covers or one with engine snapshots.
        assert!(
            ok(Action::EngineBackup {
                options: Default::default(),
                vm: "CertManager".into()
            })
            .is_ok()
        );
        assert!(
            ok(Action::EngineBackup {
                options: Default::default(),
                vm: "Netbox".into()
            })
            .is_ok()
        );
        for vm in ["zabbix", "../CertManager", "-x", "a b", ""] {
            assert!(
                ok(Action::EngineBackup {
                    vm: vm.into(),
                    options: Default::default()
                })
                .is_err(),
                "{vm}"
            );
        }
        // Enabling CBT: the same VMs, and nothing else reaches the engine's argument list.
        assert!(
            ok(Action::EnableCbt {
                vm: "CertManager".into()
            })
            .is_ok()
        );
        for vm in ["zabbix", "../CertManager", "-x", "--vms", "a b", ""] {
            assert!(ok(Action::EnableCbt { vm: vm.into() }).is_err(), "{vm}");
        }
        // Verify, unmount: a snapshot in the store.
        assert!(
            ok(Action::EngineVerify {
                snapshot: snap.into()
            })
            .is_ok()
        );
        for s in [
            "20261116-005230_CertManager",
            "20261116-005413_CertManager/../x",
            "latest",
            "20261116-005413_",
            "2026111-005413_CertManager",
        ] {
            assert!(
                ok(Action::EngineVerify { snapshot: s.into() }).is_err(),
                "{s}"
            );
            assert!(
                ok(Action::EngineUnmount { snapshot: s.into() }).is_err(),
                "{s}"
            );
        }
        assert!(
            ok(Action::EngineUnmount {
                snapshot: snap.into()
            })
            .is_ok()
        );
        // Browse and fetch: a listed snapshot, a disk it has, a plain absolute guest path.
        assert!(ok(browse(snap, "disk0", "/")).is_ok());
        assert!(ok(browse(snap, "disk0", "/etc/netplan")).is_ok());
        assert!(
            ok(browse(snap, "disk1", "/")).is_ok(),
            "disks unknown: the engine decides"
        );
        assert!(ok(browse("20261116-011729_Netbox", "disk1", "/")).is_err());
        for p in ["etc", "/etc/../..", "/../../etc/shadow", "/etc/", "/a\nb"] {
            assert!(ok(browse(snap, "disk0", p)).is_err(), "{p:?}");
            assert!(ok(fetch(snap, "disk0", p)).is_err(), "{p:?}");
        }
        for d in ["disk", "disk100", "sda", "disk0/../x", "../disk0"] {
            assert!(ok(browse(snap, d, "/")).is_err(), "{d}");
        }
        assert!(ok(fetch(snap, "disk0", "/etc/hostname")).is_ok());
        assert!(ok(fetch(snap, "disk0", "/")).is_err());
        assert!(
            ok(fetch(
                "20261116-005230_CertManager",
                "disk0",
                "/etc/hostname"
            ))
            .is_err()
        );
        // Boot checks: a VM with an engine snapshot.
        assert!(
            ok(Action::EngineBootcheck {
                vm: "Netbox".into()
            })
            .is_ok()
        );
        assert!(
            ok(Action::EngineBootcheck {
                vm: "zabbix".into()
            })
            .is_err()
        );
        // Restores and instant recovery: a snapshot in the store; keep and stop: a VM with one.
        assert!(
            ok(Action::EngineRestore {
                snapshot: "20261116-011729_Netbox".into()
            })
            .is_ok()
        );
        assert!(
            ok(Action::EngineInstant {
                host: None,
                snapshot: "20261116-011729_Netbox".into()
            })
            .is_ok()
        );
        for vm in ["zabbix", "-x", "--vms", "../Netbox", ""] {
            assert!(
                ok(Action::EngineInstantKeep { vm: vm.into() }).is_err(),
                "{vm}"
            );
            assert!(
                ok(Action::EngineInstantStop { vm: vm.into() }).is_err(),
                "{vm}"
            );
        }
        assert!(
            ok(Action::EngineInstantStop {
                vm: "Netbox".into()
            })
            .is_ok()
        );
        for s in [
            "",
            "-x",
            "../20261116-070000_Netbox",
            "20261116-070000_zabbix",
        ] {
            assert!(
                ok(Action::EngineRestore { snapshot: s.into() }).is_err(),
                "{s}"
            );
            assert!(
                ok(Action::EngineInstant {
                    snapshot: s.into(),
                    host: None
                })
                .is_err(),
                "{s}"
            );
        }
        // Readiness: a VM with an engine snapshot, and a name that cannot become an option.
        assert!(
            ok(Action::EngineReadiness {
                vm: "Netbox".into()
            })
            .is_ok()
        );
        for vm in ["zabbix", "-x", "--vms", "../Netbox", ""] {
            assert!(
                ok(Action::EngineReadiness { vm: vm.into() }).is_err(),
                "{vm}"
            );
        }
        // Make ready: a live fix or a conversion mark, for a VM with an engine snapshot.
        let fix = |vm: &str, c: &str| Action::EngineReadyFix {
            vm: vm.into(),
            confirm: c.into(),
        };
        assert!(ok(fix("Netbox", "")).is_ok());
        assert!(ok(fix("zabbix", "")).is_err());
        assert!(ok(fix("--vms", "")).is_err());
        let mark = |vm: &str, m: &str| Action::EngineReadyMark {
            vm: vm.into(),
            mark: m.into(),
        };
        assert!(ok(mark("Netbox", "convert")).is_ok());
        assert!(ok(mark("Netbox", "none")).is_ok());
        assert!(ok(mark("Netbox", "--confirm")).is_err());
        assert!(ok(mark("zabbix", "convert")).is_err());
        // A request without `confirm` (any VM not listed) parses.
        let r: Action =
            serde_json::from_str(r#"{"kind":"engine-ready-fix","vm":"Netbox"}"#).unwrap();
        assert_eq!(r, fix("Netbox", ""));
        // Worker self-tests: a deployed remote worker, or all of them when any exists.
        assert!(
            ok(Action::WorkerTest {
                worker: "worker-a".into()
            })
            .is_ok()
        );
        assert!(
            ok(Action::WorkerTest {
                worker: "all".into()
            })
            .is_ok()
        );
        assert!(
            ok(Action::WorkerTest {
                worker: "cpu".into()
            })
            .is_err()
        );
        assert!(
            ok(Action::WorkerTest {
                worker: "worker-b".into()
            })
            .is_err()
        );
        let none = Inventory::default();
        assert!(
            validate(
                &req(Action::WorkerTest {
                    worker: "all".into()
                }),
                &none
            )
            .is_err()
        );
        // None of them asks for a typed confirmation.
        assert!(expected_confirmation(&browse(snap, "disk0", "/")).is_none());
    }

    #[test]
    fn disks_and_snapshots() {
        assert!(disk_ok("disk0") && disk_ok("disk12"));
        assert!(!disk_ok("disk") && !disk_ok("disk123") && !disk_ok("disk-1"));
        assert!(snapshot_ok("20261116-005413_zz-airgap.x_y"));
        assert!(snapshot_ok("20261116-005413__archived"));
        assert!(!snapshot_ok("20261116-005413_-option"));
        assert!(!snapshot_ok("20261116-005413_.hidden"));
        assert!(!snapshot_ok("20261116-005413_.."));
        assert!(!snapshot_ok("20261116-005413_a/b"));
    }

    #[test]
    fn unknown_fields_refused() {
        let t = r#"{"id":"20261115T231500-a1b2c3","requested_by":"x","requested_at":0,"action":{"kind":"run","job":"heartbeat","extra":1}}"#;
        assert!(serde_json::from_str::<Request>(t).is_err());
    }
}
