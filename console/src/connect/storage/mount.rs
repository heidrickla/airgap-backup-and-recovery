//! One systemd mount per destination. A record of the unfinished one is saved before anything
//! changes, so the next run either completes its registration or takes it down again.

use super::{
    Res,
    host::{Host, On},
};
use crate::operation_lock::OperationLock;
use crate::{
    paths::BACKUP_DISK,
    probe::{self, Failure},
    reconnect::{self, Entry, LOCK, MARK, Machine, owner, unit_name, unit_path},
    repository::{self, DESTINATIONS},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::ErrorKind,
    os::unix::fs::DirBuilderExt,
    path::Path,
};

const PENDING: &str = "/var/lib/airgap-console/connect-pending.json";
const TRIALS: &str = "/run/airgap-mount";
/// In the form mount.cifs reads, which `credentials.d` does not take.
pub(super) const CREDENTIALS: &str = "/etc/airgap/shares.d";
const SAFE: &str = "nofail,nodev,nosuid,noexec";
/// Airgap's own folder on a share whose top folder others can change.
const OWN: &str = "airgap";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Kind {
    Ext4,
    Xfs,
    Smb,
    Nfs,
}

impl Kind {
    pub fn filesystem(self) -> &'static str {
        match self {
            Self::Ext4 => "ext4",
            Self::Xfs => "xfs",
            Self::Smb => "cifs",
            Self::Nfs => "nfs",
        }
    }

    pub fn is_disk(self) -> bool {
        matches!(self, Self::Ext4 | Self::Xfs)
    }
}

/// A destination this server mounts, with all that removing it takes.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Mount {
    pub id: String,
    pub name: String,
    pub kind: Kind,
    /// The device by filesystem UUID, `//server/share`, or `server:/export`.
    pub source: String,
    pub path: String,
    /// The protocol version and sign-in options of a share. Never a secret.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub options: String,
}

pub(crate) fn valid_id(id: &str) -> bool {
    id.starts_with("dst-") && crate::credentials::id_ok(id)
}

pub(super) fn check_name(name: &str) -> Res<()> {
    if name.trim().is_empty() || name.chars().count() > 80 || name.chars().any(char::is_control) {
        return Err("Give this destination a name of up to 80 characters.".into());
    }
    Ok(())
}

impl Mount {
    /// The first disk takes the standard backup path, which staging and restores also use.
    pub fn place(host: &dyn Host, id: &str, kind: Kind) -> Res<String> {
        if kind.is_disk() && backup_path_free(host)? {
            Ok(BACKUP_DISK.into())
        } else {
            Ok(format!("{DESTINATIONS}/{id}"))
        }
    }

    pub(super) fn credentials(&self) -> Option<String> {
        (self.kind == Kind::Smb).then(|| format!("{CREDENTIALS}/{}", self.id))
    }

    fn all_options(&self) -> String {
        let mut options = SAFE.to_string();
        if !self.kind.is_disk() {
            options.push_str(",_netdev");
        }
        if let Some(file) = self.credentials() {
            options.push_str(",credentials=");
            options.push_str(&file);
        }
        if !self.options.is_empty() {
            options.push(',');
            options.push_str(&self.options);
        }
        options
    }

    fn unit(&self) -> String {
        // systemd expands percent signs in every value.
        let plain = |text: &str| text.replace('%', "%%");
        format!(
            "{MARK}{}\n# Remove it in the Console, which also forgets its login.\n[Unit]\nDescription=Airgap backup destination {}\n\n[Mount]\nWhat={}\nWhere={}\nType={}\nOptions={}\nTimeoutSec=120\n\n[Install]\nWantedBy={}\n",
            self.id,
            plain(&self.name),
            plain(&self.source),
            self.path,
            self.kind.filesystem(),
            plain(&self.all_options()),
            if self.kind.is_disk() {
                "multi-user.target"
            } else {
                "remote-fs.target"
            },
        )
    }

    fn checked(&self) -> Res<()> {
        let printable = |text: &str| {
            !text.is_empty()
                && text.len() <= 1024
                && !text.starts_with(char::is_whitespace)
                && !text.ends_with(char::is_whitespace)
                && !text.contains(['\\', '"'])
                && !text.chars().any(char::is_control)
        };
        let place = self.path == format!("{DESTINATIONS}/{}", self.id)
            || (self.kind.is_disk() && self.path == BACKUP_DISK);
        if !valid_id(&self.id)
            || check_name(&self.name).is_err()
            || !printable(&self.source)
            || !place
            || !(self.options.is_empty() || printable(&self.options))
            || self.options.contains(char::is_whitespace)
        {
            return Err("The saved details of this destination are damaged.".into());
        }
        Ok(())
    }
}

pub(super) fn table(host: &dyn Host) -> Res<Vec<Entry>> {
    Ok(reconnect::table(&On(host).mounts()?))
}

fn mounted_at(host: &dyn Host, path: &str) -> Res<Option<Entry>> {
    Ok(reconnect::mounted_at(&On(host).mounts()?, path))
}

fn backup_path_free(host: &dyn Host) -> Res<bool> {
    let known = host.run(
        "systemctl",
        &[
            "show",
            "--value",
            "-p",
            "LoadState",
            &unit_name(BACKUP_DISK),
        ],
        b"",
        60,
    )?;
    if known.stdout.trim() != "not-found" || mounted_at(host, BACKUP_DISK)?.is_some() {
        return Ok(false);
    }
    // An empty staging folder is left behind when an earlier disk was away.
    let empty = |path: &str, except: &str| -> Res<bool> {
        match fs::read_dir(host.path(path)) {
            Ok(entries) => {
                for entry in entries {
                    if entry.map_err(|e| e.to_string())?.file_name() != except {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(true),
            Err(e) => Err(format!("Cannot look into {path}: {e}")),
        }
    };
    Ok(empty(BACKUP_DISK, "restore")? && empty(&format!("{BACKUP_DISK}/restore"), "")?)
}

/// Held from the first look at a destination until the registry holds it. Without it another
/// action would take an unfinished destination down.
pub(crate) struct Lock {
    _file: OperationLock,
}

/// Only one destination changes at a time.
pub(crate) fn exclusive(host: &dyn Host) -> Res<Lock> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(host.path(LOCK))
        .map_err(|e| format!("Cannot lock the destinations: {e}"))?;
    let file = OperationLock::of(file);
    // A child that is just starting still shares the last holder's file for a moment.
    for _ in 0..10 {
        if file.try_lock().is_ok() {
            return Ok(Lock { _file: file });
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err("Another destination is being set up. Wait until it finishes, then try again.".into())
}

fn pending(host: &dyn Host) -> Res<Option<Mount>> {
    host.read(PENDING)?
        .map(|text| {
            serde_json::from_str::<Mount>(&text)
                .map_err(|_| "damaged".to_string())
                .and_then(|mount| mount.checked().map(|()| mount))
                .map_err(|_| {
                    format!("The record of an unfinished destination at {PENDING} is damaged. Move it aside, then try again.")
                })
        })
        .transpose()
}

/// Saves what is about to change. Every step after this is undone from the record.
pub(super) fn begin(host: &dyn Host, mount: &Mount) -> Res<()> {
    mount.checked()?;
    if pending(host)?.is_some() {
        return Err("An earlier destination has not been finished. Try again.".into());
    }
    let text = serde_json::to_vec(mount).map_err(|e| e.to_string())?;
    host.write(PENDING, &text, 0o600)
}

/// Call once the registry holds the destination.
pub(crate) fn settle(host: &dyn Host, id: &str) -> Res<()> {
    match pending(host)? {
        Some(mount) if mount.id == id => host.remove(PENDING),
        _ => Ok(()),
    }
}

/// Deals with a destination whose setup stopped. One that already holds the working store is
/// returned, to be registered and then settled. Any other unregistered one is taken down.
pub(crate) fn recover(host: &dyn Host, _: &Lock, registered: &[String]) -> Res<Option<Mount>> {
    let Some(mount) = pending(host)? else {
        return Ok(None);
    };
    if !registered.contains(&mount.id) {
        if holds_store(host, &mount.path)? {
            return Ok(Some(mount));
        }
        take_down(host, &mount)?;
    }
    host.remove(PENDING)?;
    Ok(None)
}

fn make_directory(host: &dyn Host, path: &str, mode: u32) -> Res<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(mode)
        .create(host.path(path))
        .map_err(|e| format!("Cannot create {path}: {e}"))
}

#[derive(Debug)]
pub(super) enum Problem {
    /// What the mount command said.
    Mount(String),
    Probe(Failure),
    /// Others can swap the folders on it, so restores would refuse to work there.
    Open,
    /// The share gives what root writes to another account.
    Squashed,
    /// The name of Airgap's own folder is in use.
    Taken,
    Other(String),
}

impl From<String> for Problem {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

/// Mounts the storage out of the way, tests it, and unmounts it. The mount command names the
/// reason of a failure, which a failed unit does not. `disk` is the number of the chosen disk.
pub(super) fn trial(host: &dyn Host, mount: &Mount, disk: Option<&str>) -> Result<(), Problem> {
    aside(host, mount, |at| {
        is_disk(host, at, disk)?;
        probe::run(&host.path(at)).map_err(Problem::Probe)?;
        if protected(host, at)? {
            Ok(())
        } else {
            Err(Problem::Open)
        }
    })
}

fn protected(host: &dyn Host, path: &str) -> Res<bool> {
    reconnect::protected(&On(host), path)
}

/// Where Airgap's own folder is on the share from `source`.
pub(super) fn inside(source: &str) -> String {
    format!("{}/{OWN}", source.trim_end_matches('/'))
}

/// Makes Airgap's own folder on a share. Mounted instead of the top folder, it keeps out whoever
/// may write to the top: a mount stays with its folder, also when that gets another name.
pub(super) fn own_folder(host: &dyn Host, mount: &Mount) -> Result<(), Problem> {
    aside(host, mount, |at| {
        let path = format!("{at}/{OWN}");
        let real = host.path(&path);
        match DirBuilder::new().mode(0o755).create(&real) {
            Ok(()) => {
                if protected(host, &path)? {
                    return Ok(());
                }
                let _ = fs::remove_dir(&real);
                Err(Problem::Squashed)
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                if protected(host, &path)? {
                    Ok(())
                } else {
                    Err(Problem::Taken)
                }
            }
            Err(e) => Err(Problem::Other(format!("Cannot create {path}: {e}"))),
        }
    })
}

fn aside<T>(
    host: &dyn Host,
    mount: &Mount,
    test: impl FnOnce(&str) -> Result<T, Problem>,
) -> Result<T, Problem> {
    let at = format!("{TRIALS}/{}", mount.id);
    make_directory(host, TRIALS, 0o700)?;
    make_directory(host, &at, 0o700)?;
    let mut options = mount.all_options();
    if mount.kind == Kind::Nfs {
        options.push_str(",retry=0");
    }
    let output = host.run(
        "mount",
        &[
            "-t",
            mount.kind.filesystem(),
            "-o",
            &options,
            "--",
            &mount.source,
            &at,
        ],
        b"",
        90,
    )?;
    if !output.ok() {
        let _ = fs::remove_dir(host.path(&at));
        return Err(Problem::Mount(output.text()));
    }
    let tested = test(&at);
    end_trial(host, &mount.id)?;
    tested
}

/// Whether the kernel took what is mounted at `path` from the disk with this number. The caller
/// keeps that disk open, so the number stays its own. A filesystem's identity can be copied.
fn is_disk(host: &dyn Host, path: &str, disk: Option<&str>) -> Res<()> {
    match (disk, mounted_at(host, path)?) {
        (Some(number), Some(entry)) if entry.device != number => Err(reconnect::other(path)),
        _ => Ok(()),
    }
}

fn end_trial(host: &dyn Host, id: &str) -> Res<()> {
    let at = format!("{TRIALS}/{id}");
    while mounted_at(host, &at)?.is_some() {
        host.must("umount", &["--", &at])?;
    }
    let _ = fs::remove_dir(host.path(&at));
    Ok(())
}

/// Writes the unit, starts it, and checks that the kernel mounted this very storage.
pub(super) fn attach(host: &dyn Host, mount: &Mount, disk: Option<&str>) -> Res<()> {
    mount.checked()?;
    let unit = unit_name(&mount.path);
    let file = unit_path(&mount.path);
    if let Some(text) = host.read(&file)?
        && owner(&text) != Some(&mount.id)
    {
        return Err(format!(
            "This server already has its own mount unit {unit}. Remove it first, then try again."
        ));
    }
    if let Some(entry) = mounted_at(host, &mount.path)? {
        return Err(format!(
            "Something else is mounted at {}: {}. Unmount it first, then try again.",
            entry.target, entry.source
        ));
    }
    make_directory(host, &mount.path, 0o755)?;
    host.write(&file, mount.unit().as_bytes(), 0o644)?;
    host.must("systemctl", &["daemon-reload"])?;
    host.must("systemctl", &["enable", &unit])?;
    host.must("systemctl", &["start", &unit])?;
    reconnect::check(&On(host), &mount.path, &mount.source)?;
    is_disk(host, &mount.path, disk)
}

/// Whether the working store, or a volume that extends it, is on the mount at `path`.
fn holds_store(host: &dyn Host, path: &str) -> Res<bool> {
    let text = host.read(repository::SELECTION_PATH)?;
    let Some(text) = text else {
        let legacy = host.path(repository::DEFAULT_ROOT);
        return Ok(path == BACKUP_DISK
            && mounted_at(host, path)?.is_some()
            && !repository::unused_store(&legacy)?);
    };
    let entry: repository::Selection = serde_json::from_str(&text)
        .map_err(|_| "Cannot read which storage holds the working backups. Nothing changed.")?;
    if entry.location.starts_with(path) {
        return Ok(true);
    }
    if entry.extents.is_empty() {
        return Ok(false);
    }
    // An extra volume is known by its identity, which only a mounted target has.
    let at = |id: &str| {
        repository::find_for(id, repository::Purpose::Enrolled)
            .map(|target| target.mount == Path::new(path))
    };
    for extent in &entry.extents {
        if at(&extent.id).unwrap_or(true) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Removes a destination from this server. Everything stored on it stays there. `unused` says
/// whether nothing else needs it.
pub(crate) fn remove(
    host: &dyn Host,
    _: &Lock,
    mount: &Mount,
    unused: &dyn Fn() -> Res<()>,
) -> Res<()> {
    if holds_store(host, &mount.path)? {
        return Err(format!(
            "{} holds this server's working backups. Open Storage and move them to other storage first, then remove it.",
            mount.name
        ));
    }
    let _engine = engine_idle(host)?;
    // The checks above can take a while on slow storage.
    unused()?;
    take_down(host, mount)?;
    settle(host, &mount.id)
}

/// Holds the engine's own locks, so no backup or restore starts during a removal.
fn engine_idle(host: &dyn Host) -> Res<Vec<OperationLock>> {
    ["engine.lock", "gc.lock"]
        .iter()
        .filter_map(|name| {
            let path = host.path(&format!("/run/airgap-engine/{name}"));
            let file = OpenOptions::new().write(true).open(&path);
            match file.map(OperationLock::of) {
                Err(e) if e.kind() == ErrorKind::NotFound => None,
                Err(e) => Some(Err(format!("Cannot check for running backups: {e}"))),
                Ok(file) => Some(file.try_lock().map(|()| file).map_err(|_| {
                    "A backup or restore is running. Wait until it finishes, then try again.".into()
                })),
            }
        })
        .collect()
}

/// Undoes every step of a setup, whether or not each one happened.
fn take_down(host: &dyn Host, mount: &Mount) -> Res<()> {
    mount.checked()?;
    end_trial(host, &mount.id)?;
    let unit = unit_name(&mount.path);
    let file = unit_path(&mount.path);
    match host.read(&file)? {
        Some(text) if owner(&text) == Some(&mount.id) => {
            // systemd reads a unit again only after a reload; an interrupted setup may lack one.
            host.must("systemctl", &["daemon-reload"])?;
            // What systemd says about a busy mount is only where to read more.
            host.run("systemctl", &["stop", &unit], b"", 180)?;
            if mounted_at(host, &mount.path)?.is_some() {
                return Err(format!(
                    "{} is still in use on this server, so it stays connected. Close what uses {} and try again.",
                    mount.name, mount.path
                ));
            }
            host.must("systemctl", &["disable", &unit])?;
            host.remove(&file)?;
            host.must("systemctl", &["daemon-reload"])?;
            let _ = host.run("systemctl", &["reset-failed", &unit], b"", 60);
        }
        Some(_) => {
            return Err(format!(
                "The mount unit {unit} was not made by Airgap for this destination, so it stays."
            ));
        }
        // The unit went away some other way. The mount it made has not.
        None if mounted_at(host, &mount.path)?.is_some_and(|e| e.source == mount.source) => {
            host.must("umount", &["--", &mount.path])?;
        }
        None => (),
    }
    if let Some(credentials) = mount.credentials() {
        host.remove(&credentials)?;
    }
    if mount.path != BACKUP_DISK {
        // An unmounted directory is empty. One that is not holds someone's files.
        let _ = fs::remove_dir(host.path(&mount.path));
    }
    Ok(())
}
