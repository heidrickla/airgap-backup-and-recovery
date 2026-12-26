//! Works out how one system can be backed up to one destination, and says why.
//! Everything here is a pure function of what Airgap knows, so the page, the action
//! that starts the backup and the tests all get the same answer from the same facts.
use crate::{
    repository::{DEFAULT_PACK_BYTES, capacity},
    timers::Schedule,
};
use serde::Serialize;

/// What the engine keeps of every backup (`engine/src/store/retention.rs`), for a server
/// whose engine has not reported its policy yet.
pub(crate) const KEEPS: Keeps = Keeps {
    daily: 7,
    weekly: 4,
    monthly: 6,
    annual: 1,
};
/// The slowest whole-disk read measured in docs/ENGINE.md. An estimate that errs should
/// err on the long side.
const READ_BYTES_PER_SECOND: u64 = 80_000_000;

/// The ways this product can read a system.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Way {
    /// VMware snapshot, reading only the blocks that changed.
    ChangedBlocks,
    /// Proxmox snapshot of every disk at the same moment.
    ProxmoxTogether,
    /// Proxmox's own backup of the guest.
    Proxmox,
    /// VMware export of every disk.
    WholeDisks,
    /// Hyper-V export.
    Hyperv,
    /// A stopped container with its settings and volumes.
    Container,
    /// A block volume read from a storage snapshot.
    Volume,
    /// A shared folder or dataset read from a storage snapshot.
    Folder,
    /// The backup service installed on the computer itself.
    Computer,
    /// Files read over the server's own login. `snapshot` is unknown until it was tried.
    Files { snapshot: Option<bool> },
    /// A database dump or an export the vendor's tool makes.
    Export,
    /// Kubernetes objects without their data.
    Configuration,
    /// A service an administrator set up for this system.
    Service,
    /// A snapshot the cloud provider keeps.
    Provider,
}

/// How whole the copy is when the system keeps working during the backup. Best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Consistency {
    /// Nothing changes while it is read.
    Off,
    /// The system is asked to finish its writes first, where it can.
    Paused,
    /// Everything comes from the same moment.
    Moment,
    /// The files can change while they are read.
    Running,
    /// Decided by something Airgap cannot see.
    Unknown,
}

/// Where the copy ends up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Lands {
    Chosen,
    Elsewhere(&'static str),
}

impl Way {
    /// Whether the system itself has to run a program of Airgap's. It does that only
    /// when nothing else can do the job.
    fn installs(self) -> bool {
        self == Self::Computer
    }

    /// What this method leaves on the system, where Airgap knows it.
    fn footprint(self) -> Option<&'static str> {
        match self {
            Self::Computer => Some("It uses Airgap's own backup program on the computer."),
            // A limited user and the script its key may run are not nothing.
            Self::Files { .. } => Some(
                "No backup program is installed on this server. Airgap only adds a limited login of its own, with a small script that reads the files.",
            ),
            Self::Proxmox | Self::ProxmoxTogether => Some(
                "Nothing is installed on this server. Airgap only has a helper on the Proxmox server that hosts it.",
            ),
            Self::Service | Self::Export => None,
            _ => Some("Nothing is installed on this server."),
        }
    }

    fn whole_machine(self) -> bool {
        matches!(
            self,
            Self::ChangedBlocks
                | Self::ProxmoxTogether
                | Self::Proxmox
                | Self::WholeDisks
                | Self::Hyperv
                | Self::Container
        )
    }

    fn files(self) -> bool {
        matches!(
            self,
            Self::ChangedBlocks | Self::Computer | Self::Files { .. } | Self::Folder
        )
    }

    fn changes_only(self) -> bool {
        matches!(self, Self::ChangedBlocks | Self::Computer)
    }

    pub(crate) fn lands(self) -> Lands {
        match self {
            Self::Computer => Lands::Elsewhere(
                "This computer sends its backups to the place that was set up on it.",
            ),
            Self::Service => Lands::Elsewhere("The service decides where its copies go."),
            Self::Provider => Lands::Elsewhere(
                "The copy stays in the cloud account. Airgap keeps an encrypted record of it.",
            ),
            _ => Lands::Chosen,
        }
    }

    fn consistency(self, running: Option<bool>) -> Consistency {
        match self {
            Self::Service | Self::Provider | Self::Export => Consistency::Unknown,
            Self::Container => Consistency::Off,
            _ if running == Some(false) => Consistency::Off,
            Self::ChangedBlocks | Self::ProxmoxTogether | Self::WholeDisks | Self::Hyperv => {
                Consistency::Paused
            }
            Self::Files {
                snapshot: Some(true),
            }
            | Self::Proxmox
            | Self::Volume
            | Self::Folder
            | Self::Computer
            | Self::Configuration => Consistency::Moment,
            Self::Files { .. } => Consistency::Running,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::ChangedBlocks => "Copy of the whole VM, then only what changed",
            Self::ProxmoxTogether => "Copy of the whole VM, all disks at the same moment",
            Self::Proxmox => "Copy of the whole machine, made by Proxmox",
            Self::WholeDisks => "Copy of the whole VM, read in full each time",
            Self::Hyperv => "Copy of the whole VM, made by Hyper-V",
            Self::Container => "The container with its settings and volumes",
            Self::Volume => "Copy of the whole volume",
            Self::Folder => "Files from a snapshot of the shared folder",
            Self::Computer => "Files, sent by Airgap's backup program",
            Self::Files { .. } => "Files, read over the server's login",
            Self::Export => "The latest export or database dump",
            Self::Configuration => "The configuration, without its data",
            Self::Service => "The backup service set up for it",
            Self::Provider => "A snapshot kept by the cloud provider",
        }
    }

    fn why(self) -> &'static str {
        match self {
            Self::ChangedBlocks => {
                "You can get back single files or the whole VM, and after the first backup Airgap reads only what changed."
            }
            Self::ProxmoxTogether => {
                "You can get back the whole VM, and all of its disks are copied as they were at the same moment."
            }
            Self::Proxmox | Self::Hyperv | Self::WholeDisks => {
                "You can get back the whole machine. Every backup reads all of its disks again."
            }
            Self::Container => {
                "You can get back the container with its settings and the data in its volumes."
            }
            Self::Volume => {
                "You can get back the whole volume, copied from a snapshot so it all comes from the same moment."
            }
            Self::Folder => {
                "You can get back single files, copied from a snapshot so they all come from the same moment."
            }
            Self::Computer => {
                "You can get back single files, and only new and changed files are sent."
            }
            Self::Files { .. } => {
                "You can get back single files, and it works on a server that is not a VM."
            }
            Self::Export => "It stores the copy the system's own export tool makes.",
            Self::Configuration => {
                "It stores how the application is set up, so you can create it again."
            }
            Self::Service => "An administrator set up a backup service for this system.",
            Self::Provider => "The cloud provider makes the snapshot, so nothing is downloaded.",
        }
    }

    /// What a person would miss if they relied on this method alone.
    fn leaves_out(self) -> &'static [&'static str] {
        const SHARES: &str = "Files it uses from other servers, such as network drives.";
        match self {
            Self::ChangedBlocks
            | Self::ProxmoxTogether
            | Self::Proxmox
            | Self::WholeDisks
            | Self::Hyperv => &[SHARES],
            Self::Container => &[
                "Folders of the server that the container uses directly (bind mounts).",
                "Other containers it works with.",
            ],
            Self::Volume => &["The settings of the machine that uses this volume."],
            Self::Folder => &["Permissions and empty folders."],
            Self::Computer => &[
                "Everything that is not on one of the computer's ZFS file systems, such as /boot, unless the program was set up to collect it.",
            ],
            Self::Files { .. } => &[
                "A database may not open from its files alone. Also make a dump with its own tool.",
                "Removable disks, and container storage on a file system of its own.",
                SHARES,
            ],
            Self::Export => &["Everything the export tool itself leaves out."],
            Self::Configuration => &["The data in its volumes."],
            Self::Service => &["Airgap cannot see what this service leaves out."],
            Self::Provider => &["If the cloud account is lost, this copy is lost with it."],
        }
    }

    /// The exact term, for a person who looks for it under details.
    fn term(self) -> &'static str {
        match self {
            Self::ChangedBlocks => "VMware snapshot with changed block tracking (CBT)",
            Self::ProxmoxTogether => "Coordinated Proxmox storage snapshot",
            Self::Proxmox => "Proxmox vzdump in snapshot mode",
            Self::WholeDisks => "VMware snapshot export over NFC",
            Self::Hyperv => "Export-VM with a production checkpoint",
            Self::Container => "Docker image, configuration and volume archive",
            Self::Volume => "Block volume snapshot",
            Self::Folder => "File system snapshot",
            Self::Computer => "Workstation backup service",
            Self::Files { .. } => "File backup over SSH",
            Self::Export => "Registered export",
            Self::Configuration => "Kubernetes configuration projection",
            Self::Service => "Registered one-shot service",
            Self::Provider => "Provider recovery point",
        }
    }
}

/// Whether a method can run now, and if not, what a person does about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum State {
    Ready,
    /// Airgap can put its program on the system itself, over the access it has.
    Install,
    /// The program is there and starts backups by itself, so nothing is started from here.
    Installed,
    Needs {
        missing: String,
        fix: String,
    },
}

/// One method for one system, before it is ranked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Offer {
    pub source: String,
    pub object: String,
    /// The binding id Inventory uses for it.
    pub method: String,
    pub way: Way,
    pub state: State,
}

/// What is known about one system. A machine that Inventory reaches in two ways is one
/// system with the offers of both.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct System {
    pub source: String,
    pub object: String,
    pub name: String,
    pub running: Option<bool>,
    /// A person said it is often off or away, so a backup started from here would often miss it.
    pub often_off: bool,
    pub bytes: Option<u64>,
    pub offers: Vec<Offer>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Method {
    pub source: String,
    pub object: String,
    pub method: String,
    pub name: &'static str,
    pub term: &'static str,
    pub why: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub footprint: Option<&'static str>,
    pub ready: bool,
    /// The page offers an Install button for it.
    pub install: bool,
    /// The system starts its own backups.
    pub by_itself: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
    pub whole_machine: bool,
    pub files: bool,
    pub changes_only: bool,
    pub consistency: Consistency,
    pub consistency_text: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lands_elsewhere: Option<&'static str>,
    pub not_covered: &'static [&'static str],
}

fn consistency_text(way: Way, consistency: Consistency) -> &'static str {
    match (way, consistency) {
        (Way::Container, _) => "The container has to be stopped while it is backed up.",
        (_, Consistency::Off) => "It is switched off, so nothing changes while it is read.",
        (Way::ChangedBlocks | Way::WholeDisks, Consistency::Paused) => {
            "It keeps running. With VMware Tools installed it is asked to finish its writes first. Without them the copy is like a disk after a power cut, which most systems recover from."
        }
        (Way::ProxmoxTogether, Consistency::Paused) => {
            "It keeps running. With the guest agent installed it is asked to finish its writes first. Without it the copy is like a disk after a power cut, which most systems recover from."
        }
        (_, Consistency::Paused) => {
            "It keeps running and is asked to finish its writes before the copy is made."
        }
        (_, Consistency::Moment) => {
            "It keeps running. The copy comes from a snapshot, so everything in it is from the same moment."
        }
        (_, Consistency::Running) => {
            "Read while running. A file that changes during the backup can be caught halfway."
        }
        (_, Consistency::Unknown) => {
            "Airgap cannot see whether the system is paused for this copy."
        }
    }
}

/// Every method that could work, best first.
///
/// A method that installs nothing on the system comes before every method that does. Only on a
/// computer that is often off is it the other way round, since nothing else reaches it. Then one
/// that works now comes before one that needs setup, because the person is about to
/// press Back up. After that: the copy lands where they chose, it brings back the whole
/// machine, it reads only changes, and how whole the copy is. The rest of the key only
/// makes the order the same every time.
pub(crate) fn rank(system: &System) -> Vec<Method> {
    let mut offers: Vec<_> = system.offers.iter().collect();
    offers.sort_by_key(|o| {
        (
            o.way.installs() != system.often_off,
            !matches!(o.state, State::Ready | State::Installed),
            o.way.lands() != Lands::Chosen,
            !o.way.whole_machine(),
            !o.way.changes_only(),
            o.way.consistency(system.running),
            o.way,
            &o.source,
            &o.object,
            &o.method,
        )
    });
    offers
        .into_iter()
        .map(|o| {
            let consistency = o.way.consistency(system.running);
            let (missing, fix) = match &o.state {
                State::Ready | State::Install | State::Installed => (None, None),
                State::Needs { missing, fix } => (Some(missing.clone()), Some(fix.clone())),
            };
            Method {
                source: o.source.clone(),
                object: o.object.clone(),
                method: o.method.clone(),
                name: o.way.name(),
                term: o.way.term(),
                why: o.way.why(),
                footprint: o.way.footprint(),
                ready: o.state == State::Ready,
                install: o.state == State::Install,
                by_itself: o.state == State::Installed,
                missing,
                fix,
                whole_machine: o.way.whole_machine(),
                files: o.way.files(),
                changes_only: o.way.changes_only(),
                consistency,
                consistency_text: consistency_text(o.way, consistency),
                lands_elsewhere: match o.way.lands() {
                    Lands::Chosen => None,
                    Lands::Elsewhere(text) => Some(text),
                },
                not_covered: o.way.leaves_out(),
            }
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Kind {
    Disk,
    Share,
    Cloud,
}

/// What the server already uses a destination for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Role {
    /// Backups are written here first. A server has one of these.
    Working,
    /// Known to the server, and nothing is written to it for this job yet.
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Destination {
    pub id: String,
    pub name: String,
    pub kind: Kind,
    pub role: Role,
    /// The place in this server that each backup is written to before it is copied here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first: Option<String>,
    /// The place in use, when both are on one machine and would be lost together.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub beside: Option<String>,
    /// Why it cannot be used right now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_bytes: Option<u64>,
}

/// A file system of this server that could hold the working copy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Local {
    pub mount: String,
    pub system: bool,
    pub total: u64,
    pub free: u64,
}

/// The roomiest file system that keeps the reserve after the first backup, the system disk only
/// when no other has the room. A size nobody knows does not rule it out: the engine never
/// writes into the reserve, and many servers have one disk.
pub(crate) fn working_copy(disks: &[Local], bytes: Option<u64>) -> Option<&Local> {
    let needs = bytes.unwrap_or(0).max(DEFAULT_PACK_BYTES);
    disks
        .iter()
        .filter(|d| d.free >= needs.saturating_add(capacity::shared_reserve(d.total)))
        .max_by(|a, b| {
            (!a.system, a.free, std::cmp::Reverse(&a.mount)).cmp(&(
                !b.system,
                b.free,
                std::cmp::Reverse(&b.mount),
            ))
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Keeps {
    pub daily: u64,
    pub weekly: u64,
    pub monthly: u64,
    pub annual: u64,
}

impl Keeps {
    pub(crate) fn text(self) -> String {
        let part = |n: u64, one: &str, many: &str| match n {
            0 => None,
            1 => Some(format!("1 {one}")),
            n => Some(format!("{n} {many}")),
        };
        let mut parts: Vec<_> = [
            part(self.daily, "day", "days"),
            part(self.weekly, "week", "weeks"),
            part(self.monthly, "month", "months"),
            part(self.annual, "year", "years"),
        ]
        .into_iter()
        .flatten()
        .collect();
        let Some(last) = parts.pop() else {
            return "Copies are kept until you remove them.".into();
        };
        let list = if parts.is_empty() {
            last
        } else {
            format!("{} and {last}", parts.join(", "))
        };
        format!(
            "One copy for each of the last {list}. This is the same for every system on this server."
        )
    }
}

/// A time of day at which other jobs keep the server busy, in minutes after midnight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Busy {
    pub start: u16,
    pub minutes: u16,
}

const DAY: u16 = 1440;
/// The night, starting with the hour most systems are idle.
const NIGHT: [u16; 14] = [
    120, 150, 180, 210, 240, 270, 300, 90, 60, 30, 0, 1410, 1380, 1350,
];

/// Every night at the first quiet time: half an hour clear of every other job, or the time
/// that overlaps them least when the night is full.
pub(crate) fn quiet(busy: &[Busy], minutes: u16) -> Schedule {
    let overlap = |start: u16| -> u32 {
        let taken = |minute: u16| {
            busy.iter().any(|b| {
                let since = (minute + DAY - b.start % DAY) % DAY;
                let until = (b.start % DAY + DAY - minute) % DAY;
                since < b.minutes.saturating_add(30).min(DAY) || until < 30 && until > 0
            })
        };
        (0..minutes.clamp(30, DAY))
            .filter(|m| taken((start + m) % DAY))
            .count() as u32
    };
    let start = NIGHT
        .into_iter()
        .min_by_key(|start| overlap(*start))
        .expect("a night has times");
    Schedule {
        days: (1..=7).collect(),
        time: format!("{:02}:{:02}", start / 60, start % 60),
        zone: "local".into(),
        every_hours: 0,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Estimate {
    /// The most the first backup can read.
    pub bytes: u64,
    pub seconds: u64,
}

pub(crate) fn estimate(bytes: Option<u64>) -> Option<Estimate> {
    let bytes = bytes.filter(|b| *b > 0)?;
    Some(Estimate {
        bytes,
        seconds: (bytes / READ_BYTES_PER_SECOND).max(60),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Progress {
    /// Checked, or nothing to do.
    Done,
    /// Airgap does this when the person presses the button.
    Next,
    /// The person has to do something first.
    Needed,
    /// Worth knowing. It does not stop the backup.
    Note,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Step {
    pub text: String,
    pub state: Progress,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
    /// What the page can do about it with a button, so the person does not have to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<&'static str>,
}

pub(crate) fn step(state: Progress, text: impl Into<String>, fix: Option<&str>) -> Step {
    Step {
        text: text.into(),
        state,
        fix: fix.map(Into::into),
        run: None,
    }
}

/// Airgap puts its own program on the system. The person only presses the button.
pub(crate) fn install_step(name: &str) -> Step {
    Step {
        run: Some("install"),
        ..step(
            Progress::Needed,
            format!(
                "Airgap installs its backup program on {name}, because this computer is often off. The program starts backups by itself whenever the computer is on. It reads only ZFS file systems."
            ),
            Some(
                "Press Install. Airgap asks for a login, copies the program over, starts it and waits until it answers.",
            ),
        )
    }
}

/// What the server can do beyond reading and storing.
pub(crate) struct Server<'a> {
    /// Where backups are written first, once there is such a place.
    pub working: Option<&'a Destination>,
    pub disks: &'a [Local],
    /// Whether this version copies a job's backups to a further destination.
    pub copies: bool,
}

/// Where the copies go: one line per place, in the order they are written.
pub(crate) fn storage(
    server: &Server<'_>,
    chosen: &Destination,
    system: &System,
) -> (Vec<String>, Vec<Step>) {
    let mut places = vec![];
    let mut steps = vec![];
    let room = |d: &Destination| {
        let (free, bytes) = (d.free_bytes?, system.bytes?);
        (free < bytes).then(|| {
            step(
                Progress::Note,
                format!(
                    "{} has {} free and {} can hold up to {}. Backups are compressed and leave out empty space, so it can still fit.",
                    d.name,
                    size(free),
                    system.name,
                    size(bytes)
                ),
                Some("If it runs out of space, the backup stops and says so. Older backups stay."),
            )
        })
    };
    let state = |d: &Destination, steps: &mut Vec<Step>| match &d.issue {
        Some(issue) => steps.push(step(
            Progress::Needed,
            format!("{} cannot be used right now.", d.name),
            Some(issue),
        )),
        None => steps.push(step(Progress::Done, format!("{} is ready.", d.name), None)),
    };
    if chosen.role == Role::Working {
        places.extend(chosen.first.clone());
        places.push(chosen.name.clone());
        state(chosen, &mut steps);
        steps.extend(room(chosen));
        return (places, steps);
    }
    match server.working {
        Some(working) => {
            places.extend(working.first.clone());
            places.push(working.name.clone());
            state(working, &mut steps);
            steps.extend(room(working));
        }
        None if chosen.kind == Kind::Cloud && server.copies => {
            match working_copy(server.disks, system.bytes) {
                Some(disk) => {
                    let place = if disk.system {
                        "this server's own disk".to_string()
                    } else {
                        format!("this server, in {}", disk.mount)
                    };
                    places.push(format!("A working copy on {place}"));
                    steps.push(step(
                    Progress::Next,
                    format!(
                        "Airgap also keeps a working copy on {place}, so getting files back is quick."
                    ),
                    None,
                ));
                }
                None => steps.push(step(
                    Progress::Needed,
                    "Airgap needs room for a working copy on this server, and no disk has enough.",
                    Some("Add a disk or a network share under Where first."),
                )),
            }
        }
        None => {}
    }
    places.push(chosen.name.clone());
    if let Some(issue) = &chosen.issue {
        steps.push(step(
            Progress::Needed,
            format!("{} cannot be used right now.", chosen.name),
            Some(issue),
        ));
    } else if server.copies {
        steps.push(step(
            Progress::Next,
            format!("Each backup is copied to {} when it finishes.", chosen.name),
            None,
        ));
    } else if let Some(working) = server.working {
        steps.push(step(
            Progress::Needed,
            format!(
                "This version cannot copy one system's backups to {}.",
                chosen.name
            ),
            Some(&format!(
                "Choose {} for now. Copies go to a disk or share you add on this page, or to Backblaze B2.",
                working.name
            )),
        ));
    } else {
        let (text, fix) = if chosen.kind == Kind::Cloud {
            (
                format!(
                    "This version cannot send backups straight to {}.",
                    chosen.name
                ),
                "Add a disk or a network share under Where, and choose that.",
            )
        } else {
            (
                format!("{} is not set up for backups yet.", chosen.name),
                "Choose Add a destination and pick it again.",
            )
        };
        steps.push(step(Progress::Needed, text, Some(fix)));
    }
    (places, steps)
}

pub(crate) fn size(bytes: u64) -> String {
    const UNITS: [(&str, u64); 3] = [
        ("TB", 1_000_000_000_000),
        ("GB", 1_000_000_000),
        ("MB", 1_000_000),
    ];
    for (unit, n) in UNITS {
        if bytes >= n {
            let value = bytes as f64 / n as f64;
            return if value < 10.0 {
                format!("{value:.1} {unit}")
            } else {
                format!("{value:.0} {unit}")
            };
        }
    }
    "less than 1 MB".into()
}

#[cfg(test)]
mod tests;
