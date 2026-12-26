//! The disks in this server, and turning one into a backup destination. A disk is formatted
//! only when nothing at all was found on it, checked again right before the format.

use super::{
    Res,
    host::Host,
    mount::{self, Kind, Lock, Mount, Problem},
};
use crate::{
    paths::BACKUP_DISK,
    probe::Step,
    reconnect::{BY_UUID, Entry},
    repository::DESTINATIONS,
    timefmt::now,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, File},
    os::{
        fd::AsRawFd,
        unix::fs::{FileExt, OpenOptionsExt},
    },
};

/// Formats that have not finished, by `Known::retry`.
const FORMATTING: &str = "/var/lib/airgap-console/connect-formatting.json";
/// After this, what is on a half-formatted disk may be someone else's data.
const FORMAT_RETRY_S: i64 = 24 * 3600;
/// The 15 GB the engine keeps free, one data file, and room for a small first backup.
const SMALLEST: u64 = 20_000_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum State {
    /// Nothing was found on it.
    Empty,
    HasData,
    /// The server or another program needs it.
    InUse,
    /// Mounted elsewhere on this server, with a filesystem Airgap can share.
    MountedUsable,
}

/// One choice for the person: a whole disk, or a filesystem on one.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Disk {
    /// What the page sends back to say which disk it showed. Never the same for another disk that
    /// is connected later. Empty when nothing tells the disk apart.
    pub identity: String,
    pub device: String,
    pub model: String,
    pub size: u64,
    pub state: State,
    pub reason: String,
    pub filesystem: Option<String>,
    pub label: Option<String>,
    pub mounted_at: Option<String>,
    pub free: Option<u64>,
    /// Airgap may format it, after the person confirms.
    pub can_format: bool,
    /// Airgap may add backups to its filesystem without erasing anything.
    pub can_use: bool,
    #[serde(skip)]
    known: Known,
}

/// How Airgap itself tells a disk from others.
#[derive(Clone, Debug, Default, PartialEq)]
struct Known {
    /// Its major:minor number, which is another disk's once this one is gone.
    number: String,
    /// Its serial number or port, its size, and the kernel's count of connected disks.
    hardware: String,
    /// The same as far as it survives a restart of the server. None when a disk that is put in
    /// this one's place could look the same.
    retry: Option<String>,
    /// Of its filesystem.
    uuid: Option<String>,
}

/// What the person types before a disk is formatted.
pub(crate) fn confirmation(disk: &Disk) -> String {
    format!("FORMAT {}", disk.device.trim_start_matches("/dev/"))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Unfinished {
    /// The identity the filesystem will get.
    uuid: String,
    started: i64,
}

type Formats = BTreeMap<String, Unfinished>;

struct Block {
    kname: String,
    path: String,
    kind: String,
    model: String,
    size: u64,
    read_only: bool,
    number: String,
    /// Of the filesystem or volume on it, as far as the device manager knows.
    uuid: String,
    children: Vec<Block>,
}

impl Block {
    fn parse(value: &Value) -> Option<Self> {
        let text = |key: &str| value[key].as_str().unwrap_or_default().trim().to_string();
        Some(Self {
            kname: value["kname"].as_str()?.into(),
            path: value["path"].as_str()?.into(),
            kind: value["type"].as_str()?.into(),
            model: text("model"),
            // Older lsblk releases write numbers and flags as text.
            size: value["size"]
                .as_u64()
                .or_else(|| value["size"].as_str()?.parse().ok())?,
            read_only: value["ro"].as_bool().unwrap_or(value["ro"] == "1"),
            number: value["maj:min"].as_str()?.trim().into(),
            uuid: text("uuid"),
            children: value["children"]
                .as_array()
                .into_iter()
                .flatten()
                .map(Self::parse)
                .collect::<Option<_>>()?,
        })
    }

    fn all(&self) -> Vec<&Self> {
        let mut found = vec![self];
        for child in &self.children {
            found.extend(child.all());
        }
        found
    }

    /// Disks that hold their own data. Volumes of ZFS, Ceph and the like belong to other systems.
    fn physical(&self) -> bool {
        let name = &self.kname;
        self.kind == "disk"
            && self.size > 0
            && (["sd", "vd", "xvd", "hd", "nvme"]
                .iter()
                .any(|kind| name.starts_with(kind))
                || (name.starts_with("mmcblk") && !name.contains("boot") && !name.contains("rpmb")))
    }
}

/// What a direct read of a device found, without the device manager's memory of it.
#[derive(Clone, Debug, Default)]
struct Content {
    signatures: Vec<String>,
    filesystem: Option<String>,
    uuid: Option<String>,
    label: Option<String>,
}

fn content(host: &dyn Host, path: &str) -> Res<Content> {
    let listed = host.run("wipefs", &["--no-act", "--parsable", path], b"", 60)?;
    if !listed.ok() {
        return Err(listed.first_line());
    }
    let signatures = listed
        .stdout
        .lines()
        .filter(|line| !line.starts_with('#'))
        // offset,uuid,label,type
        .filter_map(|line| line.rsplit(',').next())
        .map(|kind| kind.trim().to_string())
        .collect();
    let probed = host.run("blkid", &["--probe", "--output", "export", path], b"", 60)?;
    // 2 means nothing was found and 8 that several signatures disagree.
    if !matches!(probed.code, Some(0 | 2 | 8)) {
        return Err(probed.first_line());
    }
    let field = |name: &str| {
        probed
            .stdout
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
            .map(str::to_string)
    };
    Ok(Content {
        signatures,
        filesystem: field("TYPE"),
        uuid: field("UUID"),
        label: field("LABEL"),
    })
}

/// Links with a serial number that belongs to the disk. The one of a USB link can be the dock's.
const SERIALS: [&str; 6] = ["wwn-", "nvme-", "ata-", "scsi-", "virtio-", "mmc-"];

/// Whether a link names the disk itself and not the place it is connected to.
fn own_serial(link: &str) -> bool {
    SERIALS.iter().any(|kind| link.starts_with(kind))
        // A port of a virtio disk, and the name a virtual machine gives a disk without a serial.
        && !link.starts_with("virtio-pci-")
        && !link.starts_with("scsi-0")
}

/// Whether a disk without a known signature reads as zeros: both ends and samples between.
/// Encrypted volumes and raw databases leave no signature, and must not look empty.
fn blank(file: &File, size: u64) -> Res<bool> {
    const EDGE: u64 = 4 << 20;
    const SAMPLE: u64 = 4096;
    let mut buffer = vec![0u8; EDGE as usize];
    let mut zeros = |at: u64, length: u64| -> Res<bool> {
        let part = &mut buffer[..length.min(size - at) as usize];
        file.read_exact_at(part, at).map_err(|e| e.to_string())?;
        Ok(part.iter().all(|b| *b == 0))
    };
    if !zeros(0, EDGE)? || !zeros(size.saturating_sub(EDGE), EDGE)? {
        return Ok(false);
    }
    for i in 1..256 {
        if !zeros(size / 256 * i / SAMPLE * SAMPLE, SAMPLE)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The persistent links of each kernel device, best first.
fn links(host: &dyn Host) -> HashMap<String, Vec<String>> {
    let rank = |link: &str| {
        SERIALS
            .iter()
            .chain(&["usb-"])
            .position(|kind| link.starts_with(kind))
            .unwrap_or(9)
    };
    let mut found: HashMap<String, Vec<String>> = HashMap::new();
    for (directory, offset) in [("/dev/disk/by-id", 0), ("/dev/disk/by-path", 10)] {
        for entry in fs::read_dir(host.path(directory))
            .into_iter()
            .flatten()
            .flatten()
        {
            let (Ok(target), Ok(link)) =
                (fs::read_link(entry.path()), entry.file_name().into_string())
            else {
                continue;
            };
            if let Some(kname) = target.file_name().and_then(|name| name.to_str()) {
                let order = offset + rank(&link).min(9);
                found
                    .entry(kname.into())
                    .or_default()
                    .push(format!("{order:02} {link}"));
            }
        }
    }
    for links in found.values_mut() {
        links.sort();
        for link in links {
            link.drain(..3);
        }
    }
    found
}

fn gigabytes(bytes: u64) -> String {
    if bytes >= 1_000_000_000_000 {
        format!("{:.1} TB", bytes as f64 / 1e12)
    } else {
        format!("{:.0} GB", bytes as f64 / 1e9)
    }
}

fn free_at(host: &dyn Host, path: &str) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(host.path(path).as_os_str().as_bytes()).ok()?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the path is NUL-terminated, and the result is read only after success.
    let stats = unsafe {
        if libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) != 0 {
            return None;
        }
        stats.assume_init()
    };
    Some(stats.f_bavail.saturating_mul(stats.f_frsize))
}

struct Survey<'a> {
    host: &'a dyn Host,
    scratch_uuid: Option<String>,
    mounts: Vec<Entry>,
    swaps: Vec<String>,
    links: HashMap<String, Vec<String>>,
    formatting: Formats,
    /// Which start of the server this is.
    boot: String,
}

/// Where the operating system lives. A disk with any of these belongs to the server.
fn system_path(path: &str) -> bool {
    path == "/"
        || ["/boot", "/etc", "/home", "/opt", "/root", "/usr", "/var"]
            .iter()
            .any(|dir| path == *dir || path.strip_prefix(dir).is_some_and(|r| r.starts_with('/')))
            && path != BACKUP_DISK
}

fn airgap_path(path: &str) -> bool {
    let path = std::path::Path::new(path);
    path == std::path::Path::new(BACKUP_DISK)
        || path.starts_with(DESTINATIONS)
        || path.starts_with(crate::repository::SCRATCH_DIR)
}

impl Survey<'_> {
    /// Which of all disks that were connected since the server started this one is. The kernel
    /// counts them and never uses a number twice. Empty before Linux 5.15.
    fn connection(&self, disk: &Block) -> String {
        let count = format!("/sys/class/block/{}/diskseq", disk.kname);
        match self.host.read(&count) {
            Ok(Some(count)) => format!("#{}-{}", self.boot, count.trim()),
            _ => String::new(),
        }
    }

    fn known(&self, disk: &Block, block: &Block) -> Known {
        let connection = self.connection(disk);
        let link = self.links.get(&block.kname).and_then(|all| all.first());
        let hardware = link.map(|link| format!("{link}@{}{connection}", block.size));
        let retry = match link {
            Some(link) if own_serial(link) => Some(format!("{link}@{}", block.size)),
            _ => hardware.clone().filter(|_| !connection.is_empty()),
        };
        Known {
            number: block.number.clone(),
            hardware: hardware.unwrap_or_default(),
            retry,
            uuid: None,
        }
    }

    fn row(&self, disk: &Block, block: &Block, state: State, reason: String) -> Disk {
        let known = self.known(disk, block);
        Disk {
            identity: known.hardware.clone(),
            device: block.path.clone(),
            model: if disk.model.is_empty() {
                "Disk".into()
            } else {
                disk.model.clone()
            },
            size: block.size,
            state,
            reason,
            filesystem: None,
            label: None,
            mounted_at: None,
            free: None,
            can_format: false,
            can_use: false,
            known,
        }
    }

    fn mounted(&self, block: &Block) -> impl Iterator<Item = &Entry> {
        // Btrfs reports a device number of its own, so its source tells.
        self.mounts
            .iter()
            .filter(|m| m.device == block.number || m.source == block.path)
    }

    fn held(&self, block: &Block) -> bool {
        fs::read_dir(
            self.host
                .path(&format!("/sys/class/block/{}/holders", block.kname)),
        )
        .is_ok_and(|mut entries| entries.next().is_some())
    }

    fn examine(&self, disk: &Block) -> Vec<Disk> {
        let whole = |state, reason: &str| vec![self.row(disk, disk, state, reason.into())];
        let parts = disk.all();
        if parts.iter().any(|part| {
            self.swaps.contains(&part.path)
                || self.swaps.contains(&format!("/dev/{}", part.kname))
                || self.mounted(part).any(|m| system_path(&m.target))
        }) {
            return whole(State::InUse, "This server runs from this disk.");
        }
        if self
            .scratch_uuid
            .as_ref()
            .is_some_and(|id| parts.iter().any(|part| part.uuid == *id))
        {
            return whole(
                State::InUse,
                "This disk is reserved for instant VM recovery.",
            );
        }
        if parts
            .iter()
            .any(|part| self.mounted(part).any(|m| airgap_path(&m.target)))
        {
            return whole(State::InUse, "Airgap already uses this disk.");
        }
        if parts
            .iter()
            .any(|part| self.held(part) || !matches!(part.kind.as_str(), "disk" | "part"))
        {
            return whole(
                State::InUse,
                "This disk is part of a RAID, LVM, ZFS or encrypted volume on this server.",
            );
        }
        if disk.read_only {
            return whole(
                State::InUse,
                "This disk is read-only. Check for a lock switch or a hardware fault.",
            );
        }
        if disk.children.is_empty() {
            return vec![self.examine_part(disk, disk)];
        }
        let rows: Vec<_> = disk
            .children
            .iter()
            .map(|part| self.examine_part(disk, part))
            .filter(|row| row.can_use || row.state == State::MountedUsable)
            .collect();
        if rows.is_empty() {
            whole(
                State::HasData,
                "This disk has partitions with other data. Airgap leaves it alone. To use it for backups, erase it yourself first, then look again.",
            )
        } else {
            rows
        }
    }

    fn examine_part(&self, disk: &Block, block: &Block) -> Disk {
        let found = match content(self.host, &block.path) {
            Ok(found) => found,
            Err(error) => {
                return self.row(
                    disk,
                    block,
                    State::InUse,
                    format!("Airgap cannot read this disk: {error}. Check its cable and health."),
                );
            }
        };
        if self.scratch_uuid.is_some() && found.uuid == self.scratch_uuid {
            return self.row(
                disk,
                block,
                State::InUse,
                "This disk is reserved for instant VM recovery.".into(),
            );
        }
        if found.signatures.is_empty() && found.filesystem.is_none() {
            return self.examine_unsigned(disk, block);
        }
        let mut kinds = found.signatures.clone();
        kinds.sort();
        kinds.dedup();
        let kind = found.filesystem.clone().unwrap_or_default();
        let mut row = self.row(disk, block, State::HasData, String::new());
        row.filesystem = found.filesystem.clone();
        row.label = found.label.clone();
        // A second signature means another program may also know this disk.
        let alone = kinds.len() == 1 && kinds[0] == kind;
        let mounted: Vec<_> = self.mounted(block).collect();
        if let Some(entry) = mounted.first() {
            row.mounted_at = Some(entry.target.clone());
        }
        row.reason = match (kind.as_str(), &found.uuid) {
            ("ext4" | "xfs", Some(uuid)) if alone => {
                row.identity = format!("uuid-{uuid}@{}{}", block.size, self.connection(disk));
                row.known.uuid = Some(uuid.clone());
                if mounted.iter().any(|m| !m.writable) {
                    row.state = State::InUse;
                    "This disk is mounted read-only. Remount it for writing, then look again.".into()
                } else if block.size < SMALLEST {
                    too_small(block.size)
                } else {
                    row.can_use = true;
                    if let Some(entry) = mounted.first() {
                        row.state = State::MountedUsable;
                        row.free = free_at(self.host, &entry.target);
                    }
                    "This disk has files on it. Airgap can keep backups beside them and erases nothing."
                        .into()
                }
            }
            ("vfat" | "exfat" | "ntfs", _) => "This disk is formatted for Windows or a camera, which cannot hold Airgap's backups safely. Copy off what you need, erase the disk yourself, then look again.".into(),
            _ => "This disk has data on it, so Airgap leaves it alone. To use it for backups, erase it yourself first, then look again.".into(),
        };
        row
    }

    /// A device without any signature.
    fn examine_unsigned(&self, disk: &Block, block: &Block) -> Disk {
        let row = |state, reason: String| self.row(disk, block, state, reason);
        let programs = self.host.openers(&block.number);
        if let Some(program) = programs.first() {
            return row(
                State::InUse,
                format!("The program {program} on this server is using this disk."),
            );
        }
        if self.mounted(block).next().is_some() {
            return row(State::InUse, "This disk is mounted on this server.".into());
        }
        let mut empty = row(State::Empty, String::new());
        let resumed = resumed(&self.formatting, &empty);
        if !resumed {
            let read = File::open(self.host.path(&block.path)).map_err(|e| e.to_string());
            match read.and_then(|file| blank(&file, block.size)) {
                Ok(true) => (),
                Ok(false) => {
                    return row(
                        State::HasData,
                        "This disk has data on it that Airgap does not recognize, such as an encrypted volume. To use it for backups, erase it fully yourself first, then look again.".into(),
                    );
                }
                Err(error) => {
                    return row(
                        State::InUse,
                        format!(
                            "Airgap cannot read this disk: {error}. Check its cable and health."
                        ),
                    );
                }
            }
        }
        empty.reason = if block.size < SMALLEST {
            too_small(block.size)
        } else if empty.identity.is_empty() {
            "This disk is empty, but it has no serial number or fixed place that tells it apart, so Airgap will not format it.".into()
        } else {
            empty.can_format = true;
            if resumed {
                "An earlier format of this disk stopped before it finished. Airgap can format it again.".into()
            } else {
                "This disk is empty. Airgap can format it for backups.".into()
            }
        };
        empty
    }
}

fn too_small(size: u64) -> String {
    format!(
        "This disk is too small. It holds {}, and Airgap needs at least {}.",
        gigabytes(size),
        gigabytes(SMALLEST)
    )
}

fn formatting(host: &dyn Host) -> Res<Formats> {
    host.read(FORMATTING)?.map_or(Ok(Formats::new()), |text| {
        serde_json::from_str(&text).map_err(|_| {
            format!("The record of unfinished formats at {FORMATTING} is damaged. Move it aside, then try again.")
        })
    })
}

/// Whether our own unfinished format left traces on this very disk. Nothing was ever stored there.
fn resumed(formatting: &Formats, disk: &Disk) -> bool {
    disk.known
        .retry
        .as_ref()
        .and_then(|key| formatting.get(key))
        .is_some_and(|format| (0..FORMAT_RETRY_S).contains(&(now() - format.started)))
}

fn save_formatting(host: &dyn Host, entries: &Formats) -> Res<()> {
    if entries.is_empty() {
        return host.remove(FORMATTING);
    }
    let text = serde_json::to_vec(entries).map_err(|e| e.to_string())?;
    host.write(FORMATTING, &text, 0o600)
}

/// The disks in this server, read fresh from the devices.
pub(crate) fn list(host: &dyn Host) -> Res<Vec<Disk>> {
    // A disk that was just plugged in or erased has no identity until udev is done with it.
    let _ = host.run("udevadm", &["settle", "--timeout=30"], b"", 60);
    let output = host.must(
        "lsblk",
        &[
            "--json",
            "--bytes",
            "--output",
            // Only with NAME are partitions and volumes listed below their disk.
            "NAME,KNAME,PATH,TYPE,SIZE,MODEL,RO,MAJ:MIN,UUID",
        ],
    )?;
    let listed: Value =
        serde_json::from_str(&output.stdout).map_err(|_| "Cannot read this server's disk list.")?;
    let blocks = listed["blockdevices"]
        .as_array()
        .and_then(|rows| rows.iter().map(Block::parse).collect::<Option<Vec<_>>>())
        .ok_or("Cannot read this server's disk list.")?;
    let survey = Survey {
        host,
        scratch_uuid: host
            .read("/etc/fstab")?
            .as_deref()
            .and_then(crate::repository::scratch_uuid)
            .map(str::to_owned),
        mounts: mount::table(host)?,
        swaps: host
            .read("/proc/swaps")?
            .unwrap_or_default()
            .lines()
            .skip(1)
            .filter_map(|line| line.split_whitespace().next())
            .map(str::to_string)
            .collect(),
        links: links(host),
        formatting: formatting(host)?,
        boot: host
            .read("/proc/sys/kernel/random/boot_id")?
            .unwrap_or_default()
            .chars()
            .take(8)
            .collect(),
    };
    let mut rows: Vec<_> = blocks
        .iter()
        .filter(|block| block.physical())
        .flat_map(|block| survey.examine(block))
        .collect();
    // A disk is mounted by the identity of its filesystem, so a copy anywhere on this server
    // makes that ambiguous, whatever its size and use.
    let mut holders: HashMap<String, BTreeSet<String>> = HashMap::new();
    for block in blocks.iter().flat_map(Block::all) {
        let holders = holders.entry(block.uuid.clone()).or_default();
        holders.insert(block.path.clone());
    }
    for row in &rows {
        if let Some(uuid) = &row.known.uuid {
            let holders = holders.entry(uuid.clone()).or_default();
            holders.insert(row.device.clone());
        }
    }
    for row in &mut rows {
        if row
            .known
            .uuid
            .as_ref()
            .is_some_and(|uuid| holders[uuid].len() > 1)
        {
            (row.can_format, row.can_use) = (false, false);
            row.reason = "Two disks report the same identity, so Airgap cannot tell them apart. Unplug one, then look again.".into();
        }
    }
    Ok(rows)
}

pub(crate) struct UseDisk<'a> {
    pub id: &'a str,
    pub name: &'a str,
    /// The device the person chose, checked against the identity.
    pub device: &'a str,
    pub identity: &'a str,
    pub format: bool,
    /// The words of `confirmation`, typed by the person.
    pub confirm: &'a str,
    /// Destinations the registry already holds.
    pub registered: &'a [String],
}

/// The chosen disk, open from the last check until it is mounted. As long as it is open, the
/// kernel gives its number to no other disk, and `path` leads to this one even after its name
/// went to another.
struct Held {
    file: File,
    number: String,
    path: String,
}

impl Held {
    fn open(host: &dyn Host, device: &str) -> Res<Self> {
        let file = File::open(host.path(device)).map_err(|_| GONE)?;
        Ok(Self {
            number: host.number(&file)?,
            path: format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd()),
            file,
        })
    }
}

/// Formats an empty disk, or takes one that has a filesystem as it is, and mounts it for good.
/// The caller registers the result and then calls `mount::settle`.
pub(crate) fn use_disk(host: &dyn Host, lock: &Lock, request: &UseDisk) -> Res<Mount> {
    if !mount::valid_id(request.id) {
        return Err("The destination has no valid identity.".into());
    }
    mount::check_name(request.name)?;
    if mount::recover(host, lock, request.registered)?.is_some() {
        return Err("An earlier destination is ready but not listed yet. Look at the destinations again, then retry.".into());
    }
    let held = Held::open(host, request.device)?;
    let (kind, uuid) = if request.format {
        format(host, request, &held)?
    } else {
        let disk = find(list(host)?, request, &held)?;
        if !disk.can_use {
            return Err(disk.reason);
        }
        existing(&disk)?
    };
    let mount = Mount {
        id: request.id.into(),
        name: request.name.trim().into(),
        kind,
        source: format!("{}{uuid}", BY_UUID),
        path: Mount::place(host, request.id, kind)?,
        options: String::new(),
    };
    await_link(host, &mount.source)?;
    mount::begin(host, &mount)?;
    // From here the disk may hold data, so it can never be formatted again.
    let mut unfinished = formatting(host)?;
    unfinished.retain(|_, planned| planned.uuid != uuid);
    save_formatting(host, &unfinished)?;
    if let Err(error) = connect(host, &mount, &held.number) {
        return Err(match mount::recover(host, lock, request.registered) {
            Ok(_) => error,
            Err(undo) => format!("{error} {undo}"),
        });
    }
    Ok(mount)
}

fn connect(host: &dyn Host, mount: &Mount, number: &str) -> Res<()> {
    mount::trial(host, mount, Some(number)).map_err(|problem| match problem {
        Problem::Mount(text) => format!(
            "This server could not mount the disk: {}. Check the disk's health, or choose another one.",
            text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("no reason given")
        ),
        Problem::Probe(failure) if failure.step == Step::Link => {
            "This disk cannot hold Airgap's backups safely, because it has no hard links. Choose another disk.".into()
        }
        Problem::Probe(failure) => match failure.code {
            Some(libc::ENOSPC) => "This disk is full. Free some space on it, or choose another one.".into(),
            Some(libc::EROFS) => "This disk turned read-only, which usually means it is failing. Choose another one.".into(),
            _ => format!("Writing to this disk failed: {}. Check the disk's health, or choose another one.", failure.message),
        },
        Problem::Open | Problem::Squashed | Problem::Taken => "Other accounts on this server can change files on this disk, so Airgap could not restore from it safely. Make root the owner of the disk's top folder (chown root:root) and let nobody else write to it (chmod 755), then try again, or choose another disk.".into(),
        Problem::Other(message) => message,
    })?;
    mount::attach(host, mount, Some(number))
}

const GONE: &str =
    "That disk is no longer there or has changed. Look at the disks again, then choose one.";

fn find(disks: Vec<Disk>, request: &UseDisk, held: &Held) -> Res<Disk> {
    disks
        .into_iter()
        .find(|disk| {
            !request.identity.is_empty()
                && disk.identity == request.identity
                && disk.device == request.device
                && disk.known.number == held.number
        })
        .ok_or_else(|| GONE.into())
}

fn existing(disk: &Disk) -> Res<(Kind, String)> {
    let kind = match disk.filesystem.as_deref() {
        Some("ext4") => Kind::Ext4,
        Some("xfs") => Kind::Xfs,
        _ => return Err(disk.reason.clone()),
    };
    let uuid = &disk.known.uuid;
    let uuid = uuid
        .clone()
        .ok_or("This disk has no filesystem identity.")?;
    Ok((kind, uuid))
}

fn new_uuid() -> Res<String> {
    let text = fs::read_to_string("/proc/sys/kernel/random/uuid").map_err(|e| e.to_string())?;
    Ok(text.trim().to_string())
}

/// Formats the empty disk with this identity and returns the new filesystem.
fn format(host: &dyn Host, request: &UseDisk, held: &Held) -> Res<(Kind, String)> {
    let mut unfinished = formatting(host)?;
    let disks = list(host)?;
    // The format finished, and the run stopped before it could use the disk.
    if let Some(done) = disks.iter().find(|disk| {
        disk.can_use
            && disk.known.hardware == request.identity
            && disk.known.number == held.number
            && (unfinished.values()).any(|planned| disk.known.uuid.as_ref() == Some(&planned.uuid))
    }) {
        return existing(done);
    }
    let disk = find(disks, request, held)?;
    if disk.state != State::Empty || !disk.can_format {
        return Err(disk.reason);
    }
    let phrase = confirmation(&disk);
    if request.confirm != phrase {
        return Err(format!("Type {phrase} to format this disk."));
    }
    let kind = if host.installed("mkfs.ext4") {
        Kind::Ext4
    } else if host.installed("mkfs.xfs") {
        Kind::Xfs
    } else {
        return Err("This server has no tool to format disks. Install the e2fsprogs package, then try again.".into());
    };
    // Looked at once more through the open disk, which is what the tool below writes to.
    let found = content(host, &held.path)?;
    if !found.signatures.is_empty()
        || found.filesystem.is_some()
        || !(resumed(&unfinished, &disk) || blank(&held.file, disk.size)?)
    {
        return Err(GONE.into());
    }
    // The kernel grants an exclusive open only while nothing mounts or holds the disk. The tool
    // opens it that way itself and keeps it until the filesystem is written.
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_EXCL)
        .open(&held.path)
        .map_err(|e| format!("This disk is in use: {e}. Close what uses it, then try again."))?;
    let uuid = new_uuid()?;
    if let Some(key) = disk.known.retry {
        let planned = Unfinished {
            uuid: uuid.clone(),
            started: now(),
        };
        unfinished.insert(key, planned);
        save_formatting(host, &unfinished)?;
    }
    let short: String = uuid.chars().take(8).collect();
    let identity_option = format!("uuid={uuid}");
    let output = if kind == Kind::Ext4 {
        let label = format!("airgap-{short}");
        host.run(
            "mkfs.ext4",
            &[
                "-q",
                "-m",
                "0",
                "-T",
                "largefile",
                "-L",
                &label,
                "-U",
                &uuid,
                &held.path,
            ],
            b"",
            3600,
        )?
    } else {
        let label = format!("ag-{short}");
        host.run(
            "mkfs.xfs",
            &["-q", "-m", &identity_option, "-L", &label, &held.path],
            b"",
            3600,
        )?
    };
    if !output.ok() {
        return Err(format!(
            "Formatting stopped: {}. Check the disk's health, then try again.",
            output.first_line()
        ));
    }
    let written = content(host, &held.path)?;
    if written.uuid.as_deref() != Some(&uuid) {
        return Err("The new filesystem did not read back from the disk. Check the disk's health, then try again.".into());
    }
    Ok((kind, uuid))
}

/// The unit names the disk by its filesystem, and systemd waits for the device manager's link.
fn await_link(host: &dyn Host, link: &str) -> Res<()> {
    let _ = host.run("udevadm", &["settle", "--timeout=30"], b"", 60);
    if host.path(link).exists() {
        return Ok(());
    }
    let _ = host.run(
        "udevadm",
        &["trigger", "--subsystem-match=block", "--action=change"],
        b"",
        60,
    );
    let _ = host.run("udevadm", &["settle", "--timeout=30"], b"", 60);
    if host.path(link).exists() {
        Ok(())
    } else {
        Err("This server has not noticed the filesystem on that disk yet. Reconnect the disk or restart the server, then try again.".into())
    }
}

#[cfg(test)]
#[path = "disk_tests.rs"]
mod tests;
