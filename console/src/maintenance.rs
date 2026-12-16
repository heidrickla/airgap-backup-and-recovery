//! Fixed operator actions for the local backup server.
pub(crate) mod updates;

use crate::act::{Log, stream_observe, stream_redacted};
use crate::model::Inventory;
use crate::paths::{ENGINE_BIN, ENGINE_STATE};
use crate::sys;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::net::IpAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Task {
    StoreInit {},
    StoreList {},
    StoreVerify {},
    StoreGc {},
    Mounts {},
    BenchHash {},
    GpuAdapters {},
    Proxies {},
    ProxyEnsure {
        host: String,
    },
    ProxyCleanup {},
    Cleanup {},
    ReconcileDryRun {},
    Reconcile {},
    ReconcileSweep {},
    RestoreGuardCheck {
        vm: String,
    },
    TestAlertDelivery {},
    UpdateNow {},
    UpdateSchedule {
        schedule: Option<crate::timers::Schedule>,
        enabled: bool,
        revision: String,
    },
    RunJob {
        job: String,
    },
}

const LOCAL_JOBS: &[(&str, &str)] = &[
    ("airgap-engine-backup", "Back up configured VMs"),
    ("airgap-engine-bootcheck", "Boot-check configured VMs"),
    ("airgap-engine-offsite", "Copy the VM store offsite"),
    ("airgap-engine-worker-test", "Test all hash workers"),
    (
        "airgap-engine-tree-backup",
        "Back up this server's configured ZFS trees",
    ),
    (
        "airgap-engine-tree-scrub",
        "Scrub this server's latest workstation point",
    ),
    ("gitea-backup", "Back up Forge"),
    ("gitea-backup-offsite", "Copy the Forge backup offsite"),
    ("openbao-store-backup", "Back up the Vault store"),
    (
        "ucm-backup-offsite",
        "Copy the certificate manager backup offsite",
    ),
    ("airgap-b2-metrics", "Refresh B2 metrics"),
    ("airgap-inventory", "Refresh backup inventory"),
];

impl Task {
    fn description(&self) -> (&str, &str, &str) {
        match self {
            Self::StoreInit {} => (
                "Store",
                "Initialize store",
                "Create the repository and its encryption key on the backup disk.",
            ),
            Self::StoreList {} => (
                "Store",
                "Refresh recovery points",
                "List the stored snapshots and refresh the engine's recovery-point index.",
            ),
            Self::StoreVerify {} => (
                "Store",
                "Verify whole store",
                "Re-read and authenticate every stored chunk and check every snapshot.",
            ),
            Self::StoreGc {} => (
                "Store",
                "Apply retention and collect garbage",
                "Apply retention and reclaim space after checking the remaining recovery points. The action reports any hold and its reason.",
            ),
            Self::Mounts {} => (
                "Store",
                "List active mounts",
                "Read the engine's active mounts and refresh their state.",
            ),
            Self::BenchHash {} => (
                "Diagnostics",
                "Benchmark hashing",
                "Measure local hashing and every available remote worker.",
            ),
            Self::GpuAdapters {} => (
                "Diagnostics",
                "List GPU adapters",
                "Show the adapters this engine build can open.",
            ),
            Self::Proxies {} => (
                "Proxies",
                "Refresh proxy status",
                "Read the configured vCenter's proxy state.",
            ),
            Self::ProxyEnsure { .. } => (
                "Proxies",
                "Deploy or update proxy",
                "Deploy, update and test the selected host's proxy, then run proxy cleanup.",
            ),
            Self::ProxyCleanup {} => (
                "Proxies",
                "Clean up proxies",
                "Detach foreign disks and power off the backup proxies.",
            ),
            Self::Cleanup {} => (
                "Cleanup",
                "Clean stale engine resources",
                "Clean up stale engine VMs, mounts and proxy disks outside the journal.",
            ),
            Self::ReconcileDryRun {} => (
                "Cleanup",
                "Preview journal reconciliation",
                "List each interrupted job and the resources reconciliation would remove.",
            ),
            Self::Reconcile {} => (
                "Cleanup",
                "Reconcile interrupted jobs",
                "Remove resources recorded as held by interrupted jobs.",
            ),
            Self::ReconcileSweep {} => (
                "Cleanup",
                "Reconcile and sweep",
                "Reconcile interrupted jobs and remove stale resources found outside the journal.",
            ),
            Self::RestoreGuardCheck { .. } => (
                "Diagnostics",
                "Check restore write guard",
                "Test whether the engine would refuse writing to each disk of the selected live VM.",
            ),
            Self::TestAlertDelivery {} => (
                "Diagnostics",
                "Test alert delivery",
                "Send one test email to the backup server's configured alert recipient.",
            ),
            Self::UpdateNow {} => (
                "Software",
                "Check and install updates",
                "Apply the enrolled host policy when backups are idle. The console may reconnect.",
            ),
            Self::UpdateSchedule { .. } => (
                "Software",
                "Change update schedule",
                "Set the maintenance window for this enrolled server.",
            ),
            Self::RunJob { job } => (
                "Jobs",
                job_label(job).unwrap_or("Run job"),
                "Start the installed local systemd service. Follow completion in its job history.",
            ),
        }
    }

    pub fn summary(&self) -> String {
        self.description().1.into()
    }

    pub fn confirmation(&self) -> Option<String> {
        match self {
            Self::StoreInit {} => Some("INITIALIZE STORE"),
            Self::StoreGc {} => Some("COLLECT GARBAGE"),
            Self::ProxyCleanup {} => Some("CLEAN PROXIES"),
            Self::Cleanup {} => Some("CLEANUP"),
            Self::Reconcile {} => Some("RECONCILE"),
            Self::ReconcileSweep {} => Some("SWEEP"),
            Self::TestAlertDelivery {} => Some("SEND TEST ALERT"),
            Self::UpdateNow {} => Some("INSTALL UPDATES"),
            Self::UpdateSchedule { .. } => Some("CHANGE SCHEDULE"),
            _ => None,
        }
        .map(str::to_string)
    }

    fn engine_args(&self) -> Option<Vec<&str>> {
        Some(match self {
            Self::StoreInit {} => vec!["init"],
            Self::StoreList {} => vec!["list"],
            Self::StoreVerify {} => vec!["verify"],
            Self::StoreGc {} => vec!["gc"],
            Self::Mounts {} => vec!["mounts"],
            Self::BenchHash {} => vec!["bench-hash"],
            Self::GpuAdapters {} => vec!["gpu-adapters"],
            Self::Proxies {} => vec!["proxies"],
            Self::ProxyEnsure { host } => vec!["proxy-ensure", host],
            Self::ProxyCleanup {} => vec!["proxy-cleanup"],
            Self::Cleanup {} => vec!["cleanup"],
            Self::ReconcileDryRun {} => vec!["reconcile", "--dry-run"],
            Self::Reconcile {} => vec!["reconcile"],
            Self::ReconcileSweep {} => vec!["reconcile", "--sweep"],
            Self::RestoreGuardCheck { vm } => vec!["restore-guard-check", vm],
            Self::RunJob { .. }
            | Self::TestAlertDelivery {}
            | Self::UpdateNow {}
            | Self::UpdateSchedule { .. } => return None,
        })
    }

    pub fn validate(&self, inv: &Inventory) -> Result<(), String> {
        self.validate_with(&Catalog::read(inv))
    }

    fn validate_with(&self, catalog: &Catalog) -> Result<(), String> {
        if matches!(self, Self::UpdateNow {} | Self::UpdateSchedule { .. }) {
            return updates::validate(self);
        }
        if matches!(self, Self::TestAlertDelivery {}) {
            return Ok(());
        }
        if let Self::RunJob { job } = self {
            if job_label(job).is_none() {
                return Err("Unknown maintenance job.".into());
            }
            return if unit_file_exists(job) {
                Ok(())
            } else {
                Err("The service is not installed on this backup server.".into())
            };
        }
        if !catalog.engine {
            return Err("The Airgap engine is not installed on this server.".into());
        }
        match self {
            Self::StoreInit {} if !catalog.backup_disk => {
                Err("Check that the local backup disk is mounted once, writable and accessible.".into())
            }
            Self::StoreInit {} if catalog.store_in_use => {
                Err("The store path is in use or cannot be inspected. Check the repository and its permissions.".into())
            }
            Self::GpuAdapters {} if !catalog.gpu_device => {
                Err("No local GPU render device was detected.".into())
            }
            Self::ProxyEnsure { host } if host == "all" && !catalog.hosts.is_empty() => Ok(()),
            Self::ProxyEnsure { host } if !catalog.hosts.contains(host) => {
                Err("Select a host from the configured vCenter's inventory.".into())
            }
            Self::RestoreGuardCheck { vm } if !catalog.vms.contains(vm) => {
                Err("Select a VM from the configured vCenter's inventory.".into())
            }
            _ => Ok(()),
        }
    }

    pub fn execute(&self, log: &mut Log) -> Result<String, String> {
        if matches!(self, Self::UpdateNow {} | Self::UpdateSchedule { .. }) {
            return updates::execute(self);
        }
        if matches!(self, Self::TestAlertDelivery {}) {
            return crate::alertmail::test_delivery();
        }
        if let Self::RunJob { job } = self {
            return start_job(job);
        }
        // The engine repeats the checks under its lock for both CLI and Console callers.
        if matches!(self, Self::StoreInit {}) && (!backup_disk_mounted() || store_in_use()) {
            return Err(
                "Store initialization requires a mounted backup disk and an unused store path."
                    .into(),
            );
        }
        let args = self
            .engine_args()
            .ok_or("No engine command for this action.")?;
        let mut command = sys::cmd(ENGINE_BIN)?;
        command.args(args);
        let secrets = sys::cred_values()?;
        if matches!(self, Self::StoreGc {}) {
            return run_gc(&mut command, log, &secrets);
        }
        if matches!(self, Self::GpuAdapters {}) {
            let result = command
                .stdin(Stdio::null())
                .output()
                .map_err(|e| e.to_string())?;
            if !result.status.success() {
                return Err("GPU adapter enumeration failed.".into());
            }
            let output = String::from_utf8_lossy(&result.stdout);
            if output.trim() == "built without the gpu feature" {
                return Err("This engine build has no GPU support.".into());
            }
            if output.trim().is_empty() {
                return Err("The engine found no available GPU adapters.".into());
            }
            for line in output.lines() {
                log.line(&crate::alertmail::scrub(line, &secrets));
            }
        } else {
            stream_redacted(&mut command, log, &secrets)?;
        }
        Ok(format!("{} finished", self.summary()))
    }
}

fn run_gc(command: &mut Command, log: &mut Log, secrets: &[String]) -> Result<String, String> {
    let mut outcome = None;
    stream_observe(command, log, secrets, |line| {
        if let Ok(report) = serde_json::from_str::<Value>(line) {
            outcome = crate::health::retention_result(&report);
        }
    })?;
    outcome
        .unwrap_or_else(|| {
            Err("GC outcome unavailable. The engine returned no readable report.".into())
        })
        .map(|message| crate::alertmail::scrub(&message, secrets))
        .map_err(|message| crate::alertmail::scrub(&message, secrets))
}

fn job_label(job: &str) -> Option<&str> {
    LOCAL_JOBS
        .iter()
        .find_map(|(id, label)| (*id == job).then_some(*label))
        .or_else(|| crate::validate::RUNNABLE_JOBS.contains(&job).then_some(job))
}

pub(crate) fn unit_file_exists(job: &str) -> bool {
    [
        "/etc/systemd/system",
        "/run/systemd/system",
        "/run/systemd/generator",
        "/usr/local/lib/systemd/system",
        "/usr/lib/systemd/system",
        "/lib/systemd/system",
    ]
    .iter()
    .any(|dir| Path::new(dir).join(format!("{job}.service")).is_file())
}

fn start_job(job: &str) -> Result<String, String> {
    let label = job_label(job).ok_or("Unknown maintenance job.")?;
    submit(job, label)
}

pub(crate) fn submit(job: &str, label: &str) -> Result<String, String> {
    let unit = format!("{job}.service");
    let shown = sys::cmd("systemctl")?
        .args(["show", "-p", "LoadState", "-p", "ActiveState", &unit])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if !shown.status.success() {
        return Err(format!("Could not read service state for {unit}."));
    }
    let text = String::from_utf8_lossy(&shown.stdout);
    let running = service_running(&text)?;
    if running {
        return Ok(format!("{label} is already running."));
    }
    let status = sys::cmd("systemctl")?
        .args(["start", "--no-block", "--job-mode=fail", &unit])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!("Could not request the start of {unit}."));
    }
    Ok(format!(
        "{label} requested. Follow the service for its result."
    ))
}

fn service_running(shown: &str) -> Result<bool, String> {
    if !shown.lines().any(|line| line == "LoadState=loaded") {
        return Err("The service is unavailable or masked.".into());
    }
    match shown
        .lines()
        .find_map(|line| line.strip_prefix("ActiveState="))
    {
        Some("active" | "activating" | "reloading" | "refreshing") => Ok(true),
        Some("inactive" | "failed") => Ok(false),
        _ => Err("The service is stopping or its status is unavailable.".into()),
    }
}

fn backup_disk_mounted() -> bool {
    crate::repository::find(crate::repository::LOCAL_ID)
        .and_then(|target| target.pin_mount())
        .is_ok()
}

fn store_in_use() -> bool {
    !matches!(crate::repository::selection(), Ok(None))
        || !matches!(
            crate::repository::unused_store(Path::new(crate::repository::DEFAULT_ROOT)),
            Ok(true)
        )
}

fn vm_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with(['-', '.'])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

#[derive(Default)]
struct Catalog {
    engine: bool,
    backup_disk: bool,
    store_in_use: bool,
    gpu_device: bool,
    hosts: BTreeSet<String>,
    vms: BTreeSet<String>,
}

impl Catalog {
    fn read(inv: &Inventory) -> Self {
        let vc = fs::read(Path::new(ENGINE_STATE).join("vcenter.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .unwrap_or_default();
        let hosts = vc["hosts"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(_, h)| h["path"].as_str()?.rsplit('/').next())
            .filter(|host| host.parse::<IpAddr>().is_ok())
            .map(str::to_owned)
            .collect();
        let vms = vc["vms"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(name, vm)| vm_name_ok(name) && vm["missing"].as_bool() != Some(true))
            .map(|(name, _)| name.clone())
            .collect();
        Self {
            engine: fs::metadata(ENGINE_BIN)
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0),
            backup_disk: backup_disk_mounted(),
            store_in_use: inv.engine.listed || store_in_use(),
            gpu_device: fs::read_dir("/sys/class/drm").is_ok_and(|mut entries| {
                entries.any(|e| {
                    e.is_ok_and(|e| e.file_name().to_string_lossy().starts_with("renderD"))
                })
            }) || fs::read_dir("/proc/driver/nvidia/gpus")
                .is_ok_and(|mut entries| entries.next().is_some()),
            hosts,
            vms,
        }
    }
}

pub fn known_host(inv: &Inventory, host: &str) -> bool {
    Catalog::read(inv).hosts.contains(host)
}

pub fn menu(inv: &Inventory) -> Value {
    let catalog = Catalog::read(inv);
    let tasks = [
        Task::StoreInit {},
        Task::StoreList {},
        Task::StoreVerify {},
        Task::StoreGc {},
        Task::Mounts {},
        Task::BenchHash {},
        Task::GpuAdapters {},
        Task::TestAlertDelivery {},
        Task::Proxies {},
        Task::ProxyCleanup {},
        Task::Cleanup {},
        Task::ReconcileDryRun {},
        Task::Reconcile {},
        Task::ReconcileSweep {},
        Task::ProxyEnsure { host: "all".into() },
    ]
    .into_iter()
    .chain(
        catalog
            .hosts
            .iter()
            .map(|host| Task::ProxyEnsure { host: host.clone() }),
    )
    .chain(
        catalog
            .vms
            .iter()
            .map(|vm| Task::RestoreGuardCheck { vm: vm.clone() }),
    )
    .chain(
        LOCAL_JOBS
            .iter()
            .map(|(job, _)| Task::RunJob { job: (*job).into() }),
    )
    .chain(
        crate::validate::RUNNABLE_JOBS
            .iter()
            .filter(|job| unit_file_exists(job))
            .map(|job| Task::RunJob { job: (*job).into() }),
    );
    Value::Array(
        tasks.map(|task| {
            let (group, label, detail) = task.description();
            let label = match &task {
                Task::ProxyEnsure { host } => format!("{label} on {host}"),
                Task::RestoreGuardCheck { vm } => format!("{label} for {vm}"),
                _ => label.into(),
            };
            let disabled = task.validate_with(&catalog).err();
            let confirm = task.confirmation();
            json!({"task": task, "group": group, "label": label, "detail": detail, "confirm": confirm, "disabled": disabled})
        }).collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maintenance_task_round_trips_and_rejects_extra_fields() {
        let task = Task::ProxyEnsure {
            host: "192.0.2.1".into(),
        };
        assert_eq!(
            serde_json::to_value(&task).unwrap(),
            json!({"op":"proxy-ensure","host":"192.0.2.1"})
        );
        assert_eq!(
            serde_json::from_value::<Task>(serde_json::to_value(&task).unwrap()).unwrap(),
            task
        );
        assert!(
            serde_json::from_value::<Task>(json!({"op":"store-gc","argument":"arbitrary"}))
                .is_err()
        );
        assert!(serde_json::from_value::<Task>(json!({"op":"shell"})).is_err());
    }

    #[test]
    fn typed_confirmation_and_fixed_arguments() {
        assert_eq!(
            Task::StoreGc {}.confirmation().as_deref(),
            Some("COLLECT GARBAGE")
        );
        assert!(Task::Cleanup {}.confirmation().is_some());
        assert!(Task::ProxyCleanup {}.confirmation().is_some());
        assert!(Task::ReconcileSweep {}.confirmation().is_some());
        assert_eq!(
            Task::ReconcileDryRun {}.engine_args(),
            Some(vec!["reconcile", "--dry-run"])
        );
        assert_eq!(
            job_label("airgap-engine-offsite"),
            Some("Copy the VM store offsite")
        );
        assert_eq!(job_label(" arbitrary.service"), None);
    }

    #[test]
    fn gc_action_uses_the_report_even_when_the_engine_exits_zero() {
        let run = |stdout: &str| {
            let mut cmd = Command::new("sh");
            cmd.args([
                "-c",
                r#"printf '%s\n' 'diagnostic' "$1""#,
                "sample-gc",
                stdout,
            ]);
            run_gc(&mut cmd, &mut Log::journal(), &["example-secret".into()])
        };
        assert_eq!(
            run(
                r#"{"gc":{"blocked":{"snapshot":"old_vm","error":"required chunk missing example-secret"},"bytes_freed":0,"packs_deleted":0}}"#
            ),
            Err("GC blocked by snapshot old_vm. required chunk missing [redacted]".into())
        );
        assert_eq!(
            run(r#"{"gc":{"deferred":"an active mount holds the lock"},"rollup":null}"#),
            Err("GC deferred. an active mount holds the lock".into())
        );
        assert_eq!(
            run(r#"{"gc":{"bytes_freed":120,"packs_deleted":1}}"#),
            Ok("GC ran. 120 bytes freed, 1 pack deleted.".into())
        );
        assert_eq!(
            run(r#"{"gc":{"bytes_freed":0,"packs_deleted":0},"held":["old_vm"],"rollup":{"obsolete_points":1,"shared_chunks_kept":8,"authenticated_pack_indexes":2}}"#),
            Ok("GC ran. 0 bytes freed, 0 packs deleted, 1 obsolete recovery point, 8 shared chunks kept, 2 pack indexes authenticated. Keeping mounted recovery points old_vm.".into())
        );
        assert!(run("{}").unwrap_err().contains("outcome unavailable"));
    }

    #[test]
    fn alert_delivery_test_uses_the_reviewed_operations_menu_without_an_engine() {
        let task = Task::TestAlertDelivery {};
        assert!(task.validate_with(&Catalog::default()).is_ok());
        assert!(task.engine_args().is_none());
        let menu = menu(&Inventory::default());
        let row = menu
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["task"]["op"] == "test-alert-delivery")
            .unwrap();
        assert_eq!(row["task"], json!({"op":"test-alert-delivery"}));
        assert_eq!(row["confirm"], "SEND TEST ALERT");
        assert_eq!(row["group"], "Diagnostics");
        assert_eq!(row["label"], "Test alert delivery");
        assert!(row["disabled"].is_null());
        for field in ["to", "recipient", "subject", "body"] {
            let mut request = row["task"].clone();
            request[field] = json!("unreviewed");
            assert!(serde_json::from_value::<Task>(request).is_err());
        }
    }

    #[test]
    fn initialization_requires_a_mounted_and_unused_store() {
        let task = Task::StoreInit {};
        let mut catalog = Catalog {
            engine: true,
            ..Catalog::default()
        };
        assert!(task.validate_with(&catalog).is_err());
        catalog.backup_disk = true;
        assert!(task.validate_with(&catalog).is_ok());
        catalog.store_in_use = true;
        assert!(task.validate_with(&catalog).is_err());
    }

    #[test]
    fn targets_must_be_in_primary_inventory() {
        let catalog = Catalog {
            engine: true,
            hosts: BTreeSet::from(["192.0.2.1".into()]),
            vms: BTreeSet::from(["known-vm".into()]),
            ..Catalog::default()
        };
        assert!(
            Task::ProxyEnsure { host: "all".into() }
                .validate_with(&catalog)
                .is_ok()
        );
        assert!(
            Task::ProxyEnsure {
                host: "192.0.2.1".into()
            }
            .validate_with(&catalog)
            .is_ok()
        );
        assert!(
            Task::ProxyEnsure {
                host: "192.0.2.2".into()
            }
            .validate_with(&catalog)
            .is_err()
        );
        assert!(
            Task::RestoreGuardCheck {
                vm: "known-vm".into()
            }
            .validate_with(&catalog)
            .is_ok()
        );
        assert!(
            Task::RestoreGuardCheck {
                vm: "--unlisted".into()
            }
            .validate_with(&catalog)
            .is_err()
        );
    }

    #[test]
    fn active_services_are_not_restarted_and_masked_services_are_refused() {
        assert_eq!(
            service_running("ActiveState=activating\nLoadState=loaded"),
            Ok(true)
        );
        assert_eq!(
            service_running("LoadState=loaded\nActiveState=failed"),
            Ok(false)
        );
        assert!(service_running("LoadState=masked\nActiveState=inactive").is_err());
        assert!(service_running("LoadState=loaded\nActiveState=deactivating").is_err());
    }
}
