//! Mounts a destination again before a backup or restore needs it. systemd tries once, when the
//! server starts, so a NAS that came back later stays away until something calls this. The
//! Console makes the units (`connect::storage`), and both programs call it.

use crate::operation_lock::OperationLock;
use crate::{
    enrolled::{Enrolled, Mount as Saved, MountSource},
    repository::{self, Selection},
};
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::ErrorKind,
    net::{TcpStream, ToSocketAddrs},
    os::unix::fs::MetadataExt,
    path::Path,
    process::{Command, Stdio},
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

type Res<T> = Result<T, String>;

const UNITS: &str = "/etc/systemd/system";
/// The first line of every mount unit of ours, before the destination's id.
pub(crate) const MARK: &str = "# Airgap backup destination ";
/// Held by whoever changes a destination.
pub(crate) const LOCK: &str = "/run/airgap-connect.lock";
/// The device manager's links to filesystems.
pub(crate) const BY_UUID: &str = "/dev/disk/by-uuid/";
/// What the device manager found out about each device, in one file for each.
pub(crate) const KNOWN: &str = "/run/udev/data";
pub(crate) const SMB_PORT: u16 = 445;
pub(crate) const NFS_PORT: u16 = 2049;

/// The unit name systemd requires for a mount at `path`.
pub(crate) fn unit_name(path: &str) -> String {
    let mut name = String::new();
    for (i, b) in path.trim_matches('/').bytes().enumerate() {
        match b {
            b'/' => name.push('-'),
            b'.' if i == 0 => name.push_str("\\x2e"),
            b if b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'.') => {
                name.push(b.into());
            }
            b => name.push_str(&format!("\\x{b:02x}")),
        }
    }
    name + ".mount"
}

pub(crate) fn unit_path(path: &str) -> String {
    format!("{UNITS}/{}", unit_name(path))
}

/// The destination a unit belongs to, if it is one of ours.
pub(crate) fn owner(unit: &str) -> Option<&str> {
    unit.lines().next()?.strip_prefix(MARK)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub device: String,
    pub target: String,
    pub source: String,
    pub writable: bool,
}

/// The kernel's octal escapes for spaces and the like in a mount table.
fn unescape(text: &str) -> String {
    let mut bytes = Vec::new();
    let raw = text.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        let code = (raw[i] == b'\\')
            .then(|| text.get(i + 1..i + 4))
            .flatten()
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        bytes.push(code.unwrap_or(raw[i]));
        i += if code.is_some() { 4 } else { 1 };
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

pub(crate) fn table(mountinfo: &str) -> Vec<Entry> {
    mountinfo
        .lines()
        .filter_map(|line| {
            let (info, fs) = line.split_once(" - ")?;
            let info: Vec<_> = info.split(' ').collect();
            let mut fs = fs.split(' ').skip(1);
            let (source, options) = (fs.next()?, fs.next().unwrap_or_default());
            let rw = |options: &str| options.split(',').any(|o| o == "rw");
            Some(Entry {
                device: (*info.get(2)?).into(),
                target: unescape(info.get(4)?),
                source: unescape(source),
                writable: rw(options) && rw(info.get(5)?),
            })
        })
        .collect()
}

pub(crate) fn mounted_at(mountinfo: &str, path: &str) -> Option<Entry> {
    table(mountinfo)
        .into_iter()
        .rfind(|entry| entry.target == path)
}

/// What a saved destination mounts, as the kernel names it.
pub(crate) fn source(saved: &Saved) -> String {
    match &saved.from {
        MountSource::Disk { uuid, .. } => format!("{BY_UUID}{uuid}"),
        MountSource::Smb { address, share } => format!("//{address}/{share}"),
        MountSource::Nfs { address, export } => format!("{address}:{export}"),
    }
}

/// Where the device manager keeps what it found on the device with this number. The backup
/// services have no view of the disks, and see this file.
pub(crate) fn known_path(device: &str) -> String {
    format!("{KNOWN}/b{device}")
}

/// Whether the device manager, whose records are in `records`, sees a filesystem with this UUID.
/// When it cannot tell, mounting has to show it.
pub(crate) fn plugged(records: &Path, uuid: &str) -> bool {
    let Ok(entries) = fs::read_dir(records) else {
        return true;
    };
    let own = format!("E:ID_FS_UUID={uuid}");
    entries
        .flatten()
        .filter(|entry| entry.file_name().as_encoded_bytes().starts_with(b"b"))
        .filter_map(|entry| fs::read_to_string(entry.path()).ok())
        .any(|text| text.lines().any(|line| line == own))
}

pub(crate) fn other(path: &str) -> String {
    format!(
        "A different or read-only filesystem appeared at {path}. Check the storage, then try again."
    )
}

/// Whether the storage mounted at `path` is the one from `source`, writable, and safe to restore
/// from. A disk is known by the identity of the filesystem on it.
pub(crate) fn check(on: &dyn Machine, path: &str, source: &str) -> Res<()> {
    let entry = mounted_at(&on.mounts()?, path)
        .ok_or("The storage was not mounted. Check that it is connected, then try again.")?;
    let same = match source.strip_prefix(BY_UUID) {
        Some(uuid) => on.known(&entry.device)?.is_some_and(|text| {
            text.lines()
                .any(|l| l.strip_prefix("E:ID_FS_UUID=") == Some(uuid))
        }),
        None => entry.source.trim_end_matches('/') == source.trim_end_matches('/'),
    };
    if !same || !entry.writable {
        return Err(other(path));
    }
    if protected(on, path)? {
        Ok(())
    } else {
        Err(format!(
            "Others may change the top folder at {path}, or somebody put another folder in its place. Restores from there would not be safe, so backups do not go there either. Make root the owner of that folder and let nobody else write to it (chmod 755), then try again."
        ))
    }
}

/// Restores refuse a folder that somebody besides root could swap, because the files prepared
/// there are not encrypted. The top folder of a storage is on the way to all of them.
pub(crate) fn protected(on: &dyn Machine, path: &str) -> Res<bool> {
    let (owner, mode) = on.access(path)?;
    Ok(owner == 0 && mode & 0o022 == 0)
}

/// The owner and permission bits of a folder. Anything else at `path` is an error.
pub(crate) fn access(path: &str) -> Res<(u32, u32)> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => Ok((m.uid(), m.mode() & 0o7777)),
        Ok(_) => Err(format!("{path} is not a folder.")),
        Err(e) => Err(format!("Cannot look at {path}: {e}")),
    }
}

/// What this needs from the server. Tests stand in for it.
pub(crate) trait Machine {
    /// The mount table, in the kernel's words.
    fn mounts(&self) -> Res<String>;
    fn unit(&self, path: &str) -> Res<Option<String>>;
    fn systemctl(&self, verb: &str, unit: &str) -> Res<bool>;
    /// What the device manager knows of the device with this number: see `known_path`.
    fn known(&self, device: &str) -> Res<Option<String>>;
    /// See the function of this name.
    fn plugged(&self, uuid: &str) -> bool;
    /// See the function of this name.
    fn access(&self, path: &str) -> Res<(u32, u32)>;
    /// Whether a server on the network accepts connections on a port.
    fn answers(&self, address: &str, port: u16) -> bool;
    /// Waits for whoever changes a destination now.
    fn lock(&self) -> Res<OperationLock>;
}

pub(crate) struct Server;

fn read(path: &str) -> Res<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("Cannot read {path}: {e}")),
    }
}

impl Machine for Server {
    fn mounts(&self) -> Res<String> {
        fs::read_to_string("/proc/self/mountinfo")
            .map_err(|e| format!("Cannot read this server's mounts: {e}"))
    }

    fn unit(&self, path: &str) -> Res<Option<String>> {
        read(path)
    }

    fn systemctl(&self, verb: &str, unit: &str) -> Res<bool> {
        // The caller's environment can hold backup logins.
        Command::new("/usr/bin/timeout")
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .args(["--kill-after=10s", "180s", "systemctl", verb, "--", unit])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .map_err(|e| format!("Cannot run systemctl: {e}"))
    }

    fn known(&self, device: &str) -> Res<Option<String>> {
        read(&known_path(device))
    }

    fn plugged(&self, uuid: &str) -> bool {
        plugged(Path::new(KNOWN), uuid)
    }

    fn access(&self, path: &str) -> Res<(u32, u32)> {
        access(path)
    }

    fn answers(&self, address: &str, port: u16) -> bool {
        // One lost packet or a NAS that is just waking must not cost a night's backup.
        (0..2).any(|_| {
            (address, port)
                .to_socket_addrs()
                .into_iter()
                .flatten()
                .any(|to| TcpStream::connect_timeout(&to, Duration::from_secs(5)).is_ok())
        })
    }

    fn lock(&self) -> Res<OperationLock> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(LOCK)
            .map_err(|e| format!("Cannot lock the destinations: {e}"))?;
        let file = OperationLock::of(file);
        for _ in 0..180 {
            if file.try_lock().is_ok() {
                return Ok(file);
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        Err("A destination is being changed right now. Try again in a few minutes.".into())
    }
}

fn silent(address: &str) -> String {
    format!(
        "{address} does not answer. Check that it is switched on and on the network, then try again."
    )
}

/// How long a server that did not answer is not asked again. The page asks every few seconds.
const SILENT: Duration = Duration::from_secs(30);

/// Whether a server on the network answers.
pub(crate) fn awake(address: &str, port: u16) -> Res<()> {
    static ASKED: Mutex<Option<Silent>> = Mutex::new(None);
    let mut asked = ASKED.lock().unwrap_or_else(PoisonError::into_inner);
    awake_on(&Server, asked.get_or_insert_default(), address, port)
}

/// When each server last did not answer.
type Silent = HashMap<(String, u16), Instant>;

fn awake_on(on: &dyn Machine, asked: &mut Silent, address: &str, port: u16) -> Res<()> {
    let server = (address.to_string(), port);
    if asked.get(&server).is_some_and(|at| at.elapsed() < SILENT) {
        return Err(silent(address));
    }
    if on.answers(address, port) {
        asked.remove(&server);
        Ok(())
    } else {
        asked.insert(server, Instant::now());
        Err(silent(address))
    }
}

/// Mounts one destination again. Does nothing when it is mounted and answers.
pub(crate) fn destination(on: &dyn Machine, id: &str, saved: &Saved) -> Res<()> {
    let name = &saved.name;
    let path = saved
        .path
        .to_str()
        .ok_or("This destination has no usable folder.")?;
    let server = match &saved.from {
        MountSource::Disk { .. } => None,
        MountSource::Smb { address, .. } => Some((address, SMB_PORT)),
        MountSource::Nfs { address, .. } => Some((address, NFS_PORT)),
    };
    // Asked even while the share is mounted. Its files would make every reader wait until the
    // server is back, without a word.
    if let Some((address, port)) = server
        && !on.answers(address, port)
    {
        return Err(format!("{name} is not connected: {}", silent(address)));
    }
    let unplugged = || {
        format!(
            "{name} is not connected. Check that the disk is plugged in and switched on. Then try again."
        )
    };
    // systemd would wait a minute and a half for a disk that is not there.
    if let MountSource::Disk { uuid, .. } = &saved.from
        && !on.plugged(uuid)
    {
        return Err(unplugged());
    }
    if mounted_at(&on.mounts()?, path).is_none() {
        let _lock = on.lock()?;
        // Another backup may have mounted it while this one waited.
        if mounted_at(&on.mounts()?, path).is_none() {
            let unit = unit_name(path);
            if on.unit(&unit_path(path))?.as_deref().and_then(owner) != Some(id) {
                return Err(format!(
                    "{name} has lost its mount unit. Remove it in the Console and add it again. Its backups stay."
                ));
            }
            on.systemctl("reset-failed", &unit)?;
            if !on.systemctl("start", &unit)? {
                return Err(if server.is_some() {
                    format!(
                        "{name} is not connected. Its server answers but does not offer the share. Check the share and its login there. Then try again."
                    )
                } else {
                    unplugged()
                });
            }
        }
    }
    check(on, path, &source(saved))
}

/// Mounts a destination that holds copies.
#[allow(dead_code)] // Only the engine writes them.
pub(crate) fn place(id: &str, saved: &Saved) -> Res<()> {
    destination(&Server, id, saved)
}

/// The destination that holds the working store, if the Console mounted it.
pub(crate) fn working<'a>(
    enrolled: &'a Enrolled,
    selection: Option<&Selection>,
) -> Option<(&'a String, &'a Saved)> {
    let location = selection.map_or(Path::new(repository::DEFAULT_ROOT), |s| &s.location);
    enrolled
        .mounts
        .iter()
        .find(|(_, saved)| location.starts_with(&saved.path))
}

/// How warnings about free space name the storage at `path`: as it is called in the Console, or
/// by its folder when the Console did not connect it.
pub(crate) fn label(path: &Path) -> String {
    named(&Enrolled::load().unwrap_or_default(), path)
}

fn named(enrolled: &Enrolled, path: &Path) -> String {
    match enrolled.mounts.values().find(|m| path.starts_with(&m.path)) {
        Some(saved) => format!("backup storage {}", saved.name),
        None => format!("store disk {}", path.display()),
    }
}

fn store_on(on: &dyn Machine, enrolled: &Enrolled, selection: Option<&Selection>) -> Res<()> {
    let first = working(enrolled, selection);
    if let Some((id, saved)) = first {
        destination(on, id, saved)?;
    }
    if selection.is_some_and(|s| !s.extents.is_empty()) {
        // Only a mounted volume says whether it extends the store. One that stays away and is
        // needed is reported when the store opens.
        for (id, saved) in &enrolled.mounts {
            if first.is_none_or(|(working, _)| working != id) {
                let _ = destination(on, id, saved);
            }
        }
    }
    Ok(())
}

/// Call before anything reads or writes the working store, as root. Without a destination that
/// the Console mounted it does nothing.
pub(crate) fn store() -> Res<()> {
    let enrolled = Enrolled::load()?;
    if enrolled.mounts.is_empty() {
        return Ok(());
    }
    store_on(&Server, &enrolled, repository::selection()?.as_ref())
}

fn rest_on(on: &dyn Machine, enrolled: &Enrolled, selection: Option<&Selection>) -> Res<()> {
    let first = working(enrolled, selection).map(|(id, _)| id);
    for (id, saved) in &enrolled.mounts {
        let path = saved.path.to_string_lossy();
        let there = mounted_at(&on.mounts()?, &path).is_some();
        if first != Some(id) && !enrolled.removing.contains(id) && !there {
            // One that is still away is shown as such where places are listed.
            let _ = destination(on, id, saved);
        }
    }
    Ok(())
}

/// Mounts what came back since: a disk that was plugged in again, or a NAS that started later.
/// Nobody could choose such a place for copies otherwise. The working store has `store`.
#[allow(dead_code)] // Only the Console's inventory looks for them.
pub(crate) fn rest() -> Res<()> {
    let enrolled = Enrolled::load()?;
    if enrolled.mounts.is_empty() {
        return Ok(());
    }
    rest_on(&Server, &enrolled, repository::selection()?.as_ref())
}

#[cfg(test)]
#[path = "reconnect_tests.rs"]
mod tests;
