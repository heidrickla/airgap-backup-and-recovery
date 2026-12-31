//! Reads what is really there: the store on this server, every version in the buckets, and the
//! manifests that say which packs each backup needs. Anything unreadable blocks its repository
//! instead of being left out.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde_json::Value;

use super::b2::{Api, Bucket};
use crate::cleanup_plan::{
    Evidence, File, Kind, Local, Managed, Native, Pack, Queue, Repo as Shared, Stage, Unit, Version,
};
use crate::hash::Id;
use crate::native_point::Workload;
use crate::offsite::sigv4::sha256_hex;
use crate::offsite::{DEFAULT_PREFIX, parse_rfc3339, pool};
use crate::store::snapshot::{Snapshot, split_name};
use crate::store::{Repo, pack};
use crate::util::{Res, log};
use crate::vmware_identity::VmwareIdentity;

const READS: usize = 8;
/// One bounded read covers the sealed index of any pack written at the default size.
const TAIL: u64 = 1 << 20;
const PART: u64 = 16 << 20;
/// A run's record is small; anything larger is not one.
const MAX_RECORD: u64 = 32 << 20;
/// The checksum in front of what is cached.
const SUM: usize = 64;

/// A bucket and the stored key that reads it.
pub struct Source {
    pub api: Api,
    pub bucket: Bucket,
}

/// The points here that are mounted, and those that still wait for a copy.
pub type InUse<'a> = (&'a [String], &'a [String]);

/// Turns the image job's encrypted object names back into `VM/stamp/file`.
pub type Decode<'a> = &'a dyn Fn(&[String]) -> Res<BTreeMap<String, String>>;
/// The same for what is in a file.
pub type Decrypt<'a> = &'a (dyn Fn(&[u8]) -> Res<Vec<u8>> + Sync);

pub struct Places<'a> {
    pub archive: Option<&'a Source>,
    pub image: Option<&'a Source>,
    pub decode: Decode<'a>,
    pub decrypt: Decrypt<'a>,
    /// What was read from exact versions before: they never change.
    pub cache: &'a Path,
}

fn hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn stamp_time(s: &str) -> Option<i64> {
    crate::util::valid_stamp(s).then_some(())?;
    let t = parse_rfc3339(&format!(
        "{}-{}-{}T{}:{}:{}Z",
        &s[..4],
        &s[4..6],
        &s[6..8],
        &s[9..11],
        &s[11..13],
        &s[13..15]
    ))?;
    i64::try_from(t).ok()
}

/// `<stamp>-<8 hex>`, a workstation run.
fn run_time(run: &str) -> Option<i64> {
    let (stamp, tag) = run.rsplit_once('-')?;
    hex(tag, 8).then(|| stamp_time(stamp)).flatten()
}

fn newest(f: &File) -> Option<&Version> {
    f.versions.last().filter(|v| !v.hide)
}

fn uploaded<'a>(files: impl IntoIterator<Item = &'a File>) -> i64 {
    let versions = files.into_iter().flat_map(|f| &f.versions);
    versions.map(|v| v.uploaded).max().unwrap_or(0)
}

/// A cache hit needs the size from this listing as well as the stored checksum.
/// Do not allocate from a damaged cache entry's size or follow a link.
fn read_cached(path: &Path, size: u64) -> Option<Vec<u8>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    let expected = size.checked_add(SUM as u64)?;
    if !metadata.is_file() || metadata.len() != expected {
        return None;
    }
    let mut sum = [0; SUM];
    let mut input = file.take(expected.checked_add(1)?);
    input.read_exact(&mut sum).ok()?;
    let mut bytes = Vec::new();
    input.read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 == size && sha256_hex(&bytes).as_bytes() == sum).then_some(bytes)
}

/// Bytes read once from an exact version and kept beside the state, readable by root only. The
/// copy only saves time: one that is missing, unreadable or damaged is read from B2 again, so what
/// this returns always has to be used and never looked up afterwards.
fn cached(
    dir: &Path,
    version: &str,
    size: u64,
    read: impl FnOnce() -> Res<Vec<u8>>,
) -> Res<Vec<u8>> {
    cache_with_space(dir, version, size, read, crate::space::free_bytes)
}

fn cache_with_space(
    dir: &Path,
    version: &str,
    size: u64,
    read: impl FnOnce() -> Res<Vec<u8>>,
    free: impl FnOnce(&Path) -> Res<u64>,
) -> Res<Vec<u8>> {
    let path = dir.join(sha256_hex(version.as_bytes()));
    if let Some(bytes) = read_cached(&path, size) {
        return Ok(bytes);
    }
    let bytes = read()?;
    // The cache is optional. Serialize the space check and write across readers
    // so concurrent index downloads cannot each spend the same free space.
    static WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _slot = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let needed = crate::space::ROOT.warn + SUM as u64 + bytes.len() as u64;
    if !matches!(free(dir), Ok(room) if room >= needed) {
        return Ok(bytes);
    }
    let tmp = path.with_extension("tmp");
    let _ = fs::remove_file(&tmp);
    let kept = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| {
            std::io::Write::write_all(&mut f, sha256_hex(&bytes).as_bytes())?;
            std::io::Write::write_all(&mut f, &bytes)
        })
        .and_then(|()| fs::rename(&tmp, &path));
    if let Err(e) = kept {
        log(&format!("cleanup: not cached: {e}"));
    }
    Ok(bytes)
}

fn whole(s: &Source, v: &Version) -> Res<Vec<u8>> {
    let mut out = Vec::new();
    while (out.len() as u64) < v.bytes {
        let from = out.len() as u64;
        out.extend(s.api.read(&v.id, from, PART.min(v.bytes - from))?);
    }
    Ok(out)
}

/// A pack known by its size and its last bytes.
struct Tail<'a> {
    size: u64,
    at: u64,
    bytes: &'a [u8],
}

impl Read for Tail<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let start = self.size - self.bytes.len() as u64;
        let from: &[u8] = if self.at >= start {
            &self.bytes[(self.at - start) as usize..]
        } else if self.at < pack::MAGIC.len() as u64 {
            // The sealed index and footer prove the pack; its first bytes prove nothing.
            &pack::MAGIC[self.at as usize..]
        } else {
            return Err(std::io::Error::other(
                "the index is larger than what was read",
            ));
        };
        let n = from.len().min(out.len());
        out[..n].copy_from_slice(&from[..n]);
        self.at += n as u64;
        Ok(n)
    }
}

impl Seek for Tail<'_> {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let at = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(n) => self.size.checked_add_signed(n),
            SeekFrom::Current(n) => self.at.checked_add_signed(n),
        };
        self.at = at
            .filter(|at| *at <= self.size)
            .ok_or_else(|| std::io::Error::other("outside the pack"))?;
        Ok(self.at)
    }
}

fn copied_index(
    repo: &Repo,
    name: &str,
    v: &Version,
    cache: &Path,
    s: &Source,
) -> Res<Vec<pack::PackEntry>> {
    let tail = v.bytes.min(TAIL);
    let bytes = cached(cache, &v.id, tail, || {
        s.api.read(&v.id, v.bytes - tail, tail)
    })?;
    let mut copy = Tail {
        size: v.bytes,
        at: 0,
        bytes: &bytes,
    };
    match repo.read_copied_index(&mut copy, name) {
        Ok((entries, _)) => Ok(entries),
        Err(_) if v.bytes > tail => {
            let bytes = s
                .api
                .read(&v.id, v.bytes - (v.bytes).min(PART), v.bytes.min(PART))?;
            let mut copy = Tail {
                size: v.bytes,
                at: 0,
                bytes: &bytes,
            };
            repo.read_copied_index(&mut copy, name).map(|r| r.0)
        }
        Err(e) => Err(e),
    }
}

/// A server is known by the name it was connected under, everything else by its own.
pub(super) fn whose(w: Workload) -> Native {
    let mut names = vec![w.name];
    if w.lineage.platform == "server" {
        names.insert(0, w.label);
    }
    Native::of(&w.lineage, names)
}

/// What one manifest says, read and authenticated in this scan.
struct Needs {
    here: BTreeSet<u32>,
    away: BTreeSet<u32>,
    missing: u64,
    identity: Option<VmwareIdentity>,
    native: Option<Native>,
}

/// The engine's own store: points here and in B2 are one list, joined by name.
fn engine_store(
    repo: &Repo,
    files: Vec<File>,
    source: Option<&Source>,
    (mounted, uncopied): InUse<'_>,
    cache: &Path,
) -> Res<Shared> {
    let mut blocked = None;
    let mut block = |why: String| {
        log(&format!("cleanup: {why}"));
        blocked.get_or_insert(why);
    };
    if let Some(bad) = repo.bad_packs.first() {
        block(format!(
            "A data file of the store on this server is damaged or unreadable ({}). Run a full check of the store first.",
            bad.name
        ));
    }
    let mut points = BTreeMap::<String, File>::new();
    let mut packs = BTreeMap::<String, Pack>::new();
    for p in &repo.packs {
        packs.insert(
            p.name.clone(),
            Pack {
                name: p.name.clone(),
                remote: None,
                local: Some(p.bytes),
            },
        );
    }
    for f in files {
        let rel = &f.key[DEFAULT_PREFIX.len()..];
        let parts: Vec<_> = rel.split('/').collect();
        match parts.as_slice() {
            ["snapshots", leaf] => {
                let Some(name) = leaf
                    .strip_suffix(".snap")
                    .filter(|n| split_name(n).is_some())
                else {
                    block("B2 holds a backup whose name Airgap does not understand, so it cannot tell which data it needs.".into());
                    continue;
                };
                points.insert(name.to_owned(), f);
            }
            ["packs", shard, leaf] => {
                let Some(name) = leaf
                    .strip_suffix(".pack")
                    .filter(|n| hex(n, 32) && n.starts_with(shard))
                else {
                    continue;
                };
                let name = name.to_owned();
                packs
                    .entry(name.clone())
                    .or_insert(Pack {
                        name,
                        remote: None,
                        local: None,
                    })
                    .remote = Some(f);
            }
            _ => {}
        }
    }
    let packs: Vec<Pack> = packs.into_values().collect();
    let number: HashMap<&str, u32> = packs
        .iter()
        .enumerate()
        .map(|(i, p)| (p.name.as_str(), i as u32))
        .collect();
    let here = repo.list_snapshots()?;

    // Which remote pack each chunk is counted against. The one this server uses comes first:
    // it stays anyway. The rest go by size, so the answer never depends on what was chosen.
    let mut pick = HashMap::<Id, u32>::new();
    // Data only a hidden file still has. It makes no backup whole, but it is not unused either.
    let mut buried = HashMap::<Id, u32>::new();
    // The index here speaks for a copy in B2 only when that is a copy of the same file.
    let usable = |i: u32| {
        let p = &packs[i as usize];
        let shown = p.remote.as_ref().and_then(newest);
        shown.is_some_and(|v| p.local.is_none_or(|here| here == v.bytes))
    };
    for (id, loc) in &repo.index {
        let i = number[repo.packs[loc.pack].name.as_str()];
        if usable(i) {
            pick.insert(*id, i);
        }
    }
    let mut indexes = Vec::<(bool, usize, u32, Vec<Id>)>::new();
    for p in &repo.packs {
        let i = number[p.name.as_str()];
        if usable(i) {
            let ids: Vec<Id> = p.entries.iter().map(|e| e.id).collect();
            indexes.push((false, usize::MAX - ids.len(), i, ids));
        }
    }
    if let Some(s) = source {
        let away: Vec<(u32, &str, &Version)> = packs
            .iter()
            .enumerate()
            .filter(|(_, p)| p.local.is_none())
            .filter_map(|(i, p)| {
                let shown = p.remote.as_ref()?.versions.iter().rfind(|v| !v.hide)?;
                Some((i as u32, p.name.as_str(), shown))
            })
            .collect();
        pool(
            &away,
            READS,
            |(_, name, v)| copied_index(repo, name, v, cache, s),
            |(i, name, _), index| {
                match index {
                    Ok(entries) => {
                        let ids: Vec<Id> = entries.iter().map(|e| e.id).collect();
                        if usable(*i) {
                            indexes.push((true, usize::MAX - ids.len(), *i, ids));
                        } else {
                            buried.extend(ids.into_iter().map(|id| (id, *i)));
                        }
                    }
                    Err(e) => block(format!(
                        "A data file in B2 could not be read ({name}: {e}), so Airgap cannot tell which backups need it."
                    )),
                }
                Ok(())
            },
        )?;
    }
    indexes.sort_by_key(|a| (a.0, a.1, a.2));
    for (_, _, i, ids) in indexes {
        for id in ids {
            pick.entry(id).or_insert(i);
        }
    }

    let read = |map: &Snapshot, local: bool| -> Res<Needs> {
        let mut n = Needs {
            here: BTreeSet::new(),
            away: BTreeSet::new(),
            missing: 0,
            identity: match &map.meta["vmware_identity"] {
                Value::Null => None,
                v => Some(
                    serde_json::from_value(v.clone())
                        .map_err(|_| "it does not say clearly which VM it is of")?,
                ),
            },
            native: crate::native::point(map).map(|p| whose(p.workload)),
        };
        for (id, _) in map.files.iter().flat_map(|f| &f.chunks) {
            if local && let Some(loc) = repo.index.get(id) {
                n.here.insert(number[repo.packs[loc.pack].name.as_str()]);
                continue;
            }
            let whole = pick.get(id);
            n.away.extend(whole.or_else(|| buried.get(id)));
            n.missing += u64::from(local || whole.is_none());
        }
        Ok(n)
    };
    let away: Vec<(&String, &Version)> = points
        .iter()
        .flat_map(|(name, f)| {
            let versions = f.versions.iter().filter(|v| !v.hide);
            versions.map(move |v| (name, v))
        })
        .collect();
    // By manifest. A copy in B2 answers for itself, also when this server has a point of that name.
    let mut needs = BTreeMap::<&String, Vec<Needs>>::new();
    let mut unread = BTreeSet::<&String>::new();
    if let Some(s) = source {
        log(&format!(
            "cleanup: {} backups on this server, {} in B2",
            here.len(),
            away.len()
        ));
        pool(
            &away,
            READS,
            |(name, v)| {
                read(
                    &repo.open_snapshot(name, &cached(cache, &v.id, v.bytes, || whole(s, v))?)?,
                    false,
                )
            },
            |(name, _), found| {
                match found {
                    Ok(n) => needs.entry(name).or_default().push(n),
                    Err(e) => {
                        unread.insert(name);
                        block(format!(
                            "The backup {name} in B2 could not be read ({e}), so Airgap cannot tell which data it needs."
                        ));
                    }
                }
                Ok(())
            },
        )?;
    }

    let names: BTreeSet<&String> = here.iter().chain(points.keys()).collect();
    let mut units = Vec::new();
    for name in names {
        let Some((run, vm)) = split_name(name) else {
            block(format!(
                "A backup on this server has a name Airgap does not understand: {name}."
            ));
            continue;
        };
        let remote = points.get(name);
        let local = here.binary_search(name).is_ok();
        let mut found = needs.remove(name).unwrap_or_default();
        let mut whole = !unread.contains(name);
        if local {
            match repo.load_snapshot(name).and_then(|map| read(&map, true)) {
                Ok(n) => found.insert(0, n),
                Err(e) => {
                    whole = false;
                    block(format!(
                        "A backup of {vm} from {run} could not be read ({e}), so Airgap cannot tell which data it needs."
                    ));
                }
            }
        }
        let mut need = BTreeSet::new();
        let mut need_here = BTreeSet::new();
        let mut missing = 0;
        let mut native = None;
        let mut identity = None;
        for n in found {
            need.extend(n.away);
            need_here.extend(n.here);
            missing += n.missing;
            native = native.or(n.native);
            identity = identity.or(n.identity);
        }
        let shown = remote.is_none_or(|f| newest(f).is_some());
        units.push(Unit {
            id: unit_id(DEFAULT_PREFIX, name),
            kind: Kind::Engine,
            name: name.clone(),
            system: vm.into(),
            label: native
                .as_ref()
                .and_then(|n: &Native| n.names.first())
                .map_or(vm, |n| n)
                .to_owned(),
            identity,
            native,
            time: stamp_time(run).unwrap_or(0),
            uploaded: uploaded(remote),
            good: whole && missing == 0 && (local || shown),
            unread: false,
            problem: (missing > 0)
                .then(|| "Some of its data is missing, so it cannot be restored in full.".into()),
            lead: remote.cloned().into_iter().collect(),
            rest: vec![],
            packs: need.into_iter().collect(),
            local: if local {
                let path = repo.root.join("snapshots").join(format!("{name}.snap"));
                Some(Local {
                    bytes: fs::metadata(&path)
                        .map_err(|e| format!("{}: {e}", path.display()))?
                        .len(),
                    packs: need_here.into_iter().collect(),
                    hold: repo
                        .rollup_until(name)?
                        .map(i64::try_from)
                        .transpose()
                        .map_err(|_| format!("The hold on {name} has no usable date."))?,
                    map: repo.map_fingerprint(name)?,
                    mounted: mounted.contains(name),
                    uncopied: uncopied.contains(name),
                })
            } else {
                None
            },
        });
    }
    let mut shared = Shared {
        id: DEFAULT_PREFIX.into(),
        bucket: source.map(|s| s.bucket.name.clone()),
        blocked,
        units,
        packs,
    };
    add_loose(&mut shared);
    Ok(shared)
}

fn add_loose(shared: &mut Shared) {
    let used = super::follow::needed(shared);
    let loose: Vec<u32> = shared
        .packs
        .iter()
        .enumerate()
        .filter(|(_, p)| p.remote.is_some() && !used.contains(p.name.as_str()))
        .map(|(i, _)| i as u32)
        .collect();
    if loose.is_empty() || shared.blocked.is_some() {
        return;
    }
    let time = uploaded(
        loose
            .iter()
            .filter_map(|i| shared.packs[*i as usize].remote.as_ref()),
    );
    let label = "Data no backup uses any more".to_owned();
    shared.units.push(Unit {
        id: unit_id(&shared.id, "loose"),
        kind: Kind::Loose,
        name: "loose".into(),
        system: "loose".into(),
        label,
        identity: None,
        native: None,
        time,
        uploaded: time,
        good: true,
        unread: false,
        problem: None,
        lead: vec![],
        rest: vec![],
        packs: loose,
        local: None,
    });
}

/// Missing lock information is never evidence that a dependency is protected.
fn locked_until(v: &Version) -> Res<u64> {
    v.compliance_until_ms
        .ok_or_else(|| "a required compliance lock is missing".into())
}

fn referenced<'a>(
    file: Option<&'a File>,
    id: &str,
    size: u64,
    sha: &str,
    until: u64,
) -> Res<&'a Version> {
    if size == 0 || !hex(sha, 64) {
        return Err("an object reference is incomplete".into());
    }
    let v = file
        .into_iter()
        .flat_map(|f| &f.versions)
        .find(|v| !v.hide && v.id == id && v.bytes == size)
        .ok_or("a required object version is missing or has the wrong size")?;
    if locked_until(v)? < until {
        return Err("a required object expires too early".into());
    }
    Ok(v)
}

/// Without a completion record the writer may still be using shared packs.
/// Only the exact versions left by an approved, interrupted removal are safe.
fn retiring(queue: &Queue, root: &str, run: &str, rest: &[File]) -> bool {
    let id = unit_id(root, run);
    queue.records.iter().any(|r| {
        rest.iter().all(|f| {
            r.steps.iter().any(|s| {
                s.stage == Stage::Rest
                    && s.of.as_ref() == Some(&id)
                    && s.file.bucket == f.bucket
                    && s.file.key == f.key
                    && f.versions
                        .iter()
                        .all(|v| s.file.versions.iter().any(|old| old.id == v.id))
            })
        })
    })
}

fn small_record(source: &Source, cache: &Path, v: &Version) -> Res<Vec<u8>> {
    if v.bytes > MAX_RECORD {
        return Err("a record is too large".into());
    }
    cached(cache, &v.id, v.bytes, || whole(source, v))
}

/// One workstation's repository. Its run records name the exact packs they need in the clear,
/// so nothing here needs the workstation's own key.
fn workstation(
    root: &str,
    files: Vec<File>,
    source: &Source,
    cache: &Path,
    queue: &Queue,
) -> Res<Shared> {
    let mut runs = BTreeMap::<String, Vec<File>>::new();
    let mut descriptor = None;
    let mut packs = Vec::new();
    for f in files {
        let rel = &f.key[root.len()..];
        if rel == "repository.json" {
            descriptor = Some(f);
        } else if let Some(leaf) = rel.strip_prefix("packs/") {
            packs.push(Pack {
                name: leaf.trim_end_matches(".pack").into(),
                remote: Some(f),
                local: None,
            });
        } else if let Some((run, _)) = rel.strip_prefix("runs/").and_then(|r| r.split_once('/')) {
            runs.entry(run.to_owned()).or_default().push(f);
        }
    }
    packs.sort_by(|a, b| a.name.cmp(&b.name));
    let number: HashMap<&str, u32> = packs
        .iter()
        .enumerate()
        .map(|(i, p)| (p.name.as_str(), i as u32))
        .collect();
    let host = root
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(root);
    let host = if host.is_empty() { "Workstation" } else { host };
    let mut blocked = None;
    let mut units = Vec::new();
    for (run, files) in runs {
        let (lead, rest): (Vec<_>, Vec<_>) = files
            .into_iter()
            .partition(|f| f.key.ends_with("/success.json"));
        let Some(record) = lead.first() else {
            if retiring(queue, root, &run, &rest) {
                continue;
            }
            blocked.get_or_insert_with(|| format!(
                "Workstation {host} has an unfinished backup ({run}). Check its writer and checkpoint before cleanup."
            ));
            continue;
        };
        let check = || -> Res<BTreeSet<u32>> {
            let (v, prior) = record
                .versions
                .split_last()
                .ok_or("the completion record is empty")?;
            if v.hide {
                return Err("the completion record is hidden".into());
            }
            let bytes = small_record(source, cache, v)?;
            let mut until = locked_until(v)?;
            for other in prior.iter().filter(|v| !v.hide) {
                if small_record(source, cache, other)? != bytes {
                    return Err("the completion records disagree".into());
                }
                until = until.max(locked_until(other)?);
            }
            let point = crate::workstation::parse_record(&bytes, &run)
                .map_err(|_| "the completion record or retention proof is invalid")?;
            let planned = parse_rfc3339(&point.deadline)
                .and_then(|t| t.checked_mul(1000))
                .ok_or("invalid terminal deadline")?;
            if until < planned {
                return Err("the completion record expires too early".into());
            }
            let d = &point.descriptor;
            let desc = referenced(descriptor.as_ref(), &d.version, d.size, &d.sha256, until)?;
            let data = small_record(source, cache, desc)?;
            if sha256_hex(&data) != d.sha256 {
                return Err("the repository descriptor does not match".into());
            }
            crate::workstation::descriptor_check(&data, &point.repository)
                .map_err(|_| "the repository descriptor is invalid")?;
            let m = &point.manifest;
            let manifest = rest.iter().find(|f| f.key.ends_with("/tree.manifest"));
            referenced(manifest, &m.version, m.size, &m.sha256, until)?;
            let pack_until = until
                .checked_add(crate::workstation::PACK_GRACE_SECS * 1000)
                .ok_or("invalid pack deadline")?;
            let mut need = BTreeSet::new();
            for p in point.packs {
                let i = *number
                    .get(p.name.as_str())
                    .ok_or("a required pack is missing")?;
                referenced(
                    packs[i as usize].remote.as_ref(),
                    &p.version,
                    p.size,
                    &p.sha256,
                    pack_until,
                )?;
                if !need.insert(i) {
                    return Err("a pack appears twice in the recovery map".into());
                }
            }
            Ok(need)
        };
        let (need, problem) = match check() {
            Ok(need) => (need, None),
            Err(why) => {
                let reason = format!(
                    "Cannot verify {host} backup {run} because {why}. Check the workstation before cleanup."
                );
                blocked.get_or_insert_with(|| reason.clone());
                (BTreeSet::new(), Some(reason))
            }
        };
        units.push(Unit {
            id: unit_id(root, &run),
            kind: Kind::Workstation,
            name: run.clone(),
            system: root.into(),
            label: host.into(),
            identity: None,
            native: None,
            time: run_time(&run).unwrap_or(0),
            uploaded: uploaded(lead.iter().chain(&rest)),
            good: problem.is_none(),
            unread: problem.is_some(),
            problem,
            lead,
            rest,
            packs: need.into_iter().collect(),
            local: None,
        });
    }
    Ok(Shared {
        id: root.into(),
        bucket: Some(source.bucket.name.clone()),
        blocked,
        units,
        packs,
    })
}

/// A finished speed test: everything under its own folder, run records first.
fn test_repository(root: &str, files: Vec<File>, bucket: &str) -> Shared {
    let (mut lead, mut rest): (Vec<_>, Vec<_>) = files
        .into_iter()
        .partition(|f| f.key.ends_with("/success.json"));
    if lead.is_empty() {
        std::mem::swap(&mut lead, &mut rest);
    }
    let time = uploaded(lead.iter().chain(&rest));
    let parts: Vec<_> = root.trim_end_matches('/').split('/').collect();
    let label = match parts.as_slice() {
        ["benchmarks", "airgap", source, trial] => {
            format!("Speed test of {source} ({})", &trial[..8])
        }
        _ => "Lock test".into(),
    };
    Shared {
        id: root.into(),
        bucket: Some(bucket.into()),
        blocked: None,
        units: vec![Unit {
            id: unit_id(root, "test"),
            kind: Kind::Test,
            name: root.into(),
            system: root.into(),
            label,
            identity: None,
            native: None,
            time,
            uploaded: time,
            good: true,
            unread: false,
            problem: None,
            lead,
            rest,
            packs: vec![],
            local: None,
        }],
        packs: vec![],
    }
}

enum Home {
    Store,
    Test(String),
    Workstation(String),
    Other(String),
}

fn home(key: &str) -> Home {
    if key.starts_with(DEFAULT_PREFIX) {
        return Home::Store;
    }
    let parts: Vec<_> = key.split('/').collect();
    match parts.as_slice() {
        ["benchmarks", "airgap", source, trial, _, ..] if !source.is_empty() && hex(trial, 16) => {
            return Home::Test(format!("benchmarks/airgap/{source}/{trial}/"));
        }
        ["airgap-lock-test", _, ..] => return Home::Test("airgap-lock-test/".into()),
        [root @ .., "packs", leaf] if leaf.strip_suffix(".pack").is_some_and(|n| hex(n, 32)) => {
            return Home::Workstation(prefix(root));
        }
        [
            root @ ..,
            "runs",
            run,
            "success.json" | "tree.manifest" | "start.json",
        ] if run_time(run).is_some() => {
            return Home::Workstation(prefix(root));
        }
        [root @ .., "repository.json"] => return Home::Workstation(prefix(root)),
        _ => {}
    }
    Home::Other(if parts.len() > 1 {
        parts[0].into()
    } else {
        "Files outside any folder".into()
    })
}

pub(super) fn workstation_root(key: &str) -> Option<String> {
    match home(key) {
        Home::Workstation(root) => Some(root),
        _ => None,
    }
}

fn prefix(root: &[&str]) -> String {
    root.iter().map(|p| format!("{p}/")).collect()
}

fn manage(managed: &mut BTreeMap<(String, String), Managed>, f: &File, label: &str) {
    let m = managed
        .entry((f.bucket.clone(), label.to_owned()))
        .or_insert_with(|| Managed {
            bucket: f.bucket.clone(),
            label: label.into(),
            files: 0,
            bytes: 0,
        });
    m.files += 1;
    m.bytes += f.bytes();
}

/// Whether an export has every file its own descriptor names. `None` when that descriptor is not
/// one Airgap can read, and an error when B2 did not hand it out.
fn export_complete(
    source: &Source,
    files: &[(String, File)],
    decrypt: Decrypt<'_>,
    cache: &Path,
) -> Res<Option<bool>> {
    let shown: Vec<(String, u64)> = files
        .iter()
        .filter_map(|(n, f)| Some((n.clone(), newest(f)?.bytes)))
        .collect();
    let Some(ovf) = crate::ovf::single_ovf(&shown) else {
        return Ok(Some(false));
    };
    let ovf = files.iter().find(|(n, _)| n == ovf);
    let Some(v) = ovf.and_then(|(_, f)| newest(f)) else {
        return Ok(Some(false));
    };
    if v.bytes > MAX_RECORD {
        return Ok(None);
    }
    let sealed = cached(cache, &v.id, v.bytes, || whole(source, v))?;
    Ok(decrypt(&sealed)
        .map(|text| crate::ovf::export_complete(&shown, &String::from_utf8_lossy(&text)))
        .inspect_err(|e| log(&format!("cleanup: a VM export's description: {e}")))
        .ok())
}

/// The image job's exports: `VM/stamp/files`, each on its own.
fn images(
    source: &Source,
    files: Vec<File>,
    places: &Places<'_>,
    managed: &mut BTreeMap<(String, String), Managed>,
) -> Res<Shared> {
    let keys: Vec<String> = files.iter().map(|f| f.key.clone()).collect();
    let plain = if keys.is_empty() {
        BTreeMap::new()
    } else {
        (places.decode)(&keys)?
    };
    let mut exports = BTreeMap::<(String, String), Vec<(String, File)>>::new();
    for f in files {
        let Some(name) = plain.get(&f.key) else {
            manage(managed, &f, "Files Airgap cannot name");
            continue;
        };
        let parts: Vec<_> = name.splitn(3, '/').collect();
        match parts.as_slice() {
            [vm, stamp, leaf] if stamp_time(stamp).is_some() && crate::paths::valid_vm_name(vm) => {
                exports
                    .entry(((*vm).into(), (*stamp).into()))
                    .or_default()
                    .push(((*leaf).into(), f));
            }
            [top, _, ..] => manage(managed, &f, top),
            _ => manage(managed, &f, "Files outside any folder"),
        }
    }
    let exports: Vec<_> = exports.into_iter().collect();
    let mut complete = vec![Some(false); exports.len()];
    let mut blocked = None;
    let numbered: Vec<_> = exports.iter().enumerate().collect();
    let (decrypt, cache) = (places.decrypt, places.cache);
    pool(
        &numbered,
        READS,
        |(_, (_, files))| export_complete(source, files, decrypt, cache),
        |(i, ((vm, stamp), _)), read| {
            match read {
                Ok(whole) => complete[*i] = whole,
                Err(e) => {
                    blocked.get_or_insert(format!(
                        "The export of {vm} from {stamp} could not be read ({e}), so Airgap cannot tell which exports are complete."
                    ));
                }
            }
            Ok(())
        },
    )?;
    // One damaged description says nothing about the rest, so only its own export is held back.
    // With a wrong passphrase none opens, and then nobody knows which export is the last good one.
    if complete.contains(&None) && complete.iter().all(|c| *c != Some(true)) {
        blocked.get_or_insert("No VM export could be confirmed as complete, so Airgap cannot tell which ones are good. Check the stored passphrase of the VM image exports.".into());
    }
    let units = exports
        .into_iter()
        .zip(complete)
        .map(|(((vm, stamp), files), complete)| {
            let ovf = |name: &str| name.to_ascii_lowercase().ends_with(".ovf");
            let good = complete == Some(true);
            let hidden = files.iter().all(|(_, f)| newest(f).is_none());
            let (lead, rest): (Vec<_>, Vec<_>) = files.into_iter().partition(|(n, _)| ovf(n));
            let bare = |v: Vec<(String, File)>| v.into_iter().map(|(_, f)| f).collect::<Vec<_>>();
            let (mut lead, mut rest) = (bare(lead), bare(rest));
            if lead.is_empty() {
                std::mem::swap(&mut lead, &mut rest);
            }
            let name = format!("{vm}/{stamp}");
            Unit {
                id: unit_id("images", &name),
                kind: Kind::Image,
                name,
                system: vm.clone(),
                label: vm,
                identity: None,
                native: None,
                time: stamp_time(&stamp).unwrap_or(0),
                uploaded: uploaded(lead.iter().chain(&rest)),
                good,
                unread: complete.is_none(),
                problem: (!good).then(|| {
                    if complete.is_none() {
                        "Airgap could not read its description, so it cannot tell whether this export is complete.".into()
                    } else if hidden {
                        "It was already deleted, but B2 still keeps the old files.".into()
                    } else {
                        "This export is not complete.".into()
                    }
                }),
                lead,
                rest,
                packs: vec![],
                local: None,
            }
        })
        .collect();
    Ok(Shared {
        id: "images".into(),
        bucket: Some(source.bucket.name.clone()),
        blocked,
        units,
        packs: vec![],
    })
}

/// Everything there is, read once and at one moment.
pub fn scan(
    repo: &Repo,
    in_use: InUse<'_>,
    places: &Places<'_>,
    now: i64,
    queue: &Queue,
) -> Res<Evidence> {
    if let Err(e) = fs::create_dir_all(places.cache) {
        log(&format!("cleanup: nothing is cached: {e}"));
    }
    let mut managed = BTreeMap::new();
    let mut store = Vec::new();
    let mut tests = BTreeMap::<String, Vec<File>>::new();
    let mut machines = BTreeMap::<String, Vec<File>>::new();
    let mut listed = BTreeMap::new();
    let list = |s: &Source, listed: &mut BTreeMap<_, _>| -> Res<Vec<File>> {
        let files = s.api.list(&s.bucket)?;
        let all: BTreeMap<_, _> = files.iter().map(|f| (f.key.clone(), f.clone())).collect();
        listed.insert(s.bucket.name.clone(), all);
        Ok(files)
    };
    if let Some(s) = places.archive {
        for f in list(s, &mut listed)? {
            match home(&f.key) {
                Home::Store => store.push(f),
                Home::Test(root) => tests.entry(root).or_default().push(f),
                Home::Workstation(root) => machines.entry(root).or_default().push(f),
                Home::Other(top) => manage(&mut managed, &f, &top),
            }
        }
    }
    let mut repos = vec![engine_store(
        repo,
        store,
        places.archive,
        in_use,
        places.cache,
    )?];
    if let Some(s) = places.archive {
        for (root, files) in machines {
            let mut desk = workstation(&root, files, s, places.cache, queue)?;
            let prefix = format!("{root}runs/");
            if listed[&s.bucket.name]
                .range(prefix.clone()..)
                .take_while(|(name, _)| name.starts_with(&prefix))
                .any(|(name, _)| !matches!(home(name), Home::Workstation(r) if r == root))
            {
                desk.blocked = Some(
                    "The workstation has an unknown run record. Check the writer before cleanup."
                        .into(),
                );
            }
            repos.push(desk);
        }
        for (root, files) in tests {
            repos.push(test_repository(&root, files, &s.bucket.name));
        }
    }
    if let Some(s) = places.image {
        let files = list(s, &mut listed)?;
        repos.push(images(s, files, places, &mut managed)?);
    }
    // What was cached for versions that are gone is of no use to anyone.
    let versions: BTreeSet<String> = listed
        .values()
        .flat_map(BTreeMap::values)
        .flat_map(|f: &File| f.versions.iter().map(|v| sha256_hex(v.id.as_bytes())))
        .collect();
    for entry in fs::read_dir(places.cache).into_iter().flatten().flatten() {
        if !versions.contains(entry.file_name().to_string_lossy().as_ref()) {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(Evidence {
        at: now,
        repos,
        managed: managed.into_values().collect(),
        listed,
    })
}

fn unit_id(repo: &str, name: &str) -> String {
    crate::repository::checksum(format!("{repo}\n{name}").as_bytes())[..24].into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_regular_cache_entries_can_replace_a_download() {
        let dir = crate::testdir::TempDir::new("cache-entry");
        let path = dir.join("cached");
        let mut data = sha256_hex(b"body").into_bytes();
        data.extend(b"body");
        std::fs::write(&path, &data).unwrap();
        assert_eq!(read_cached(&path, 4).unwrap(), b"body");
        // Size mismatches must be rejected before reading a payload. Backdate access
        // so even a relatime mount records a read. A noatime mount still checks rejection.
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_times(fs::FileTimes::new().set_accessed(std::time::UNIX_EPOCH))
            .unwrap();
        let before = file.metadata().unwrap().accessed().unwrap();
        for size in [3, 5, u64::MAX] {
            assert_eq!(read_cached(&path, size), None);
        }
        assert_eq!(file.metadata().unwrap().accessed().unwrap(), before);
        let link = dir.join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert_eq!(read_cached(&link, 4), None);
        data[SUM] ^= 1;
        std::fs::write(&path, data).unwrap();
        assert_eq!(read_cached(&path, 4), None);
    }

    #[test]
    fn cache_respects_the_root_reserve_even_for_a_large_inventory() {
        let limit = crate::space::ROOT.warn + SUM as u64 + 4;
        for (free, writes) in [
            (Err("unknown".to_string()), false),
            (Ok(limit - 1), false),
            (Ok(limit), true),
        ] {
            let dir = crate::testdir::TempDir::new("capacity");
            let body =
                cache_with_space(&dir, "test", 4, || Ok(b"data".to_vec()), |_| free).unwrap();
            assert_eq!(body, b"data");
            assert_eq!(dir.join(sha256_hex(b"test")).is_file(), writes);
        }
    }

    #[test]
    fn every_object_has_one_home_and_strangers_are_left_alone() {
        let pack = format!("{}.pack", "a".repeat(32));
        let run = "20261211-000003-123456ab";
        let place = |key: &str| match home(key) {
            Home::Store => "store".to_owned(),
            Home::Test(r) => format!("test {r}"),
            Home::Workstation(r) => format!("workstation {r}"),
            Home::Other(t) => format!("other {t}"),
        };
        for (key, want) in [
            (format!("airgap-store/packs/aa/{pack}"), "store"),
            ("airgap-store/config.json".into(), "store"),
            (
                format!("hosts/desk/packs/{pack}"),
                "workstation hosts/desk/",
            ),
            (
                format!("hosts/desk/runs/{run}/success.json"),
                "workstation hosts/desk/",
            ),
            (format!("hosts/desk/runs/{run}/other.json"), "other hosts"),
            ("hosts/desk/runs/latest/success.json".into(), "other hosts"),
            (
                format!("benchmarks/airgap/nvme/{}/packs/{pack}", "0".repeat(16)),
                "test benchmarks/airgap/nvme/0000000000000000/",
            ),
            (
                "benchmarks/airgap/nvme/notes.txt".into(),
                "other benchmarks",
            ),
            ("vcenter/backup.tar".into(), "other vcenter"),
            // Archives of the B2 destinations, whose sets share their files.
            (
                format!("airgap/1a2b3c4d/objects/{}", "a".repeat(64)),
                "other airgap",
            ),
            (
                format!(
                    "airgap/1a2b3c4d/commits/20261211-000003-123456abcdef/{:020}-{}.commit",
                    1,
                    "a".repeat(64)
                ),
                "other airgap",
            ),
            ("gitea/dump/packs/list.txt".into(), "other gitea"),
            ("readme".into(), "other Files outside any folder"),
        ] {
            assert_eq!(place(&key), want, "{key}");
        }
    }

    #[test]
    fn run_and_point_names_must_be_real_dates() {
        assert_eq!(
            run_time("20261211-000003-123456ab"),
            stamp_time("20261211-000003")
        );
        assert!(stamp_time("20261211-000003").is_some());
        for bad in [
            "20261211-000003",
            "20261211-000003-123456AB",
            "latest-123456ab",
        ] {
            assert_eq!(run_time(bad), None, "{bad}");
        }
    }
}
