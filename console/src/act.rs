//! `airgap-console act <id>`, as root in `airgap-act@<id>.service`: carries out one request.

use crate::alertmail;
use crate::model::Inventory;
use crate::parse;
use crate::paths::*;
use crate::sys::{self, cmd, output};
use crate::timefmt::{self, now};
use crate::validate::{self, Action, RecoveryPoint, Request};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

/// Linux O_NOFOLLOW: a request path that is a link is refused rather than followed.
const O_NOFOLLOW: i32 = 0o400000;
const MAX_REQUEST: u64 = 64 * 1024;
const GIB: u64 = 1 << 30;

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct ActResult {
    pub id: String,
    pub kind: String,
    pub summary: String,
    pub requested_by: String,
    pub requested_at: i64,
    /// running, ok or failed.
    pub state: String,
    pub started: i64,
    pub finished: Option<i64>,
    pub message: String,
    /// File in the downloads folder, and the name it is offered under.
    pub download: Option<String>,
    pub download_name: Option<String>,
    pub stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_point: Option<RecoveryPoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<crate::destinations::recovery::Archive>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_operation: Option<crate::destinations::recovery::Operation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_setup: Option<serde_json::Value>,
    /// What a `connect` operation found or made, for the page. Never a secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect: Option<serde_json::Value>,
    /// Set while the running action waits for a login: what to ask for, never an answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awaiting_secret: Option<crate::connect::secret::Ask>,
    /// Refused at validation (bad input or a mistyped confirmation): shown in the log, never
    /// an alert, since nothing ran.
    #[serde(default)]
    pub refused: bool,
    /// A guest directory listed by the file browser.
    #[serde(default)]
    pub listing: Option<crate::browse::Listing>,
}

pub struct Log {
    file: Option<File>,
}

impl Log {
    pub fn journal() -> Self {
        Self { file: None }
    }
    #[cfg(test)]
    pub fn to(path: &Path) -> Self {
        Self {
            file: File::create(path).ok(),
        }
    }
    pub fn line(&mut self, s: &str) {
        println!("{s}");
        if let Some(f) = &mut self.file {
            let _ = writeln!(f, "{s}");
        }
    }
}

pub fn result_path(id: &str) -> String {
    format!("{RESULTS}/{id}.json")
}

pub fn log_path(id: &str) -> String {
    format!("{RESULTS}/{id}.log")
}

/// The inventory timer can run during a multi-hour restore. Never offer a
/// partially written directory for discard, and recheck before removal.
pub fn stage_finished(id: &str) -> bool {
    validate::id_ok(id)
        && std::fs::read(result_path(id))
            .ok()
            .and_then(|b| serde_json::from_slice::<ActResult>(&b).ok())
            .is_some_and(|r| {
                r.id == id && r.finished.is_some() && matches!(r.state.as_str(), "ok" | "failed")
            })
}

pub(crate) fn save(r: &ActResult) {
    let gid = sys::gid_of(GROUP);
    let body = serde_json::to_vec_pretty(r).unwrap_or_default();
    if let Err(e) = sys::write_atomic(&result_path(&r.id), &body, 0o640, gid) {
        eprintln!("cannot write result: {e}");
    }
}

fn read_request(id: &str) -> Result<Request, String> {
    let path = format!("{REQUESTS}/{id}.json");
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW)
        .open(&path)
        .map_err(|e| format!("open {path}: {e}"))?;
    let md = f.metadata().map_err(|e| e.to_string())?;
    if !md.is_file() || md.len() > MAX_REQUEST {
        return Err("request is not a small regular file".into());
    }
    let mut text = String::new();
    f.take(MAX_REQUEST)
        .read_to_string(&mut text)
        .map_err(|e| e.to_string())?;
    let r: Request = serde_json::from_str(&text).map_err(|e| format!("request unreadable: {e}"))?;
    if r.id != id {
        return Err("request id does not match its file".into());
    }
    Ok(r)
}

pub fn main(id: Option<&String>) -> ExitCode {
    let Some(id) = id.filter(|i| validate::id_ok(i)) else {
        eprintln!("usage: airgap-console act <request id>");
        return ExitCode::from(2);
    };
    if let Err(e) = crate::inventory::ensure_layout() {
        eprintln!("{e}");
        return ExitCode::FAILURE;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o640)
        .open(log_path(id))
        .ok();
    if let Some(g) = sys::gid_of(GROUP) {
        let _ = std::os::unix::fs::chown(log_path(id), Some(0), Some(g));
    }
    let mut log = Log { file };
    let mut res = ActResult {
        id: id.clone(),
        state: "running".into(),
        started: now(),
        ..Default::default()
    };
    let req = match read_request(id) {
        Ok(r) => r,
        Err(e) => {
            log.line(&format!("refused: {e}"));
            res.state = "failed".into();
            res.refused = true;
            res.message = e;
            res.finished = Some(now());
            save(&res);
            return ExitCode::FAILURE;
        }
    };
    res.kind = req.action.kind().into();
    res.summary = req.action.summary();
    res.archive_operation = req.action.archive_operation();
    res.requested_by = req.requested_by.clone();
    res.requested_at = req.requested_at;
    log.line(&format!(
        "{} requested by {} at {}",
        res.summary,
        req.requested_by,
        timefmt::iso(req.requested_at)
    ));

    let mut inv: Inventory = match crate::inventory::current() {
        Some(i) => i,
        None if matches!(
            req.action,
            Action::ApprovalDecision { .. }
                | Action::RepositorySetup { .. }
                | Action::ApplicationRecovery { .. }
                | Action::Cleanroom { .. }
                | Action::Connect { .. }
                | Action::Protect(_)
        ) =>
        {
            Inventory::default()
        }
        None => {
            res.state = "failed".into();
            res.message = "no inventory yet".into();
            res.finished = Some(now());
            save(&res);
            return ExitCode::FAILURE;
        }
    };
    let mut effective = std::borrow::Cow::Borrowed(&req);
    let outcome = (|| {
        connect_store(&req.action, crate::reconnect::store)?;
        res.refused = true;
        res.recovery_point = req.validate_current(&mut inv, Path::new(HA_REPO))?;
        if let Action::ApprovalDecision {
            request,
            digest,
            decision,
        } = &req.action
        {
            let Some(mut reviewed) =
                crate::approvals::decide(&req, request, digest, *decision, now())?
            else {
                res.refused = false;
                return Ok("Request rejected.".into());
            };
            reviewed.id.clone_from(&req.id);
            res.kind = reviewed.action.kind().into();
            res.summary = reviewed.action.summary();
            res.archive_operation = reviewed.action.archive_operation();
            res.refused = false;
            connect_store(&reviewed.action, crate::reconnect::store)?;
            res.refused = true;
            res.recovery_point = reviewed.validate_current(&mut inv, Path::new(HA_REPO))?;
            log.line(&format!(
                "Executing reviewed request {request} after approval from {}",
                req.requested_by
            ));
            effective = std::borrow::Cow::Owned(reviewed);
        } else if crate::approvals::queue(&req, now())? {
            res.state = "pending-approval".into();
            res.refused = false;
            return Ok("Awaiting a different administrator in Configuration > Approvals.".into());
        }
        res.refused = false;
        save(&res);
        execute(&effective, &inv, &mut log, &mut res)
    })();
    res.finished = Some(now());
    match outcome {
        Ok(msg) => {
            if res.state != "pending-approval" {
                res.state = "ok".into();
            }
            res.message = msg;
            log.line(&format!("done: {}", res.message));
        }
        Err(e) => {
            res.state = "failed".into();
            res.message = if res.refused {
                format!("refused: {e}")
            } else {
                e
            };
            log.line(&format!("failed: {}", res.message));
        }
    }
    save(&res);
    let _ = std::fs::remove_file(format!("{REQUESTS}/{id}.json"));
    // Actions that change what exists are followed by a fresh inventory, so the page shows it.
    if !res.refused
        && (res.stage.is_some()
            || matches!(
                effective.action,
                Action::Run { .. }
                    | Action::StageVm { .. }
                    | Action::StageVcenter { .. }
                    | Action::Discard { .. }
                    | Action::DeployVm { .. }
                    | Action::Media { .. }
                    | Action::InventoryBackup { .. }
                    | Action::Replica { .. }
                    | Action::NativeRecovery {
                        task: crate::sources::native::Task::Restore { .. },
                        ..
                    }
                    | Action::EngineBackup { .. }
                    | Action::EngineMount { .. }
                    | Action::EngineUnmount { .. }
                    | Action::WorkerTest { .. }
                    | Action::EnableCbt { .. }
                    | Action::EngineRestore { .. }
                    | Action::EngineInstant { .. }
                    | Action::EngineInstantKeep { .. }
                    | Action::EngineInstantStop { .. }
                    | Action::Cleanup {
                        task: crate::cleanup_plan::Task::Remove { .. }
                            | crate::cleanup_plan::Task::Due {},
                    }
                    | Action::Connect {
                        task: crate::connect::Task::AddSystem(_)
                            | crate::connect::Task::RemoveSystem(_)
                            | crate::connect::Task::MarkSystem(_)
                            | crate::connect::Task::InstallProgram(_)
                            | crate::connect::Task::UpdateProgram(_)
                            | crate::connect::Task::RemoveProgram(_)
                            | crate::connect::Task::UseDisk(_)
                            | crate::connect::Task::UseShare(_)
                            | crate::connect::Task::AddB2(_)
                            | crate::connect::Task::RemoveDestination(_)
                            | crate::connect::Task::UseCopy(_),
                    }
            ))
        && let Ok(mut c) = cmd("systemctl")
    {
        let _ = c
            .args(["start", "--no-block", "airgap-inventory.service"])
            .status();
    }
    if matches!(res.state.as_str(), "ok" | "pending-approval") {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// The forge a mirror is pushed back to, and the programs that reach it.
pub struct Forge {
    api: String,
    base: String,
    owner: String,
    curl: String,
    git: String,
}

impl Forge {
    /// The site file's forge (`forge_url`) and the owner of the restored repositories
    /// (`forge_owner`).
    fn live() -> Result<Forge, String> {
        let url = crate::site::string("forge_url")?;
        Ok(Forge {
            api: format!("{}/api/v1", url.trim_end_matches('/')),
            base: url.trim_end_matches('/').into(),
            owner: crate::site::string("forge_owner")?,
            curl: "curl".into(),
            git: "git".into(),
        })
    }
}

/// Creates the private forge repository `name` and pushes the bare mirror `src`'s branches and
/// tags to it. The write token reaches curl as a header on stdin and git as a header in its
/// environment (`GIT_CONFIG_*`), never in an argument or the URL. Without a token it does
/// nothing and says why.
fn push_forge(
    src: &str,
    name: &str,
    token: Option<&str>,
    f: &Forge,
    log: &mut Log,
) -> Result<String, String> {
    let token = token
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or(validate::FORGE_PUSH_DISABLED)?;
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(format!("{name:?} is not a forge repository name"));
    }
    let body = serde_json::json!({
        "name": name,
        "private": true,
        "auto_init": false,
        "description": format!("restored from the airgap mirror {src}"),
    })
    .to_string();
    let mut c = isolated_forge_cmd(&f.curl)?;
    c.args([
        "-sS",
        "--fail-with-body",
        "--max-time",
        "60",
        "--write-out",
        "\n%{http_code}",
        "-X",
        "POST",
        "-H",
        "@-",
        "-H",
        "Content-Type: application/json",
        "--data-binary",
        &body,
        &format!("{}/orgs/{}/repos", f.api, f.owner),
    ]);
    let header = format!("Authorization: token {token}\n");
    let made = sys::output_with_stdin(&mut c, header.as_bytes()).map_err(|e| {
        format!(
            "creating {}/{name} on the forge failed: {}",
            f.owner,
            alertmail::scrub(&e, &[token.into()])
        )
    })?;
    let (reply, status) = made
        .trim_end()
        .rsplit_once('\n')
        .ok_or("the forge returned no creation status")?;
    if status.trim() != "201" {
        return Err(format!(
            "the forge did not create {}/{name} (HTTP {})",
            f.owner,
            status.trim()
        ));
    }
    let repo: serde_json::Value = serde_json::from_str(reply)
        .map_err(|_| "the forge returned an unreadable creation response")?;
    let full = repo["full_name"]
        .as_str()
        .ok_or("the forge returned no full_name")?;
    if repo["id"].as_u64().filter(|id| *id > 0).is_none()
        || repo["name"] != name
        || repo["owner"]["login"] != f.owner
        || full != format!("{}/{name}", f.owner)
        || repo["empty"] != true
        || repo["private"] != true
    {
        return Err(
            "the forge response is not a new empty private repository owned by example".into(),
        );
    }
    log.line(&format!(
        "created {full} on the forge ({} bytes of reply)",
        reply.len()
    ));
    let url = format!("{}/{full}.git", f.base);
    let mut g = isolated_forge_cmd(&f.git)?;
    g.args([
        "-c",
        &format!("safe.directory={src}"),
        "-C",
        src,
        "push",
        "--porcelain",
        &url,
        "refs/heads/*:refs/heads/*",
        "refs/tags/*:refs/tags/*",
    ])
    .env("GIT_TERMINAL_PROMPT", "0")
    .env("GIT_CONFIG_COUNT", "1")
    .env("GIT_CONFIG_KEY_0", "http.extraHeader")
    .env(
        "GIT_CONFIG_VALUE_0",
        format!("Authorization: token {token}"),
    );
    stream_redacted(&mut g, log, &[token.to_string()]).map_err(|e| {
        format!(
            "created {}/{name} on the forge, but the push failed ({e}); the repository is left for a person to fill or delete",
            f.owner
        )
    })?;
    Ok(format!(
        "pushed the branches and tags of {src} to {}/{name} on the forge",
        f.owner
    ))
}

fn isolated_forge_cmd(prog: &str) -> Result<Command, String> {
    let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
    let mut c = cmd(prog)?;
    c.env_clear().env("PATH", path).env("LC_ALL", "C");
    Ok(c)
}

/// Runs a command, copying each output line into the log as it arrives.
pub fn stream(c: &mut Command, log: &mut Log) -> Result<(), String> {
    stream_redacted(c, log, &[])
}

pub(crate) fn stream_redacted(
    c: &mut Command,
    log: &mut Log,
    secrets: &[String],
) -> Result<(), String> {
    stream_observe(c, log, secrets, |_| {})
}

/// Unbuffered tools use carriage returns, regular commands use newlines.
/// A pathological frame is omitted in full so a partial secret cannot be logged.
fn frames(mut input: impl BufRead, mut emit: impl FnMut(String)) -> std::io::Result<()> {
    const MAX: usize = 64 * 1024;
    let mut frame = Vec::new();
    let mut overflow = false;
    loop {
        let data = input.fill_buf()?;
        let n = data
            .iter()
            .position(|c| matches!(c, b'\r' | b'\n'))
            .unwrap_or(data.len());
        if frame.len() + n > MAX {
            overflow = true;
        } else if !overflow {
            frame.extend_from_slice(&data[..n]);
        }
        let end = n < data.len();
        if end || data.is_empty() {
            if overflow {
                emit("[oversize output line omitted]".into());
            } else if !frame.is_empty() {
                emit(String::from_utf8_lossy(&frame).into_owned());
            }
            frame.clear();
            overflow = false;
        }
        if data.is_empty() {
            return Ok(());
        }
        input.consume(n + usize::from(end));
    }
}

/// Keep structured stdout separate from diagnostics, bounding the queue for slow logs.
pub(crate) fn stream_observe(
    c: &mut Command,
    log: &mut Log,
    secrets: &[String],
    stdout: impl FnMut(&str),
) -> Result<(), String> {
    stream_input(c, None, log, secrets, stdout)
}

/// `stream_observe` for a program that reads its whole request on stdin, where neither an
/// argument list nor an environment shows it.
pub(crate) fn stream_input(
    c: &mut Command,
    input: Option<&[u8]>,
    log: &mut Log,
    secrets: &[String],
    mut stdout: impl FnMut(&str),
) -> Result<(), String> {
    let prog = c.get_program().to_string_lossy().to_string();
    let mut child = c
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| sys::not_started(&prog, &e))?;
    if let (Some(bytes), Some(mut pipe)) = (input, child.stdin.take())
        && let Err(e) = pipe.write_all(bytes)
    {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("{prog} did not take its request: {e}"));
    }
    let (tx, rx) = std::sync::mpsc::sync_channel::<(bool, String)>(32);
    let tx2 = tx.clone();
    let t1 = child.stdout.take().map(|o| {
        std::thread::spawn(move || {
            frames(BufReader::new(o), |l| {
                let _ = tx.send((true, l));
            })
        })
    });
    let t2 = child.stderr.take().map(|o| {
        std::thread::spawn(move || {
            frames(BufReader::new(o), |l| {
                let _ = tx2.send((false, l));
            })
        })
    });
    let mut last_progress: Option<std::time::Instant> = None;
    for (out, line) in rx {
        let l = last_frame(&line);
        if l.trim().is_empty() {
            continue;
        }
        if out {
            stdout(&l);
        }
        if is_progress(&l) {
            if last_progress.is_some_and(|t| t.elapsed().as_secs() < 30) {
                continue;
            }
            last_progress = Some(std::time::Instant::now());
        }
        log.line(&alertmail::scrub(&l, secrets));
    }
    let complete = [t1, t2]
        .into_iter()
        .flatten()
        .map(|t| matches!(t.join(), Ok(Ok(()))))
        .fold(true, |ok, next| ok & next);
    let st = child.wait().map_err(|e| e.to_string())?;
    if !complete {
        return Err(format!("Could not read all output from {prog}"));
    }
    if st.success() {
        Ok(())
    } else {
        Err(format!("{prog} exited {}", st.code().unwrap_or(-1)))
    }
}

/// govc redraws its progress on one line with carriage returns and erase-line codes; the last
/// frame is what a reader needs.
pub fn last_frame(line: &str) -> String {
    line.rsplit('\r')
        .map(|f| f.replace("\x1b[K", ""))
        .find(|f| !f.trim().is_empty())
        .unwrap_or_default()
}

/// A progress frame that is not the last one (`... (42%, 31.0MiB/s)`).
pub fn is_progress(line: &str) -> bool {
    line.contains("%, ") && !line.contains("(100%")
}

fn rclone(env: &[(String, String)]) -> Result<Command, String> {
    let mut c = cmd("rclone")?;
    c.envs(env.iter().map(|(a, b)| (a, b)));
    Ok(c)
}

fn govc(env: &[(String, String)]) -> Result<Command, String> {
    let mut c = cmd("govc")?;
    c.envs(env.iter().map(|(a, b)| (a, b)));
    Ok(c)
}

/// ssh to the Home Assistant host, the site file's `console.ha_host` (`user@address`).
fn ssh_ha() -> Result<Command, String> {
    let host = crate::site::string("console.ha_host")?;
    let mut c = cmd("ssh")?;
    c.args([
        "-i",
        HA_KEY,
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=accept-new",
        "-o",
        "ConnectTimeout=15",
        "-p",
        "22",
        &host,
    ]);
    Ok(c)
}

fn point_files(
    env: &[(String, String)],
    vm: &str,
    point: &str,
) -> Result<Vec<(String, u64)>, String> {
    let out = output(rclone(env)?.args(["lsjson", "-R", &format!("vmcrypt:{vm}/{point}")]))?;
    let entries = parse::lsjson(&out)?;
    Ok(entries
        .into_iter()
        .filter(|e| !e.is_dir)
        .map(|e| (e.path, e.size.max(0) as u64))
        .collect())
}

fn confirmed_forge_target(
    mirror: &str,
    confirm: &str,
    requested_at: i64,
) -> Result<String, String> {
    let name = validate::forge_target(mirror, requested_at);
    if confirm != name {
        return Err(format!(
            "the confirmed repository {confirm} differs from {name}"
        ));
    }
    Ok(name)
}

/// Before the request is checked, since the points it names are read from the store.
fn connect_store(
    action: &Action,
    connect: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if action.uses_store() {
        connect()
    } else {
        Ok(())
    }
}

fn execute(
    req: &Request,
    inv: &Inventory,
    log: &mut Log,
    res: &mut ActResult,
) -> Result<String, String> {
    let id = req.id.as_str();
    match &req.action {
        Action::ApprovalDecision { .. } => {
            Err("An approval cannot be executed as an operation.".into())
        }
        Action::Connect { task } => crate::connect::run(id, task, log, res),
        Action::RepositorySetup {
            target,
            prepare,
            review,
        } => {
            let report = crate::repo_setup::run(target, *prepare, review.as_deref())?;
            res.repository_setup = Some(report);
            Ok(if *prepare {
                "Isolated repository prepared and verified."
            } else {
                "Read-only repository checks completed."
            }
            .into())
        }
        Action::ApplicationRecovery { task } => task.execute(id, log, res),
        Action::Protection { task } => task.execute(&req.id, log),
        Action::ReportSchedule { task } => task.execute(id, &req.requested_by),
        Action::Destination { task } => task.execute(id, res),
        Action::ArchiveRecovery { stage, task } => task.execute(id, stage, res),
        Action::Cleanup { task } => crate::cleanup::execute(id, &req.requested_by, task, log, res),
        Action::StorageChange { change } => change.execute(),
        Action::StorageAdd { target } => crate::sources::storage::enroll(&req.id, target),
        Action::NativeRecovery { task, .. } => task.execute(id, log, res),
        Action::Replica { task, .. } => task.execute(id, log),
        Action::Cleanroom { task, .. } => task.execute(id, &req.requested_by, log),
        Action::Maintenance { task, .. } => task.execute(log),
        Action::Media { task, .. } => task.execute(id, log, res),
        Action::Workstation { source, task } => {
            crate::workstation_ops::send(&crate::sources::workstation(source, task)?, id, task)
        }
        Action::InventoryRegister { .. }
        | Action::InventoryProbe { .. }
        | Action::InventoryAdd { .. }
        | Action::InventoryRescan { .. }
        | Action::InventoryRemove { .. }
        | Action::InventoryHide { .. }
        | Action::InventoryUnhide { .. }
        | Action::InventoryBackup { .. } => crate::sources::execute(id, &req.action, log),
        Action::Protect(task) => task.execute(id, log),
        Action::Run { job } => run_job(job, log),
        Action::VerifyVm { vm, point } => {
            let env = sys::rclone_env()?;
            let files = point_files(&env, vm, point)?;
            for (p, s) in &files {
                log.line(&format!("  {p}  {s} bytes"));
            }
            let ovf = parse::single_ovf(&files)
                .ok_or("not exactly one .ovf in the point")?
                .to_string();
            let text = output(rclone(&env)?.args(["cat", &format!("vmcrypt:{vm}/{point}/{ovf}")]))?;
            let refs = parse::ovf_hrefs(&text);
            log.line(&format!("the descriptor references {}", refs.join(", ")));
            if !parse::export_complete(&files, &text) {
                return Err("incomplete: a file the .ovf references is missing or empty".into());
            }
            // Read the first MiB of each disk through the crypt layer: it decrypts, and it is a VMDK.
            let folder = ovf
                .rsplit_once('/')
                .map(|x| x.0.to_string())
                .unwrap_or_default();
            for h in refs.iter().filter(|h| h.ends_with(".vmdk")) {
                let path = if folder.is_empty() {
                    h.clone()
                } else {
                    format!("{folder}/{h}")
                };
                let out = rclone(&env)?
                    .args([
                        "cat",
                        "--count",
                        "1048576",
                        &format!("vmcrypt:{vm}/{point}/{path}"),
                    ])
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|e| e.to_string())?;
                if !out.status.success() || out.stdout.len() < 4 || &out.stdout[..4] != b"KDMV" {
                    return Err(format!("{h} did not decrypt to a VMDK header"));
                }
                log.line(&format!("  {h}: decrypts, VMDK header present"));
            }
            Ok(format!(
                "{vm} {point} complete: {} files, every referenced file present and readable",
                files.len()
            ))
        }
        Action::VerifyVcenter { archive } => {
            let env = sys::rclone_env()?;
            let out =
                output(rclone(&env)?.args(["lsjson", &format!("vmcrypt:vcenter-dr/{archive}")]))?;
            let e = parse::lsjson(&out)?;
            let size = e.first().map(|x| x.size).unwrap_or(0);
            if size <= 0 {
                return Err("archive missing or empty".into());
            }
            let head = rclone(&env)?
                .args([
                    "cat",
                    "--count",
                    "16",
                    &format!("vmcrypt:vcenter-dr/{archive}"),
                ])
                .stdin(Stdio::null())
                .output()
                .map_err(|e| e.to_string())?;
            if !head.stdout.starts_with(b"Salted__") {
                return Err("archive did not decrypt to an openssl envelope".into());
            }
            Ok(format!(
                "{archive}: {size} bytes in B2, decrypts to an openssl envelope"
            ))
        }
        Action::VerifyMirror { mirror } => {
            let path = format!("{MIRRORS}/{mirror}");
            stream(
                cmd("git")?.args(["-C", &path, "fsck", "--no-progress", "--no-dangling"]),
                log,
            )?;
            Ok(format!("{mirror}: git fsck clean"))
        }
        Action::StageVm { vm, point } => {
            let env = sys::rclone_env()?;
            let files = point_files(&env, vm, point)?;
            let bytes: u64 = files.iter().map(|f| f.1).sum();
            let place = crate::staging::open_plain()?;
            let free = crate::staging::room(&place, 0)?;
            if bytes + GIB > free {
                return Err(format!(
                    "needs {bytes} bytes plus 1 GiB; {free} bytes free on the backup disk"
                ));
            }
            let dir = format!("{}/{id}", place.restore().display());
            sys::ensure_dir(&dir, 0o700, 0, Some(0))?;
            res.stage = Some(id.to_string());
            stream(
                rclone(&env)?.args([
                    "copy",
                    &format!("vmcrypt:{vm}/{point}"),
                    &dir,
                    "--transfers",
                    "4",
                    "--multi-thread-streams",
                    "8",
                    "--stats",
                    "30s",
                    "--stats-one-line",
                    "-v",
                ]),
                log,
            )?;
            stream(
                rclone(&env)?.args([
                    "check",
                    &format!("vmcrypt:{vm}/{point}"),
                    &dir,
                    "--one-way",
                    "--size-only",
                ]),
                log,
            )?;
            let ovf = parse::single_ovf(&files).unwrap_or("");
            let steps = format!(
                "Staged {vm} {point} from vmcrypt:{vm}/{point}, decrypted.\n\nDeploy beside the original, powered off:\n  govc import.ovf -name {vm}-restored-{point} -options <spec with PowerOn false> {dir}/{ovf}\n\nRemove this copy from the console (Discard) when done.\n"
            );
            std::fs::write(format!("{dir}/RESTORE-STEPS.txt"), steps).map_err(|e| e.to_string())?;
            Ok(format!("staged {bytes} bytes in {dir}"))
        }
        Action::StageVcenter { archive } => {
            let env = sys::rclone_env()?;
            let size = inv
                .b2
                .vcenter
                .iter()
                .find(|a| &a.name == archive)
                .map(|a| a.bytes)
                .unwrap_or(0);
            let place = crate::staging::open_plain()?;
            let free = crate::staging::room(&place, 0)?;
            if 2 * size + GIB > free {
                return Err(format!(
                    "needs {} bytes; {free} free on the backup disk",
                    2 * size + GIB
                ));
            }
            let pass = sys::credential("VCSA_OFFSITE_PASSPHRASE")?
                .filter(|p| !p.trim().is_empty())
                .ok_or("VCSA_OFFSITE_PASSPHRASE is not set")?;
            let dir = format!("{}/{id}", place.restore().display());
            sys::ensure_dir(&dir, 0o700, 0, Some(0))?;
            res.stage = Some(id.to_string());
            stream(
                rclone(&env)?.args([
                    "copy",
                    &format!("vmcrypt:vcenter-dr/{archive}"),
                    &dir,
                    "--stats",
                    "30s",
                    "--stats-one-line",
                    "-v",
                ]),
                log,
            )?;
            let enc = format!("{dir}/{archive}");
            let tar = format!("{dir}/{}", archive.trim_end_matches(".enc"));
            let pfile = format!("/dev/shm/.airgap-vcsa.{}", std::process::id());
            let written = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&pfile)
                .and_then(|mut f| f.write_all(pass.trim().as_bytes()));
            let dec = written.map_err(|e| e.to_string()).and_then(|_| {
                output(cmd("openssl")?.args([
                    "enc",
                    "-d",
                    "-aes-256-cbc",
                    "-pbkdf2",
                    "-iter",
                    "200000",
                    "-pass",
                    &format!("file:{pfile}"),
                    "-in",
                    &enc,
                    "-out",
                    &tar,
                ]))
            });
            let _ = cmd("shred")?.args(["-u", &pfile]).status();
            let _ = std::fs::remove_file(&pfile);
            dec?;
            let _ = std::fs::remove_file(&enc);
            let list = output(cmd("tar")?.args(["-tf", &tar]))?;
            for l in list.lines().take(30) {
                log.line(&format!("  {l}"));
            }
            let steps = format!(
                "Decrypted VAMI backup set: {tar}\n\nRestore: deploy a fresh vCenter appliance of the same version, choose Restore in its installer, and point it at this set (unpack the tar to an SFTP or HTTPS location the installer can reach).\n"
            );
            std::fs::write(format!("{dir}/RESTORE-STEPS.txt"), steps).map_err(|e| e.to_string())?;
            Ok(format!("decrypted {archive} into {dir}"))
        }
        Action::Discard { stage } => {
            if !stage_finished(stage) {
                return Err("Wait for the staging action to finish".into());
            }
            let _exclusive = crate::destinations::recovery::stage_lock(stage, true)?;
            let restore = crate::workspace::Workspace::ready()?.restore();
            let dir = format!("{}/{stage}", restore.display());
            std::fs::remove_dir_all(&dir).map_err(|e| format!("remove {dir}: {e}"))?;
            Ok(format!("removed {dir}"))
        }
        Action::DeployVm { vm, point, .. } => deploy(inv, id, vm, point, log),
        Action::Bundle { mirror } => {
            let src = format!("{MIRRORS}/{mirror}");
            let file = format!("{id}.bundle");
            let dest = format!("{DOWNLOADS}/{file}");
            stream(
                cmd("git")?.args(["-C", &src, "bundle", "create", &dest, "--all"]),
                log,
            )?;
            finish_download(&dest)?;
            let name = mirror
                .trim_end_matches(".git")
                .rsplit('/')
                .next()
                .unwrap_or("repo");
            res.download = Some(file);
            res.download_name = Some(format!("{name}-{}.bundle", &timefmt::stamp(now())[..8]));
            Ok(format!(
                "bundle of {mirror} ready, {} bytes",
                std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0)
            ))
        }
        Action::PushForge { mirror, confirm } => {
            let name = confirmed_forge_target(mirror, confirm, req.requested_at)?;
            let token = sys::credential("FORGE_TOKEN_RW")?;
            // Without a token nothing runs, so the site file is not needed to say so.
            if token.as_deref().is_none_or(|t| t.trim().is_empty()) {
                return Err(validate::FORGE_PUSH_DISABLED.into());
            }
            push_forge(
                &format!("{MIRRORS}/{mirror}"),
                &name,
                token.as_deref(),
                &Forge::live()?,
                log,
            )
        }
        Action::CaDownload { file } => {
            let dest = format!("{DOWNLOADS}/{id}.ucmbkp");
            std::fs::copy(format!("{CA_DIR}/{file}"), &dest).map_err(|e| e.to_string())?;
            finish_download(&dest)?;
            res.download = Some(format!("{id}.ucmbkp"));
            res.download_name = Some(file.clone());
            Ok(format!("{file} ready for download"))
        }
        Action::HaDiff { rev, path } => {
            let (version, live) = ha_versions(rev, path, log)?;
            let diff = ha_diff(id, path, &version, live.as_deref().unwrap_or(&[]))?;
            let n = diff
                .lines()
                .filter(|l| {
                    (l.starts_with('+') || l.starts_with('-'))
                        && !l.starts_with("+++")
                        && !l.starts_with("---")
                })
                .count();
            for l in diff.lines().take(2000) {
                log.line(l);
            }
            Ok(if live.is_none() {
                format!("{path} is absent on Home Assistant; the version would create it")
            } else if n == 0 {
                format!("{path} on Home Assistant is identical to {}", &rev[..8])
            } else {
                format!("{n} lines differ between live {path} and {}", &rev[..8])
            })
        }
        Action::HaRollback { rev, path, .. } => ha_rollback(id, rev, path, log),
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
            crate::staged_vm::execute(
                id,
                target,
                matches!(req.action, Action::StagedVmFetch { .. }),
                res,
            )
        }
        Action::EngineBackup { .. }
        | Action::EngineMount { .. }
        | Action::EngineVerify { .. }
        | Action::EngineRollup { .. }
        | Action::EngineBrowse { .. }
        | Action::EngineFetch { .. }
        | Action::EngineUnmount { .. }
        | Action::EngineBootcheck { .. }
        | Action::EngineBootcheckPoint { .. }
        | Action::EngineReadiness { .. }
        | Action::EngineReadyFix { .. }
        | Action::EngineReadyMark { .. }
        | Action::EngineRestore { .. }
        | Action::EngineRestoreOci { .. }
        | Action::EngineInstant { .. }
        | Action::EngineInstantKeep { .. }
        | Action::EngineInstantStop { .. }
        | Action::WorkerTest { .. }
        | Action::EnableCbt { .. } => crate::engine_act::execute(id, &req.action, log, res),
    }
}

pub(crate) fn finish_download(path: &str) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o640))
        .map_err(|e| e.to_string())?;
    std::os::unix::fs::chown(path, Some(0), sys::gid_of(GROUP)).map_err(|e| e.to_string())
}

fn run_job(job: &str, log: &mut Log) -> Result<String, String> {
    let unit = format!("{job}.service");
    log.line(&format!("systemctl start {unit}"));
    let started = cmd("systemctl")?
        .args(["start", &unit])
        .stdin(Stdio::null())
        .status()
        .map_err(|e| e.to_string())?;
    let show = output(cmd("systemctl")?.args([
        "show",
        &unit,
        "-p",
        "InvocationID",
        "-p",
        "Result",
        "-p",
        "ExecMainStatus",
    ]))?;
    let props = parse::systemctl_show(&show)
        .into_iter()
        .next()
        .unwrap_or_default();
    let inv_id = props.get("InvocationID").cloned().unwrap_or_default();
    if inv_id.len() == 32 && inv_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        log.line(&format!("journal of invocation {inv_id}:"));
        let j = output(cmd("journalctl")?.args([
            &format!("_SYSTEMD_INVOCATION_ID={inv_id}"),
            "-o",
            "cat",
            "--no-pager",
            "-n",
            "300",
        ]))
        .unwrap_or_default();
        for l in j.lines() {
            log.line(&format!("  {l}"));
        }
    }
    let result = props.get("Result").cloned().unwrap_or_default();
    let status = props.get("ExecMainStatus").cloned().unwrap_or_default();
    if started.success() && result == "success" {
        Ok(format!("{unit} finished: success"))
    } else {
        Err(format!("{unit} finished: {result}, exit {status}"))
    }
}

fn free_port() -> Result<u16, String> {
    let l = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    Ok(l.local_addr().map_err(|e| e.to_string())?.port())
}

struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn deploy(
    inv: &Inventory,
    id: &str,
    vm: &str,
    point: &str,
    log: &mut Log,
) -> Result<String, String> {
    let name = validate::restored_name(vm, point);
    let renv = sys::rclone_env()?;
    let genv = sys::govc_env()?;
    if !parse::vm_absent(&output(govc(&genv)?.args(["vm.info", "-json", &name]))?) {
        return Err(format!("a VM named {name} already exists"));
    }
    let info = output(govc(&genv)?.args(["vm.info", "-json", vm]))?;
    let place = parse::vm_placement(&info).ok_or(format!(
        "{vm} is not in vCenter, so there is no placement to copy"
    ))?;
    let path_of = |r: &str| -> Result<String, String> {
        let p = output(govc(&genv)?.args(["ls", "-L", r]))?
            .trim()
            .to_string();
        if p.is_empty() {
            Err(format!("{r} did not resolve"))
        } else {
            Ok(p)
        }
    };
    let host = path_of(&format!("HostSystem:{}", place.host_ref))?;
    let pool = path_of(&format!("ResourcePool:{}", place.pool_ref))?;
    let folder = path_of(&format!("Folder:{}", place.folder_ref))?;
    log.line(&format!(
        "placement beside {vm}: datastore {} host {host} pool {pool} folder {folder}",
        place.datastore
    ));

    let files = point_files(&renv, vm, point)?;
    let bytes: u64 = files.iter().map(|f| f.1).sum();
    let ds = output(govc(&genv)?.args(["datastore.info", "-json", &place.datastore]))?;
    let free = serde_json::from_str::<serde_json::Value>(&ds)
        .ok()
        .and_then(|v| {
            v.pointer("/datastores/0/summary/freeSpace")
                .or_else(|| v.pointer("/Datastores/0/Summary/FreeSpace"))
                .and_then(|x| x.as_u64())
        })
        .ok_or("datastore free space unreadable")?;
    let used = inv
        .b2
        .vms
        .iter()
        .find(|v| v.name == vm)
        .and_then(|v| v.points.iter().find(|p| p.stamp == point))
        .and_then(|p| p.used_bytes);
    let need = used.unwrap_or(3 * bytes).max(bytes) + 10 * GIB;
    log.line(&format!(
        "datastore {} has {free} bytes free; the copy needs about {need}",
        place.datastore
    ));
    if free < need {
        return Err(format!(
            "datastore {} has {free} bytes free, needs about {need}",
            place.datastore
        ));
    }

    let ovf = parse::single_ovf(&files)
        .ok_or("not exactly one .ovf")?
        .to_string();
    let ovf_text = output(rclone(&renv)?.args(["cat", &format!("vmcrypt:{vm}/{point}/{ovf}")]))?;
    let nets: Vec<serde_json::Value> = parse::ovf_networks(&ovf_text)
        .into_iter()
        .map(|n| serde_json::json!({"Name": n, "Network": n}))
        .collect();
    let spec = serde_json::json!({
        "DiskProvisioning": "thin", "IPAllocationPolicy": "dhcpPolicy", "IPProtocol": "IPv4",
        "NetworkMapping": nets, "MarkAsTemplate": false, "PowerOn": false, "InjectOvfEnv": false,
        "WaitForIP": false, "Name": name,
    });
    let spec_path = format!("{WORK}/{id}.options.json");
    std::fs::write(&spec_path, spec.to_string()).map_err(|e| e.to_string())?;

    let port = free_port()?;
    let serve = rclone(&renv)?
        .args([
            "serve",
            "http",
            &format!("vmcrypt:{vm}/{point}"),
            "--addr",
            &format!("127.0.0.1:{port}"),
            "--read-only",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("rclone serve: {e}"))?;
    let _guard = KillOnDrop(serve);
    let mut up = false;
    for _ in 0..60 {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            up = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    if !up {
        return Err("rclone serve http did not start".into());
    }
    let url = format!("http://127.0.0.1:{port}/{ovf}");
    log.line(&format!(
        "importing from {url} (served by rclone from vmcrypt:{vm}/{point})"
    ));
    let r = stream(
        govc(&genv)?.args([
            "import.ovf",
            "-options",
            &spec_path,
            "-name",
            &name,
            "-ds",
            &place.datastore,
            "-pool",
            &pool,
            "-folder",
            &folder,
            "-host",
            &host,
            &url,
        ]),
        log,
    );
    let _ = std::fs::remove_file(&spec_path);
    r?;
    let after = output(govc(&genv)?.args(["vm.info", "-json", &name]))?;
    let state = serde_json::from_str::<serde_json::Value>(&after)
        .ok()
        .and_then(|v| {
            v.pointer("/virtualMachines/0/runtime/powerState")
                .and_then(|x| x.as_str())
                .map(String::from)
        })
        .unwrap_or_default();
    log.line(&format!("{name}: powerState {state}"));
    if state != "poweredOff" {
        return Err(format!("{name} exists but its power state is {state}"));
    }
    Ok(format!(
        "deployed {name} on {}, powered off",
        place.datastore
    ))
}

/// The version's bytes from the HA config history, and the live file (None when absent).
fn ha_versions(rev: &str, path: &str, log: &mut Log) -> Result<(Vec<u8>, Option<Vec<u8>>), String> {
    let version = crate::ha_history::file_version(Path::new(HA_REPO), rev, path)?;
    let remote = format!(
        "if [ -f '{HA_CONFIG_DIR}/{path}' ]; then echo present; cat -- '{HA_CONFIG_DIR}/{path}'; else echo absent; fi"
    );
    let out = ssh_ha()?
        .arg(remote)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!(
            "reading the live file over ssh failed: {}",
            String::from_utf8_lossy(&out.stderr)
                .lines()
                .next()
                .unwrap_or("")
        ));
    }
    let (head, body) = match out.stdout.iter().position(|b| *b == b'\n') {
        Some(i) => (&out.stdout[..i], out.stdout[i + 1..].to_vec()),
        None => (&out.stdout[..], Vec::new()),
    };
    log.line(&format!(
        "version {} of {path}: {} bytes; live: {}",
        &rev[..8],
        version.len(),
        String::from_utf8_lossy(head)
    ));
    Ok((version, (head == b"present").then_some(body)))
}

fn ha_diff(id: &str, path: &str, version: &[u8], live: &[u8]) -> Result<String, String> {
    let a = format!("{WORK}/{id}.live");
    let b = format!("{WORK}/{id}.version");
    std::fs::write(&a, live).map_err(|e| e.to_string())?;
    std::fs::write(&b, version).map_err(|e| e.to_string())?;
    let out = cmd("diff")?
        .args([
            "-u",
            "--label",
            &format!("live/{path}"),
            "--label",
            &format!("version/{path}"),
            &a,
            &b,
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string());
    let _ = std::fs::remove_file(&a);
    let _ = std::fs::remove_file(&b);
    let out = out?;
    match out.status.code() {
        Some(0) | Some(1) => Ok(String::from_utf8_lossy(&out.stdout).to_string()),
        _ => Err("diff failed".into()),
    }
}

fn sha256_hex(b: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, b)
        .as_ref()
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

fn ha_rollback(id: &str, rev: &str, path: &str, log: &mut Log) -> Result<String, String> {
    let (version, live) = ha_versions(rev, path, log)?;
    let diff = ha_diff(id, path, &version, live.as_deref().unwrap_or(&[]))?;
    for l in diff.lines().take(400) {
        log.line(l);
    }
    let stamp = timefmt::stamp(now());
    let backup = format!(".airgap-rollback/{stamp}");
    // The new content arrives on stdin and is complete in a temporary file before the live file
    // is copied aside and then replaced. The path's charset excludes quotes (validate::ha_path_ok).
    let script = format!(
        "set -e; cd '{HA_CONFIG_DIR}'; p='{path}'; t='.airgap-new-{id}'; cat > \"$t\"; \
         if [ -e \"$p\" ]; then mkdir -p \"{backup}/$(dirname \"$p\")\"; cp -p \"$p\" \"{backup}/$p\"; echo \"copied live file to {HA_CONFIG_DIR}/{backup}/$p\"; \
         else mkdir -p \"$(dirname \"$p\")\"; echo 'no live file; creating it'; fi; \
         cat \"$t\" > \"$p\"; rm -f \"$t\"; sha256sum \"$p\""
    );
    let mut child = ssh_ha()?
        .arg(script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    child
        .stdin
        .take()
        .ok_or("ssh stdin")?
        .write_all(&version)
        .map_err(|e| e.to_string())?;
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    for l in text.lines() {
        log.line(l);
    }
    if !out.status.success() {
        return Err(format!(
            "writing on Home Assistant failed: {}",
            String::from_utf8_lossy(&out.stderr)
                .lines()
                .next()
                .unwrap_or("")
        ));
    }
    let want = sha256_hex(&version);
    if !text.lines().any(|l| l.starts_with(&want)) {
        return Err("the file on Home Assistant does not match the version after writing".into());
    }
    log.line("ha core check");
    let check = ssh_ha()?
        .arg("ha core check")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    for l in String::from_utf8_lossy(&check.stdout)
        .lines()
        .chain(String::from_utf8_lossy(&check.stderr).lines())
    {
        log.line(&format!("  {l}"));
    }
    let restore = match live {
        Some(_) => format!("the previous file is at {HA_CONFIG_DIR}/{backup}/{path}"),
        None => "there was no previous file".to_string(),
    };
    if check.status.success() {
        Ok(format!(
            "{path} rolled back to {}; configuration check passed; {restore}",
            &rev[..8]
        ))
    } else {
        Err(format!(
            "{path} rolled back to {}, but the configuration check FAILED; {restore}",
            &rev[..8]
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Push to forge against stand-ins: a curl that makes the new repository as a local bare
    /// repository, and a git that records its arguments and the header it was given. The token
    /// never appears in an argument; the branches and tags arrive; no token, no call.
    #[test]
    fn push_forge_carries_the_token_only_out_of_band() {
        let t = crate::testdir::TempDir::new("push");
        // Fixture repositories must not pick up the caller's worktree or Git configuration.
        let sh = |script: &str| {
            let o = isolated_forge_cmd("sh")
                .unwrap()
                .current_dir(&t)
                .args(["-c", script])
                .output()
                .unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).to_string()
        };
        let d = t.display();
        sh("set -e; git init -q w; cd w; \
             git -c user.name=t -c user.email=t@t commit -q --allow-empty -m one; git tag v1; \
             git checkout -q -b side; git -c user.name=t -c user.email=t@t commit -q --allow-empty -m two; \
             git clone -q --bare . ../src.git");
        let target = format!("{d}/example/x-restored-20261117.git");
        let curl = t.join("curl");
        crate::testdir::stub(
            &curl,
            &format!(
                "#!/bin/sh\ncase \"$*\" in *'/orgs/example/repos'*) ;; *) exit 3 ;; esac\nprintf '%s\\n' \"$@\" > {d}/curl-args\ncat > {d}/curl-stdin\ngit init -q --bare {target}\necho '{{\"id\":1,\"name\":\"x-restored-20261117\",\"full_name\":\"example/x-restored-20261117\",\"owner\":{{\"login\":\"example\"}},\"empty\":true,\"private\":true}}'\necho 201\n"
            ),
        );
        let git = t.join("git");
        crate::testdir::stub(
            &git,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" >> {d}/git-args\nprintf '%s\\n' \"${{GIT_CONFIG_VALUE_0:-}}\" >> {d}/git-header\necho \"${{GIT_CONFIG_VALUE_0:-}}\" >&2\nexec /usr/bin/git \"$@\"\n"
            ),
        );
        let forge = Forge {
            api: "http://forge.invalid/api/v1".into(),
            base: format!("file://{d}"),
            owner: "example".into(),
            curl: curl.to_string_lossy().into(),
            git: git.to_string_lossy().into(),
        };
        let token = ["planted", "forge", "token"].join("-");
        let token = token.as_str();
        let mut log = Log {
            file: Some(std::fs::File::create(t.join("action.log")).unwrap()),
        };
        let src = format!("{d}/src.git");
        // No token: nothing runs, and the page's reason comes back.
        let e = push_forge(&src, "x-restored-20261117", None, &forge, &mut log).unwrap_err();
        assert_eq!(e, validate::FORGE_PUSH_DISABLED);
        assert!(!t.join("curl-args").exists());
        // A token: the repository is made and filled.
        let out = push_forge(&src, "x-restored-20261117", Some(token), &forge, &mut log).unwrap();
        assert!(out.contains("example/x-restored-20261117"), "{out}");
        let read = |f: &str| std::fs::read_to_string(t.join(f)).unwrap_or_default();
        assert_eq!(
            read("curl-stdin"),
            format!("Authorization: token {token}\n")
        );
        assert!(read("curl-args").contains("http://forge.invalid/api/v1/orgs/example/repos"));
        assert!(
            !read("action.log").contains(token),
            "git echoed the token into the action log"
        );
        for f in ["curl-args", "git-args"] {
            assert!(!read(f).is_empty(), "{f}");
            assert!(!read(f).contains(token), "the token is in {f}: {}", read(f));
        }
        assert_eq!(
            read("git-header").trim(),
            format!("Authorization: token {token}")
        );
        let refs = |repo: &str| {
            sh(&format!(
                "git -C {repo} for-each-ref --format='%(refname) %(objectname)'"
            ))
        };
        assert_eq!(refs(&target), refs(&src));
        assert!(
            refs(&target).contains("refs/tags/v1") && refs(&target).contains("refs/heads/side")
        );
        let before = read("git-args");
        crate::testdir::stub(
            &curl,
            "#!/bin/sh\ncat >/dev/null\necho '{\"id\":2,\"name\":\"other\",\"full_name\":\"bot/other\",\"owner\":{\"login\":\"bot\"},\"empty\":true,\"private\":true}'\necho 201\n",
        );
        let err = push_forge(&src, "other", Some(token), &forge, &mut log).unwrap_err();
        assert!(err.contains("not a new empty private repository"), "{err}");
        assert_eq!(
            read("git-args"),
            before,
            "an unverified repository was pushed to"
        );
    }

    #[test]
    fn a_forge_push_refuses_a_confirmation_for_another_target() {
        let at = crate::timefmt::epoch(2026, 11, 17, 23, 59, 59).unwrap();
        let mirror = "gitea/example/tool-pxe.git";
        let err = confirmed_forge_target(mirror, "other-restored-20261117", at).unwrap_err();
        assert!(
            err.contains("differs from tool-pxe-restored-20261117"),
            "{err}"
        );
        assert_eq!(
            confirmed_forge_target(mirror, "tool-pxe-restored-20261117", at).unwrap(),
            "tool-pxe-restored-20261117"
        );
    }

    #[test]
    fn execute_confirms_a_forge_push_by_the_date_the_request_was_made() {
        // With no forge token, a confirmed push stops at the token check and contacts nothing.
        if std::env::var_os("FORGE_TOKEN_RW").is_some() {
            return;
        }
        let at = crate::timefmt::epoch(2025, 3, 4, 23, 59, 59).unwrap();
        let mirror = "gitea/example/tool-pxe.git";
        let request = |confirm: &str| Request {
            id: "20250304T235959-a1b2c3".into(),
            requested_by: "t".into(),
            actor: None,
            requested_at: at,
            action: Action::PushForge {
                mirror: mirror.into(),
                confirm: confirm.into(),
            },
        };
        let run = |req: &Request| {
            let mut log = Log { file: None };
            execute(
                req,
                &Inventory::default(),
                &mut log,
                &mut ActResult::default(),
            )
        };
        let err = run(&request("tool-pxe-restored-20250304")).unwrap_err();
        assert_eq!(
            err,
            validate::FORGE_PUSH_DISABLED,
            "the confirmation was refused"
        );
        let today = format!(
            "tool-pxe-restored-{}",
            &crate::timefmt::stamp(crate::timefmt::now())[..8]
        );
        let err = run(&request(&today)).unwrap_err();
        assert!(
            err.contains("differs from tool-pxe-restored-20250304"),
            "{err}"
        );
    }

    #[test]
    fn frames_are_bounded_across_delimiters_and_pipe_reads() {
        let data = format!("a\rb\r\nc\n{}private\nd", "x".repeat(65537));
        for capacity in [1, 7, 8192, 70000] {
            let mut rows = vec![];
            frames(BufReader::with_capacity(capacity, data.as_bytes()), |s| {
                rows.push(s)
            })
            .unwrap();
            assert_eq!(rows, ["a", "b", "c", "[oversize output line omitted]", "d"]);
        }
    }

    #[test]
    fn observes_only_stdout_and_propagates_failures() {
        let mut rows = vec![];
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "printf 'out\\n'; printf 'diag\\n' >&2; exit 3"]);
        let err = stream_observe(&mut cmd, &mut Log::journal(), &[], |s| {
            rows.push(s.to_owned())
        })
        .unwrap_err();
        assert!(err.contains("exited 3"));
        assert_eq!(rows, ["out"]);
    }

    #[test]
    fn govc_progress_is_condensed() {
        let l = "\x1b[K[15-11-26 23:41:55] Uploading d.vmdk... (0%, 220.7KiB/s)\r\x1b[K[15-11-26 23:41:56] Uploading d.vmdk... (1%, 5.0MiB/s)";
        assert_eq!(
            last_frame(l),
            "[15-11-26 23:41:56] Uploading d.vmdk... (1%, 5.0MiB/s)"
        );
        assert!(is_progress(&last_frame(l)));
        assert!(!is_progress(
            "[15-11-26 23:43:23] Uploading d.vmdk... (100%, 32.0MiB/s)"
        ));
        assert!(!is_progress("[15-11-26 23:43:23] Uploading d.vmdk... OK"));
        assert_eq!(last_frame("plain"), "plain");
    }

    #[test]
    fn an_action_connects_the_store_only_when_it_needs_it() {
        let action = |v: serde_json::Value| serde_json::from_value::<Action>(v).unwrap();
        let away = |a: &Action| connect_store(a, || Err("Office NAS is not connected".into()));
        let point = "20261117-010101_database";
        for needs in [
            serde_json::json!({"kind": "engine-restore", "snapshot": point}),
            serde_json::json!({"kind": "engine-verify", "snapshot": point}),
            serde_json::json!({"kind": "engine-fetch", "snapshot": point, "disk": "disk0", "path": "/etc/hosts"}),
            serde_json::json!({"kind": "discard", "stage": "20261117T030405-a1b2c3"}),
            serde_json::json!({"kind": "media", "task": {"op": "restore", "snapshot": point, "file": "disk0.raw"}}),
            serde_json::json!({"kind": "destination", "task": {"op": "copy", "revision": "", "id": "0123456789abcdef"}}),
            serde_json::json!({"kind": "native-recovery", "task": {"op": "verify", "snapshot": point}}),
            serde_json::json!({"kind": "cleanup", "task": {"do": "scan"}}),
            serde_json::json!({"kind": "cleanup", "task": {"do": "due"}}),
            serde_json::json!({"kind": "cleanup", "task": {"do": "rule", "scope": "old-points", "days": 30}}),
        ] {
            let error = away(&action(needs.clone())).unwrap_err();
            assert!(error.contains("not connected"), "{needs}");
        }
        for elsewhere in [
            serde_json::json!({"kind": "run", "job": "airgap-engine-backup"}),
            serde_json::json!({"kind": "verify-mirror", "mirror": "owner/repo.git"}),
            serde_json::json!({"kind": "engine-instant-stop", "vm": "database"}),
            serde_json::json!({"kind": "cleanup", "task": {"do": "cancel", "id": "20261117T030405-a1b2c3"}}),
            serde_json::json!({"kind": "cleanup", "task": {"do": "unrule", "scope": "old-points"}}),
            serde_json::json!({"kind": "cleanup", "task": {"do": "forget-key", "bucket": "archive"}}),
            serde_json::json!({"kind": "destination", "task": {"op": "remove", "revision": "", "id": "0123456789abcdef", "confirm": ""}}),
        ] {
            away(&action(elsewhere)).unwrap();
        }
    }
}
