//! Dispatch workstation jobs through an administrator-installed SSH forced command.

mod full;
pub(crate) use full::launch as launch_full;

use crate::{sys, validate};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::process::{Command, ExitCode, ExitStatus, Stdio};

const SSH_COMMAND: &str = "airgap-workstation";
const SSH_CONFIG: &str = "/etc/airgap/inventory_ssh_config";
const BACKUP_UNIT: &str = "airgap-engine-tree-backup.service";
const SCRUB_UNIT: &str = "airgap-engine-tree-scrub.service";
const RESTORE_UNIT_PREFIX: &str = "airgap-workstation-restore-";
pub(crate) const REQUEST_UNIT_PREFIX: &str = "airgap-workstation-request@";

pub(crate) fn backup_request_template_installed() -> bool {
    crate::maintenance::unit_file_exists(REQUEST_UNIT_PREFIX)
}

pub(crate) fn full_request_template() -> Option<String> {
    full::installed().then(|| format!("{}observer.service", full::PREFIX))
}

pub(crate) fn active_backup_request_units() -> Vec<String> {
    system_command(SYSTEMCTL)
        .and_then(|mut cmd| {
            system_output(cmd.args([
                "--system",
                "--full",
                "--plain",
                "--no-pager",
                "--no-legend",
                "list-units",
                "--type=service",
                "--state=active,activating,reloading,deactivating",
                "airgap-workstation-request@*.service",
                "airgap-workstation-full@*.service",
            ]))
        })
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .map(|body| {
            body.lines()
                .filter_map(|line| line.split_ascii_whitespace().next())
                .filter(|unit| backup_request_id(unit).is_some())
                .take(16)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn backup_request_id(unit: &str) -> Option<&str> {
    unit.strip_prefix(REQUEST_UNIT_PREFIX)
        .and_then(|suffix| suffix.strip_suffix(".service"))
        .filter(|id| validate::id_ok(id))
        .or_else(|| full::unit_binding(unit).map(|(id, _)| id))
}
pub(crate) fn full_request_baseline(unit: &str) -> Option<&str> {
    full::unit_binding(unit).map(|(_, after)| after)
}

const RESTORE_ROOT: &str = "/var/lib/airgap-engine/workstation-restores";
const DISPATCH_ROOT: &str = "/run/airgap-workstation-requests";
const SYSTEMCTL: &str = "/usr/bin/systemctl";
const SYSTEMD_RUN: &str = "/usr/bin/systemd-run";
const MAX_REQUEST: u64 = 128 * 1024;
const MAX_REPLY: u64 = 1024;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Task {
    Backup {},
    Full { after: String, confirmation: String },
    Check {},
    Scrub {},
    Restore { run: String, paths: Vec<String> },
}

impl Task {
    pub fn validate(&self) -> Result<(), String> {
        if let Self::Full {
            after,
            confirmation,
        } = self
        {
            return if valid_run(after) && confirmation == after {
                Ok(())
            } else {
                Err("Type the exact latest committed workstation run to confirm an independent backup".into())
            };
        }
        let Self::Restore { run, paths } = self else {
            return Ok(());
        };
        if !valid_run(run) {
            return Err("Invalid workstation recovery point".into());
        }
        if paths.is_empty() || paths.len() > 16 {
            return Err("Select one to sixteen restore paths".into());
        }
        let mut distinct = BTreeSet::new();
        if paths
            .iter()
            .any(|path| !valid_path(path) || !distinct.insert(path))
        {
            return Err("Choose distinct, relative workstation restore paths".into());
        }
        Ok(())
    }
}

fn valid_run(run: &str) -> bool {
    let bytes = run.as_bytes();
    bytes.len() == 24
        && bytes[8] == b'-'
        && bytes[15] == b'-'
        && bytes[..8].iter().all(u8::is_ascii_digit)
        && bytes[9..15].iter().all(u8::is_ascii_digit)
        && bytes[16..]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}

fn valid_path(path: &str) -> bool {
    // Percent specifiers are reserved in systemd. Dollar expansion is disabled on the unit.
    path.len() <= 4096
        && !path.chars().any(char::is_control)
        && !path.contains('%')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
        && path != "--"
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    id: String,
    task: Task,
}

impl Request {
    fn decode(bytes: &[u8]) -> Result<Self, Refusal> {
        let request = serde_json::from_slice::<Self>(bytes).map_err(|_| Refusal::Invalid)?;
        if !validate::id_ok(&request.id) || request.task.validate().is_err() {
            return Err(Refusal::Invalid);
        }
        Ok(request)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "kebab-case", deny_unknown_fields)]
enum Receipt {
    Queued { id: String },
    FullQueued { id: String, after: String },
    Available { id: String },
    Refused { reason: Refusal },
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Refusal {
    Unauthorized,
    Invalid,
    Busy,
    Duplicate,
    BaselineReserved,
    UnsupportedFull,
    StaleBaseline,
    Unavailable,
    Unconfirmed,
}

impl Refusal {
    fn message(self) -> &'static str {
        match self {
            Self::Unauthorized => "Workstation SSH command is not authorized",
            Self::Invalid => "Workstation refused the request format",
            Self::Busy => "A workstation operation is already active or queued",
            Self::Duplicate => "This workstation request was already submitted",
            Self::BaselineReserved => {
                "An independent backup was already requested after this point"
            }
            Self::UnsupportedFull => "This workstation does not support independent backups yet",
            Self::StaleBaseline => {
                "The workstation has a different latest committed point. Refresh and review it again"
            }
            Self::Unavailable => "Workstation request prerequisites are unavailable",
            Self::Unconfirmed => "Could not confirm workstation queueing",
        }
    }
}

fn ssh_command(alias: &str) -> Result<Command, String> {
    if !validate::name_ok(alias, 100) {
        return Err("Invalid workstation SSH alias".into());
    }
    let mut command = sys::cmd("/usr/bin/timeout")?;
    command.env_clear().env("HOME", "/").args([
        "--kill-after=3s",
        "25s",
        "/usr/bin/ssh",
        "-F",
        SSH_CONFIG,
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "ConnectTimeout=8",
        "-o",
        "ClearAllForwardings=yes",
        "-o",
        "ForwardAgent=no",
        "-o",
        "PermitLocalCommand=no",
        "-o",
        "ControlPath=none",
        "-T",
        "--",
        alias,
        SSH_COMMAND,
    ]);
    Ok(command)
}

#[derive(Debug, PartialEq)]
pub(crate) enum DispatchError {
    NotQueued(String),
    Unknown,
}

impl DispatchError {
    pub(crate) fn message(self) -> String {
        match self {
            Self::NotQueued(message) => message,
            Self::Unknown => Refusal::Unconfirmed.message().into(),
        }
    }
}

pub fn send(alias: &str, id: &str, task: &Task) -> Result<String, String> {
    dispatch(alias, id, task).map_err(DispatchError::message)
}

pub(crate) fn dispatch(alias: &str, id: &str, task: &Task) -> Result<String, DispatchError> {
    use DispatchError::{NotQueued, Unknown};
    if !validate::id_ok(id) {
        return Err(NotQueued("Invalid workstation request ID".into()));
    }
    task.validate().map_err(NotQueued)?;
    let bytes = serde_json::to_vec(&Request {
        id: id.into(),
        task: task.clone(),
    })
    .map_err(|_| NotQueued("Could not encode workstation request".into()))?;
    if bytes.len() as u64 > MAX_REQUEST {
        return Err(NotQueued("Workstation request is too large".into()));
    }
    let mut command = ssh_command(alias).map_err(NotQueued)?;
    let (status, reply) = run(&mut command, Some(&bytes), MAX_REPLY).map_err(|_| Unknown)?;
    interpret(id, task, status.code(), &reply)
}

fn interpret(
    id: &str,
    task: &Task,
    code: Option<i32>,
    reply: &[u8],
) -> Result<String, DispatchError> {
    match (code, serde_json::from_slice(reply)) {
        (Some(0), Ok(Receipt::Available { id: saved })) if saved == id && matches!(task, Task::Check {}) => {
            Ok("The restricted command accepted the access check. The backup service and sealed credential files are present.".into())
        }
        (Some(0), Ok(Receipt::FullQueued { id: saved, after })) if saved == id
            && matches!(task, Task::Full { after: expected, .. } if expected == &after) => {
            Ok(format!("Independent workstation backup queued after {after}. Completion is pending."))
        }
        (Some(0), Ok(Receipt::Queued { id: saved })) if saved == id && !matches!(task, Task::Check {} | Task::Full { .. }) => {
            Ok("Workstation queued the request. Completion is pending.".into())
        }
        (Some(1), Ok(Receipt::Refused { reason: Refusal::Invalid }))
            if matches!(task, Task::Full { .. }) => Err(DispatchError::NotQueued(Refusal::UnsupportedFull.message().into())),
        // A duplicate ID or a lost systemd acknowledgement may mean the request already ran.
        (Some(1), Ok(Receipt::Refused { reason })) if !matches!(reason, Refusal::Unconfirmed | Refusal::Duplicate) => {
            Err(DispatchError::NotQueued(reason.message().into()))
        }
        _ => Err(DispatchError::Unknown),
    }
}

pub fn receive() -> ExitCode {
    let authorized = std::env::var("SSH_ORIGINAL_COMMAND").as_deref() == Ok(SSH_COMMAND)
        && fs::read_to_string("/proc/self/status").is_ok_and(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("Uid:"))
                .and_then(|ids| ids.split_whitespace().nth(1))
                == Some("0")
        });
    let result = if authorized {
        read_limit(io::stdin().lock(), MAX_REQUEST)
            .map_err(|_| Refusal::Invalid)
            .and_then(|bytes| Request::decode(&bytes))
            .and_then(|request| {
                let id = request.id.clone();
                if matches!(request.task, Task::Check {}) {
                    let mut cmd = system_command(SYSTEMCTL)?;
                    let loaded = system_output(cmd.args([
                        "show",
                        "-p",
                        "LoadState",
                        "--value",
                        BACKUP_UNIT,
                    ]))?;
                    if loaded != b"loaded\n"
                        || ["airgap-workstation-b2.json", "airgap-workstation-store-key"]
                            .iter()
                            .any(|key| {
                                !Path::new("/etc/airgap-engine/workstation-credentials")
                                    .join(key)
                                    .is_file()
                            })
                    {
                        return Err(Refusal::Unavailable);
                    }
                    Ok(Receipt::Available { id })
                } else {
                    enqueue(&request).map(|()| match request.task {
                        Task::Full { after, .. } => Receipt::FullQueued { id, after },
                        _ => Receipt::Queued { id },
                    })
                }
            })
    } else {
        Err(Refusal::Unauthorized)
    };
    let success = result.is_ok();
    let receipt = match result {
        Ok(receipt) => receipt,
        Err(reason) => Receipt::Refused { reason },
    };
    if serde_json::to_writer(io::stdout().lock(), &receipt).is_ok() && success {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn read_limit(reader: impl Read, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::other("response exceeds size limit"));
    }
    Ok(bytes)
}

fn run(
    command: &mut Command,
    input: Option<&[u8]>,
    limit: u64,
) -> io::Result<(ExitStatus, Vec<u8>)> {
    let mut child = command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let response = (|| {
        if let Some(input) = input {
            child
                .stdin
                .take()
                .ok_or_else(|| io::Error::other("missing child input"))?
                .write_all(input)?;
        }
        read_limit(
            child
                .stdout
                .take()
                .ok_or_else(|| io::Error::other("missing child output"))?,
            limit,
        )
    })();
    let status = child.wait()?;
    response.map(|bytes| (status, bytes))
}

fn private_dir(path: &Path) -> Result<(), Refusal> {
    for parent in path.ancestors().skip(1) {
        let metadata = fs::symlink_metadata(parent).map_err(|_| Refusal::Unavailable)?;
        if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            return Err(Refusal::Unavailable);
        }
    }
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(Refusal::Unavailable),
    }
    let metadata = fs::symlink_metadata(path).map_err(|_| Refusal::Unavailable)?;
    if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o077 != 0 {
        return Err(Refusal::Unavailable);
    }
    Ok(())
}

fn exclusive_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

fn system_command(path: &str) -> Result<Command, Refusal> {
    let mut command = sys::cmd("/usr/bin/timeout").map_err(|_| Refusal::Unavailable)?;
    command
        .env_clear()
        .env("LC_ALL", "C")
        .args(["--kill-after=2s", "5s", path]);
    Ok(command)
}

fn system_output(command: &mut Command) -> Result<Vec<u8>, Refusal> {
    let (status, output) = run(command, None, 128 * 1024).map_err(|_| Refusal::Unavailable)?;
    if !status.success() {
        return Err(Refusal::Unavailable);
    }
    Ok(output)
}

fn workstation_unit(unit: &str) -> bool {
    matches!(
        unit,
        BACKUP_UNIT | SCRUB_UNIT | "airgap-workstation-backup.service"
    ) || backup_request_id(unit).is_some()
        || unit.starts_with(RESTORE_UNIT_PREFIX) && unit.ends_with(".service")
}

fn ensure_idle() -> Result<(), Refusal> {
    let active = system_output(system_command(SYSTEMCTL)?.args([
        "--system",
        "--full",
        "--plain",
        "--no-pager",
        "--no-legend",
        "list-units",
        "--type=service",
        "--state=active,activating,reloading,deactivating",
    ]))?;
    let queued = system_output(system_command(SYSTEMCTL)?.args([
        "--system",
        "--full",
        "--plain",
        "--no-pager",
        "--no-legend",
        "list-jobs",
    ]))?;
    let has_unit = |bytes, column| {
        String::from_utf8_lossy(bytes)
            .lines()
            .filter_map(|line| line.split_ascii_whitespace().nth(column))
            .any(workstation_unit)
    };
    if has_unit(&active, 0) || has_unit(&queued, 1) {
        return Err(Refusal::Busy);
    }
    Ok(())
}

fn enqueue(request: &Request) -> Result<(), Refusal> {
    let dispatch = Path::new(DISPATCH_ROOT);
    private_dir(dispatch)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dispatch.join("dispatch.lock"))
        .map_err(|_| Refusal::Unavailable)?;
    lock.try_lock().map_err(|_| Refusal::Busy)?;
    ensure_idle()?;
    let mut command = match &request.task {
        Task::Check {} => return Err(Refusal::Invalid),
        Task::Full { after, .. } => {
            if !full::installed() {
                return Err(Refusal::UnsupportedFull);
            }
            let unit = full::unit(&request.id, after);
            let mut check = system_command(SYSTEMCTL)?;
            if system_output(check.args(["show", "-p", "LoadState", "--value", &unit]))?
                != b"loaded\n"
            {
                return Err(Refusal::UnsupportedFull);
            }
            if crate::progress::latest_workstation_commit().as_deref() != Some(after) {
                return Err(Refusal::StaleBaseline);
            }
            ensure_idle()?;
            let mut command = system_command(SYSTEMCTL)?;
            command.args([
                "--system",
                "--no-ask-password",
                "--no-block",
                "--job-mode=fail",
                "start",
                &unit,
            ]);
            command
        }
        Task::Backup {} | Task::Scrub {} => {
            let mut command = system_command(SYSTEMCTL)?;
            let unit = if matches!(request.task, Task::Scrub {}) {
                SCRUB_UNIT.to_owned()
            } else if backup_request_template_installed() {
                let instance = format!("{REQUEST_UNIT_PREFIX}{}.service", request.id);
                let mut check = system_command(SYSTEMCTL)?;
                if system_output(check.args(["show", "-p", "LoadState", "--value", &instance]))?
                    != b"loaded\n"
                {
                    return Err(Refusal::Unavailable);
                }
                instance
            } else {
                BACKUP_UNIT.to_owned()
            };
            command.args([
                "--system",
                "--no-ask-password",
                "--no-block",
                "--job-mode=fail",
                "start",
                &unit,
            ]);
            command
        }
        Task::Restore { run, paths } => {
            let stage = restore_stage(&request.id)?;
            restore_command(&request.id, run, paths, &stage)?
        }
    };
    // Reserve the ID before handing work to the manager. A lost reply must not replay it.
    exclusive_file(&dispatch.join(&request.id)).map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists {
            Refusal::Duplicate
        } else {
            Refusal::Unavailable
        }
    })?;
    if let Task::Full { after, .. } = &request.task {
        full::reserve(&request.id, after)?;
    }
    system_output(&mut command)
        .map(|_| ())
        .map_err(|_| Refusal::Unconfirmed)
}

fn restore_stage(id: &str) -> Result<std::path::PathBuf, Refusal> {
    let root = Path::new(RESTORE_ROOT);
    private_dir(root)?;
    let stage = root.join(id);
    DirBuilder::new()
        .mode(0o700)
        .create(&stage)
        .map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                Refusal::Duplicate
            } else {
                Refusal::Unavailable
            }
        })?;
    Ok(stage)
}

fn restore_command(
    id: &str,
    run: &str,
    paths: &[String],
    stage: &Path,
) -> Result<Command, Refusal> {
    let mut command = system_command(SYSTEMD_RUN)?;
    command
        .args([
            "--system",
            "--no-ask-password",
            "--no-block",
            "--expand-environment=no",
            "--service-type=exec",
            "--property=UMask=0077",
            "--property=NoNewPrivileges=yes",
            "--property=PrivateTmp=yes",
            "--property=ProtectSystem=strict",
            "--property=RuntimeMaxSec=12h",
            "--property=LoadCredentialEncrypted=airgap-workstation-b2.json:/etc/airgap-engine/workstation-credentials/airgap-workstation-b2.json",
            "--property=LoadCredentialEncrypted=airgap-workstation-store-key:/etc/airgap-engine/workstation-credentials/airgap-workstation-store-key",
        ])
        .arg(format!("--unit={RESTORE_UNIT_PREFIX}{id}.service"))
        .arg(format!("--property=ReadWritePaths={}", stage.display()))
        .args(["--", crate::paths::adapter_engine(), "tree-restore", run]);
    for (index, path) in paths.iter().enumerate() {
        let destination = stage.join(format!("selection-{}", index + 1));
        command.arg(path).arg(destination);
    }
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "20261213T050000-a1b2c3";
    const RUN: &str = "20261213-050000-a1b2c3d4";

    #[test]
    fn a_workstation_backup_instance_requires_the_closed_request_id() {
        assert_eq!(
            backup_request_id(&format!("{REQUEST_UNIT_PREFIX}{ID}.service")),
            Some(ID)
        );
        for unit in [
            "airgap-engine-tree-backup.service",
            "airgap-workstation-request@.service",
            "airgap-workstation-request@20261213T050000-a1b2c3.socket",
            "airgap-workstation-request@20261213T050000-aaaaaa.service.service",
        ] {
            assert!(backup_request_id(unit).is_none(), "{unit}");
        }
    }

    #[test]
    fn retry_only_definite_refusals_of_a_backup() {
        let task = Task::Backup {};
        let busy = br#"{"status":"refused","reason":"busy"}"#;
        assert!(matches!(
            interpret(ID, &task, Some(1), busy),
            Err(DispatchError::NotQueued(_))
        ));
        for response in ["duplicate", "unconfirmed"] {
            let bytes = format!(r#"{{"status":"refused","reason":"{response}"}}"#);
            assert_eq!(
                interpret(ID, &task, Some(1), bytes.as_bytes()),
                Err(DispatchError::Unknown)
            );
        }
        let reply = serde_json::to_vec(&Receipt::Queued { id: ID.into() }).unwrap();
        assert!(interpret(ID, &task, Some(0), &reply).is_ok());
        for (id, status, data) in [
            (ID, Some(255), busy.as_slice()),
            (ID, None, &[]),
            ("wrong", Some(0), &reply),
        ] {
            assert_eq!(
                interpret(id, &task, status, data),
                Err(DispatchError::Unknown)
            );
        }
    }

    #[test]
    fn request_round_trips_and_rejects_extra_fields() {
        let task = Task::Restore {
            run: RUN.into(),
            paths: vec![
                "projects/file with $dollars.txt".into(),
                "whole-root".into(),
            ],
        };
        let request = Request {
            id: ID.into(),
            task: task.clone(),
        };
        let bytes = serde_json::to_vec(&request).unwrap();
        assert_eq!(Request::decode(&bytes).unwrap().task, task);
        assert_eq!(
            serde_json::from_str::<Task>(r#"{"op":"backup"}"#).unwrap(),
            Task::Backup {}
        );
        for extra in [
            r#"{"op":"backup","unit":"other.service"}"#,
            r#"{"op":"scrub","options":[]}"#,
            r#"{"op":"restore","run":"x","paths":["root"],"destination":"/etc"}"#,
        ] {
            assert!(serde_json::from_str::<Task>(extra).is_err());
        }
        assert!(Request::decode(br#"{"id":"../../x","task":{"op":"backup"}}"#).is_err());
    }

    #[test]
    fn restore_rejects_traversal_substitution_and_ambiguity() {
        for path in [
            "",
            "/root/file",
            "root/../file",
            "root/./file",
            "root//file",
            "root/file/",
            "root/%n",
            "root/line\nbreak",
            "root/nul\0byte",
            "--",
        ] {
            assert!(
                Task::Restore {
                    run: RUN.into(),
                    paths: vec![path.into()]
                }
                .validate()
                .is_err()
            );
        }
        assert!(
            Task::Restore {
                run: RUN.into(),
                paths: vec!["root/path".into(), "root/path".into()],
            }
            .validate()
            .is_err()
        );
        assert!(
            Task::Restore {
                run: "../point".into(),
                paths: vec!["root".into()]
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn responses_have_a_fixed_receipt_and_a_hard_size_limit() {
        let payload = br#"{"status":"refused","reason":"busy","detail":"ignored"}"#;
        assert!(serde_json::from_slice::<Receipt>(payload).is_err());
        assert!(read_limit(payload.as_slice(), 4).is_err());
        assert!(workstation_unit("airgap-workstation-restore-foo.service"));
        assert!(!workstation_unit("airgap-inventory.service"));
    }

    #[test]
    fn restore_job_uses_literal_arguments_and_fixed_destinations() {
        let stage = Path::new(RESTORE_ROOT).join(ID);
        let selections = [
            "projects/file with ${dollars}.txt".into(),
            "whole-root".into(),
        ];
        let command = restore_command(ID, RUN, &selections, &stage).unwrap();
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        let boundary = args.iter().position(|arg| *arg == "--").unwrap();
        assert!(args[..boundary].contains(&"--expand-environment=no"));
        assert!(args[..boundary].contains(&"--property=ProtectSystem=strict"));
        assert_eq!(
            args[boundary + 1..],
            [
                crate::paths::adapter_engine(),
                "tree-restore",
                RUN,
                &selections[0],
                stage.join("selection-1").to_str().unwrap(),
                &selections[1],
                stage.join("selection-2").to_str().unwrap(),
            ]
        );
    }
}
