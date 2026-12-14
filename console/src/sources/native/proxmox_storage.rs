//! A Proxmox snapshot supplies one configuration and immutable member per attached disk.
use super::{
    Consistency, CoordinatedStorage, Guest, Kind, PVESH, QM, Res, Stage, Subject, VMA, ZSTD, bind,
    cluster, get, local_node, numbered, option, protection, wire,
};
use crate::native_point::StorageDriver;
use serde_json::Value;
use std::{
    cell::OnceCell,
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{FileTypeExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const PVESM: &str = "/usr/sbin/pvesm";
const QEMU_IMG: &str = "/usr/bin/qemu-img";
const LVS: &str = "/sbin/lvs";
const LVCHANGE: &str = "/sbin/lvchange";
const ZFS: &str = "/usr/sbin/zfs";
const SYSTEMD_RUN: &str = "/usr/bin/systemd-run";
const SYSTEMCTL: &str = "/usr/bin/systemctl";
const READ_LIMIT: u64 = 1 << 20;
const FREEZE_BUDGET: Duration = Duration::from_secs(25);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Backing {
    Rbd(String),
    Lvm { vg: String, pool: String },
    Zfs(String),
}

impl Backing {
    fn driver(&self) -> StorageDriver {
        match self {
            Self::Rbd(_) => StorageDriver::CephRbd,
            Self::Lvm { .. } => StorageDriver::LvmThin,
            Self::Zfs(_) => StorageDriver::Zfs,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Disk {
    slot: String,
    store: String,
    volume: String,
    backing: Backing,
}

fn part(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 127
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn components(s: &str) -> bool {
    s.split('/').all(part)
}

fn field(value: &Value, key: &str, valid: fn(&str) -> bool) -> Res<String> {
    value[key]
        .as_str()
        .filter(|v| valid(v))
        .map(str::to_owned)
        .ok_or_else(|| "Proxmox storage lacks a canonical backing name".into())
}

// Proxmox obtains the authentication options from storage.cfg and its private keyring.
// The snapshot selector belongs to the exact registered image, before those options.
fn rbd_snapshot_uri(path: &str, volume: &str, snap: &str) -> Res<String> {
    let (image, options) = path
        .strip_prefix("rbd:")
        .and_then(|v| v.split_once(':'))
        .ok_or("Ceph RBD requires the Proxmox userspace RBD path")?;
    if !components(image)
        || !image.rsplit_once('/').is_some_and(|(_, v)| v == volume)
        || options.is_empty()
        || options.chars().any(char::is_control)
    {
        return Err("Proxmox did not resolve the enrolled Ceph RBD image".into());
    }
    Ok(format!("rbd:{image}@{snap}:{options}"))
}

fn command_text(program: &str, timeout: &str, args: &[&str]) -> Res<String> {
    let bytes = wire::text(
        wire::provider_command(program, timeout).args(args),
        READ_LIMIT,
    )?;
    String::from_utf8(bytes).map_err(|_| "Invalid Proxmox command response".into())
}

fn json_command(method: &str, path: &str, args: &[&str], timeout: &str) -> Res<Value> {
    let response = wire::text(
        wire::provider_command(PVESH, timeout)
            .args([method, path, "--output-format", "json"])
            .args(args),
        READ_LIMIT,
    )?;
    serde_json::from_slice(&response).map_err(|_| "Invalid Proxmox command JSON".into())
}

fn disk_layout(
    config: &Value,
    vmid: &str,
    resolve: impl Fn(&str, &str) -> Res<Backing>,
) -> Res<Vec<Disk>> {
    protection(Kind::Qemu, config)?;
    let rows = config
        .as_object()
        .ok_or("Missing Proxmox VM configuration")?;
    if !config["special-sections"].is_null()
        && !config["special-sections"]
            .as_object()
            .is_some_and(serde_json::Map::is_empty)
    {
        return Err("The VM uses a special Proxmox configuration section".into());
    }
    let mut disks = Vec::new();
    let mut owners = BTreeSet::new();
    for (slot, value) in rows {
        if matches!(
            slot.as_str(),
            "cicustom" | "cipassword" | "ivshmem" | "vmstate"
        ) || ["virtiofs", "rng", "serial", "parallel", "tpmstate"]
            .iter()
            .any(|prefix| {
                numbered(slot, prefix) && { !matches!(value.as_str(), Some("socket" | "none")) }
            })
        {
            return Err(
                "The VM uses a storage or host resource that this capture path cannot reproduce"
                    .into(),
            );
        }
        if !["scsi", "virtio", "sata", "ide", "efidisk"]
            .iter()
            .any(|prefix| numbered(slot, prefix))
        {
            continue;
        }
        let entry = value.as_str().ok_or("Invalid Proxmox disk entry")?;
        let disk = entry
            .split(',')
            .next()
            .ok_or("Missing Proxmox disk entry")?;
        if disk == "none" && option(entry, "media", "cdrom") {
            continue;
        }
        let (store, volume) = disk
            .split_once(':')
            .ok_or("Expected a Proxmox-managed disk")?;
        let suffix = volume
            .strip_prefix(&format!("vm-{vmid}-disk-"))
            .ok_or("A disk belongs to another guest or uses an unsupported layout")?;
        if !part(store)
            || suffix.is_empty()
            || !suffix.bytes().all(|b| b.is_ascii_digit())
            || !owners.insert(disk)
            || entry
                .split(',')
                .any(|v| v.starts_with("file=") || v == "shared=1")
        {
            return Err("A disk is shared, ambiguous or uses an unsupported volume name".into());
        }
        disks.push(Disk {
            slot: slot.clone(),
            store: store.into(),
            volume: volume.into(),
            backing: resolve(store, volume)?,
        });
    }
    if !(1..=128).contains(&disks.len()) {
        return Err("Coordinated backup requires between 1 and 128 supported disks".into());
    }
    Ok(disks)
}

fn resolve(store: &str, volume: &str) -> Res<Backing> {
    let cfg = get(&format!("/storage/{store}"), &[])?;
    if cfg["disable"].as_u64() == Some(1) || cfg["disable"] == true {
        return Err("The VM uses disabled Proxmox storage".into());
    }
    match cfg["type"].as_str() {
        Some("rbd") if cfg["krbd"] != true && cfg["krbd"].as_u64() != Some(1) => {
            let path = command_text(PVESM, "5s", &["path", &format!("{store}:{volume}")])?;
            rbd_snapshot_uri(path.trim(), volume, "check")?;
            Ok(Backing::Rbd(path.trim().to_owned()))
        }
        Some("lvmthin") => Ok(Backing::Lvm {
            vg: field(&cfg, "vgname", part)?,
            pool: field(&cfg, "thinpool", part)?,
        }),
        Some("zfspool") => Ok(Backing::Zfs(field(&cfg, "pool", components)?)),
        _ => Err("Every VM disk must be on userspace Ceph RBD, LVM-thin or a ZFS zvol".into()),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Running(u64),
    Stopped,
}

fn state(guest: &Guest<'_>, subject: &Subject) -> Res<State> {
    if Some(cluster(&get, super::local_instance)?) != subject.instance {
        return Err("The Proxmox cluster identity changed".into());
    }
    local_state(guest, &subject.identity)
}

fn local_state(guest: &Guest<'_>, uid: &str) -> Res<State> {
    let status = verify_uid(guest, uid)?;
    match status["status"].as_str() {
        Some("stopped") => Ok(State::Stopped),
        Some("running") if status["qmpstatus"].as_str() == Some("running") => status["pid"]
            .as_u64()
            .filter(|pid| *pid > 0)
            .map(State::Running)
            .ok_or_else(|| "Could not identify the running Proxmox guest process".into()),
        _ => Err("The Proxmox VM must be stopped or running normally".into()),
    }
}

fn agent(guest: &Guest<'_>, op: &str) -> Res<String> {
    command_text(QM, "3s", &["guest", "cmd", guest.id, op])
}

fn agent_state(guest: &Guest<'_>) -> Res<&'static str> {
    match agent(guest, "fsfreeze-status")?.trim() {
        "frozen" => Ok("frozen"),
        "thawed" => Ok("thawed"),
        _ => Err("The QEMU Guest Agent did not return its filesystem freeze state".into()),
    }
}

fn same_process(status: &Value, expected_pid: u64) -> Res<bool> {
    match status["status"].as_str() {
        Some("stopped") => Ok(false),
        Some("running") => status["pid"]
            .as_u64()
            .map(|pid| expected_pid == 0 || pid == expected_pid)
            .ok_or_else(|| "Invalid running VM process".into()),
        _ => Err("Cannot determine whether the protected VM is still running".into()),
    }
}

fn thaw_running(
    expected_pid: u64,
    verify: impl Fn() -> Res<Value>,
    command: impl Fn(&str) -> Res<String>,
) -> Res<()> {
    for attempt in 0..3 {
        if !same_process(&verify()?, expected_pid)?
            || command("fsfreeze-status").is_ok_and(|state| state.trim() == "thawed")
        {
            return Ok(());
        }
        if attempt < 2 {
            let _ = command("fsfreeze-thaw");
        }
    }
    Err("Guest thaw could not be confirmed. Check the Proxmox guest agent immediately.".into())
}

fn confirm_thaw(guest: &Guest<'_>, uid: &str, expected_pid: u64) -> Res<()> {
    thaw_running(
        expected_pid,
        || verify_uid(guest, uid),
        |op| agent(guest, op),
    )
}

struct Plan {
    config: Value,
    firewall: Option<Vec<u8>>,
    disks: Vec<Disk>,
    state: State,
}

impl Plan {
    fn read(guest: &Guest<'_>, subject: &Subject) -> Res<Self> {
        if guest.kind != Kind::Qemu {
            return Err("Coordinated storage backup requires a Proxmox VM".into());
        }
        for tool in [QM, VMA, PVESM, QEMU_IMG, ZSTD, SYSTEMD_RUN, SYSTEMCTL] {
            if !Path::new(tool).is_file() {
                return Err(
                    "Coordinated storage backup tools are missing on the Proxmox node".into(),
                );
            }
        }
        let state = state(guest, subject)?;
        let config = get(&guest.path("config"), &["--current", "1"])?;
        if config != guest.config(&get)? {
            return Err("Apply or clear pending Proxmox VM configuration changes first".into());
        }
        let disks = disk_layout(&config, guest.id, resolve)?;
        for disk in &disks {
            let tools: &[_] = match disk.backing {
                Backing::Rbd(_) => &[],
                Backing::Lvm { .. } => &[LVS, LVCHANGE],
                Backing::Zfs(_) => &[ZFS],
            };
            if tools.iter().any(|tool| !Path::new(tool).is_file()) {
                return Err("Required disk snapshot tools are missing on the Proxmox node".into());
            }
        }
        if matches!(state, State::Running(_))
            && (config["agent"]
                .as_str()
                .is_some_and(|agent| option(agent, "freeze-fs-on-backup", "0"))
                || agent_state(guest) != Ok("thawed"))
        {
            return Err("A running VM needs a reachable, unfrozen QEMU Guest Agent".into());
        }
        Ok(Self {
            config,
            firewall: firewall(guest.id)?,
            disks,
            state,
        })
    }
}

fn firewall(id: &str) -> Res<Option<Vec<u8>>> {
    let path = format!("/etc/pve/firewall/{id}.fw");
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Cannot read the Proxmox guest firewall configuration".into()),
    };
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err("The Proxmox guest firewall configuration is not a regular file".into());
    }
    let mut bytes = Vec::new();
    file.take((60 << 10) + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Cannot read the Proxmox guest firewall configuration")?;
    if bytes.len() > 60 << 10 {
        return Err("The Proxmox guest firewall configuration exceeds the VMA header limit".into());
    }
    Ok((!bytes.is_empty()).then_some(bytes))
}

pub(super) fn check(guest: &Guest<'_>, subject: &Subject) -> Res<()> {
    Plan::read(guest, subject).map(|_| ())
}

struct Snapshot<'a> {
    guest: &'a Guest<'a>,
    subject: &'a Subject,
    name: String,
    task: OnceCell<String>,
}

fn snapshot_name(name: &str) -> bool {
    name.strip_prefix("ag_").is_some_and(|s| {
        s.len() == 24
            && s.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    })
}

fn marked_snapshot(rows: &Value, name: &str) -> Res<Option<bool>> {
    let rows = rows.as_array().ok_or("Invalid Proxmox snapshot list")?;
    let mut exact = rows.iter().filter(|row| row["name"].as_str() == Some(name));
    let Some(row) = exact.next() else {
        return Ok(None);
    };
    if exact.next().is_some() || row["description"].as_str() != Some(&format!("Airgap {name}")) {
        return Err("A conflicting snapshot occupies the temporary name".into());
    }
    Ok(Some(
        row["snapstate"].is_null()
            && (row["vmstate"] == false || row["vmstate"].as_u64() == Some(0)),
    ))
}

impl Snapshot<'_> {
    fn present(&self) -> Res<Option<bool>> {
        marked_snapshot(&get(&self.guest.path("snapshot"), &[])?, &self.name)
    }

    fn create(&self, running: bool, started: Instant) -> Res<()> {
        let route = self.guest.path("snapshot");
        // Local pvesh runs the worker before printing its JSON return value.
        let response = command_text(
            PVESH,
            if running { "18s" } else { "85s" },
            &[
                "create",
                &route,
                "--output-format",
                "json",
                "--snapname",
                &self.name,
                "--description",
                &format!("Airgap {}", self.name),
                "--vmstate",
                "0",
            ],
        )?;
        let id = snapshot_reply(&response, self.guest)?;
        let task = self
            .task
            .get_or_init(|| format!("/nodes/{}/tasks/{id}", self.guest.node));
        let limit = if running {
            FREEZE_BUDGET
        } else {
            Duration::from_secs(90)
        };
        let deadline = started + limit;
        let wait = wait_task(task, deadline, true);
        if wait.is_err() {
            let _ = wire::run(wire::provider_command(PVESH, "3s").args(["delete", task]));
            return wait;
        }
        if running {
            let log = json_command("get", &format!("{task}/log"), &["--limit", "2048"], "4s")?;
            if !log.as_array().is_some_and(|rows| {
                rows.iter().any(|row| {
                    row["t"].as_str() == Some("skipping guest filesystem freeze - already frozen")
                })
            }) {
                return Err(
                    "Proxmox did not recognize the guest freeze during the snapshot".into(),
                );
            }
        }
        Ok(())
    }

    fn remove(&self) -> Res<()> {
        verify_uid(self.guest, &self.subject.identity)?;
        if let Some(task) = self.task.get() {
            wait_task(task, Instant::now() + Duration::from_secs(20), false)?;
        }
        if self.present()?.is_some() {
            wire::run(wire::provider_command(QM, "90s").args([
                "delsnapshot",
                self.guest.id,
                &self.name,
                "--force",
                "0",
            ]))?;
        }
        if self.present()?.is_some() {
            return Err("The temporary Proxmox snapshot still exists".into());
        }
        Ok(())
    }

    fn config(&self, plan: &Plan) -> Res<Value> {
        if self.present()? != Some(true) {
            return Err("The owned Proxmox snapshot was not committed".into());
        }
        let stored = get(&self.guest.path("config"), &["--snapshot", &self.name])?;
        let original = &plan.config;
        let current = get(&self.guest.path("config"), &["--current", "1"])?;
        if current["description"] != original["description"] {
            return Err("The Proxmox VM description changed during capture".into());
        }
        confirmed_config(original, stored)
    }
}

fn confirmed_config(original: &Value, mut stored: Value) -> Res<Value> {
    let omit = ["digest", "parent", "description", "snaptime", "snapstate"];
    if [&original["special-sections"], &stored["special-sections"]]
        .iter()
        .any(|value| !value.is_null() && !value.as_object().is_some_and(serde_json::Map::is_empty))
    {
        return Err("The snapshot contains a special Proxmox configuration section".into());
    }
    let mut original = original
        .as_object()
        .ok_or("Missing valid VM configuration")?
        .clone();
    let actual = stored
        .as_object_mut()
        .ok_or("Missing valid snapshot configuration")?;
    let description = original.remove("description");
    for key in omit {
        original.remove(key);
        actual.remove(key);
    }
    original.remove("special-sections");
    actual.remove("special-sections");
    if original != *actual {
        return Err(
            "The Proxmox snapshot configuration changed from the admitted VM layout".into(),
        );
    }
    if let Some(description) = description {
        actual.insert("description".into(), description);
    }
    Ok(stored)
}

// Only the last non-blank line is the API result. Earlier lines are worker output.
fn snapshot_reply(response: &str, guest: &Guest<'_>) -> Res<String> {
    response
        .trim_end()
        .lines()
        .next_back()
        .and_then(|line| serde_json::from_str::<String>(line).ok())
        .filter(|id| snapshot_task(id, guest))
        .ok_or_else(|| "Proxmox did not return the owned snapshot task".into())
}

fn snapshot_task(id: &str, guest: &Guest<'_>) -> bool {
    if id.len() > 240
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@._:-".contains(&b))
    {
        return false;
    }
    let fields: Vec<_> = id.split(':').collect();
    matches!(fields.as_slice(), ["UPID", node, pid, process_start, time, "qmsnapshot", vmid, "root@pam", ""]
        if *node == guest.node && *vmid == guest.id
            && [pid, process_start, time].iter().all(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_hexdigit())))
}

fn wait_task(task: &str, deadline: Instant, require_success: bool) -> Res<()> {
    while Instant::now() < deadline {
        let status = json_command("get", &format!("{task}/status"), &[], "4s")?;
        match status["status"].as_str() {
            Some("running") => thread::sleep(Duration::from_millis(250)),
            Some("stopped") if !require_success || status["exitstatus"] == "OK" => return Ok(()),
            _ => return Err("The Proxmox snapshot task failed".into()),
        }
    }
    Err("The Proxmox snapshot task exceeded its coordination deadline".into())
}

fn verify_uid(guest: &Guest<'_>, uid: &str) -> Res<Value> {
    let status = json_command("get", &guest.path("status/current"), &[], "4s")?;
    if status["uid"].as_str() == Some(uid) {
        Ok(status)
    } else {
        Err("The Proxmox guest UID changed".into())
    }
}

fn arm(snapshot: &Snapshot<'_>, state: State) -> Res<String> {
    let executable = std::env::current_exe().map_err(|_| "Cannot locate the thaw receiver")?;
    let unit = format!("airgap-thaw-qemu-{}", snapshot.guest.id);
    let pid = match state {
        State::Running(pid) => pid,
        State::Stopped => 0,
    };
    let deadline = if pid == 0 {
        "--on-active=120s"
    } else {
        "--on-active=35s"
    };
    wire::run(
        wire::provider_command(SYSTEMD_RUN, "5s")
            .args([
                "--quiet",
                "--collect",
                "--unit",
                &unit,
                deadline,
                "--timer-property=AccuracySec=1s",
                "--property=TimeoutStartSec=55s",
                "--",
            ])
            .arg(executable)
            .args([
                "native-thaw",
                snapshot.guest.node,
                snapshot.guest.id,
                &snapshot.subject.identity,
                &pid.to_string(),
                &snapshot.name,
            ]),
    )
    .map_err(|_| "Cannot arm the independent Proxmox guest thaw watchdog")?;
    Ok(unit)
}

pub(super) fn thaw_watchdog(args: &[String]) -> Res<()> {
    // SAFETY: geteuid reads the caller's effective uid.
    if unsafe { libc::geteuid() } != 0 || std::env::var_os("SSH_ORIGINAL_COMMAND").is_some() {
        return Err("The thaw watchdog must run as a local root service".into());
    }
    let [node, id, uid, pid, name] = args else {
        return Err("Invalid Proxmox thaw watchdog arguments".into());
    };
    let pid = pid
        .parse()
        .map_err(|_| "Invalid thaw watchdog process ID")?;
    if !super::valid_destination(id)
        || !super::valid_uid(uid)
        || !snapshot_name(name)
        || !crate::sources::key(node)
        || local_node()? != *node
    {
        return Err("Invalid Proxmox thaw watchdog target".into());
    }
    let guest = Guest {
        kind: Kind::Qemu,
        id,
        node,
    };
    if pid == 0 && marked_snapshot(&get(&guest.path("snapshot"), &[])?, name)?.is_none() {
        return Ok(());
    }
    let outcome = confirm_thaw(&guest, uid, pid);
    if outcome.is_err() {
        eprintln!("airgap native freeze watchdog: Proxmox VM {id}, temporary snapshot {name}");
    }
    outcome
}

fn while_frozen<T>(
    status: impl Fn() -> Res<&'static str>,
    freeze: impl FnOnce() -> Res<String>,
    snapshot: impl FnOnce() -> Res<T>,
    thaw: impl FnOnce() -> Res<()>,
) -> (Res<T>, bool) {
    match status() {
        Ok("thawed") => (),
        Ok(_) => {
            return (
                Err("The guest filesystems were frozen by another operation".into()),
                true,
            );
        }
        Err(error) => return (Err(error), true),
    }
    let result = (|| {
        let count = freeze()?;
        if !count.trim().parse::<u64>().is_ok_and(|n| n > 0) || status()? != "frozen" {
            return Err("The guest agent did not confirm that filesystems were frozen".into());
        }
        let point = snapshot()?;
        if status()? != "frozen" {
            return Err("The guest filesystems thawed before the snapshot was confirmed".into());
        }
        Ok(point)
    })();
    match thaw() {
        Ok(()) => (result, true),
        Err(error) => (Err(error), false),
    }
}

fn coordinated(snapshot: &Snapshot<'_>, expected: State) -> Res<Consistency> {
    let guest = snapshot.guest;
    let uid = &snapshot.subject.identity;
    if local_state(guest, uid)? != expected {
        return Err("The guest power state changed before the coordinated snapshot".into());
    }
    let unit = arm(snapshot, expected)?;
    let start = Instant::now();
    let (result, thawed) = match expected {
        State::Running(pid) => while_frozen(
            || agent_state(guest),
            || agent(guest, "fsfreeze-freeze"),
            || {
                snapshot.create(true, start)?;
                if local_state(guest, uid)? != expected || start.elapsed() >= FREEZE_BUDGET {
                    return Err(
                        "The guest did not remain running within the snapshot deadline".into(),
                    );
                }
                Ok(Consistency::Quiesced)
            },
            || confirm_thaw(guest, uid, pid),
        ),
        State::Stopped => {
            let result = snapshot.create(false, start).and_then(|()| {
                if local_state(guest, uid)? != State::Stopped {
                    return Err("The guest started during a stopped snapshot".into());
                }
                Ok(Consistency::PoweredOff)
            });
            if result.is_err() && snapshot.present()?.is_some() {
                match confirm_thaw(guest, uid, 0) {
                    Ok(()) => (result, true),
                    Err(error) => (Err(error), false),
                }
            } else {
                (result, true)
            }
        }
    };
    if thawed {
        wire::run(wire::provider_command(SYSTEMCTL, "5s").args(["stop", &format!("{unit}.timer")]))
            .map_err(|_| "Could not disarm the guest thaw watchdog")?;
    }
    result
}

fn ro_block(path: &Path) -> Res<()> {
    for _ in 0..20 {
        if fs::metadata(path).is_ok_and(|metadata| metadata.file_type().is_block_device()) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err("The read-only member block device was not available".into())
}

fn lvm_member(vg: &str, pool: &str, volume: &str, snap: &str) -> Res<PathBuf> {
    let name = format!("snap_{volume}_{snap}");
    let lv = format!("{vg}/{name}");
    let output = command_text(
        LVS,
        "10s",
        &[
            "--reportformat",
            "json",
            "-o",
            "vg_name,lv_name,origin,pool_lv,lv_attr",
            &lv,
        ],
    )?;
    let report: Value =
        serde_json::from_str(&output).map_err(|_| "Invalid LVM snapshot metadata")?;
    if !lvm_origin(&report, vg, pool, &name, volume) {
        return Err("LVM did not confirm the expected read-only thin snapshot".into());
    }
    wire::run(wire::provider_command(LVCHANGE, "15s").args(["-ay", "-K", &lv]))?;
    let path = PathBuf::from(format!("/dev/{lv}"));
    ro_block(&path)?;
    Ok(path)
}

fn lvm_origin(report: &Value, vg: &str, pool: &str, name: &str, volume: &str) -> bool {
    let rows = report["report"][0]["lv"].as_array();
    rows.is_some_and(|rows| {
        matches!(rows.as_slice(), [row] if
        row["vg_name"] == vg && row["lv_name"] == name && row["origin"] == volume
            && row["pool_lv"] == pool
            && row["lv_attr"].as_str().is_some_and(|attr| attr.starts_with("Vr")))
    })
}

struct ZfsClone {
    parent: String,
    origin: String,
    name: String,
    owner: String,
}

impl ZfsClone {
    fn new(parent: &str, volume: &str, snap: &str, index: usize) -> Self {
        Self {
            parent: parent.into(),
            origin: format!("{parent}/{volume}@{snap}"),
            name: format!("{parent}/airgap-{snap}-{index}"),
            owner: snap.into(),
        }
    }

    fn exists(&self) -> Res<bool> {
        let children = command_text(
            ZFS,
            "10s",
            &["list", "-H", "-o", "name", "-d", "1", &self.parent],
        )?;
        Ok(children.lines().any(|name| name == self.name))
    }

    fn properties(&self) -> Res<String> {
        command_text(
            ZFS,
            "10s",
            &[
                "get",
                "-Hp",
                "-o",
                "property,value",
                "origin,readonly,airgap:owner",
                &self.name,
            ],
        )
    }

    fn owns(&self, properties: &str) -> bool {
        let mut pairs = properties.lines().filter_map(|line| line.split_once('\t'));
        let found = pairs.by_ref().collect::<std::collections::BTreeMap<_, _>>();
        found.get("origin") == Some(&self.origin.as_str())
            && found.get("airgap:owner") == Some(&self.owner.as_str())
    }

    fn open(&self) -> Res<PathBuf> {
        wire::run(wire::provider_command(ZFS, "20s").args([
            "clone",
            "-o",
            "readonly=on",
            "-o",
            "volmode=dev",
            "-o",
            &format!("airgap:owner={}", self.owner),
            &self.origin,
            &self.name,
        ]))?;
        let properties = self.properties()?;
        if !self.owns(&properties) || !properties.lines().any(|line| line == "readonly\ton") {
            return Err("ZFS did not confirm the expected read-only snapshot clone".into());
        }
        let path = PathBuf::from(format!("/dev/zvol/{}", self.name));
        ro_block(&path)?;
        Ok(path)
    }

    fn clean(&self) -> Res<()> {
        if !self.exists()? {
            return Ok(());
        }
        if !self.owns(&self.properties()?) {
            return Err("A foreign ZFS clone occupies the temporary name".into());
        }
        wire::run(wire::provider_command(ZFS, "20s").args(["destroy", &self.name]))?;
        if self.exists()? {
            return Err("The temporary ZFS clone still exists".into());
        }
        Ok(())
    }
}

fn raw_bytes(source: &str) -> Res<u64> {
    let output = command_text(
        QEMU_IMG,
        "15s",
        &["info", "-f", "raw", "--output=json", source],
    )?;
    let info: Value = serde_json::from_str(&output).map_err(|_| "Invalid raw disk metadata")?;
    info["virtual-size"]
        .as_u64()
        .filter(|n| *n > 0 && n % 512 == 0)
        .ok_or_else(|| "Snapshot disk size is unavailable or invalid".into())
}

fn member(disk: &Disk, snap: &str, index: usize, clones: &mut Vec<ZfsClone>) -> Res<String> {
    let path = match &disk.backing {
        Backing::Rbd(path) => return rbd_snapshot_uri(path, &disk.volume, snap),
        Backing::Lvm { vg, pool } => lvm_member(vg, pool, &disk.volume, snap)?,
        Backing::Zfs(dataset) => {
            let clone = ZfsClone::new(dataset, &disk.volume, snap, index);
            if clone.exists()? {
                return Err("A ZFS volume already uses the temporary name".into());
            }
            clones.push(clone);
            clones
                .last()
                .expect("clone registered for cleanup")
                .open()?
        }
    };
    path.into_os_string()
        .into_string()
        .map_err(|_| "Non-UTF-8 Proxmox member path".into())
}

fn archive_config(config: &Value, disks: &[Disk]) -> Res<String> {
    let rows = config.as_object().ok_or("Missing snapshot configuration")?;
    let mut text = String::new();
    if let Some(description) = config["description"].as_str() {
        use std::fmt::Write as _;
        for line in description.lines() {
            text.push('#');
            for byte in line.bytes() {
                if matches!(byte, 32..=126) && !matches!(byte, b'%' | b':') {
                    text.push(char::from(byte));
                } else {
                    write!(text, "%{byte:02X}").expect("write to string");
                }
            }
            text.push('\n');
        }
    }
    for (key, raw) in rows {
        if key == "description" {
            continue;
        }
        let value = match raw {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => u8::from(*b).to_string(),
            _ => {
                return Err("A snapshot configuration value cannot be represented in a VMA".into());
            }
        };
        if !part(key) || value.chars().any(char::is_control) {
            return Err("A snapshot configuration field cannot be represented safely".into());
        }
        text.push_str(&format!("{key}: {value}\n"));
    }
    for disk in disks {
        text.push_str(&format!(
            "#qmdump#map:{}:drive-{}:{}:raw:\n",
            disk.slot, disk.slot, disk.store
        ));
    }
    if text.len() > 60 << 10 {
        return Err("The Proxmox snapshot configuration exceeds the VMA header limit".into());
    }
    Ok(text)
}

fn stream_name(slot: &str) -> String {
    format!("drive-{slot}")
}

fn vma_member(slot: &str, source: &str) -> String {
    format!("format=raw:{}={source}", stream_name(slot))
}

fn copy_config(config: &Value) -> Res<Value> {
    let changes = super::isolated_config(config)?;
    let mut copy = config.clone();
    let rows = copy
        .as_object_mut()
        .ok_or("Invalid Proxmox VM configuration")?;
    for [key, value] in changes.as_chunks::<2>().0 {
        let key = key.trim_start_matches("--");
        let value = if key == "onboot" {
            Value::Bool(false)
        } else {
            Value::String(value.clone())
        };
        rows.insert(key.into(), value);
    }
    Ok(copy)
}

fn archive(
    stage: &Stage,
    config: &Value,
    plan: &Plan,
    snap: &str,
    clones: &mut Vec<ZfsClone>,
) -> Res<PathBuf> {
    let disks = &plan.disks;
    let original = archive_config(config, disks)?;
    let isolated = archive_config(&copy_config(config)?, disks)?;
    let mut files = BTreeMap::from([
        ("qemu-server.conf", isolated.as_bytes()),
        ("airgap-original.conf", original.as_bytes()),
    ]);
    if let Some(firewall) = &plan.firewall {
        files.insert("qemu-server.fw", firewall.as_slice());
    }
    let mut cmd = wire::provider_command(VMA, "100m");
    cmd.current_dir(stage.path()).arg("create");
    for (name, bytes) in &files {
        wire::new_file(&stage.path().join(name))?
            .write_all(bytes)
            .map_err(|_| "Cannot stage the Proxmox snapshot configuration")?;
        cmd.args(["-c", name]);
    }
    let mut expected = BTreeMap::new();
    let mut sources = BTreeSet::new();
    for (index, disk) in disks.iter().enumerate() {
        let source = member(disk, snap, index, clones)?;
        if !sources.insert(source.clone()) {
            return Err("Multiple configured disk slots resolved to one snapshot member".into());
        }
        let bytes = raw_bytes(&source)?;
        expected.insert(stream_name(&disk.slot), bytes);
        cmd.args(["-d", &vma_member(&disk.slot, &source)]);
    }
    cmd.arg("/dev/stdout");
    let path = stage.path().join("vm.vma.zst");
    let mut target = wire::new_file(&path)?;
    let limit = stage.capacity()?;
    let mut compress = wire::provider_command(ZSTD, "100m");
    compress.args(["-q", "-c", "-T1"]);
    let copied = piped(cmd, &mut compress, |output| {
        io::copy(&mut output.take(limit + 1), &mut target)
            .map_err(|_| "Cannot write compressed snapshot archive".into())
    })?;
    if copied == 0 || copied > limit {
        return Err("The compressed snapshot archive does not fit private staging".into());
    }
    target
        .sync_all()
        .map_err(|_| "Cannot sync the Proxmox snapshot archive")?;

    let mut decode = wire::provider_command(ZSTD, "100m");
    decode.args(["-q", "-d", "-c"]).arg(&path);
    let mut verify = wire::provider_command(VMA, "100m");
    verify.args(["verify", "-v", "-"]);
    let mut listing = String::new();
    piped(decode, &mut verify, |output| {
        output
            .take(READ_LIMIT + 1)
            .read_to_string(&mut listing)
            .map_err(|_| "Cannot verify the Proxmox snapshot archive".into())
    })?;
    if listing.len() as u64 > READ_LIMIT || !matches_archive(&listing, &expected, &files) {
        return Err("VMA did not verify the expected configuration and every disk stream".into());
    }
    Ok(path)
}

fn matches_archive(
    listing: &str,
    expected: &BTreeMap<String, u64>,
    configs: &BTreeMap<&str, &[u8]>,
) -> bool {
    let mut streams = BTreeMap::new();
    let mut config_files = BTreeSet::new();
    for line in listing.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        match fields.as_slice() {
            ["DEV:", _, "size:", bytes, "devname:", stream]
                if streams
                    .insert((*stream).to_string(), bytes.parse::<u64>().unwrap_or(0))
                    .is_none() => {}
            ["CFG:", "size:", bytes, "name:", file]
                if configs
                    .get(file)
                    .is_some_and(|data| bytes.parse::<usize>() == Ok(data.len()))
                    && config_files.insert(*file) => {}
            ["DEV:" | "CFG:" | "VMSTATE:", ..] => return false,
            _ => (),
        }
    }
    config_files.len() == configs.len() && streams == *expected
}

fn piped<T>(
    mut producer: Command,
    consumer: &mut Command,
    read: impl FnOnce(&mut dyn Read) -> Res<T>,
) -> Res<T> {
    let mut first = producer
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| "Cannot start the Proxmox archive producer")?;
    let spawned = consumer
        .stdin(first.stdout.take().expect("piped producer"))
        .stdout(Stdio::piped())
        .spawn();
    consumer.stdin(Stdio::null());
    let mut last = match spawned {
        Ok(child) => child,
        Err(_) => {
            let _ = first.wait();
            return Err("Cannot start the Proxmox archive consumer".into());
        }
    };
    let output = read(&mut last.stdout.take().expect("piped consumer"));
    let last_ok = last.wait().is_ok_and(|s| s.success());
    let first_ok = first.wait().is_ok_and(|s| s.success());
    if !first_ok || !last_ok {
        return Err("Proxmox VMA creation, compression or readback failed".into());
    }
    output
}

pub(super) fn lock(spool: &Path, guest: &Guest<'_>) -> Res<File> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(spool.join(format!(".{}-{}.lock", guest.kind.name(), guest.id)))
        .map_err(|_| "Cannot open the native Proxmox guest lock")?;
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err("The native Proxmox guest lock must be a regular file".into());
    }
    file.try_lock()
        .map_err(|_| "This Proxmox guest already has a native backup in progress")?;
    Ok(file)
}

pub(super) fn capture(spool: &Path, guest: &Guest<'_>, subject: &Subject) -> Res<()> {
    let _lock = lock(spool, guest)?;
    let plan = Plan::read(guest, subject)?;
    let stage = Stage::new(spool)?;
    let suffix = stage
        .path()
        .file_name()
        .and_then(|v| v.to_str())
        .and_then(|v| v.strip_prefix("native-"))
        .ok_or("Invalid storage stage name")?;
    let snapshot = Snapshot {
        guest,
        subject,
        name: format!("ag_{suffix}"),
        task: OnceCell::new(),
    };
    if !snapshot_name(&snapshot.name) || snapshot.present()?.is_some() {
        return Err("Cannot reserve an unused temporary snapshot name".into());
    }
    let mut clones = Vec::new();
    let result = (|| -> Res<_> {
        let consistency = coordinated(&snapshot, plan.state)?;
        let config = snapshot.config(&plan)?;
        if disk_layout(&config, guest.id, resolve)? != plan.disks {
            return Err("The disk backing changed during the Proxmox snapshot".into());
        }
        if firewall(guest.id)? != plan.firewall {
            return Err(
                "The Proxmox guest firewall configuration changed during the snapshot".into(),
            );
        }
        let path = archive(&stage, &config, &plan, &snapshot.name, &mut clones)?;
        bind(subject, &local_node()?, &get)?;
        verify_uid(guest, &subject.identity)?;
        Ok((consistency, path))
    })();
    let cleanup = cleanup(&snapshot, &clones);
    if let Err(error) = &result {
        eprintln!(
            "airgap native: VM {} coordinated capture failed: {error}",
            guest.id
        );
    }
    if let Err(error) = cleanup {
        return Err(format!(
            "VM {}: unable to clean up snapshot {}: {error}{}",
            guest.id,
            snapshot.name,
            result
                .as_ref()
                .err()
                .map_or_else(String::new, |cause| format!(". Capture failed: {cause}"))
        ));
    }
    let (consistency, file) = result?;
    let mut file = File::open(file).map_err(|_| "Cannot reopen the verified snapshot archive")?;
    let mut output = io::stdout().lock();
    wire::write_reply(
        &mut output,
        &wire::Reply::StorageCaptured {
            consistency,
            storage: CoordinatedStorage {
                disks: plan.disks.len(),
                drivers: plan
                    .disks
                    .iter()
                    .map(|disk| disk.backing.driver())
                    .collect(),
            },
        },
    )?;
    io::copy(&mut file, &mut output).map_err(|_| "Cannot send the verified snapshot archive")?;
    output
        .flush()
        .map_err(|_| "Cannot finish sending the verified snapshot archive".into())
}

fn cleanup(snapshot: &Snapshot<'_>, clones: &[ZfsClone]) -> Res<()> {
    let mut error = None;
    for clone in clones.iter().rev() {
        if let Err(message) = clone.clean() {
            error = Some(message);
        }
    }
    if let Some(error) = error {
        return Err(error);
    }
    snapshot.remove()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::{Cell, RefCell};

    fn backend(store: &str, disk: &str) -> Res<Backing> {
        Ok(match store {
            "ceph" => Backing::Rbd(format!("rbd:images/guests/{disk}:id=backup")),
            "thin" => Backing::Lvm {
                vg: "pve".into(),
                pool: "data".into(),
            },
            "zvol" => Backing::Zfs("tank/guests".into()),
            _ => return Err("unsupported storage type".into()),
        })
    }

    #[test]
    fn mixed_storage_snapshot_keeps_the_configuration_and_every_admitted_slot() -> Res<()> {
        let mut original = json!({
            "agent": "1", "digest": "live", "special-sections": {},
            "description": "Site: Test %\nÁpp", "name": "multi-disk",
            "efidisk0": "zvol:vm-310-disk-0,size=4M",
            "scsi0": "thin:vm-310-disk-0,size=16G",
            "virtio1": "ceph:vm-310-disk-0,size=32G",
            "ide2":"none,media=cdrom"
        });
        let disks = disk_layout(&original, "310", backend)?;
        assert_eq!(
            disks
                .iter()
                .map(|disk| disk.backing.driver())
                .collect::<BTreeSet<_>>(),
            [
                StorageDriver::CephRbd,
                StorageDriver::LvmThin,
                StorageDriver::Zfs
            ]
            .into()
        );
        let mut snapshot = original.clone();
        snapshot.as_object_mut().unwrap().remove("special-sections");
        snapshot["digest"] = json!("snapshot");
        snapshot["snaptime"] = json!(100);
        snapshot["description"] = json!("Airgap owner");
        let config = confirmed_config(&original, snapshot.clone())?;
        let archive = archive_config(&config, &disks)?;
        assert!(archive.starts_with("#Site%3A Test %25\n#%C3%81pp\n"));
        assert!(archive.contains("#qmdump#map:efidisk0:drive-efidisk0:zvol:raw:\n"));
        assert!(archive.contains("#qmdump#map:scsi0:drive-scsi0:thin:raw:\n"));
        assert!(archive.contains("#qmdump#map:virtio1:drive-virtio1:ceph:raw:\n"));
        assert!(!archive.contains("ide2:drive-"));
        let mut active = config.clone();
        active["onboot"] = json!(true);
        active["net0"] = json!("virtio=02:00:00:00:00:01,bridge=vmbr0");
        let prepared = archive_config(&copy_config(&active)?, &disks)?;
        assert!(prepared.contains("onboot: 0\n"));
        assert!(prepared.contains("net0: virtio=02:00:00:00:00:01,bridge=vmbr0,link_down=1\n"));
        assert!(!archive_config(&active, &disks)?.contains("link_down=1"));
        snapshot["virtio1"] = json!("ceph:vm-310-disk-1");
        assert!(confirmed_config(&original, snapshot).is_err());
        for rejected in [
            "ceph:vm-310-disk-0,backup=0",
            "ceph:vm-310-disk-0,shared=1",
            "thin:vm-310-disk-0",
            "ceph:vm-311-disk-1",
            "dir:vm-310-disk-1",
            "/dev/loop1",
            "ceph:vm-310-cloudinit,media=cdrom",
        ] {
            original["virtio1"] = json!(rejected);
            assert!(
                disk_layout(&original, "310", backend).is_err(),
                "{rejected}"
            );
        }
        Ok(())
    }

    #[test]
    fn local_snapshot_receipt_follows_progress_and_must_identify_the_selected_task() -> Res<()> {
        let guest = Guest {
            kind: Kind::Qemu,
            id: "100",
            node: "lab",
        };
        let id = "UPID:lab:00000346:0000051C:6B1FB35D:qmsnapshot:100:root@pam:";
        let json = format!("\"{id}\"\n");
        let progress =
            "snapshotting 'drive-virtio0' (testthin:vm-100-disk-0)\n  Logical volume created.\n";
        assert_eq!(snapshot_reply(&json, &guest)?, id);
        assert_eq!(snapshot_reply(&format!("{progress}{json}\n"), &guest)?, id);
        for reply in [
            progress.to_string(),
            id.to_string(),
            format!("{json}error"),
            format!("{json}null"),
            format!("{json}{}", json.replace(":100:", ":123:")),
        ] {
            assert!(snapshot_reply(&reply, &guest).is_err());
        }
        Ok(())
    }

    #[test]
    fn backup_handles_remain_scoped_to_the_owned_snapshot() -> Res<()> {
        let name = "ag_0123456789abcdef01234567";
        assert!(snapshot_name(name));
        assert!(!snapshot_name("ag_../../other"));
        let owned = json!([{"name":name,"description":format!("Airgap {name}"),"vmstate":0}]);
        assert_eq!(marked_snapshot(&owned, name)?, Some(true));
        let mut pending = owned.clone();
        pending[0]["snapstate"] = json!("prepare");
        assert_eq!(marked_snapshot(&pending, name)?, Some(false));
        pending[0]["description"] = json!("Different backup");
        assert!(marked_snapshot(&pending, name).is_err());
        assert_eq!(marked_snapshot(&json!([{"name":"other"}]), name)?, None);
        let g = Guest {
            kind: Kind::Qemu,
            id: "310",
            node: "lab",
        };
        assert!(snapshot_task(
            "UPID:lab:0010:00DEFA:FF:qmsnapshot:310:root@pam:",
            &g
        ));
        assert!(!snapshot_task(
            "UPID:lab:0010:00DEFA:FF:qmsnapshot:311:root@pam:",
            &g
        ));
        assert!(!snapshot_task(
            "UPID:lab:0010:00DEFA:FF:qmstart:310:root@pam:",
            &g
        ));

        let volume = "vm-310-disk-0";
        let rbd = format!("rbd:images/guests/{volume}:id=backup:mon_host=10.0.0.1\\:3300");
        assert_eq!(
            rbd_snapshot_uri(&rbd, volume, name)?,
            rbd.replacen(":id=", &format!("@{name}:id="), 1)
        );
        assert!(rbd_snapshot_uri(&rbd, "different", name).is_err());
        assert!(rbd_snapshot_uri("/dev/rbd0", volume, name).is_err());
        let clone = ZfsClone::new("tank/guests", volume, name, 0);
        let owned = format!(
            "readonly\ton\norigin\t{}\nairgap:owner\t{name}\n",
            clone.origin
        );
        assert!(clone.owns(&owned));
        assert!(!clone.owns(&owned.replace("tank/guests", "tank/foreign")));

        let lvm = json!({"report":[{"lv":[{
            "vg_name":"vg","pool_lv":"pool","origin":volume,"lv_name":"snap","lv_attr":"Vri---tz-k"
        }]}]});
        assert!(lvm_origin(&lvm, "vg", "pool", "snap", volume));
        let mut writable = lvm;
        writable["report"][0]["lv"][0]["lv_attr"] = json!("Vwi---tz-k");
        assert!(!lvm_origin(&writable, "vg", "pool", "snap", volume));
        Ok(())
    }

    #[test]
    fn live_coordination_releases_guest_after_partial_or_failed_freeze() {
        for phase in [
            "complete",
            "freeze lost",
            "snapshot failed",
            "thaw failed",
            "foreign freeze",
        ] {
            let state = Cell::new(if phase == "foreign freeze" {
                "frozen"
            } else {
                "thawed"
            });
            let events = RefCell::new(Vec::new());
            let (result, released) = while_frozen(
                || Ok(state.get()),
                || {
                    events.borrow_mut().push("freeze");
                    state.set("frozen");
                    if phase == "freeze lost" {
                        Err("lost response".into())
                    } else {
                        Ok("3\n".into())
                    }
                },
                || {
                    events.borrow_mut().push("snapshot");
                    assert_eq!(state.get(), "frozen");
                    if phase == "snapshot failed" {
                        Err("second storage snapshot failed".into())
                    } else {
                        Ok(3)
                    }
                },
                || {
                    events.borrow_mut().push("thaw");
                    if phase == "thaw failed" {
                        return Err("watchdog still armed".into());
                    }
                    state.set("thawed");
                    Ok(())
                },
            );
            assert_eq!(result.is_ok(), phase == "complete");
            assert_eq!(released, phase != "thaw failed");
            assert_eq!(
                &*events.borrow(),
                match phase {
                    "foreign freeze" => &[][..],
                    "freeze lost" => &["freeze", "thaw"][..],
                    _ => &["freeze", "snapshot", "thaw"][..],
                }
            );
        }
    }

    #[test]
    fn watchdog_attempts_are_bounded_and_uid_and_process_pinned() -> Res<()> {
        let sent = RefCell::new(Vec::new());
        let response = || Ok(json!({"status":"running","pid":11}));
        let command = |op: &str| {
            sent.borrow_mut().push(op.to_owned());
            Ok(if op == "fsfreeze-status" {
                "frozen"
            } else {
                "0"
            }
            .into())
        };
        assert!(thaw_running(11, response, command).is_err());
        assert_eq!(
            &*sent.borrow(),
            &[
                "fsfreeze-status",
                "fsfreeze-thaw",
                "fsfreeze-status",
                "fsfreeze-thaw",
                "fsfreeze-status"
            ]
        );
        sent.borrow_mut().clear();
        thaw_running(10, response, command)?;
        assert!(sent.borrow().is_empty());
        assert!(thaw_running(11, || Err("Guest UID changed".into()), command).is_err());
        assert!(sent.borrow().is_empty());
        Ok(())
    }

    #[test]
    fn archive_inventory_must_match_configuration_and_all_disk_names_and_lengths() {
        let config = BTreeMap::from([
            ("qemu-server.conf", &b"config"[..]),
            ("qemu-server.fw", &b"firewall"[..]),
        ]);
        let disks = BTreeMap::from([("drive-scsi0".into(), 1024), ("drive-virtio1".into(), 2048)]);
        let listing = "CFG: size: 6 name: qemu-server.conf\nCFG: size: 8 name: qemu-server.fw\nDEV: dev_id=1 size: 1024 devname: drive-scsi0\nDEV: dev_id=2 size: 2048 devname: drive-virtio1\n";
        assert!(matches_archive(listing, &disks, &config));
        assert!(!matches_archive(
            &listing.replace("2048", "512"),
            &disks,
            &config
        ));
        assert!(!matches_archive(
            &listing.replace("drive-virtio1", "drive-scsi0"),
            &disks,
            &config
        ));
        assert!(!matches_archive(
            &listing.replace("CFG: size: 8", "CFG: size: 7"),
            &disks,
            &config
        ));
        assert!(!matches_archive(
            &format!("{listing}VMSTATE: dev_id=3 memory: 512\n"),
            &disks,
            &config
        ));

        assert_eq!(
            vma_member("scsi0", "rbd:pool/image@snap:id=test"),
            "format=raw:drive-scsi0=rbd:pool/image@snap:id=test"
        );
    }

    #[test]
    fn per_guest_capture_lock_releases_without_removing_the_lock_file() -> Res<()> {
        let spool = crate::testdir::TempDir::new("vm-storage-lock");
        let first = Guest {
            kind: Kind::Qemu,
            id: "310",
            node: "lab",
        };
        let second = Guest { id: "311", ..first };
        let taken = lock(&spool, &first)?;
        assert!(lock(&spool, &first).is_err());
        let _other = lock(&spool, &second)?;
        drop(taken);
        let _retaken = lock(&spool, &first)?;
        Ok(())
    }
}
