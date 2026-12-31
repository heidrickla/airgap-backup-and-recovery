//! Which old backups may be deleted, what that frees and when. Pure: the engine lists the store
//! and B2, the console names what its jobs cover, and both run this same plan, so what an
//! administrator reviewed is what the root action checks again before it deletes anything.

use crate::native_point::Lineage;
use crate::repository::checksum;
use crate::vmware_identity::VmwareIdentity;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const DAY: i64 = 86_400;
/// A list older than this is not acted on.
const STALE: i64 = DAY;
/// An export or test repository written this recently may still be in progress.
const SETTLE: i64 = 2 * DAY;
pub const MAX_CHOICES: usize = 2_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lock {
    Free,
    Until(i64),
    /// B2 did not say. Never treated as free.
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    pub id: String,
    pub bytes: u64,
    pub uploaded: i64,
    pub hide: bool,
    pub lock: Lock,
    /// Exact provider proof for workstations. The delete deadline rounds up and
    /// also covers governance locks, which cannot prove compliance retention.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compliance_until_ms: Option<u64>,
    /// `None` when the key that made the list may not read holds. The delete itself then needs
    /// a key that can, and an answer of no.
    pub hold: Option<bool>,
}

/// Every version of one object, oldest first: deleting the newest first would bring an older
/// one back as the current object.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct File {
    pub bucket: String,
    pub key: String,
    pub versions: Vec<Version>,
}

pub const HELD: &str =
    "It is on legal hold in B2. Only a person who may lift that hold can release it.";
const NO_LOCK_DATE: &str = "B2 did not say how long it is locked. Give the stored B2 key permission to read file retentions and legal holds, then check again.";

impl File {
    pub fn bytes(&self) -> u64 {
        self.versions.iter().map(|v| v.bytes).sum()
    }

    /// The moment every version may go: 0 when that is now.
    pub fn free_at(&self, now: i64) -> Result<i64, &'static str> {
        let mut at = 0;
        for v in &self.versions {
            if v.hold == Some(true) {
                return Err(HELD);
            }
            match v.lock {
                Lock::Free => {}
                Lock::Until(t) if t <= now => {}
                Lock::Until(t) => at = at.max(t),
                Lock::Unknown => return Err(NO_LOCK_DATE),
            }
        }
        Ok(at)
    }

    fn hold_unknown(&self) -> bool {
        self.versions.iter().any(|v| !v.hide && v.hold.is_none())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    Engine,
    Image,
    Workstation,
    Test,
    /// Packs no remaining backup needs.
    Loose,
}

/// The copy on this server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Local {
    pub bytes: u64,
    pub packs: Vec<u32>,
    pub hold: Option<i64>,
    pub map: String,
    pub mounted: bool,
    /// A job still has to copy it to one of its destinations.
    #[serde(default)]
    pub uncopied: bool,
}

/// One backup a person can choose.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unit {
    /// Opaque: the browser sees this and never a path.
    pub id: String,
    pub kind: Kind,
    pub name: String,
    pub system: String,
    pub label: String,
    pub identity: Option<VmwareIdentity>,
    #[serde(default)]
    pub native: Option<Native>,
    pub time: i64,
    pub uploaded: i64,
    /// Complete, as far as its listing and manifest show.
    pub good: bool,
    /// Nobody could read whether it is complete.
    #[serde(default)]
    pub unread: bool,
    pub problem: Option<String>,
    /// Without these the backup no longer looks usable, so they go first.
    pub lead: Vec<File>,
    pub rest: Vec<File>,
    pub packs: Vec<u32>,
    pub local: Option<Local>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pack {
    pub name: String,
    pub remote: Option<File>,
    pub local: Option<u64>,
}

/// Backups that can share packs with each other and with nothing else.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Repo {
    pub id: String,
    pub bucket: Option<String>,
    /// Why nothing in it may be deleted: something in it could not be read.
    pub blocked: Option<String>,
    pub units: Vec<Unit>,
    pub packs: Vec<Pack>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Managed {
    pub bucket: String,
    pub label: String,
    pub files: u64,
    pub bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    pub at: i64,
    pub repos: Vec<Repo>,
    pub managed: Vec<Managed>,
    /// Every object of each bucket that was listed, by bucket and key. A half-deleted backup is
    /// no longer in `repos`, and its files are still here.
    #[serde(skip)]
    pub listed: BTreeMap<String, BTreeMap<String, File>>,
}

/// A connected system, by what names its backups: a Linux server, a Proxmox VM, a volume. The
/// store calls them after a digest of where the system is and which machine it is, not by a name.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Native {
    pub source: String,
    pub object: String,
    /// What the machine says it is. It stays the same when the system is added again.
    pub machine: Option<String>,
    /// The one a person knows comes first.
    pub names: Vec<String>,
    /// What the store calls its backups.
    pub slots: BTreeSet<String>,
    /// Nothing here can work out what the store calls them.
    #[serde(default)]
    pub unknown: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Same {
    Yes,
    Maybe,
    No,
}

impl Native {
    pub fn of(l: &Lineage, names: Vec<String>) -> Self {
        let slot = l.slot().ok();
        Self {
            source: l.source.clone(),
            object: l.object.clone(),
            machine: Some(l.identity.clone()).filter(|i| !i.trim().is_empty()),
            names,
            unknown: slot.is_none(),
            slots: slot.into_iter().collect(),
        }
    }

    fn placed_as(&self, other: &Self) -> bool {
        !self.source.is_empty() && (&self.source, &self.object) == (&other.source, &other.object)
    }

    fn machine_of(&self, other: &Self) -> bool {
        self.machine.is_some() && self.machine == other.machine
    }

    fn named_as(&self, other: &Self) -> bool {
        let mut names = self.names.iter();
        names.any(|a| other.names.iter().any(|b| a.eq_ignore_ascii_case(b)))
    }

    /// Whether the backups `own` describes are of this system.
    fn wrote(&self, own: &Self) -> Same {
        if !self.slots.is_disjoint(&own.slots) || (self.placed_as(own) && self.machine_of(own)) {
            Same::Yes
        } else if self.unknown && (own.source.is_empty() || self.placed_as(own)) {
            Same::Maybe
        } else {
            Same::No
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    /// The name its job was saved with.
    pub name: String,
    /// The name it has today, when that is another one.
    pub today: Option<String>,
    pub identity: Option<VmwareIdentity>,
    pub job: String,
    /// On a VMware server, or on one that is not known any more.
    pub vmware: bool,
    #[serde(default)]
    pub native: Native,
}

impl Member {
    fn called(&self, name: &str) -> bool {
        let mut names = [Some(&self.name), self.today.as_ref()]
            .into_iter()
            .flatten();
        names.any(|n| n.eq_ignore_ascii_case(name))
    }

    fn shown(&self) -> &str {
        let known = self.native.names.first().filter(|_| !self.vmware);
        known.or(self.today.as_ref()).unwrap_or(&self.name)
    }

    /// Whether a backup is certainly of this system.
    fn owns(&self, key: &SystemKey, u: &Unit) -> bool {
        if !is_vm(u) {
            return self.native.wrote(&native(&[u])) == Same::Yes;
        }
        match &self.identity {
            Some(i) => *key == identity_key(i),
            None => self.called(&u.system),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Known {
    pub name: String,
    pub identity: Option<VmwareIdentity>,
}

/// What the console knows about the systems themselves.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Facts {
    pub members: Vec<Member>,
    pub known: Vec<Known>,
    /// Every system in the inventory, by what names its backups when the engine's own VM backup
    /// does not make them.
    #[serde(default)]
    pub connected: Vec<Native>,
    /// Servers whose list of systems is not current.
    pub stale: Vec<String>,
    /// Why job membership cannot be trusted at all.
    pub problem: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Again {
    pub name: String,
    pub job: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Cover {
    /// No job backs it up.
    Retired {
        exists: bool,
        now_called: Option<String>,
        /// The same machine was added again and is backed up under that entry.
        #[serde(default)]
        again: Option<Again>,
    },
    Covered {
        jobs: Vec<String>,
        now_called: Option<String>,
    },
    /// Nothing here can tell, so its newest backup always stays. `jobs` are the ones whose
    /// systems cannot be worked out.
    Unsure { jobs: Vec<String> },
    /// Not a system: a finished test or leftover data.
    Spare,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Lead,
    Rest,
    Pack,
}

/// One object to delete, by exact version ids.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub stage: Stage,
    /// The backup it belongs to; `None` for data several can share.
    pub of: Option<String>,
    pub file: File,
    /// 0 when it may go now.
    pub at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub id: String,
    pub name: String,
    pub kind: Kind,
    pub system: String,
    pub time: i64,
    pub cover: Cover,
    /// When the copy on this server may go, 0 for now; `None` once there is none.
    pub local: Option<i64>,
    pub at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Later {
    pub at: i64,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stay {
    pub why: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sums {
    pub local: u64,
    pub now: u64,
    /// One entry per lock end, earliest first, so mixed locks are never told by one date.
    pub later: Vec<Later>,
    pub stays: Vec<Stay>,
    /// Bytes whose legal hold the stored key may not read.
    pub hold_unknown: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub digest: String,
    pub choices: Vec<Choice>,
    pub steps: Vec<Step>,
    pub sums: Sums,
    /// What must be typed to confirm.
    pub confirm: String,
}

impl Plan {
    /// Buckets a key that may delete is needed for, now or ever.
    pub fn buckets(&self, now_only: bool) -> BTreeSet<&str> {
        self.steps
            .iter()
            .filter(|s| !now_only || s.at == 0)
            .map(|s| s.file.bucket.as_str())
            .collect()
    }
}

pub(crate) type At = (usize, usize);
/// One machine: what the server that runs it identifies it by, or its name where a backup says
/// no more. A VM's exports and engine points are one system; a workstation of that name another.
pub(crate) type SystemKey = (u8, String);

pub(crate) struct System {
    /// What a person reads and types. No two systems share it.
    pub(crate) name: String,
    pub(crate) cover: Cover,
    /// Why this may be the only backup of a system a job covers, although it looks retired.
    doubt: Option<String>,
}

/// Why a backup stays. `passing` when the reason can end by itself, so a queued removal waits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub why: String,
    pub passing: bool,
}

pub(crate) struct Ctx<'a> {
    pub(crate) e: &'a Evidence,
    f: &'a Facts,
    now: i64,
    pub(crate) systems: BTreeMap<SystemKey, System>,
    keys: Vec<Vec<SystemKey>>,
    /// The newest good backup of every system in each place. A standing rule never reaches these,
    /// and a person only those of a system no job covers.
    pub(crate) last_good: BTreeSet<At>,
    /// Per repository and pack, the units that need it in B2 or here.
    owners: Vec<Vec<BTreeSet<usize>>>,
}

/// Engine points of anything else are told by `Native`, never by their name.
fn is_vm(u: &Unit) -> bool {
    u.kind == Kind::Image
        || u.identity.is_some()
        || ![
            "native-",
            "qemu-",
            "lvm-",
            "rbd-",
            "cephfs-",
            "zfs-",
            "openstack-",
        ]
        .iter()
        .any(|p| u.system.starts_with(p))
}

/// The machines each name stands for, from every backup, server and job that says so.
type Bearers<'a> = BTreeMap<String, BTreeSet<&'a VmwareIdentity>>;

fn bearers<'a>(e: &'a Evidence, f: &'a Facts) -> Bearers<'a> {
    let units = e.repos.iter().flat_map(|r| &r.units);
    let units = units.map(|u| (&u.system, &u.identity));
    let known = f.known.iter().map(|k| (&k.name, &k.identity));
    let members = f.members.iter().flat_map(|m| {
        let names = [Some(&m.name), m.today.as_ref()].into_iter().flatten();
        names.map(|n| (n, &m.identity))
    });
    let mut out = Bearers::new();
    for (name, identity) in units.chain(known).chain(members) {
        if let Some(i) = identity {
            out.entry(name.to_lowercase()).or_default().insert(i);
        }
    }
    out
}

fn identity_key(i: &VmwareIdentity) -> SystemKey {
    (0, format!("{}/{}/{}", i.instance, i.object, i.identity))
}

/// A copy that has only a name belongs to the one machine known by it. A name several machines
/// had stays on its own, since nothing can tell whose copy it is.
fn key_of(u: &Unit, bearers: &Bearers<'_>) -> SystemKey {
    let name = u.system.to_lowercase();
    match u.kind {
        Kind::Workstation => (1, name),
        Kind::Test => (2, name),
        Kind::Loose => (3, name),
        Kind::Engine | Kind::Image => match (&u.identity, bearers.get(&name)) {
            (Some(i), _) => identity_key(i),
            (None, Some(who)) if who.len() == 1 && is_vm(u) => {
                identity_key(who.iter().next().unwrap())
            }
            _ => (0, name),
        },
    }
}

/// `units` are the backups of one system, the newest first.
fn cover(units: &[&Unit], bearers: &Bearers<'_>, f: &Facts) -> Cover {
    let newest = units[0];
    match newest.kind {
        Kind::Workstation => return Cover::Unsure { jobs: vec![] },
        Kind::Test | Kind::Loose => return Cover::Spare,
        Kind::Engine | Kind::Image => {}
    }
    if !is_vm(newest) {
        return cover_native(&native(units), f);
    }
    let own = units.iter().find_map(|u| u.identity.as_ref());
    // Whoever may have made a copy without an identity keeps it covered.
    let mut who: BTreeSet<&VmwareIdentity> = own.into_iter().collect();
    for u in units.iter().filter(|_| own.is_none()) {
        who.extend(bearers.get(&u.system.to_lowercase()).into_iter().flatten());
    }
    let is = |identity: &Option<VmwareIdentity>, named: bool| match identity {
        Some(i) => who.contains(i),
        None => named,
    };
    let jobs: BTreeSet<_> = f
        .members
        .iter()
        .filter(|m| is(&m.identity, units.iter().any(|u| m.called(&u.system))))
        .map(|m| m.job.clone())
        .collect();
    let same = |name: &str| units.iter().any(|u| name.eq_ignore_ascii_case(&u.system));
    let now_called = who.first().filter(|_| who.len() == 1).and_then(|i| {
        let known = f.known.iter().filter(|k| k.identity.as_ref() == Some(i));
        let members = f.members.iter().filter(|m| m.identity.as_ref() == Some(i));
        let mut names = known
            .map(|k| &k.name)
            .chain(members.map(|m| m.today.as_ref().unwrap_or(&m.name)));
        names
            .next()
            .filter(|n| !n.eq_ignore_ascii_case(&newest.system))
            .cloned()
    });
    if jobs.is_empty() {
        Cover::Retired {
            exists: f.known.iter().any(|k| is(&k.identity, same(&k.name))),
            now_called,
            again: None,
        }
    } else {
        Cover::Covered {
            jobs: jobs.into_iter().collect(),
            now_called,
        }
    }
}

/// Whose backups these are, as far as they say so themselves.
fn native(units: &[&Unit]) -> Native {
    let mut own = units
        .iter()
        .find_map(|u| u.native.clone())
        .unwrap_or_default();
    own.slots.extend(units.iter().map(|u| u.system.clone()));
    own
}

fn cover_native(own: &Native, f: &Facts) -> Cover {
    let jobs = |same: Same| -> Vec<String> {
        // A VM may be called like one of these slots.
        let is = |m: &&Member| match own.slots.iter().any(|s| m.called(s)) {
            true => same == Same::Yes,
            false => m.native.wrote(own) == same,
        };
        let jobs: BTreeSet<_> = f.members.iter().filter(is).map(|m| &m.job).collect();
        jobs.into_iter().cloned().collect()
    };
    let today = f.connected.iter().find(|c| c.wrote(own) == Same::Yes);
    let now_called = today
        .filter(|c| !own.names.is_empty() && !c.named_as(own))
        .and_then(|c| c.names.first().cloned());
    let covered = jobs(Same::Yes);
    if !covered.is_empty() {
        return Cover::Covered {
            jobs: covered,
            now_called,
        };
    }
    let unclear = jobs(Same::Maybe);
    if !unclear.is_empty() {
        return Cover::Unsure { jobs: unclear };
    }
    let again = f.members.iter().find(|m| m.native.machine_of(own));
    Cover::Retired {
        exists: today.is_some() || f.connected.iter().any(|c| c.machine_of(own)),
        now_called,
        again: again.map(|m| Again {
            name: m.shown().into(),
            job: m.job.clone(),
        }),
    }
}

/// `doubt` for a connected system: added again it has other slots, and until the new entry has
/// a newer backup these are the only ones of that machine.
fn doubt_native(own: &Native, last: i64, all: &[(&SystemKey, &Unit)], f: &Facts) -> Option<String> {
    let listed = f.connected.iter().any(|c| c.wrote(own) == Same::Yes);
    let m = f.members.iter().find(|m| {
        let machine = m.native.machine_of(own);
        let maybe = machine || (!listed && (m.native.placed_as(own) || m.native.named_as(own)));
        maybe
            && !all.iter().any(|(key, u)| {
                // Two entries of one machine may have been backed up side by side.
                m.owns(key, u)
                    && (if machine {
                        u.time > last && u.good
                    } else {
                        u.time <= last || u.good
                    })
            })
    })?;
    Some(older_copy(m))
}

fn older_copy(m: &Member) -> String {
    format!(
        "It may be an older copy of {}, which {} backs up and which has no newer backup yet.",
        m.shown(),
        m.job
    )
}

/// A job's system these backups may be of under an earlier name, or from before it was added to
/// its server again, while that system has no backup of its own to take their place.
fn doubt(units: &[&Unit], all: &[(&SystemKey, &Unit)], f: &Facts) -> Option<String> {
    let last = units[0].time;
    if !is_vm(units[0]) {
        return doubt_native(&native(units), last, all, f);
    }
    let own = units.iter().find_map(|u| u.identity.as_ref());
    if own.is_some() && f.known.iter().any(|k| k.identity.as_ref() == own) {
        return None;
    }
    let m = f.members.iter().filter(|m| m.vmware).find(|m| {
        let maybe = match (own, &m.identity) {
            (Some(a), Some(b)) => {
                (&a.instance, &a.identity) == (&b.instance, &b.identity)
                    || units.iter().any(|u| m.called(&u.system))
            }
            (Some(_), None) => false,
            (None, _) => true,
        };
        // Backups of both from the same time are of two systems.
        maybe
            && !all
                .iter()
                .any(|(key, u)| m.owns(key, u) && (u.time <= last || u.good))
    })?;
    Some(older_copy(m))
}

/// Tells systems with the same name apart by something a person can look up or at least compare.
fn set_apart(systems: &mut BTreeMap<SystemKey, System>) {
    let end = |s: &str| {
        s.chars()
            .rev()
            .take(6)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<String>()
    };
    for full in [false, true] {
        let mut seen = BTreeMap::<String, usize>::new();
        for s in systems.values() {
            *seen.entry(s.name.to_lowercase()).or_default() += 1;
        }
        for (key, s) in systems.iter_mut() {
            if seen[&s.name.to_lowercase()] == 1 {
                continue;
            }
            let mark = match key {
                (0, id) if (id.contains('/') || id.starts_with("native-")) && !full => {
                    format!("ID {}", end(id))
                }
                (0, _) if !full => "no ID".into(),
                _ => system_id(key)[..6].into(),
            };
            s.name = format!("{} ({mark})", s.name);
        }
    }
}

impl<'a> Ctx<'a> {
    pub(crate) fn new(e: &'a Evidence, f: &'a Facts, now: i64) -> Self {
        let bearers = bearers(e, f);
        let mut members = BTreeMap::<SystemKey, Vec<At>>::new();
        let mut keys = Vec::new();
        let mut owners = Vec::new();
        for (r, repo) in e.repos.iter().enumerate() {
            let mut packs = vec![BTreeSet::new(); repo.packs.len()];
            let mut own = Vec::new();
            for (i, u) in repo.units.iter().enumerate() {
                let key = key_of(u, &bearers);
                members.entry(key.clone()).or_default().push((r, i));
                own.push(key);
                let here = u.local.iter().flat_map(|l| &l.packs);
                for p in u.packs.iter().chain(here) {
                    if let Some(set) = packs.get_mut(*p as usize) {
                        set.insert(i);
                    }
                }
            }
            keys.push(own);
            owners.push(packs);
        }
        let unit = |at: &At| &e.repos[at.0].units[at.1];
        let all: Vec<_> = members
            .iter()
            .flat_map(|(key, ats)| ats.iter().map(move |at| (key, unit(at))))
            .collect();
        let mut systems = BTreeMap::new();
        for (key, ats) in &members {
            let mut units: Vec<&Unit> = ats.iter().map(unit).collect();
            units.sort_by_key(|u| std::cmp::Reverse(u.time));
            let cover = cover(&units, &bearers, f);
            let retired = matches!(cover, Cover::Retired { .. });
            let system = System {
                name: units[0].label.clone(),
                doubt: retired.then(|| doubt(&units, &all, f)).flatten(),
                cover,
            };
            systems.insert(key.clone(), system);
        }
        set_apart(&mut systems);
        let mut last_good = BTreeSet::new();
        for (key, ats) in &members {
            if systems[key].cover == Cover::Spare {
                continue;
            }
            let mut keep = |r: usize, here: &dyn Fn(&Unit) -> bool| {
                let latest = |good: bool| {
                    ats.iter()
                        .filter(|at| at.0 == r && here(unit(at)) && (unit(at).good || !good))
                        .max_by_key(|at| unit(at).time)
                };
                let good = latest(true);
                last_good.extend(good.or_else(|| latest(false)).copied());
                // A newer one nobody could read may be the newest good one.
                let since = good.map_or(i64::MIN, |at| unit(at).time);
                let newer = |at: &&At| unit(at).unread && unit(at).time > since;
                last_good.extend(
                    ats.iter()
                        .filter(|at| at.0 == r && here(unit(at)))
                        .filter(newer),
                );
            };
            // The newest point here may not have reached B2 yet, so each place keeps its own.
            for r in ats.iter().map(|at| at.0).collect::<BTreeSet<_>>() {
                keep(r, &|u| u.local.is_some());
                keep(r, &|u| !u.lead.is_empty());
            }
        }
        Self {
            e,
            f,
            now,
            systems,
            keys,
            last_good,
            owners,
        }
    }

    pub(crate) fn unit(&self, at: At) -> &'a Unit {
        &self.e.repos[at.0].units[at.1]
    }

    pub(crate) fn key(&self, at: At) -> &SystemKey {
        &self.keys[at.0][at.1]
    }

    pub(crate) fn system(&self, at: At) -> &System {
        &self.systems[self.key(at)]
    }

    pub(crate) fn cover(&self, at: At) -> &Cover {
        &self.system(at).cover
    }

    pub(crate) fn stale(&self) -> Option<String> {
        (self.now - self.e.at > STALE || self.e.at > self.now + 300).then(|| {
            "This list of backups is more than a day old. Choose Check again first.".into()
        })
    }

    /// Why this backup may not be deleted, in words that say what to do about it.
    pub(crate) fn blocked(&self, at: At) -> Option<Block> {
        let u = self.unit(at);
        let wait = |why: String| Some(Block { why, passing: true });
        let stay = |why: String| {
            Some(Block {
                why,
                passing: false,
            })
        };
        if let Some(why) = self.stale() {
            return wait(why);
        }
        if let Some(why) = &self.e.repos[at.0].blocked {
            return wait(why.clone());
        }
        if matches!(u.kind, Kind::Engine | Kind::Image) {
            if let Some(why) = &self.f.problem {
                return wait(format!(
                    "Airgap cannot tell which systems your jobs back up: {why}"
                ));
            }
            if is_vm(u)
                && matches!(self.cover(at), Cover::Retired { .. })
                && !self.f.stale.is_empty()
            {
                return wait(format!(
                    "The list of systems on {} is out of date, so this one may only have been renamed. Open Inventory and refresh it.",
                    self.f.stale.join(", ")
                ));
            }
        }
        if self.last_good.contains(&at) {
            match self.cover(at) {
                Cover::Retired { .. } => {
                    if let Some(why) = &self.system(at).doubt {
                        return wait(why.clone());
                    }
                }
                _ if u.unread => {
                    return stay(
                        "Airgap could not read whether this backup is complete. It may be the newest good one, so it stays.".into(),
                    );
                }
                Cover::Covered { jobs, .. } => {
                    return stay(format!(
                        "This is the newest backup of a system {} still backs up.",
                        jobs.join(", ")
                    ));
                }
                Cover::Unsure { jobs } if !jobs.is_empty() => {
                    return stay(format!(
                        "Airgap cannot tell whether {} still backs this up, so its newest backup stays. Open that job and check its systems.",
                        jobs.join(", ")
                    ));
                }
                _ => {
                    return stay(
                        "This is the newest backup of this system, so it always stays.".into(),
                    );
                }
            }
        }
        if u.local.as_ref().is_some_and(|l| l.mounted) {
            return wait("It is open for browsing or recovery right now. Close it first.".into());
        }
        if u.local.as_ref().is_some_and(|l| l.uncopied) {
            return wait(
                "Its copy to another destination is not made yet. Try again after that.".into(),
            );
        }
        if matches!(u.kind, Kind::Image | Kind::Test) && self.now - u.uploaded < SETTLE {
            return wait(
                "It was written in the last two days and may not be finished. Try again later."
                    .into(),
            );
        }
        u.lead
            .iter()
            .chain(&u.rest)
            .find_map(|f| f.free_at(self.now).err())
            .and_then(|why| stay(why.into()))
    }

    /// The day the backup itself may go: its own locks and any hold a person put on it here.
    pub(crate) fn free_at(&self, u: &Unit) -> i64 {
        let hold = u
            .local
            .as_ref()
            .and_then(|l| l.hold)
            .filter(|t| *t > self.now);
        u.lead
            .iter()
            .filter_map(|f| f.free_at(self.now).ok())
            .chain(hold)
            .max()
            .unwrap_or(0)
    }

    pub(crate) fn build(&self, chosen: &BTreeSet<At>) -> (Vec<Step>, Sums) {
        let mut steps = Vec::new();
        let mut sums = Sums::default();
        let mut later = BTreeMap::<i64, u64>::new();
        let mut stays = BTreeMap::<&str, u64>::new();
        let mut local = |at: i64, bytes: u64, sums: &mut Sums| {
            if at == 0 {
                sums.local += bytes;
            } else {
                *later.entry(at).or_default() += bytes;
            }
        };
        for at in chosen {
            let u = self.unit(*at);
            let first = self.free_at(u);
            if let Some(l) = &u.local {
                local(
                    l.hold.filter(|t| *t > self.now).unwrap_or(0),
                    l.bytes,
                    &mut sums,
                );
            }
            for (stage, files) in [(Stage::Lead, &u.lead), (Stage::Rest, &u.rest)] {
                for file in files {
                    if let Ok(own) = file.free_at(self.now) {
                        steps.push(Step {
                            stage,
                            of: Some(u.id.clone()),
                            file: file.clone(),
                            at: first.max(own),
                        });
                    }
                }
            }
        }
        for (r, packs) in self.owners.iter().enumerate() {
            let mine: BTreeSet<usize> = chosen.iter().filter(|c| c.0 == r).map(|c| c.1).collect();
            if mine.is_empty() {
                continue;
            }
            for (p, owners) in packs.iter().enumerate() {
                if owners.is_disjoint(&mine) {
                    continue;
                }
                let pack = &self.e.repos[r].packs[p];
                let size = pack.remote.as_ref().map_or(0, File::bytes) + pack.local.unwrap_or(0);
                if !owners.is_subset(&mine) {
                    *stays
                        .entry("Shared with backups you are keeping")
                        .or_default() += size;
                    continue;
                }
                let units = || owners.iter().map(|i| self.unit((r, *i)));
                let held = units()
                    .filter_map(|u| u.local.as_ref()?.hold)
                    .filter(|t| *t > self.now)
                    .max()
                    .unwrap_or(0);
                local(held, pack.local.unwrap_or(0), &mut sums);
                let Some(file) = &pack.remote else { continue };
                match file.free_at(self.now) {
                    Ok(own) => steps.push(Step {
                        stage: Stage::Pack,
                        of: None,
                        file: file.clone(),
                        at: units().map(|u| self.free_at(u)).max().unwrap_or(0).max(own),
                    }),
                    Err(why) => *stays.entry(why).or_default() += file.bytes(),
                }
            }
        }
        for s in &steps {
            if s.file.hold_unknown() {
                sums.hold_unknown += s.file.bytes();
            }
            if s.at == 0 {
                sums.now += s.file.bytes();
            } else {
                *later.entry(s.at).or_default() += s.file.bytes();
            }
        }
        steps.sort_by(|a, b| {
            (a.stage, &a.file.bucket, &a.file.key).cmp(&(b.stage, &b.file.bucket, &b.file.key))
        });
        sums.later = later
            .into_iter()
            .map(|(at, bytes)| Later { at, bytes })
            .collect();
        sums.stays = stays
            .into_iter()
            .map(|(why, bytes)| Stay {
                why: why.into(),
                bytes,
            })
            .collect();
        (steps, sums)
    }

    pub(crate) fn all(&self) -> impl Iterator<Item = At> + '_ {
        self.e
            .repos
            .iter()
            .enumerate()
            .flat_map(|(r, repo)| (0..repo.units.len()).map(move |u| (r, u)))
    }

    /// The points a named group offers. Everything in it passed `blocked`.
    pub(crate) fn group(&self, id: &str) -> BTreeSet<At> {
        let wanted = |at: At| {
            let u = self.unit(at);
            let repo = &self.e.repos[at.0];
            match id {
                "old-points" => {
                    u.kind == Kind::Engine
                        && u.local.is_none()
                        && !matches!(self.cover(at), Cover::Retired { .. })
                        && repo.units.iter().any(|x| x.local.is_some())
                }
                "replaced-runs" => {
                    let mut newest = self.last_good.iter().filter(|n| n.0 == at.0);
                    u.kind == Kind::Workstation
                        && !u.packs.is_empty()
                        && !newest.any(|n| self.unit(*n).packs.iter().any(|p| u.packs.contains(p)))
                }
                "finished-tests" => u.kind == Kind::Test,
                "loose-data" => u.kind == Kind::Loose,
                _ => false,
            }
        };
        self.all()
            .filter(|at| wanted(*at) && self.blocked(*at).is_none())
            .collect()
    }

    /// The name of the system or group a rule may be made for.
    pub(crate) fn rule_name(&self, scope: &str) -> Result<String, String> {
        if let Some((_, title, _)) = GROUPS.iter().find(|g| g.0 == scope) {
            return Ok((*title).into());
        }
        let (_, system) = self
            .systems
            .iter()
            .find(|(key, _)| system_id(key) == scope)
            .ok_or("That system is no longer in the list. Look at it again.")?;
        match &system.cover {
            Cover::Retired { .. } => Ok(system.name.clone()),
            Cover::Covered { jobs, .. } => Err(format!(
                "{} is backed up by {}, so its backups follow that schedule and no rule can remove them.",
                system.name,
                jobs.join(", ")
            )),
            _ => Err(format!(
                "Airgap cannot tell whether {} is still in use, so no rule can remove its backups.",
                system.name
            )),
        }
    }
}

pub(crate) const GROUPS: [(&str, &str, &str); 4] = [
    (
        "old-points",
        "Old copies in B2 that this server no longer keeps",
        "This server has already let these older backups go, but their copies in B2 were never removed. The systems are still backed up and their newest backups stay.",
    ),
    (
        "replaced-runs",
        "Workstation backups replaced by a newer full one",
        "The newest backup of each workstation uses none of their data.",
    ),
    (
        "finished-tests",
        "Finished test repositories",
        "Speed tests of this product made these. They hold no backup of your systems.",
    ),
    (
        "loose-data",
        "Data no backup uses any more",
        "Every backup that needed this data is already gone.",
    ),
];

pub(crate) fn system_id(key: &SystemKey) -> String {
    checksum(format!("{}/{}", key.0, key.1).as_bytes())[..24].into()
}

/// A person's standing permission to delete old B2 copies of one system or group.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    /// A system's or a group's id.
    pub scope: String,
    pub name: String,
    pub days: u32,
    pub by: String,
    pub at: i64,
}

pub const RULE_DAYS: std::ops::RangeInclusive<u32> = 7..=3650;

/// The exact deletions a choice leads to, or why it cannot be made. The digest covers what the
/// person could see and every version id, lock and hold behind it.
pub fn plan(e: &Evidence, f: &Facts, now: i64, ids: &BTreeSet<String>) -> Result<Plan, String> {
    if ids.is_empty() || ids.len() > MAX_CHOICES {
        return Err(format!("Choose between 1 and {MAX_CHOICES} backups."));
    }
    let ctx = Ctx::new(e, f, now);
    let chosen: BTreeSet<At> = ctx
        .all()
        .filter(|at| ids.contains(&ctx.unit(*at).id))
        .collect();
    if chosen.len() != ids.len() {
        return Err(
            "Some of the backups you chose are no longer there. Look at the list again.".into(),
        );
    }
    let mut seen = Vec::new();
    let mut choices = Vec::new();
    for at in &chosen {
        let u = ctx.unit(*at);
        let system = ctx.system(*at);
        if let Some(b) = ctx.blocked(*at) {
            return Err(format!(
                "The backup of {} you chose cannot be deleted. {}",
                system.name, b.why
            ));
        }
        let cover = system.cover.clone();
        seen.push(serde_json::json!([
            u.id,
            u.kind,
            u.system,
            system.name,
            u.identity,
            u.time,
            u.lead,
            u.rest,
            cover,
            u.local.as_ref().map(|l| (&l.map, l.hold)),
        ]));
        choices.push(Choice {
            id: u.id.clone(),
            name: u.name.clone(),
            kind: u.kind,
            system: system.name.clone(),
            time: u.time,
            cover,
            local: u
                .local
                .as_ref()
                .map(|l| l.hold.filter(|t| *t > now).unwrap_or(0)),
            at: ctx.free_at(u),
        });
    }
    let (steps, sums) = ctx.build(&chosen);
    let files: Vec<_> = steps.iter().map(|s| (s.stage, &s.file)).collect();
    let digest = checksum(serde_json::json!([seen, files]).to_string().as_bytes());
    let names: BTreeSet<&str> = choices.iter().map(|c| c.system.as_str()).collect();
    let confirm = match names.first() {
        Some(name) if names.len() == 1 => (*name).to_owned(),
        _ => "DELETE".into(),
    };
    Ok(Plan {
        digest,
        choices,
        steps,
        sums,
        confirm,
    })
}

/// Something approved and not finished: kept until its last locked version is gone or it is
/// cancelled.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub by: String,
    pub at: i64,
    /// The rule that made it, by name. `None` for a person's own choice.
    pub rule: Option<String>,
    /// What that rule is for, so turning it off also ends what it queued.
    #[serde(default)]
    pub scope: Option<String>,
    pub choices: Vec<Choice>,
    /// The systems it was approved for, for when none of its choices is left.
    #[serde(default)]
    pub about: BTreeSet<String>,
    /// What is left, each file with the end of its own lock.
    pub steps: Vec<Step>,
    pub done: Done,
    /// What the last run could not do, for the page.
    pub note: Option<String>,
    pub checked: Option<i64>,
    #[serde(default)]
    pub told: Told,
}

/// How much of `done` already stands in a receipt, so an interrupted run is still reported.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Told {
    pub removed: usize,
    pub local: usize,
    pub local_freed: u64,
    pub kept: Vec<Stay>,
    /// Backups, by id, a receipt already names.
    #[serde(default)]
    pub backups: BTreeSet<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Done {
    pub removed: Vec<Gone>,
    pub local: Vec<String>,
    pub local_freed: u64,
    /// Files that were approved and stay after all, with the reason.
    pub kept: Vec<Stay>,
}

impl Done {
    pub fn freed(&self) -> u64 {
        self.local_freed + self.removed.iter().map(|g| g.bytes).sum::<u64>()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gone {
    pub bucket: String,
    pub key: String,
    pub version: String,
    pub bytes: u64,
}

impl Record {
    /// What was done has no receipt yet.
    pub fn untold(&self) -> bool {
        (self.told.removed, self.told.local) != (self.done.removed.len(), self.done.local.len())
            || self.told.kept != self.done.kept
    }
    /// When there is something to do again; `None` once all is done and in a receipt.
    pub fn next(&self) -> Option<i64> {
        if self.untold() {
            return Some(0);
        }
        let here = self.choices.iter().filter_map(|c| c.local);
        self.steps.iter().map(|s| s.at).chain(here).min()
    }
    pub fn later(&self) -> Vec<Later> {
        let mut out = BTreeMap::<i64, u64>::new();
        for s in &self.steps {
            *out.entry(s.at).or_default() += s.file.bytes();
        }
        out.into_iter()
            .map(|(at, bytes)| Later { at, bytes })
            .collect()
    }
    pub fn systems(&self) -> BTreeSet<&str> {
        if self.choices.is_empty() {
            return self.about.iter().map(String::as_str).collect();
        }
        self.choices.iter().map(|c| c.system.as_str()).collect()
    }
}

/// `queue.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Queue {
    pub records: Vec<Record>,
    pub rules: Vec<Rule>,
    pub rules_checked: Option<i64>,
    pub rules_note: Option<String>,
    /// Buckets a delete key is kept for on this server.
    pub kept_keys: BTreeSet<String>,
    /// Those of them Airgap made, with the moment Backblaze ends each.
    pub made_keys: BTreeMap<String, i64>,
}

impl Queue {
    pub fn due(&self, now: i64) -> bool {
        self.records
            .iter()
            .any(|r| r.next().is_some_and(|t| t <= now))
            || (!self.rules.is_empty() && self.rules_checked.is_none_or(|t| now - t >= DAY))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Backup {
    pub system: String,
    pub time: i64,
}

/// One line of `receipts.jsonl`: what one run did, and what a new listing showed afterwards.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub id: String,
    pub by: String,
    pub rule: Option<String>,
    pub at: i64,
    pub systems: Vec<String>,
    /// The backups that are gone since the receipt before this one.
    #[serde(default)]
    pub backups: Vec<Backup>,
    pub done: Done,
    pub freed: u64,
    pub left: Vec<Later>,
    /// A listing made after the last deletion no longer has any of the removed versions.
    pub proven: bool,
    pub note: Option<String>,
    pub cancelled: bool,
}

/// What an administrator can ask for. The console sends it on as it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Task {
    /// Look again at what there is.
    Scan {},
    Remove {
        points: Vec<String>,
        digest: String,
        confirm: String,
        #[serde(default)]
        keep_key: bool,
    },
    /// Remove what is due now.
    Due {},
    Cancel {
        id: String,
    },
    Rule {
        scope: String,
        days: u32,
    },
    Unrule {
        scope: String,
    },
    ForgetKey {
        bucket: String,
    },
}

impl Task {
    pub fn check(&self) -> Result<(), String> {
        let id = |s: &str| {
            !s.is_empty()
                && s.len() <= 96
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        };
        let ok = match self {
            Self::Scan {} | Self::Due {} => true,
            Self::Remove {
                points,
                digest,
                confirm,
                ..
            } => {
                (1..=MAX_CHOICES).contains(&points.len())
                    && points.iter().all(|p| id(p))
                    && digest.len() == 64
                    && id(digest)
                    && confirm.len() <= 256
            }
            Self::Cancel { id: x } | Self::Unrule { scope: x } | Self::ForgetKey { bucket: x } => {
                id(x)
            }
            Self::Rule { scope, days } => {
                if !RULE_DAYS.contains(days) {
                    return Err(format!(
                        "Choose between {} and {} days.",
                        RULE_DAYS.start(),
                        RULE_DAYS.end()
                    ));
                }
                id(scope)
            }
        };
        ok.then_some(())
            .ok_or_else(|| "That cleanup request is not valid. Open the page again.".into())
    }
}

#[cfg(test)]
#[path = "cleanup_tests.rs"]
pub(crate) mod tests;
