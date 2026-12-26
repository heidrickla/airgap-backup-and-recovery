//! A Linux server backed up over SSH: every file of its own disks, streamed straight into the
//! engine, so this backup server never needs room for a second copy.
use super::{super::collect, *};
use crate::{
    connect::source::{self, Facts, Reading},
    native_point::Receipt,
};
use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Child, Stdio},
};

/// Longer than a first backup of a few terabytes takes over an ordinary network, and shorter
/// than the job that runs it may last.
const CAPTURE: &str = "7h";
const PIECE: usize = 1 << 20;

fn alias(profile: &Profile) -> Res<&str> {
    profile
        .native
        .as_ref()
        .and_then(|n| n.ssh.as_deref())
        .ok_or_else(|| "This server has no saved connection. Connect it again.".into())
}

fn ask(profile: &Profile, word: &str, timeout: &str) -> Res<Facts> {
    let alias = alias(profile)?;
    let ssh = collect::ssh_command(alias, timeout, source::COMMAND)?;
    source::facts(&source::ask(ssh, word, &source::program(alias)?)?)
}

pub(crate) fn scan(profile: &Profile) -> Res<collect::Scan> {
    let facts = ask(profile, "facts", "60s")?;
    if facts.identity.is_empty() {
        return Err("This server did not say which machine it is. Connect it again.".into());
    }
    if let Some(report) = &facts.program
        && let Err(e) = crate::progress::accept(alias(profile)?, report.as_bytes())
    {
        eprintln!("report of {}: {e}", facts.name);
    }
    let used = facts.filesystems.iter().map(|f| f.bytes).sum();
    Ok(collect::Scan {
        instance: Some(facts.identity.clone()),
        objects: vec![Object {
            id: "server".into(),
            kind: "server".into(),
            name: facts.name,
            os: Some(facts.os),
            state: Some("connected".into()),
            address: Some(profile.address.clone()),
            disk_bytes: Some(used).filter(|n| *n > 0),
            identity: Some(facts.identity),
            hardware: facts.hardware,
            ..Object::default()
        }],
        rule_inventory: None,
    })
}

pub(super) fn preflight(target: &Target) -> Res<()> {
    let facts = ask(&target.profile, "facts", "60s")?;
    same_machine(target, Some(&facts.identity))?;
    facts.ready()
}

fn files(count: u64) -> String {
    format!("{count} file{}", if count == 1 { "" } else { "s" })
}

fn same_machine(target: &Target, identity: Option<&String>) -> Res<()> {
    if identity == Some(&target.identity) {
        Ok(())
    } else {
        Err("Another machine answers at this server's address. If you replaced the server, remove it here and add it again.".into())
    }
}

/// The engine's own last words. It writes no secret, and most are about room.
fn refused(errors: &str) -> String {
    if errors.contains("no space:") || errors.contains("No space left on device") {
        return "The disk that holds the backups is full. Free some space on it or choose a larger one, then try again.".into();
    }
    match super::last_words(errors) {
        Some(said) => format!("The backup could not be stored: {said}"),
        None => "The backup could not be stored. Check the backup disk on the Storage page.".into(),
    }
}

/// Where a restored server goes. It never needs the server itself, which may be gone.
pub(super) const RESTORES_TO: &str = "A folder on this backup server";
pub(super) const LOCAL: &str = "local";

/// Whether this task is about a server's files, refusing what does not fit such a point.
pub(super) fn handles(task: &Task, point: &Point) -> Res<bool> {
    let server = point.workload.server.is_some();
    match task {
        Task::Browse { path, .. } | Task::Fetch { path, .. } => {
            if !server {
                Err("Only the backup of a Linux server can be opened like this".into())
            } else if !crate::browse::guest_path_ok(path) {
                Err("Choose a file or folder from the list".into())
            } else {
                Ok(true)
            }
        }
        Task::Restore {
            destination,
            revision,
            ..
        } if server => {
            if revision != LOCAL {
                Err("This recovery point changed. Open it again.".into())
            } else if destination == "/" || !crate::browse::guest_path_ok(destination) {
                Err("Enter the full path of a new or empty folder on this backup server, for example /srv/restore".into())
            } else {
                Ok(true)
            }
        }
        _ => Ok(false),
    }
}

/// Runs one of the engine's file commands and returns what it printed.
fn engine_files(args: &[&str]) -> Res<Value> {
    let output = sys::cmd(adapter_engine())?
        .args(args)
        .output()
        .map_err(|_| "Cannot start the backup engine")?;
    let errors = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(super::last_words(&errors)
            .unwrap_or_else(|| "The backup engine could not read this backup".into()));
    }
    serde_json::from_slice(&output.stdout).map_err(|_| "The backup engine gave no answer".into())
}

pub(super) fn recover(
    task: &Task,
    point: &Point,
    id: &str,
    log: &mut Log,
    res: &mut ActResult,
) -> Res<String> {
    let snapshot = &point.snapshot;
    match task {
        Task::Browse { path, .. } => {
            let found = engine_files(&["native-list", snapshot, path])?;
            let entries: Vec<crate::browse::GuestEntry> =
                serde_json::from_value(found["entries"].clone())
                    .map_err(|_| "The backup engine gave no list")?;
            let n = entries.len();
            res.listing = Some(crate::browse::Listing {
                snapshot: snapshot.clone(),
                disk: FILES.into(),
                path: path.clone(),
                entries,
                truncated: found["truncated"] == true,
            });
            Ok(format!("{n} entries in {path}"))
        }
        Task::Fetch { path, .. } => {
            let free = sys::df(crate::paths::STATE_DIR).map_or(0, |(_, free)| free);
            let max = crate::engine_act::FETCH_MAX.min(free.saturating_sub(1 << 30));
            let file = format!("{id}.file");
            let dest = format!("{}/{file}", crate::paths::DOWNLOADS);
            let got = engine_files(&["native-file", snapshot, path, &max.to_string(), &dest])?;
            std::os::unix::fs::chown(&dest, Some(0), sys::gid_of(crate::paths::GROUP))
                .and_then(|()| {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&dest, fs::Permissions::from_mode(0o640))
                })
                .map_err(|e| e.to_string())?;
            res.download = Some(file);
            res.download_name = Some(crate::browse::base_name(path));
            Ok(format!(
                "{path} is ready to download, {} bytes",
                got["size"]
            ))
        }
        Task::Restore { destination, .. } => {
            log.line(&format!(
                "Restore every file of {} to {destination}",
                point.workload.name
            ));
            let done = engine_files(&["native-tree", snapshot, destination])?;
            let apart: Vec<_> = done["apart"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            for line in &apart {
                log.line(line);
            }
            let note = if apart.is_empty() {
                ""
            } else {
                " Some of it is not quite as it was. The log of this request says what."
            };
            Ok(format!(
                "Restored {} files and folders to {destination}/files. Only root can open the folder.{note}",
                done["files"]
            ))
        }
        Task::Verify { .. } => Err("Verify reads the whole point".into()),
    }
}

/// The name the file browser shows where a virtual machine has a disk.
pub(super) const FILES: &str = "files";

/// Ends a helper that was left running by an early return.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub(super) fn capture(target: &Target, log: &mut Log) -> Res<Point> {
    let alias = alias(&target.profile)?;
    let program = source::program(alias)?;
    let ssh = collect::ssh_command(alias, CAPTURE, source::COMMAND)?;
    let mut engine = sys::cmd(adapter_engine())?;
    engine.args(["native-backup", "-"]);
    crate::jobs::owes_copies(&mut engine)?;
    capture_with(target, ssh, &program, engine, log)
}

fn capture_with(
    target: &Target,
    mut ssh: std::process::Command,
    program: &str,
    mut engine: std::process::Command,
    log: &mut Log,
) -> Res<Point> {
    let piped = |command: &mut std::process::Command, what: &str| {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map(Running)
            .map_err(|_| format!("Cannot start {what} on this backup server"))
    };
    let mut engine = piped(&mut engine, "the backup engine")?;
    let mut store = engine.0.stdin.take().expect("piped");
    let mut answers = BufReader::new(engine.0.stdout.take().expect("piped"));
    let complaints = engine.0.stderr.take().expect("piped");
    let complaints = std::thread::spawn(move || source::limited(complaints));
    let give_up = |mut engine: Running, complaints: std::thread::JoinHandle<String>| {
        let _ = engine.0.wait();
        refused(&complaints.join().unwrap_or_default())
    };
    // The engine says so once no other job is using the store. Only then does the server start,
    // so it never holds a snapshot open while it waits its turn.
    let mut ready = String::new();
    let _ = answers.by_ref().take(64).read_line(&mut ready);
    if ready != "ready\n" {
        drop(store);
        return Err(give_up(engine, complaints));
    }
    log.line(&format!("Connect to {}", target.label));
    let mut ssh = piped(&mut ssh, "ssh")?;
    let mut request = ssh.0.stdin.take().expect("piped");
    let mut data = ssh.0.stdout.take().expect("piped");
    let said = ssh.0.stderr.take().expect("piped");
    let body = source::request("capture auto", program);
    let (reading, stored, bytes) = std::thread::scope(|scope| {
        scope.spawn(move || {
            let _ = request.write_all(&body);
        });
        let follower = scope.spawn(|| {
            let mut reading = Reading::default();
            reading.follow(said, &mut |line| log.line(line));
            reading
        });
        let mut piece = vec![0; PIECE];
        let mut bytes = 0u64;
        let stored = loop {
            match data.read(&mut piece) {
                Ok(0) => break true,
                Ok(n) => {
                    bytes += n as u64;
                    let length = (n as u32).to_le_bytes();
                    if store
                        .write_all(&length)
                        .and_then(|()| store.write_all(&piece[..n]))
                        .is_err()
                    {
                        break false;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break true,
            }
        };
        // Closing this end is what stops a server whose data nobody can store any more.
        drop(data);
        (follower.join().unwrap_or_default(), stored, bytes)
    });
    let status = ssh.0.wait().map_err(|_| "Cannot wait for ssh")?;
    if !stored {
        drop(store);
        return Err(give_up(engine, complaints));
    }
    let leftover = reading.leftover;
    let identity = reading.identity.clone();
    // Without the end mark below, the engine keeps nothing of what it was sent.
    let (server, layout) = reading.finish(status)?;
    same_machine(target, identity.as_ref())?;
    if leftover {
        log.line("A snapshot could not be removed from the server. The next backup tries again.");
    }
    if server.changed + server.vanished > 0 {
        log.line(&format!(
            "While they were read, {} changed and {} disappeared, among them {}",
            files(server.changed),
            files(server.vanished),
            server.named.join(", ")
        ));
    }
    let mut workload = target.workload();
    workload.consistency = Some(server.consistency());
    workload.server = Some(server);
    log.line(&format!(
        "Received {:.1} GB. Read back every byte from the encrypted store",
        bytes as f64 / 1e9
    ));
    let receipt = Receipt { workload, layout };
    let sent = store
        .write_all(&0u32.to_le_bytes())
        .and_then(|()| {
            store.write_all(&serde_json::to_vec(&receipt).expect("a receipt serializes"))
        })
        .is_ok();
    drop(store);
    let mut answer = String::new();
    let _ = answers.take(8 << 20).read_to_string(&mut answer);
    let status = engine
        .0
        .wait()
        .map_err(|_| "Cannot wait for the backup engine")?;
    if !sent || !status.success() {
        return Err(give_up(engine, complaints));
    }
    let point = answer
        .lines()
        .filter_map(|line| serde_json::from_str::<Point>(line).ok())
        .find(valid_point)
        .ok_or("The backup engine gave no receipt for this backup")?;
    if point.workload != receipt.workload || point.bytes != bytes {
        return Err("The backup engine's receipt is for something else".into());
    }
    Ok(point)
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
