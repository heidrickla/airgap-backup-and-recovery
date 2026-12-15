//! Engine actions, carried out by `act` as root after the request was checked against the
//! inventory, and the guest file system unit (`airgap-console-guest@<run>_<vm>_<disk>`).
//!
//! The file browser needs a guest file system that outlives one action: libguestfs runs in its
//! own unit, beside the engine's snapshot mount unit, so the oneshot action unit can end
//! without taking it down. Both are read-only; unmounting stops them.

use crate::act::{ActResult, Log, stream};
use crate::browse::{self, Listing};
use crate::engine;
use crate::paths::*;
use crate::sys::{self, cmd, output};
use crate::validate::{self, Action};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

const GIB: u64 = 1 << 30;
/// A single guest file offered for download stops at this size.
pub const FETCH_MAX: u64 = 16 * GIB;
const GUEST_WAIT: Duration = Duration::from_secs(240);

pub fn guest_dir(vm: &str, run: &str, disk: &str) -> String {
    format!("{ENGINE_GUEST}/{vm}/{run}/{disk}")
}

pub fn guest_unit(run: &str, vm: &str, disk: &str) -> String {
    format!("airgap-console-guest@{run}_{vm}_{disk}.service")
}

/// `<run>_<vm>_<disk>` -> (run, vm, disk), each checked.
pub fn split_instance(i: &str) -> Option<(&str, &str, &str)> {
    let (snap, disk) = i.rsplit_once('_')?;
    let (run, vm) = engine::split_snapshot(snap)?;
    (validate::snapshot_ok(snap) && validate::disk_ok(disk)).then_some((run, vm, disk))
}

fn mountinfo() -> String {
    std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default()
}

fn mounted(dir: &str) -> bool {
    engine::is_mount_point(&mountinfo(), dir)
}

fn engine_cmd() -> Result<std::process::Command, String> {
    cmd(ENGINE_BIN)
}

pub fn execute(id: &str, a: &Action, log: &mut Log, res: &mut ActResult) -> Result<String, String> {
    match a {
        Action::EngineBackup { vm, options } => {
            crate::act::stream_redacted(&mut options.command(vm)?, log, &sys::cred_values()?)?;
            Ok(format!("engine backup of {vm} finished"))
        }
        Action::EngineRollup { snapshot, days, .. } => {
            stream(
                engine_cmd()?.args(["rollup", snapshot, &days.to_string()]),
                log,
            )?;
            Ok(format!(
                "Verified {snapshot} locally and retained its full map for at least {days} days from capture. Check the next offsite copy for remote protection."
            ))
        }
        Action::EngineVerify { snapshot } => {
            stream(engine_cmd()?.args(["check-restore", snapshot]), log)?;
            Ok(format!(
                "{snapshot}: every file restored with every chunk authenticated and re-hashed against its id; whole-file hashes compared where the run recorded one"
            ))
        }
        Action::EngineBootcheckPoint { snapshot } => {
            let (run, vm) = engine::split_snapshot(snapshot).ok_or("choose a valid snapshot")?;
            stream(engine_cmd()?.args(["bootcheck-point", snapshot]), log)?;
            let state = std::fs::read(format!("{ENGINE_STATE}/point-checks.json"))
                .map_err(|e| format!("read selected boot check: {e}"))?;
            let report: serde_json::Value =
                serde_json::from_slice(&state).map_err(|e| e.to_string())?;
            let point = &report["latest"][vm];
            if point["run"] != run || point["vm"] != vm || point["result"] != "pass" {
                return Err(format!("no matching successful boot check for {snapshot}"));
            }
            Ok(format!(
                "{snapshot}: boot check passed, heartbeat after {} s on {}",
                point["heartbeat_seconds"],
                point["host"].as_str().unwrap_or("?")
            ))
        }
        Action::EngineBootcheck { vm } => {
            let r = stream(engine_cmd()?.args(["bootcheck", "--vms", vm]), log);
            let latest = std::fs::read_to_string(format!("{ENGINE_STATE}/bootchecks.json"))
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                .map(|v| v["latest"][vm.as_str()].clone())
                .unwrap_or_default();
            let result = latest["result"].as_str().unwrap_or("unknown").to_string();
            r?;
            if result == "pass" {
                Ok(format!(
                    "{vm}: boot check passed, heartbeat after {} s on {}",
                    latest["heartbeat_seconds"],
                    latest["host"].as_str().unwrap_or("?")
                ))
            } else {
                Err(format!(
                    "{vm}: boot check {result}: {}",
                    latest["reason"].as_str().unwrap_or("")
                ))
            }
        }
        Action::EngineRestore { snapshot } => {
            stream(engine_cmd()?.args(["restore-vm", snapshot]), log)?;
            Ok(last_line(id, "restored ").unwrap_or_else(|| format!("{snapshot} restored")))
        }
        Action::EngineRestoreOci {
            snapshot,
            target,
            name,
            revision,
            confirm,
        } => {
            stream(
                engine_cmd()?.args([
                    "oci",
                    "restore",
                    snapshot,
                    target,
                    name,
                    revision,
                    "--confirm",
                    confirm,
                ]),
                log,
            )?;
            Ok(last_line(id, "OCI instance ")
                .unwrap_or_else(|| format!("OCI restore of {snapshot} finished")))
        }
        Action::EngineInstant { snapshot, host } => {
            let (run, vm) = crate::engine::split_snapshot(snapshot)
                .ok_or_else(|| format!("bad snapshot name {snapshot}"))?;
            let mut cmd = engine_cmd()?;
            cmd.args(["instant", vm, run]);
            if let Some(host) = host {
                cmd.args(["--host", host]);
            }
            stream(&mut cmd, log)?;
            Ok(format!(
                "zz-instant-{vm} running from {snapshot}, isolated; keep it to move it onto a host datastore, or stop it"
            ))
        }
        Action::EngineInstantKeep { vm } => {
            stream(engine_cmd()?.args(["instant-finish", vm]), log)?;
            Ok(last_line(id, "kept as ").unwrap_or_else(|| format!("{vm}: instant VM kept")))
        }
        Action::EngineInstantStop { vm } => {
            stream(engine_cmd()?.args(["instant-teardown", vm]), log)?;
            Ok(format!(
                "zz-instant-{vm} destroyed; NFS released, the snapshot unmounted"
            ))
        }
        Action::EngineReadyFix { vm, confirm } => {
            let mut c = cmd(adapter_engine())?;
            c.args(["ready-fix", vm]);
            if !confirm.is_empty() {
                c.args(["--confirm", confirm]);
            }
            stream(&mut c, log)?;
            Ok(last_line(id, &format!("{vm}: ")).unwrap_or_else(|| format!("{vm}: done")))
        }
        Action::EngineReadyMark { vm, mark } => {
            stream(cmd(adapter_engine())?.args(["ready-mark", vm, mark]), log)?;
            Ok(last_line(id, &format!("{vm}: ")).unwrap_or_else(|| format!("{vm}: {mark}")))
        }
        Action::EngineReadiness { vm } => {
            let r = stream(cmd(adapter_engine())?.args(["readiness", "--vms", vm]), log);
            let row = std::fs::read_to_string(format!("{ENGINE_STATE}/readiness.json"))
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                .map(|v| v["vms"][vm.as_str()].clone())
                .unwrap_or_default();
            r?;
            let verdict = row["verdict"].as_str().unwrap_or("unknown");
            if verdict == "not inspected" || verdict == "unknown" {
                return Err(format!(
                    "{vm}: not inspected: {}",
                    row["error"].as_str().unwrap_or("no report written")
                ));
            }
            let n = row["missing"].as_array().map_or(0, Vec::len);
            Ok(if n == 0 {
                format!("{vm}: {verdict}")
            } else {
                format!("{vm}: {verdict}, {n} to fix before a move")
            })
        }
        Action::WorkerTest { worker } => {
            stream(engine_cmd()?.args(["worker-test", worker]), log)?;
            Ok(format!("self-test of {worker} passed"))
        }
        Action::EnableCbt { vm } => {
            stream(engine_cmd()?.args(["cbt-enable", vm]), log)?;
            Ok(last_line(id, "CBT on for ").unwrap_or_else(|| format!("CBT on for {vm}")))
        }
        Action::EngineBrowse {
            snapshot,
            disk,
            path,
        } => {
            let root = ensure_guest(snapshot, disk, log)?;
            let (entries, truncated) = browse::list(Path::new(&root), path)?;
            log.line(&format!(
                "{disk}:{path}: {} entries{}",
                entries.len(),
                if truncated { " (cut)" } else { "" }
            ));
            let n = entries.len();
            res.listing = Some(Listing {
                snapshot: snapshot.clone(),
                disk: disk.clone(),
                path: path.clone(),
                entries,
                truncated,
            });
            Ok(format!("{n} entries in {disk}:{path}"))
        }
        Action::EngineFetch {
            snapshot,
            disk,
            path,
        } => {
            let root = ensure_guest(snapshot, disk, log)?;
            let free = sys::df(STATE_DIR).map(|x| x.1).unwrap_or(0);
            let max = FETCH_MAX.min(free.saturating_sub(GIB));
            let file = format!("{id}.file");
            let dest = format!("{DOWNLOADS}/{file}");
            let n = browse::copy_out(Path::new(&root), path, Path::new(&dest), max)?;
            std::os::unix::fs::chown(&dest, Some(0), sys::gid_of(GROUP))
                .map_err(|e| e.to_string())?;
            res.download = Some(file);
            res.download_name = Some(browse::base_name(path));
            log.line(&format!("copied {disk}:{path}, {n} bytes"));
            Ok(format!("{disk}:{path} ready for download, {n} bytes"))
        }
        Action::EngineMount { snapshot } => {
            let (run, vm) = engine::split_snapshot(snapshot).ok_or("bad snapshot name")?;
            let dir = format!("{ENGINE_MNT}/{vm}/{run}");
            if !mounted(&dir) {
                stream(engine_cmd()?.args(["mount", vm, run]), log)?;
            }
            if !mounted(&dir) {
                return Err("The read-only mount did not appear".into());
            }
            Ok(format!("Mounted {snapshot} read-only at {dir}"))
        }
        Action::EngineUnmount { snapshot } => unmount(snapshot, log),
        _ => Err("not an engine action".into()),
    }
}

/// The guest root of a snapshot's disk, mounting the snapshot and its guest file system first
/// when they are not up.
pub(crate) fn ensure_guest(snapshot: &str, disk: &str, log: &mut Log) -> Result<String, String> {
    let (run, vm) = engine::split_snapshot(snapshot).ok_or("bad snapshot name")?;
    let dir = guest_dir(vm, run, disk);
    if mounted(&dir) {
        return Ok(dir);
    }
    let snap_dir = format!("{ENGINE_MNT}/{vm}/{run}");
    if !mounted(&snap_dir) {
        log.line(&format!("mounting {snapshot} read-only"));
        stream(engine_cmd()?.args(["mount", vm, run]), log)?;
    }
    let raw = format!("{snap_dir}/{disk}.raw");
    if !Path::new(&raw).exists() {
        return Err(format!("{snapshot} has no {disk}"));
    }
    let unit = guest_unit(run, vm, disk);
    log.line(&format!(
        "opening the guest file system: systemctl start {unit}"
    ));
    output(cmd("systemctl")?.args(["start", &unit]))?;
    let t0 = Instant::now();
    while t0.elapsed() < GUEST_WAIT {
        if mounted(&dir) {
            log.line(&format!(
                "guest file system open after {} s",
                t0.elapsed().as_secs()
            ));
            return Ok(dir);
        }
        let state = output(cmd("systemctl")?.args(["is-active", &unit])).unwrap_or_default();
        if !matches!(state.trim(), "active" | "activating") {
            break;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    let tail =
        output(cmd("journalctl")?.args(["-u", &unit, "-n", "15", "-o", "cat", "--no-pager"]))
            .unwrap_or_default();
    for l in tail.lines() {
        log.line(&format!("  {l}"));
    }
    let _ = cmd("systemctl")?.args(["stop", &unit]).status();
    Err(format!(
        "the guest file system of {snapshot} {disk} did not open"
    ))
}

fn unmount(snapshot: &str, log: &mut Log) -> Result<String, String> {
    let (run, vm) = engine::split_snapshot(snapshot).ok_or("bad snapshot name")?;
    let mut closed = Vec::new();
    for (r, v, disk) in engine::guest_mounts(&mountinfo()) {
        if r != run || v != vm {
            continue;
        }
        let unit = guest_unit(run, vm, &disk);
        log.line(&format!(
            "closing the guest file system: systemctl stop {unit}"
        ));
        let _ = output(cmd("systemctl")?.args(["stop", &unit]));
        let dir = guest_dir(vm, run, &disk);
        // A guest mount the engine's own `ls --keep` left, outside our unit.
        if mounted(&dir) {
            stream(cmd("guestunmount")?.arg(&dir), log)?;
        }
        if mounted(&dir) {
            return Err(format!("{dir} is still mounted"));
        }
        prune_guest_dirs(&dir);
        closed.push(disk);
    }
    let snap_dir = format!("{ENGINE_MNT}/{vm}/{run}");
    if mounted(&snap_dir) {
        stream(engine_cmd()?.args(["unmount", vm, run]), log)?;
    }
    if mounted(&snap_dir) {
        return Err(format!("{snap_dir} is still mounted"));
    }
    Ok(if closed.is_empty() {
        format!("{snapshot} unmounted")
    } else {
        format!(
            "{snapshot} unmounted with its guest file systems ({})",
            closed.join(", ")
        )
    })
}

/// Removes an emptied guest directory and its empty parents up to the guest base.
fn prune_guest_dirs(dir: &str) {
    let base = Path::new(ENGINE_GUEST);
    let mut d = PathBuf::from(dir);
    while d.starts_with(base) && d != base {
        if std::fs::remove_dir(&d).is_err() {
            break;
        }
        d.pop();
    }
}

/// `airgap-console guest-serve <run>_<vm>_<disk>`, the main process of the guest unit: becomes
/// libguestfs' `guestmount`, read-only, in the foreground so the unit holds it.
pub fn guest_serve(inst: Option<&String>) -> ExitCode {
    let Some((run, vm, disk)) = inst.and_then(|i| split_instance(i)) else {
        eprintln!("usage: airgap-console guest-serve <run>_<vm>_<disk>");
        return ExitCode::from(2);
    };
    let raw = format!("{ENGINE_MNT}/{vm}/{run}/{disk}.raw");
    if !mounted(&format!("{ENGINE_MNT}/{vm}/{run}")) || !Path::new(&raw).exists() {
        eprintln!("{raw}: the snapshot is not mounted");
        return ExitCode::FAILURE;
    }
    let dir = guest_dir(vm, run, disk);
    if let Err(e) = sys::ensure_dir(&dir, 0o700, 0, Some(0)) {
        eprintln!("{e}");
        return ExitCode::FAILURE;
    }
    let mut c = match cmd("guestmount") {
        Ok(c) => c,
        Err(e) => {
            eprintln!("guestmount: {e}");
            return ExitCode::FAILURE;
        }
    };
    let err = c
        .args(["--no-fork", "--ro", "-i", "--format=raw", "-a", &raw, &dir])
        .exec();
    eprintln!("guestmount: {err}");
    ExitCode::FAILURE
}

/// `airgap-console guest-stop <instance>`, the unit's ExecStop: unmounts, which ends guestmount.
pub fn guest_stop(inst: Option<&String>) -> ExitCode {
    let Some((run, vm, disk)) = inst.and_then(|i| split_instance(i)) else {
        eprintln!("usage: airgap-console guest-stop <run>_<vm>_<disk>");
        return ExitCode::from(2);
    };
    let dir = guest_dir(vm, run, disk);
    if mounted(&dir)
        && !cmd("guestunmount").is_ok_and(|mut c| c.arg(&dir).status().is_ok_and(|s| s.success()))
    {
        eprintln!("guestunmount {dir} failed");
        return ExitCode::FAILURE;
    }
    prune_guest_dirs(&dir);
    ExitCode::SUCCESS
}

/// The last line of an action's log that starts with `prefix`: the engine's own summary.
fn last_line(id: &str, prefix: &str) -> Option<String> {
    std::fs::read_to_string(crate::act::log_path(id))
        .ok()?
        .lines()
        .rev()
        .find(|l| l.starts_with(prefix))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_instances() {
        assert_eq!(
            split_instance("20261116-005413_CertManager_disk0"),
            Some(("20261116-005413", "CertManager", "disk0"))
        );
        assert_eq!(
            split_instance("20261116-005413_zz_odd_name_disk1"),
            Some(("20261116-005413", "zz_odd_name", "disk1"))
        );
        for bad in [
            "20261116-005413_CertManager",
            "20261116-005413_../x_disk0",
            "x_CertManager_disk0",
            "20261116-005413_CertManager_disk0/..",
            "",
        ] {
            assert_eq!(split_instance(bad), None, "{bad}");
        }
        assert_eq!(
            guest_unit("20261116-005413", "CertManager", "disk0"),
            "airgap-console-guest@20261116-005413_CertManager_disk0.service"
        );
        assert_eq!(
            guest_dir("CertManager", "20261116-005413", "disk0"),
            "/run/airgap-engine/guest/CertManager/20261116-005413/disk0"
        );
    }
}
