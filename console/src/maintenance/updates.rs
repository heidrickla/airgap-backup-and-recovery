//! A browser can schedule the installed updater, never supply a feed or a command.
use super::Task;
use crate::{repository, timers};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

const POLICY: &str = "/etc/airgap-updates/config.json";
const STATUS: &str = "/var/lib/airgap-updates/status.json";
const JOB: &str = "airgap-updates";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Receipt {
    schema: u32,
    role: Option<String>,
    state: String,
    message: String,
    started_at: i64,
    updated_at: i64,
    release_sequence: Option<u64>,
    os_applied: bool,
    reboot_required: Option<bool>,
}

impl Receipt {
    pub(crate) fn valid(&self, t: i64) -> bool {
        self.schema == 1
            && self.started_at > 0
            && self.updated_at >= self.started_at
            && self.updated_at <= t.saturating_add(60)
            && matches!(self.role.as_deref(), Some("server" | "worker") | None)
            && matches!(
                self.state.as_str(),
                "deferred"
                    | "updated"
                    | "updating"
                    | "failed"
                    | "no-update"
                    | "rolled-back"
                    | "interrupted"
                    | "recovery-required"
            )
            && !self.message.chars().any(char::is_control)
            && self.message.len() <= 1024
    }
    pub(crate) fn worker(&self, t: i64) -> bool {
        self.valid(t)
            && self.role.as_deref() == Some("worker")
            && !self.os_applied
            && self.reboot_required.is_none()
    }
}

pub(crate) fn receipt() -> Result<Option<Receipt>, String> {
    let mut bytes = Vec::new();
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(STATUS)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Cannot read the last update result.".into()),
    };
    let m = file
        .metadata()
        .map_err(|_| "Cannot inspect update status.")?;
    if !m.is_file() || m.uid() != 0 || m.mode() & 0o022 != 0 || m.len() > 8192 {
        return Err("The update result is not a small, root-controlled file.".into());
    }
    file.take(8193)
        .read_to_end(&mut bytes)
        .map_err(|_| "Cannot read update status.")?;
    serde_json::from_slice::<Receipt>(&bytes)
        .ok()
        .filter(|r| r.valid(crate::timefmt::now()))
        .map(Some)
        .ok_or_else(|| "Invalid or future-dated update result.".into())
}

fn revision(timer: &Value) -> String {
    let schedule = json!([
        timer["enabled"],
        timer["active"],
        timer["calendar"],
        timer["monotonic"],
        timer["jitter"]
    ]);
    repository::checksum(schedule.to_string().as_bytes())
}

pub(crate) fn view() -> Value {
    let enrolled = fs::symlink_metadata(POLICY)
        .is_ok_and(|m| m.is_file() && m.uid() == 0 && m.mode() & 0o022 == 0);
    let installed = super::unit_file_exists(JOB);
    let timer = if installed {
        timers::view(JOB)
    } else {
        Value::Null
    };
    let result = receipt();
    json!({"installed":installed, "enrolled":enrolled,"timer":timer,"revision":revision(&timer),
        "status":result.as_ref().ok(), "error":result.as_ref().err()})
}

pub(super) fn validate(task: &Task) -> Result<(), String> {
    let data = view();
    if data["installed"] != true || data["enrolled"] != true {
        return Err("Enroll this server with a local update policy first.".into());
    }
    if let Task::UpdateSchedule {
        revision, schedule, ..
    } = task
    {
        if data["timer"]["installed"] != true || data["revision"] != *revision {
            return Err("Reopen the current software update schedule before editing.".into());
        }
        if let Some(s) = schedule {
            timers::validate(s)?;
        }
    }
    Ok(())
}

pub(super) fn execute(task: &Task) -> Result<String, String> {
    validate(task)?;
    match task {
        Task::UpdateSchedule {
            enabled, schedule, ..
        } => {
            timers::apply(JOB, schedule.as_ref(), *enabled)?;
            Ok("Rechecked the software update schedule.".into())
        }
        Task::UpdateNow {} => {
            // Allow the action unit to finish before taking the exclusive window.
            if !Path::new(POLICY).is_file() {
                return Err("No local update policy.".into());
            }
            crate::sys::output(crate::sys::cmd("systemctl")?.args([
                "start",
                "--job-mode=fail",
                "airgap-updates-manual.timer",
            ]))?;
            Ok("Update check queued. Follow the result under Configuration.".into())
        }
        _ => Err("Unknown update action.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_edit_is_stable_across_refresh_and_rejects_a_changed_calendar() {
        let mut sample = json!({"enabled":true,"active":true,"calendar":["Sat *-*-* 12:00:00 UTC"],"next":"Saturday"});
        let before = revision(&sample);
        sample["next"] = json!("Following Saturday");
        assert_eq!(revision(&sample), before);
        sample["calendar"] = json!(["Sun *-*-* 12:00:00 UTC"]);
        assert_ne!(revision(&sample), before);
    }

    #[test]
    fn worker_receipts_never_describe_system_upgrades() {
        let mut r = Receipt {
            schema: 1,
            role: Some("worker".into()),
            state: "updated".into(),
            message: "Done".into(),
            started_at: 10,
            updated_at: 12,
            release_sequence: Some(2),
            os_applied: false,
            reboot_required: None,
        };
        assert!(r.worker(12));
        r.os_applied = true;
        assert!(!r.worker(12));
        r.os_applied = false;
        r.updated_at = 90;
        assert!(!r.valid(12));
        r.updated_at = 9;
        assert!(!r.valid(12));
    }

    #[test]
    fn update_controls_are_separate_from_service_jobs() {
        assert!(!crate::jobs::existing_timer(JOB));
        assert!(super::super::job_label(JOB).is_none());
        assert!(Task::UpdateNow {}.confirmation().is_some());
        assert!(
            serde_json::from_value::<Task>(json!({"op":"update-now","url":"https://example.org"}))
                .is_err()
        );
    }
}
