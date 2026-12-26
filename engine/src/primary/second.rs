//! Copies recovery points to a second disk or share that a person connected in the Console.
//! The copy is a repository of its own with the working store's identity and key, so it can
//! become the working store when that one is lost.

use super::{
    OWNER, OWNER_DATA, instance, io_error, is_hex, metadata_dir, open_new, owned, public_directory,
    sync_dir,
};
use crate::{
    cloud_b2::valid_set,
    destinations::refused,
    enrolled::{Enrolled, Mount},
    hash::Id,
    operation_lock::OperationLock,
    reconnect,
    repository::{self, Pinned, Target},
    store::{
        IngestStats, Repo, Writer,
        crypto::load_key,
        retention::{POLICY, Policy},
        retention_guard::{Pins, Points, RetentionReport, obsolete_points},
        snapshot::Snapshot,
    },
    util::{self, Res, log},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    io::{ErrorKind, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
    time::{Duration, Instant},
};

/// A copy holds off cleanup, and a backup waits for its cleanup. A long copy stops after this
/// time and goes on in the next call with what it already wrote.
const TURN: Duration = Duration::from_secs(3600);
/// How much one write takes from the working store.
const BATCH: usize = if cfg!(test) { 64 << 10 } else { 64 << 20 };

/// Nobody else copies to this place, takes it over or removes it as long as this is held.
pub(super) fn hold(id: &str) -> Res<OperationLock> {
    util::lock_at(
        &crate::enrolled::hold_path(id),
        false,
        "the lock of this destination",
    )
}

/// Call it with the place held.
pub(super) fn place(id: &str) -> Res<(Mount, Target)> {
    let mut enrolled = Enrolled::load()?;
    enrolled.in_use(id)?;
    let saved = enrolled
        .mounts
        .remove(id)
        .ok_or("This disk or share is no longer connected in the Console.")?;
    reconnect::place(id, &saved)?;
    let target = repository::find_at(&saved.path, repository::Purpose::ExistingPrimary)?;
    Ok((saved, target))
}

pub(super) fn key() -> Res<[u8; 32]> {
    load_key(Path::new(crate::paths::STORE_KEY))
}

/// All connected disks and shares that can be read now, by name, without the one called `own`.
fn others(
    enrolled: Enrolled,
    own: Option<&str>,
    open: impl Fn(&Path) -> Res<Pinned>,
) -> Vec<(String, Pinned)> {
    (enrolled.mounts.into_iter())
        .filter(|(id, _)| own != Some(id.as_str()))
        .filter_map(|(_, saved)| Some((saved.name, open(&saved.path).ok()?)))
        .collect()
}

fn inspect(path: &Path) -> Res<Pinned> {
    repository::find_at(path, repository::Purpose::ExistingPrimary)?.pin_for_inspection()
}

/// Refuses a disk or share that was just connected at `path` if it is storage in use already.
pub(super) fn check_new(name: &str, path: &str) -> Res<Value> {
    let mount = repository::find_at(Path::new(path), repository::Purpose::Primary)?.pin_mount()?;
    // The working store may be the lost one, and this place the one to go on with.
    let working: Vec<_> = repository::pin_all()
        .unwrap_or_default()
        .iter()
        .filter_map(|root| instance::ensure(&root.io_path()).ok())
        .collect();
    // Before the comparison: another name for this storage then shows the id too.
    instance::enroll(&mount)?;
    instance::distinct(
        name,
        &mount,
        &working,
        &others(Enrolled::load()?, None, inspect),
    )?;
    Ok(json!({"ok":true}))
}

/// The folder a first copy of the store with this identity goes to.
fn own_name(digest: &str) -> String {
    let name = blake3::hash(format!("airgap second copy\0{digest}").as_bytes());
    name.to_hex()[..32].into()
}

/// The copy of the store with identity `digest` in `base`: the one made here, or an earlier
/// working store that `usable` accepts.
pub(super) fn existing(
    base: &Pinned,
    digest: Option<&str>,
    key: &[u8; 32],
    current: Option<&Path>,
    usable: fn(&Repo) -> bool,
) -> Res<Option<Pinned>> {
    let mut whole = Vec::new();
    for entry in fs::read_dir(base.io_path()).map_err(io_error)? {
        let name = entry.map_err(io_error)?.file_name();
        let Some(name) = name.to_str().filter(|name| is_hex(name, 32)) else {
            continue;
        };
        let dir = base.directory(name)?;
        if current == Some(dir.path.as_path()) || owned(&dir.io_path()).is_err() {
            continue;
        }
        let Ok(found) = repository::config_digest(&dir.io_path()) else {
            continue;
        };
        if digest.is_some_and(|digest| digest != found) {
            continue;
        }
        if name == own_name(&found) {
            // Without a known identity only a copy this server's key opens is ours.
            if digest.is_some() || Repo::open_manifests(&dir.io_path(), key).is_ok() {
                return Ok(Some(dir));
            }
        } else if Repo::open(&dir.io_path(), key).is_ok_and(|repo| usable(&repo)) {
            whole.push(dir);
        }
    }
    if whole.len() > 1 {
        return Err("This storage holds more than one earlier store of this server.".into());
    }
    Ok(whole.pop())
}

pub(super) fn undamaged(repo: &Repo) -> bool {
    let damage = repo.damage();
    damage.damaged.is_empty() && damage.unreadable.is_empty()
}

/// Makes an empty copy under another name and renames it once it is complete and on the disk, so
/// that a power cut leaves either no copy or a whole one. `parent` is on the same storage.
fn make_copy(parent: &Pinned, base: &Pinned, source: &Repo, name: &str) -> Res<Pinned> {
    // The name comes from the identity of this server's store, so what is there is ours.
    let staging = format!(".airgap-copy-{name}");
    let staged = parent.io_path().join(&staging);
    match fs::remove_dir_all(&staged) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(io_error(e)),
        _ => (),
    }
    let work = public_directory(parent, &staging)?;
    let root = work.io_path();
    for child in ["packs", "snapshots", "tmp"] {
        public_directory(&work, child)?;
    }
    source.give_identity(&root)?;
    let mut marker = open_new(&root.join(OWNER))?;
    marker
        .set_permissions(fs::Permissions::from_mode(0o644))
        .and_then(|()| marker.write_all(OWNER_DATA))
        .and_then(|()| marker.sync_all())
        .map_err(io_error)?;
    sync_dir(&root)?;
    // A Windows share renames no folder that has an open file in it.
    drop((marker, work));
    fs::rename(&staged, base.io_path().join(name)).map_err(io_error)?;
    sync_dir(&base.io_path())?;
    sync_dir(&parent.io_path())?;
    base.directory(name)
}

/// The copy on a place, made empty when there is none.
fn open_copy(parent: &Pinned, base: &Pinned, source: &Repo, key: &[u8; 32]) -> Res<Repo> {
    let from = source.roots().swap_remove(0);
    let digest = repository::config_digest(&from)?;
    let root = match existing(
        base,
        Some(&digest),
        key,
        Some(source.logical_root()),
        undamaged,
    )? {
        Some(root) => root,
        None => make_copy(parent, base, source, &own_name(&digest))?,
    };
    instance::ensure(&root.io_path())?;
    Repo::open_pinned(vec![root], key)
}

/// Copies the named points to a connected disk or share.
pub(super) fn copy_points(id: &str, set: &str, points: &[&str]) -> Res<Value> {
    if !valid_set(set) {
        return Err("Invalid name for the set of copies.".into());
    }
    let _hold = hold(id)?;
    let (saved, target) = place(id)?;
    let key = key()?;
    let engine = util::engine_lock()?;
    let _gc = util::gc_lock(true)?;
    let source = Repo::open_active(&key)?;
    if source.logical_root().starts_with(&saved.path) {
        return Err(format!(
            "{} is where backups are written first.",
            saved.name
        ));
    }
    let mount = target.pin_mount()?;
    super::probe(&mount)?;
    let working = (source.roots().iter())
        .map(|root| instance::ensure(root))
        .collect::<Res<Vec<_>>>()?;
    // Two names for one storage can both be connected if one was away when the other was added.
    let others = others(Enrolled::load()?, Some(id), inspect);
    instance::distinct(&saved.name, &mount, &working, &others)?;
    let (parent, base) = base_of(&target, mount, metadata_dir)?;
    let mut copy = open_copy(&parent, &base, &source, &key)?;
    // Until here two copies to one storage cannot pass each other. The shared GC lock keeps
    // every point in place while other backups run.
    drop(engine);
    copy.space.label = saved.name;
    let memory = Path::new(crate::paths::STATE_DIR).join(format!("second-{id}.json"));
    let mut seen = Seen::load(&memory);
    let reply = fill(&source, &mut copy, set, points, &mut seen, TURN);
    // Also after a failure: what was read once need not be read again.
    if let Err(error) = seen.save(&memory, &copy) {
        log(&format!("what was checked on {id}: {error}"));
    }
    let mut reply = reply?;
    if reply["status"] == "online" && !others_wait(Path::new(crate::copies::DIR), id, points)? {
        match clean(&source, &mut copy, POLICY) {
            Ok(report) => reply["retention"] = json!(report),
            // The points are there. Old ones that stay a day longer do no harm.
            Err(error) => log(&format!("cleanup of the copy: {error}")),
        }
    }
    Ok(reply)
}

/// The folder that holds the stores of a place, after the folder it is in.
pub(super) fn base_of(
    target: &Target,
    mount: Pinned,
    open: impl Fn(&Pinned, &str) -> Res<Pinned>,
) -> Res<(Pinned, Pinned)> {
    let names = target.base_names()?;
    let (last, above) = names.split_last().ok_or("invalid primary target path")?;
    let parent = above.iter().try_fold(mount, |dir, name| open(&dir, name))?;
    let base = open(&parent, last)?;
    Ok((parent, base))
}

/// Whether other points still wait for this place. Part of one may be there already without a
/// point that names it, and cleanup would throw that part away.
fn others_wait(dir: &Path, id: &str, asked: &[&str]) -> Res<bool> {
    let records = crate::copies::read_all(dir)?;
    Ok(records
        .iter()
        .filter(|record| record.destination == id)
        // One that cannot be copied may never be, and cleanup must not wait for that.
        .flat_map(|record| (record.pending.iter()).filter(|p| !record.failed.contains_key(*p)))
        .any(|point| !asked.contains(&point.as_str())))
}

/// Drops the points that the schedule no longer keeps and the working store has dropped too, so
/// the copy never holds less than the first place does.
fn clean(source: &Repo, copy: &mut Repo, policy: Policy) -> Res<RetentionReport> {
    let there = source.list_snapshots()?;
    let mut old: Vec<_> = obsolete_points(&copy.list_snapshots()?, policy)
        .into_iter()
        .filter(|name| there.binary_search(name).is_err())
        .collect();
    old.sort();
    copy.collect_after(Pins::default(), Points::Named(&old), |_| Ok(()))
}

/// What was read on a disk or share. A pack that did not change since is not read again.
#[derive(Default, Serialize, Deserialize)]
struct Seen {
    packs: BTreeMap<String, SeenPack>,
    /// The packs of the open copy whose damaged chunks are out of use.
    #[serde(skip)]
    ready: HashSet<usize>,
}

#[derive(Serialize, Deserialize)]
struct SeenPack {
    stamp: (u64, i64, i64),
    damaged: Vec<Id>,
}

impl Seen {
    /// Without a readable record everything is read again.
    fn load(path: &Path) -> Self {
        let saved = util::read_json(path).ok().flatten();
        saved
            .and_then(|saved| serde_json::from_value(saved).ok())
            .unwrap_or_default()
    }

    fn save(&mut self, path: &Path, copy: &Repo) -> Res<()> {
        let there: HashSet<_> = copy.packs.iter().map(|pack| &pack.name).collect();
        self.packs.retain(|name, _| there.contains(name));
        util::write_json_atomic(path, &json!(self))
    }

    /// Takes the damaged chunks of a pack out of use. True when that took a read of it.
    fn prepare(&mut self, copy: &mut Repo, pack: usize) -> bool {
        self.ready.insert(pack);
        let name = copy.packs[pack].name.clone();
        let stamp = copy.stamp(pack);
        if let (Some(known), Ok(stamp)) = (self.packs.get(&name), &stamp)
            && known.stamp == *stamp
        {
            copy.forget(pack, &known.damaged);
            return false;
        }
        match (copy.damaged(pack), stamp) {
            (Ok(damaged), Ok(stamp)) => {
                copy.forget(pack, &damaged);
                self.packs.insert(name, SeenPack { stamp, damaged });
            }
            // Not readable now. Its chunks are written again, and the next copy looks again.
            _ => {
                let all: Vec<_> = copy.packs[pack].entries.iter().map(|e| e.id).collect();
                copy.forget(pack, &all);
                self.packs.remove(&name);
            }
        }
        true
    }
}

/// Why a copy stopped.
#[derive(Debug)]
enum Stop {
    /// This point cannot be read here. Others may be fine.
    Point(String),
    /// Nothing can be copied to this place now.
    Place(String),
}

impl From<String> for Stop {
    fn from(why: String) -> Self {
        Self::Place(why)
    }
}

fn fill(
    source: &Repo,
    copy: &mut Repo,
    set: &str,
    wanted: &[&str],
    seen: &mut Seen,
    turn: Duration,
) -> Res<Value> {
    let started = Instant::now();
    let here = source.list_snapshots()?;
    let wanted: BTreeSet<_> = wanted.iter().copied().collect();
    let (wanted, missing): (Vec<_>, Vec<_>) = wanted
        .into_iter()
        .partition(|name| here.iter().any(|known| known == name));
    if wanted.is_empty() {
        return Ok(json!({"status":"nothing","points":[],"missing":missing}));
    }
    let mut stats = IngestStats::default();
    let mut points = Vec::new();
    let mut failed = Vec::new();
    let mut unfinished = false;
    let over = || started.elapsed() >= turn;
    for name in wanted {
        if !points.is_empty() && over() {
            break;
        }
        let taken = source
            .load_snapshot(name)
            .map_err(Stop::Point)
            .and_then(|snapshot| take_chunks(source, copy, &snapshot, seen, &over, &mut stats));
        match taken {
            Ok(true) => {
                copy.take_point(source, name)?;
                points.push(name);
            }
            Ok(false) => {
                unfinished = true;
                break;
            }
            Err(Stop::Point(why)) => failed.push(refused(name, &why)),
            Err(Stop::Place(why)) => return Err(why),
        }
    }
    copy.take_holds(source)?;
    if points.is_empty() {
        let status = if unfinished { "continues" } else { "nothing" };
        return Ok(json!({"status":status,"points":[],"missing":missing,"failed":failed}));
    }
    let now = util::unix_now();
    Ok(json!({"status":"online",
        "id":set,
        "created":now, "bytes":stats.stored_bytes, "points":points, "missing":missing, "failed":failed}))
}

/// Makes sure that every chunk of the point can be read from the copy. False when the turn ended
/// before that.
fn take_chunks(
    source: &Repo,
    copy: &mut Repo,
    snapshot: &Snapshot,
    seen: &mut Seen,
    over: &dyn Fn() -> bool,
    stats: &mut IngestStats,
) -> Result<bool, Stop> {
    let chunks = || snapshot.files.iter().flat_map(|file| &file.chunks);
    // Each turn does one step at least, or a slow disk would never get anywhere.
    let mut worked = false;
    for written in [false, true] {
        loop {
            let unread: BTreeSet<usize> = chunks()
                .filter_map(|(id, _)| Some(copy.index.get(id)?.pack))
                .filter(|pack| !seen.ready.contains(pack))
                .collect();
            if unread.is_empty() {
                break;
            }
            for pack in unread {
                if worked && over() {
                    return Ok(false);
                }
                worked |= seen.prepare(copy, pack);
            }
        }
        if chunks().all(|(id, _)| copy.index.contains_key(id)) {
            return Ok(true);
        }
        if written {
            return Err(Stop::Place(format!(
                "What was written to {} cannot be read back. Check the disk or share.",
                copy.space.label
            )));
        }
        if (worked && over()) || !write_chunks(source, copy, snapshot, over, stats)? {
            return Ok(false);
        }
        worked = true;
    }
    Ok(false)
}

/// Unpacks and hashes each chunk before it is written.
fn put(
    writer: &mut Writer<'_>,
    batch: Vec<(Id, u32, Vec<u8>)>,
    stats: &mut IngestStats,
) -> Result<(), Stop> {
    Writer::check_packed(&batch).map_err(Stop::Point)?;
    writer.add_checked(batch, stats)?;
    Ok(())
}

/// Adds the chunks the copy lacks. False when the turn ended before the last one.
fn write_chunks(
    source: &Repo,
    copy: &mut Repo,
    snapshot: &Snapshot,
    over: &dyn Fn() -> bool,
    stats: &mut IngestStats,
) -> Result<bool, Stop> {
    let mut seen = HashSet::new();
    let mut batch = Vec::new();
    let mut size = 0;
    let mut writer = copy.writer();
    let mut result = (|| {
        for (id, _) in snapshot.files.iter().flat_map(|file| &file.chunks) {
            if writer.knows(id) || !seen.insert(*id) {
                continue;
            }
            let (frame, len) = source.read_frame(id).map_err(Stop::Point)?;
            size += frame.len();
            batch.push((*id, len, frame));
            if size >= BATCH {
                size = 0;
                put(&mut writer, std::mem::take(&mut batch), stats)?;
                if over() {
                    return Ok(false);
                }
            }
        }
        put(&mut writer, batch, stats)?;
        Ok(true)
    })();
    if result.is_ok()
        && let Err(error) = writer.settle()
    {
        result = Err(error.into());
    }
    if result.is_err() {
        writer.abandon();
    }
    result
}

#[cfg(test)]
#[path = "second_tests.rs"]
mod tests;
