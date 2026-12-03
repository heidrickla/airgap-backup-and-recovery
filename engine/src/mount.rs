//! Read-only snapshot mounts at `/run/airgap-engine/mnt/<vm>/<run>/`, each served by its own
//! unit, `airgap-engine-mount@<run>_<vm>.service` (Type=notify: `systemctl start` returns once
//! the mount is up). libguestfs, boot checks and instant recovery all read through it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::json;

use crate::paths::{MNT_DIR, STATE_DIR, valid_vm_name};
use crate::store::snapshot::split_name;
use crate::store::{Repo, open_default};
use crate::util::{
    Res, capture, checked, gc_lock, log, read_json, rfc3339, unix_now, update_json_with,
};

pub fn dir_of(vm: &str, run: &str) -> PathBuf {
    Path::new(MNT_DIR).join(vm).join(run)
}

pub fn unit_of(name: &str) -> String {
    format!("airgap-engine-mount@{name}.service")
}

/// The snapshot name for a VM and a run stamp or `latest`.
pub fn resolve(repo: &Repo, vm: &str, run: &str) -> Res<String> {
    if !valid_vm_name(vm) {
        return Err(format!("bad VM name {vm:?}"));
    }
    let mut runs: Vec<String> = repo
        .list_snapshots()?
        .into_iter()
        .filter_map(|n| {
            split_name(&n)
                .filter(|(_, v)| *v == vm)
                .map(|(r, _)| r.to_string())
        })
        .collect();
    runs.sort();
    let r = if run == "latest" {
        runs.pop().ok_or_else(|| format!("no snapshot of {vm}"))?
    } else if runs.iter().any(|r| r == run) {
        run.to_string()
    } else {
        return Err(format!("no snapshot {run}_{vm}"));
    };
    Ok(format!("{r}_{vm}"))
}

fn split(name: &str) -> Res<(String, String)> {
    let (run, vm) = split_name(name).ok_or_else(|| format!("bad snapshot name {name:?}"))?;
    if !valid_vm_name(vm) {
        return Err(format!("bad VM name in {name:?}"));
    }
    Ok((vm.to_string(), run.to_string()))
}

/// Mounts a snapshot through its unit; returns the directory.
pub fn mount(vm: &str, run: &str) -> Res<PathBuf> {
    let name = resolve(&open_default()?, vm, run)?;
    let (vm, run) = split(&name)?;
    let dir = dir_of(&vm, &run);
    if is_mounted(&dir) {
        return Ok(dir);
    }
    // Who made the mount, before it exists, so `cleanup` leaves what it did not make.
    if let Err(e) = record_owner(&name) {
        log(&format!("{name}: owner not recorded: {e}"));
    }
    checked(
        Command::new("systemctl").args(["start", &unit_of(&name)]),
        "systemctl start",
    )?;
    if !is_mounted(&dir) {
        return Err(format!(
            "{} started but {} is not mounted",
            unit_of(&name),
            dir.display()
        ));
    }
    Ok(dir)
}

pub fn unmount(vm: &str, run: &str) -> Res<()> {
    let name = if run == "latest" {
        resolve(&open_default()?, vm, run)?
    } else {
        format!("{run}_{vm}")
    };
    split(&name)?;
    checked(
        Command::new("systemctl").args(["stop", &unit_of(&name)]),
        "systemctl stop",
    )?;
    let (vm, run) = split(&name)?;
    let dir = dir_of(&vm, &run);
    if is_mounted(&dir) {
        return Err(format!("{} is still mounted (busy?)", dir.display()));
    }
    Ok(())
}

/// The unit's main process: mounts, tells systemd it is ready, serves until unmounted.
pub fn serve(name: &str) -> Res<()> {
    let (vm, run) = split(name)?;
    let dir = dir_of(&vm, &run);
    fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    let mut session = {
        // Shared GC lock while the pack index is loaded and until the mount shows in mountinfo:
        // GC cannot move chunks meanwhile, and from then on it pins every pack holding a chunk
        // of this snapshot.
        let _gc = gc_lock(true)?;
        let repo = open_default()?;
        let snap = repo.load_snapshot(name)?;
        let fs_ = crate::fusefs::SnapFs::new(repo, snap);
        // Session::new mounts; run() serves until the file system is unmounted. (A
        // BackgroundSession's join() unmounts first, so it cannot be used to wait.)
        fuser::Session::new(fs_, &dir, &crate::fusefs::options(name))
            .map_err(|e| format!("FUSE mount at {}: {e}", dir.display()))?
    };
    log(&format!("{name} mounted read-only at {}", dir.display()));
    sd_notify("READY=1");
    write_state();
    let served = session.run();
    drop(session);
    let _ = fs::remove_dir(&dir);
    let _ = fs::remove_dir(dir.parent().unwrap_or(&dir));
    write_state();
    log(&format!("{name} unmounted"));
    served.map_err(|e| format!("FUSE session: {e}"))
}

/// ExecStop and ExecStopPost: unmount (lazily after the server is gone) and tidy up.
pub fn stop(name: &str, lazy: bool) -> Res<()> {
    let (vm, run) = split(name)?;
    let dir = dir_of(&vm, &run);
    if is_mounted(&dir) {
        let mut c = Command::new("umount");
        if lazy {
            c.arg("-l");
        }
        let o = capture(c.arg(&dir))?;
        if !o.ok() {
            return Err(format!("umount {}: {}", dir.display(), o.why()));
        }
    }
    let _ = fs::remove_dir(&dir);
    let _ = fs::remove_dir(dir.parent().unwrap_or(&dir));
    write_state();
    Ok(())
}

/// (snapshot name, mount directory) of every engine FUSE mount, from mountinfo. Unread is an
/// error, never "nothing mounted": GC would unpin the packs a mount reads through.
pub fn active() -> Res<Vec<(String, PathBuf)>> {
    active_at(Path::new("/proc/self/mountinfo"))
}

fn active_at(path: &Path) -> Res<Vec<(String, PathBuf)>> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(parse_mountinfo(&text))
}

pub fn parse_mountinfo(text: &str) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let mp = left.split(' ').nth(4).unwrap_or("");
        let mut r = right.split(' ');
        let (fstype, source) = (r.next().unwrap_or(""), r.next().unwrap_or(""));
        // The pure-Rust mount ignores the subtype, so the type is `fuse`; the source names us.
        if (fstype == "fuse" || fstype == "fuse.airgap")
            && mp.starts_with(MNT_DIR)
            && let Some(name) = source.strip_prefix("airgap:")
        {
            out.push((name.to_string(), PathBuf::from(mp)));
        }
    }
    out
}

pub fn is_mounted(dir: &Path) -> bool {
    // Only guards a mount or unmount, which fails on its own when this is wrong.
    active().is_ok_and(|a| a.iter().any(|(_, d)| d == dir))
}

fn state_path() -> PathBuf {
    Path::new(STATE_DIR).join("mounts.json")
}

/// A browse mount (the console, `mount`, `ls`/`cp --keep`) or one with no known maker is removed
/// by `cleanup` only once it is this old and its maker is gone.
pub const BROWSE_LIMIT_SECS: u64 = 72 * 3600;
/// An owner record younger than this survives without its mount: the mount is being started.
const PENDING_SECS: u64 = 600;

/// Who is making a mount, from the command this process runs.
pub fn owner_kind(cmd: Option<&str>) -> &'static str {
    match cmd {
        Some("readiness") => "readiness",
        Some("instant") => "instant",
        Some("bootcheck") => "bootcheck",
        Some("restore-vm") => "restore",
        _ => "browse",
    }
}

/// A process's start time (clock ticks since boot, `/proc/<pid>/stat` field 22), which tells a
/// living owner from a reused pid.
pub fn proc_start(pid: u64) -> Option<u64> {
    let t = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &t[t.rfind(')')? + 1..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// Whether the process an owner record names still runs (same pid, same start time).
pub fn owner_alive(rec: &serde_json::Value) -> bool {
    match (rec["pid"].as_u64(), rec["pid_start"].as_u64()) {
        (Some(pid), Some(start)) => proc_start(pid) == Some(start),
        _ => false,
    }
}

fn record_owner(name: &str) -> Res<()> {
    let pid = u64::from(std::process::id());
    let now = unix_now();
    let kind = owner_kind(std::env::args().nth(1).as_deref());
    update_json_with(&state_path(), |cur| {
        let mut v = derived(cur);
        v["owners"][name] = json!({"owner": kind, "pid": pid, "pid_start": proc_start(pid),
                                   "since": rfc3339(now), "since_unix": now});
        v["updated"] = json!(rfc3339(now));
        Ok(v)
    })
    .map(|_| ())
}

/// mounts.json is rebuilt from mountinfo; an unreadable one is replaced, which leaves every mount
/// without a record, and so to the browse limit.
fn derived(cur: Res<Option<serde_json::Value>>) -> serde_json::Value {
    match cur {
        Ok(Some(v)) if v.is_object() => v,
        Ok(_) => json!({"schema": 1}),
        Err(e) => {
            log(&format!("{e}; rebuilt from mountinfo"));
            json!({"schema": 1})
        }
    }
}

/// The owner records, for `cleanup`. Unreadable is an error, and then no mount is removed.
pub fn owners() -> Res<serde_json::Value> {
    Ok(read_json(&state_path())?.unwrap_or_else(|| json!({})))
}

/// mounts.json from the active mounts and the earlier records: each mount with its owner, the
/// owner records of mounts that are gone dropped, a mount nobody recorded noted as first seen now.
pub fn merge_state(
    prev: serde_json::Value,
    active: &[(String, PathBuf)],
    now: u64,
) -> serde_json::Value {
    let mut owners = prev["owners"].as_object().cloned().unwrap_or_default();
    owners.retain(|name, rec| {
        active.iter().any(|(n, _)| n == name)
            || now.saturating_sub(rec["since_unix"].as_u64().unwrap_or(0)) < PENDING_SECS
    });
    for (name, _) in active {
        owners.entry(name.clone()).or_insert_with(|| {
            json!({"owner": "unknown", "pid": null, "pid_start": null,
                   "since": rfc3339(now), "since_unix": now})
        });
    }
    let list: Vec<_> = active
        .iter()
        .map(|(name, dir)| {
            let (vm, run) = split(name).unwrap_or_default();
            let rec = &owners[name];
            json!({"snapshot": name, "vm": vm, "run": run, "path": dir, "unit": unit_of(name),
                   "owner": rec["owner"], "owner_pid": rec["pid"], "since": rec["since"]})
        })
        .collect();
    json!({"schema": 1, "updated": rfc3339(now), "mounts": list, "owners": owners})
}

pub fn write_state() {
    // Unread mounts would drop every owner record; mounts.json stays as last written.
    let active = match active() {
        Ok(a) => a,
        Err(e) => {
            log(&format!("mounts.json not written: {e}"));
            return;
        }
    };
    let now = unix_now();
    if let Err(e) = update_json_with(&state_path(), |cur| {
        Ok(merge_state(derived(cur), &active, now))
    }) {
        log(&format!("mounts.json not written: {e}"));
    }
}

/// What `cleanup` does with a mount, from its owner record.
#[derive(Debug, PartialEq)]
pub enum Keep {
    Leave(String),
    Remove(String),
}

/// A mount is removed only when its maker is gone and it is the engine's own job leftover (boot
/// check, restore, instant, readiness), or a browse or unknown mount past `BROWSE_LIMIT_SECS`.
pub fn verdict(
    rec: Option<&serde_json::Value>,
    now: u64,
    alive: &dyn Fn(&serde_json::Value) -> bool,
) -> Keep {
    let Some(rec) = rec.filter(|r| r.is_object()) else {
        return Keep::Leave("no owner record".into());
    };
    let owner = rec["owner"].as_str().unwrap_or("unknown");
    let hours = now.saturating_sub(rec["since_unix"].as_u64().unwrap_or(now)) / 3600;
    if alive(rec) {
        return Keep::Leave(format!(
            "its maker ({owner}, pid {}) still runs",
            rec["pid"]
        ));
    }
    match owner {
        "bootcheck" | "restore" | "instant" | "readiness" => {
            Keep::Remove(format!("left by a {owner} run that is gone"))
        }
        _ if hours * 3600 >= BROWSE_LIMIT_SECS => Keep::Remove(format!(
            "a {owner} mount {hours} h old, past the {} h limit",
            BROWSE_LIMIT_SECS / 3600
        )),
        _ => Keep::Leave(format!(
            "a {owner} mount {hours} h old; left until {} h",
            BROWSE_LIMIT_SECS / 3600
        )),
    }
}

fn sd_notify(msg: &str) {
    let Ok(path) = std::env::var("NOTIFY_SOCKET") else {
        return;
    };
    let Ok(sock) = std::os::unix::net::UnixDatagram::unbound() else {
        return;
    };
    let r = if let Some(abs) = path.strip_prefix('@') {
        use std::os::linux::net::SocketAddrExt;
        std::os::unix::net::SocketAddr::from_abstract_name(abs.as_bytes())
            .and_then(|a| sock.send_to_addr(msg.as_bytes(), &a))
    } else {
        sock.send_to(msg.as_bytes(), &path)
    };
    if let Err(e) = r {
        log(&format!("sd_notify: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Unread mountinfo is an error, never "nothing mounted": GC would unpin what a mount reads.
    #[test]
    fn unread_mountinfo_is_not_nothing_mounted() {
        let t = crate::testdir::TempDir::new("mountinfo");
        assert!(active_at(&t.0).is_err(), "a directory read as no mounts");
        assert!(active_at(&t.0.join("missing")).is_err());
    }

    #[test]
    fn mountinfo_finds_engine_mounts_only() {
        let t = "36 25 0:32 / /run/airgap-engine/mnt/CertStore/20261116-070000 ro,nosuid,nodev,noexec,relatime shared:1 - fuse airgap:20261116-070000_CertStore ro,user_id=0,group_id=0,allow_other\n\
                 37 25 0:33 / /mnt/other rw - fuse.sshfs host:/x rw\n\
                 38 25 0:34 / /run/airgap-engine/guest/x ro - fuse /dev/fuse ro\n";
        let m = parse_mountinfo(t);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].0, "20261116-070000_CertStore");
        assert_eq!(
            m[0].1,
            PathBuf::from("/run/airgap-engine/mnt/CertStore/20261116-070000")
        );
    }

    #[test]
    fn owner_records_are_kept_joined_and_pruned() {
        let now = 1_800_000_000;
        let active = vec![
            (
                "20261116-070000_secrets".to_string(),
                dir_of("secrets", "20261116-070000"),
            ),
            (
                "20261115-070000_Wiki".to_string(),
                dir_of("Wiki", "20261115-070000"),
            ),
        ];
        let prev = json!({"owners": {
            "20261116-070000_secrets": {"owner": "readiness", "pid": 7, "pid_start": 9, "since_unix": now - 50},
            "20261101-070000_gone": {"owner": "browse", "since_unix": now - 4000},
            "20261116-070000_starting": {"owner": "instant", "since_unix": now - 30},
        }});
        let v = merge_state(prev, &active, now);
        let o = v["owners"].as_object().unwrap();
        assert_eq!(o["20261116-070000_secrets"]["owner"], "readiness");
        assert_eq!(o["20261115-070000_Wiki"]["owner"], "unknown");
        assert_eq!(o["20261115-070000_Wiki"]["since_unix"], now);
        assert!(!o.contains_key("20261101-070000_gone"));
        assert!(o.contains_key("20261116-070000_starting"));
        assert_eq!(v["mounts"][0]["owner"], "readiness");
        assert_eq!(v["mounts"].as_array().unwrap().len(), 2);
    }

    /// Cleanup leaves what it did not make: a browse mount under the limit, any mount whose maker
    /// still runs, a mount with no record; it removes job leftovers whose maker is gone.
    #[test]
    fn cleanup_verdicts_follow_ownership() {
        let now = 1_800_000_000;
        let dead = |_: &serde_json::Value| false;
        let live = |_: &serde_json::Value| true;
        let rec = |owner: &str, age: u64| json!({"owner": owner, "pid": 1, "pid_start": 2, "since_unix": now - age});
        let leave = |k: Keep| matches!(k, Keep::Leave(_));
        assert!(leave(verdict(Some(&rec("browse", 3600)), now, &dead)));
        assert!(leave(verdict(Some(&rec("unknown", 71 * 3600)), now, &dead)));
        assert!(!leave(verdict(Some(&rec("browse", 73 * 3600)), now, &dead)));
        assert!(!leave(verdict(
            Some(&rec("unknown", 80 * 3600)),
            now,
            &dead
        )));
        assert!(leave(verdict(Some(&rec("readiness", 60)), now, &live)));
        assert!(!leave(verdict(Some(&rec("readiness", 60)), now, &dead)));
        assert!(!leave(verdict(Some(&rec("bootcheck", 60)), now, &dead)));
        assert!(leave(verdict(Some(&rec("browse", 100 * 3600)), now, &live)));
        assert!(leave(verdict(None, now, &dead)));
        assert_eq!(owner_kind(Some("readiness")), "readiness");
        assert_eq!(owner_kind(Some("restore-vm")), "restore");
        assert_eq!(owner_kind(Some("ls")), "browse");
        // This process is alive by its own record; a made-up start time is not.
        let me = u64::from(std::process::id());
        assert!(owner_alive(
            &json!({"pid": me, "pid_start": proc_start(me)})
        ));
        assert!(!owner_alive(
            &json!({"pid": me, "pid_start": proc_start(me).unwrap() + 1})
        ));
    }

    #[test]
    fn names_split_and_are_checked() {
        assert_eq!(
            split("20261116-070000_CertStore").unwrap(),
            ("CertStore".into(), "20261116-070000".into())
        );
        assert!(split("20261116-070000_../x").is_err());
        assert_eq!(
            unit_of("20261116-070000_secrets"),
            "airgap-engine-mount@20261116-070000_secrets.service"
        );
    }
}
