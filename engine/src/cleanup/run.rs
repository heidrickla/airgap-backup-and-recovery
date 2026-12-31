//! Deletes what a person approved, and nothing else. Every run looks again before it acts,
//! keeps what is left in `queue.json`, and proves the result with a new listing.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::Value;

use super::b2::{Api, Deleted};
use super::follow::{dates, due_by_rule, recheck, users};
use super::scan::{Places, Source, scan};
use crate::cleanup_plan::{
    Backup, Choice, Ctx, Done, Evidence, Facts, File, Gone, HELD, Kind, Local, Lock, Plan, Queue,
    Receipt, Record, Rule, Stage, Stay, Step, Told, plan,
};
use crate::offsite::pool;
use crate::store::Repo;
use crate::util::{Res, append_jsonl, log, read_json, rfc3339, write_json_atomic};

const DELETES: usize = 8;
/// Files between two looks at the jobs, the servers and the clock.
const BATCH: usize = 100;
/// How far this server's clock may be from B2's.
const SKEW: i64 = 300;
pub(super) const HOLD_UNKNOWN: &str = "B2 did not say whether it is on legal hold, so it was treated as held. Use a key that may read legal holds (readFileLegalHolds).";
const LOCK_UNKNOWN: &str = "B2 did not say how long it is locked, so it was left alone.";
pub(super) const CHANGED: &str =
    "It changed in B2 after you approved this, so it stays. Look at the list again.";
const REUSED: &str = "A backup you are keeping uses it now, so it stays.";

pub struct Site<'a> {
    pub state: &'a Path,
    pub places: Places<'a>,
    pub open: &'a dyn Fn() -> Res<Repo>,
    pub retire: &'a dyn Fn(&mut Repo, &[String]) -> Res<Value>,
    pub mounted: &'a dyn Fn() -> Res<Vec<String>>,
    /// Points a job still has to copy somewhere.
    pub uncopied: &'a dyn Fn() -> Res<Vec<String>>,
    /// What the jobs cover and which systems there are, as of now.
    pub facts: &'a dyn Fn() -> Res<Facts>,
    pub now: &'a dyn Fn() -> i64,
}

/// Keys that may delete, each asked only about the buckets it reaches.
pub type Keys = [Api];

pub struct Asked<'a> {
    pub id: &'a str,
    pub by: &'a str,
    /// Nobody could be asked for a key, so copies in B2 may wait for one.
    pub wait: bool,
}

impl Site<'_> {
    pub fn queue(&self) -> Res<Queue> {
        match read_json(&self.state.join("queue.json"))? {
            None => Ok(Queue::default()),
            Some(v) => serde_json::from_value(v).map_err(|e| {
                format!("The cleanup queue cannot be read ({e}). Nothing was deleted.")
            }),
        }
    }

    pub fn save(&self, q: &Queue) -> Res<()> {
        let v = serde_json::to_value(q).map_err(|e| e.to_string())?;
        write_json_atomic(&self.state.join("queue.json"), &v)
    }

    fn put(&self, r: &Record) -> Res<()> {
        let mut q = self.queue()?;
        q.records.retain(|x| x.id != r.id);
        if r.next().is_some() {
            q.records.push(r.clone());
        }
        self.save(&q)
    }

    pub fn look(&self) -> Res<Evidence> {
        let repo = (self.open)()?;
        let (mounted, uncopied) = ((self.mounted)()?, (self.uncopied)()?);
        let e = scan(
            &repo,
            (&mounted, &uncopied),
            &self.places,
            (self.now)(),
            &self.queue()?,
        )?;
        let v = serde_json::to_value(&e).map_err(|e| e.to_string())?;
        write_json_atomic(&self.state.join("evidence.json"), &v)?;
        Ok(e)
    }

    fn sources(&self) -> [Option<&Source>; 2] {
        [self.places.archive, self.places.image]
    }

    /// Refuses to go on when this server's clock and B2's disagree: a hold or an age would then
    /// seem to be over too early. Without B2 there is no other clock to ask.
    fn clock(&self) -> Res<()> {
        for s in self.sources().into_iter().flatten() {
            let theirs = s.api.time().ok_or(
                "B2 did not say what time it is, so this server's clock could not be checked.",
            )?;
            let off = (self.now)() - theirs;
            if off.abs() > SKEW {
                let (n, unit) = match off.abs() {
                    s @ 0..7_200 => (s / 60, "minutes"),
                    s @ 7_200..172_800 => (s / 3_600, "hours"),
                    s => (s / 86_400, "days"),
                };
                let way = if off > 0 { "ahead of" } else { "behind" };
                return Err(format!(
                    "This server's clock is {n} {unit} {way} B2's, so Airgap cannot tell which locks and holds have ended. Set the clock."
                ));
            }
        }
        Ok(())
    }

    /// The key to delete with in this bucket, or what is wrong with the ones there are.
    pub fn key<'k>(&self, keys: &'k Keys, bucket: &str) -> Res<&'k Api> {
        let source = named(self.sources(), bucket).ok_or_else(|| {
            format!("This server no longer has a key that reads the bucket {bucket}.")
        })?;
        let reach = |k: &&Api| k.covers(&source.bucket);
        let Some(key) = keys
            .iter()
            .filter(reach)
            .find(|k| k.can("deleteFiles") && k.can("listFiles"))
        else {
            return Err(match keys.iter().find(reach) {
                Some(_) => format!(
                    "This key may not delete files in {bucket}. Make one in Backblaze that may list and delete files there."
                ),
                None if keys.is_empty() => {
                    format!("Deleting from {bucket} needs a B2 key that may delete files there.")
                }
                None => format!(
                    "This key does not reach the whole bucket {bucket}. Make one for that bucket, without a file name prefix."
                ),
            });
        };
        if source.bucket.locks != Some(false)
            && !key.can("readFileLegalHolds")
            && !source.api.can("readFileLegalHolds")
        {
            return Err(format!(
                "Neither this key nor the stored one may read legal holds in {bucket}, so nothing can be deleted safely. Make the key with permission to read file legal holds and file retentions (readFileLegalHolds, readFileRetentions)."
            ));
        }
        Ok(key)
    }
}

fn named<'a>(sources: [Option<&'a Source>; 2], bucket: &str) -> Option<&'a Source> {
    sources
        .into_iter()
        .flatten()
        .find(|s| s.bucket.name == bucket)
}

fn keep(done: &mut Done, why: &str, bytes: u64) {
    match done.kept.iter_mut().find(|s| s.why == why) {
        Some(s) => s.bytes += bytes,
        None => done.kept.push(Stay {
            why: why.into(),
            bytes,
        }),
    }
}

/// The approved deletion: refused unless everything it rested on is still exactly so.
pub fn remove(
    site: &Site<'_>,
    asked: &Asked<'_>,
    ids: &BTreeSet<String>,
    digest: &str,
    confirm: &str,
    keys: &Keys,
) -> Res<Record> {
    let e = site.look()?;
    site.clock()
        .map_err(|why| format!("Nothing was deleted. {why}"))?;
    let plan = plan(&e, &(site.facts)()?, (site.now)(), ids)?;
    if plan.digest != digest {
        return Err("Something changed since you reviewed this: a backup, a lock date or a job. Nothing was deleted. Look at the list again.".into());
    }
    if confirm != plan.confirm {
        return Err(format!(
            "Type {} exactly to confirm. Nothing was deleted.",
            plan.confirm
        ));
    }
    for bucket in plan.buckets(true) {
        if !asked.wait {
            site.key(keys, bucket)?;
        }
    }
    if site
        .queue()?
        .records
        .iter()
        .flat_map(|r| &r.choices)
        .any(|c| ids.contains(&c.id))
    {
        return Err(
            "Some of these are already waiting to be removed. Cancel that first to change it."
                .into(),
        );
    }
    let mut r = record(asked.id, asked.by, None, (site.now)(), plan);
    site.put(&r)?;
    advance(site, &mut r, e, keys)?;
    Ok(r)
}

/// The approved plan as the queue keeps it.
pub(super) fn record(id: &str, by: &str, rule: Option<&Rule>, now: i64, plan: Plan) -> Record {
    Record {
        id: id.into(),
        by: by.into(),
        at: now,
        rule: rule.map(|r| r.name.clone()),
        scope: rule.map(|r| r.scope.clone()),
        about: plan.choices.iter().map(|c| c.system.clone()).collect(),
        choices: plan.choices,
        steps: plan.steps,
        done: Default::default(),
        note: None,
        checked: None,
        told: Default::default(),
    }
}

/// Backups that turned out to stay leave the record with everything else of theirs, so data
/// only they use stays too.
fn drop_choices(r: &mut Record, stay: &BTreeSet<String>) {
    r.choices.retain(|c| !stay.contains(&c.id));
    r.steps
        .retain(|s| s.of.as_ref().is_none_or(|id| !stay.contains(id)));
}

fn waits(why: &str) -> String {
    format!("This is waiting. {why} Airgap tries again later.")
}

/// Asked before each system's deletions and between long batches: somebody may have put a system
/// back into a job meanwhile. What must stay now leaves the record; an error stops the run.
fn still_allowed(site: &Site<'_>, r: &mut Record, e: &Evidence) -> Result<(), String> {
    let f = site
        .clock()
        .and_then(|()| (site.facts)())
        .map_err(|why| waits(&why))?;
    let ctx = Ctx::new(e, &f, (site.now)());
    let mut stay = BTreeSet::new();
    for c in &r.choices {
        let lead = |s: &Step| s.stage == Stage::Lead && s.of.as_ref() == Some(&c.id);
        // What is no longer usable protects nobody, and the rest of it is only in the way.
        if c.local.is_none() && !r.steps.iter().any(lead) {
            continue;
        }
        match recheck(&ctx, c) {
            Some(b) if b.passing => return Err(waits(&b.why)),
            Some(b) => {
                stay.insert(c.id.clone());
                keep(&mut r.done, &format!("{}: {}", c.system, b.why), 0);
            }
            None => {}
        }
    }
    drop_choices(r, &stay);
    Ok(())
}

fn gone(f: &File, id: &str) -> Option<Gone> {
    f.versions.iter().find(|v| v.id == id).map(|v| Gone {
        bucket: f.bucket.clone(),
        key: f.key.clone(),
        version: v.id.clone(),
        bytes: v.bytes,
    })
}

/// Brings what is left in line with a fresh list: dates, versions already gone, and files that
/// may not go any more.
/// `false` when the whole record has to wait for something that can pass.
fn refresh(r: &mut Record, e: &Evidence, f: &Facts, now: i64) -> bool {
    let ctx = Ctx::new(e, f, now);
    let mut checks: Vec<_> = r.choices.iter().map(|c| recheck(&ctx, c)).collect();
    if let Some(b) = checks.iter().flatten().find(|b| b.passing) {
        r.note = Some(waits(&b.why));
        return false;
    }
    let mut out = BTreeSet::new();
    let done = &mut r.done;
    r.choices.retain(|c| match checks.remove(0) {
        None => true,
        Some(b) => {
            out.insert(c.id.clone());
            keep(done, &format!("{}: {}", c.system, b.why), 0);
            false
        }
    });
    let here: BTreeSet<&str> = e
        .repos
        .iter()
        .flat_map(|x| &x.units)
        .filter(|u| u.local.is_some())
        .map(|u| u.id.as_str())
        .collect();
    for c in &mut r.choices {
        // Gone from here although no run saved that: one was interrupted just after.
        if c.local.is_some() && !here.contains(c.id.as_str()) {
            c.local = None;
            if !r.done.local.contains(&c.name) {
                r.done.local.push(c.name.clone());
            }
        }
    }
    let ids: BTreeSet<String> = r.choices.iter().map(|c| c.id.clone()).collect();
    let dates = dates(e, f, now, &ids);
    let mut extended = 0;
    let mut stay = BTreeSet::new();
    let mut lead = |s: &Step| {
        if s.stage == Stage::Lead {
            stay.extend(s.of.clone());
        }
        false
    };
    let done = &mut r.done;
    r.steps.retain_mut(|s| {
        if s.of.as_ref().is_some_and(|id| out.contains(id)) {
            return false;
        }
        let key = (s.file.bucket.clone(), s.file.key.clone());
        // A bucket nobody could list says nothing about its files.
        let Some(there) = e.listed.get(&s.file.bucket) else {
            return true;
        };
        let Some(fresh) = there.get(&s.file.key) else {
            done.removed
                .extend(s.file.versions.iter().filter_map(|v| gone(&s.file, &v.id)));
            return false;
        };
        let known = |id: &str| s.file.versions.iter().any(|v| v.id == id);
        if !fresh.versions.iter().all(|v| known(&v.id)) {
            keep(done, CHANGED, fresh.bytes());
            return lead(s);
        }
        let left = |id: &str| fresh.versions.iter().any(|v| v.id == id);
        done.removed.extend(
            s.file
                .versions
                .iter()
                .filter(|v| !left(&v.id))
                .filter_map(|v| gone(&s.file, &v.id)),
        );
        match fresh.free_at(now) {
            Ok(own) => {
                let at = dates.get(&key).copied().unwrap_or(own).max(own);
                extended += u32::from(at > s.at.max(now));
                s.file = fresh.clone();
                s.at = at;
                true
            }
            Err(why) => {
                keep(done, why, fresh.bytes());
                lead(s)
            }
        }
    });
    drop_choices(r, &stay);
    r.note = (extended > 0).then(|| {
        format!("{extended} files are locked for longer than when this was approved. They stay until the new date.")
    });
    true
}

enum Outcome {
    Gone(Vec<Gone>),
    Later(i64),
    Keep(&'static str),
    Failed(Vec<Gone>, String),
}

/// Reads this one file's versions, locks and holds again, then deletes the approved versions,
/// oldest first.
fn delete(sources: [Option<&Source>; 2], key: &Api, s: &Step, now: i64) -> Outcome {
    let failed = |e| Outcome::Failed(Vec::new(), e);
    let Some(source) = named(sources, &s.file.bucket) else {
        return failed("its bucket is no longer configured".into());
    };
    let mut fresh = match key.look(&source.bucket, &s.file.key) {
        Ok(Some(f)) => f,
        Ok(None) => {
            return Outcome::Gone(
                s.file
                    .versions
                    .iter()
                    .filter_map(|v| gone(&s.file, &v.id))
                    .collect(),
            );
        }
        Err(e) => return failed(e),
    };
    let ids = |f: &File| {
        f.versions
            .iter()
            .map(|v| v.id.clone())
            .collect::<BTreeSet<_>>()
    };
    if !ids(&fresh).is_subset(&ids(&s.file)) {
        return Outcome::Keep(CHANGED);
    }
    if fresh
        .versions
        .iter()
        .any(|v| v.hold.is_none() || v.lock == Lock::Unknown)
    {
        // What the delete key may not read, the stored key may.
        let stored = match source.api.look(&source.bucket, &s.file.key) {
            Ok(f) => f,
            Err(e) => return failed(e),
        };
        for v in &mut fresh.versions {
            let Some(o) = stored
                .iter()
                .flat_map(|f| &f.versions)
                .find(|o| o.id == v.id)
            else {
                continue;
            };
            v.hold = v.hold.or(o.hold);
            if v.lock == Lock::Unknown {
                v.lock = o.lock;
            }
        }
    }
    if fresh.versions.iter().any(|v| v.hold.is_none()) {
        return Outcome::Keep(HOLD_UNKNOWN);
    }
    match fresh.free_at(now) {
        Err(why) => return Outcome::Keep(if why == HELD { HELD } else { LOCK_UNKNOWN }),
        Ok(at) if at > now => return Outcome::Later(at),
        Ok(_) => {}
    }
    let mut out = Vec::new();
    for v in &fresh.versions {
        match key.delete(&s.file.key, &v.id) {
            Ok(Deleted::Now | Deleted::Already) => out.extend(gone(&s.file, &v.id)),
            Err(e) => return Outcome::Failed(out, e),
        }
    }
    Outcome::Gone(out)
}

/// The writer does not share this server's GC lock. Check the run records,
/// including start.json, and every dependency before each removal batch.
/// Only the versions already removed by this request may have disappeared.
pub(super) fn check_writers(site: &Site<'_>, r: &Record, e: &Evidence, batch: &[Step]) -> Res<()> {
    let Some(source) = site.places.archive else {
        return Ok(());
    };
    let bucket = &source.bucket;
    let roots: BTreeSet<_> = batch
        .iter()
        .filter(|s| s.file.bucket == bucket.name)
        .filter_map(|s| super::scan::workstation_root(&s.file.key))
        .collect();
    for root in roots {
        let repo = e
            .repos
            .iter()
            .find(|p| p.id == root && p.bucket.as_ref() == Some(&bucket.name))
            .ok_or("The workstation recovery map is missing. Check again.")?;
        if let Some(why) = &repo.blocked {
            return Err(why.clone());
        }
        if !repo.units.iter().any(|u| {
            u.good && u.kind == Kind::Workstation && !r.choices.iter().any(|c| c.id == u.id)
        }) {
            return Err("No complete workstation backup would remain. Make a new backup before removing these files.".into());
        }
        let before = e
            .listed
            .get(&bucket.name)
            .ok_or("The workstation inventory is missing. Check again.")?;
        let mut expected = BTreeMap::new();
        for (key, file) in before
            .range(root.clone()..)
            .take_while(|(k, _)| k.starts_with(&root))
        {
            for v in &file.versions {
                expected.insert((key.as_str(), v.id.as_str()), v);
            }
        }
        for gone in &r.done.removed {
            if gone.bucket == bucket.name {
                expected.remove(&(gone.key.as_str(), gone.version.as_str()));
            }
        }
        let fresh = source
            .api
            .versions(bucket, (!root.is_empty()).then_some(root.as_str()))?;
        // An earlier attempt may have deleted the approved completion version.
        // A retry must not remove metadata from a newly published point.
        for step in batch.iter().filter(|s| s.stage == Stage::Rest) {
            let (run, _) = step.file.key.rsplit_once('/').ok_or("Missing run folder")?;
            let key = format!("{run}/success.json");
            if fresh.iter().any(|f| f.key == key) {
                return Err("A workstation completion record reappeared. Keep its recovery files and check again.".into());
            }
        }
        let unchanged = fresh.iter().all(|f| {
            f.versions
                .iter()
                .all(|v| expected.remove(&(f.key.as_str(), v.id.as_str())) == Some(v))
        });
        if !unchanged || !expected.is_empty() {
            return Err("The workstation backup list changed. Wait for active backups to finish and check again.".into());
        }
    }
    Ok(())
}

/// Deletes the due steps `pick` accepts, one system after another and its oldest backup first.
/// `Ok(Err(..))` says why it stopped before the end.
fn delete_all(
    site: &Site<'_>,
    r: &mut Record,
    e: &Evidence,
    keys: &Keys,
    pick: impl Fn(&Step) -> bool,
) -> Res<Result<(), String>> {
    let now = (site.now)();
    let order: BTreeMap<String, (String, i64)> = r
        .choices
        .iter()
        .map(|c| (c.id.clone(), (c.system.clone(), c.time)))
        .collect();
    let of = |s: &Step| s.of.as_ref().and_then(|id| order.get(id));
    let mut due: Vec<Step> = r
        .steps
        .iter()
        .filter(|s| s.at <= now && pick(s))
        .cloned()
        .collect();
    due.sort_by_key(|s| of(s));
    for system in due.chunk_by(|a, b| of(a).map(|o| &o.0) == of(b).map(|o| &o.0)) {
        for batch in system.chunks(BATCH) {
            if let Err(why) = still_allowed(site, r, e) {
                site.put(r)?;
                return Ok(Err(why));
            }
            if let Err(why) = check_writers(site, r, e, batch) {
                return Ok(Err(waits(&why)));
            }
            delete_batch(site, r, keys, batch, now)?;
        }
    }
    Ok(Ok(()))
}

/// Saves what it did, so a crash loses no more than a receipt line.
fn delete_batch(site: &Site<'_>, r: &mut Record, keys: &Keys, batch: &[Step], now: i64) -> Res<()> {
    let mut ready = Vec::new();
    for s in batch.iter().filter(|s| r.steps.contains(s)) {
        match site.key(keys, &s.file.bucket) {
            Ok(key) => ready.push((key, s)),
            Err(why) => r.note = Some(why),
        }
    }
    let mut stay = BTreeSet::new();
    let sources = site.sources();
    pool(
        &ready,
        DELETES,
        |(key, s)| delete(sources, key, s, now),
        |(_, s), outcome| {
            let mine = |x: &Step| x.file.bucket == s.file.bucket && x.file.key == s.file.key;
            match outcome {
                Outcome::Gone(gone) => {
                    r.done.removed.extend(gone);
                    r.steps.retain(|x| !mine(x));
                }
                Outcome::Keep(why) => {
                    keep(&mut r.done, why, s.file.bytes());
                    r.steps.retain(|x| !mine(x));
                    if s.stage == Stage::Lead {
                        stay.extend(s.of.clone());
                    }
                }
                Outcome::Later(at) => {
                    r.note = Some(format!(
                        "A lock was made longer. That file stays until {}.",
                        rfc3339(at as u64)
                    ));
                    r.steps
                        .iter_mut()
                        .filter(|x| mine(x))
                        .for_each(|x| x.at = at);
                }
                Outcome::Failed(gone, why) => {
                    for x in r.steps.iter_mut().filter(|x| mine(x)) {
                        x.file
                            .versions
                            .retain(|v| gone.iter().all(|g| g.version != v.id));
                    }
                    r.done.removed.extend(gone);
                    r.note = Some(format!(
                        "Some files could not be deleted ({why}). Airgap tries again later."
                    ));
                }
            }
            Ok(())
        },
    )?;
    log(&format!(
        "cleanup: {} files, {} left",
        ready.len(),
        r.steps.len()
    ));
    drop_choices(r, &stay);
    site.put(r)
}

/// Removes the copies on this server, one system after another. True when any went.
fn retire(site: &Site<'_>, r: &mut Record, e: &Evidence) -> Res<(bool, Result<(), String>)> {
    let now = (site.now)();
    let mut systems = BTreeMap::<String, Vec<(String, String)>>::new();
    for u in e.repos.iter().flat_map(|x| &x.units) {
        let over = |l: &Local| l.hold.is_none_or(|t| t <= now);
        if u.local.as_ref().is_some_and(over)
            && let Some(c) = r.choices.iter().find(|c| c.id == u.id)
        {
            let backups = systems.entry(c.system.clone()).or_default();
            backups.push((u.id.clone(), u.name.clone()));
        }
    }
    let mut any = false;
    for backups in systems.into_values() {
        if let Err(why) = still_allowed(site, r, e) {
            return Ok((any, Err(why)));
        }
        let here: Vec<String> = backups
            .into_iter()
            .filter(|(id, _)| r.choices.iter().any(|c| c.id == *id))
            .map(|(_, name)| name)
            .collect();
        if here.is_empty() {
            continue;
        }
        let report = (site.retire)(&mut (site.open)()?, &here)?;
        let gc = &report["gc"];
        let why = gc["deferred"].as_str().or(gc["blocked"]["error"].as_str());
        if let Some(why) = why {
            return Ok((
                any,
                Err(format!(
                    "This server's copies have to go first, and that has to wait: {why}. Airgap tries again later."
                )),
            ));
        }
        let deleted = |n: &String| {
            report["deleted"]
                .as_array()
                .is_some_and(|d| d.iter().any(|x| x == n))
        };
        r.done
            .local
            .extend(here.iter().filter(|n| deleted(n)).cloned());
        r.done.local_freed += gc["bytes_freed"].as_u64().unwrap_or(0);
        site.put(r)?;
        any = true;
    }
    Ok((any, Ok(())))
}

/// The due files in B2: what makes a backup look usable first, its data last.
fn delete_remote(
    site: &Site<'_>,
    r: &mut Record,
    e: &mut Evidence,
    keys: &Keys,
) -> Res<Result<(), String>> {
    let now = (site.now)();
    let still_here: BTreeSet<String> = e
        .repos
        .iter()
        .flat_map(|x| &x.units)
        .filter(|u| u.local.is_some())
        .map(|u| u.id.clone())
        .collect();
    let away = |s: &Step| s.of.as_ref().is_none_or(|id| !still_here.contains(id));
    let lead = |s: &Step| s.stage == Stage::Lead && away(s);
    if let Err(why) = delete_all(site, r, e, keys, lead)? {
        return Ok(Err(why));
    }
    let leads: BTreeSet<Option<String>> = r
        .steps
        .iter()
        .filter(|s| s.stage == Stage::Lead)
        .map(|s| s.of.clone())
        .collect();
    let rest = |s: &Step| s.stage == Stage::Rest && away(s) && !leads.contains(&s.of);
    if let Err(why) = delete_all(site, r, e, keys, rest)? {
        return Ok(Err(why));
    }
    if !r
        .steps
        .iter()
        .any(|s| s.stage == Stage::Pack && s.at <= now)
    {
        return Ok(Ok(()));
    }
    // Only a new listing can say that no backup needs a pack any more.
    *e = site.look()?;
    let ready = free_packs(r, e);
    let pack = |s: &Step| s.stage == Stage::Pack && ready.contains(&s.file.key);
    delete_all(site, r, e, keys, pack)
}

/// Does everything that may be done now. A backup's copy here goes first, or the next offsite
/// copy would upload it again.
pub fn advance(site: &Site<'_>, r: &mut Record, mut e: Evidence, keys: &Keys) -> Res<Evidence> {
    let now = (site.now)();
    let f = match site.clock().and_then(|()| (site.facts)()) {
        Ok(f) => f,
        Err(why) => {
            r.note = Some(waits(&why));
            site.put(r)?;
            return Ok(e);
        }
    };
    if !refresh(r, &e, &f, now) {
        site.put(r)?;
        return Ok(e);
    }
    let (any, mut went) = retire(site, r, &e)?;
    if any {
        e = site.look()?;
        if went.is_ok() && !refresh(r, &e, &(site.facts)()?, now) {
            site.put(r)?;
            return Ok(e);
        }
    }
    if went.is_ok() && r.steps.iter().any(|s| s.at <= now) {
        went = delete_remote(site, r, &mut e, keys)?;
    }
    if let Err(why) = went {
        r.note = Some(why);
    }
    let mut proven = true;
    if r.untold() {
        // A run whose last listing fails keeps this record, and the next one writes the receipt.
        e = site.look()?;
        let back = r
            .done
            .removed
            .iter()
            .filter(|g| {
                let there = e.listed.get(&g.bucket).map(|files| files.get(&g.key));
                // Not listed at all is not proof either.
                there
                    .is_none_or(|f| f.is_some_and(|f| f.versions.iter().any(|v| v.id == g.version)))
            })
            .count();
        if back > 0 {
            proven = false;
            r.note = Some(format!(
                "B2 still lists {back} of the files this run deleted, or could not be asked. Check again in a while."
            ));
        }
    }
    r.checked = Some(now);
    tell(site, r, proven, false)?;
    site.put(r)?;
    Ok(e)
}

/// Packs of this record no listed backup needs and this server no longer holds. One a kept
/// backup uses now leaves the record; one a queued backup still needs waits for it.
fn free_packs(r: &mut Record, e: &Evidence) -> BTreeSet<String> {
    let mine: BTreeSet<&str> = r.choices.iter().map(|c| c.id.as_str()).collect();
    let mut free = BTreeSet::new();
    let mut reused = BTreeSet::new();
    for repo in &e.repos {
        let users = users(repo);
        for p in &repo.packs {
            let Some(file) = &p.remote else { continue };
            match users.get(p.name.as_str()) {
                Some(u) if !u.is_subset(&mine) => {
                    reused.insert(file.key.clone());
                }
                Some(_) => {}
                None if p.local.is_some() || repo.blocked.is_some() => {}
                None => {
                    free.insert(file.key.clone());
                }
            }
        }
    }
    let done = &mut r.done;
    r.steps.retain(|s| {
        let stays = s.stage == Stage::Pack && reused.contains(&s.file.key);
        if stays {
            keep(done, REUSED, s.file.bytes());
        }
        !stays
    });
    free
}

/// Backups of which nothing that made them usable is left, here or in B2.
fn removed(r: &Record) -> impl Iterator<Item = &Choice> {
    r.choices.iter().filter(|c| {
        let lead = |s: &Step| s.stage == Stage::Lead && s.of.as_ref() == Some(&c.id);
        c.kind != Kind::Loose && c.local.is_none() && !r.steps.iter().any(lead)
    })
}

/// Writes a receipt for what no receipt has yet.
fn tell(site: &Site<'_>, r: &mut Record, proven: bool, cancelled: bool) -> Res<()> {
    if !r.untold() && !cancelled {
        return Ok(());
    }
    let mut done = r.done.clone();
    done.removed.drain(..r.told.removed);
    done.local.drain(..r.told.local);
    done.local_freed -= r.told.local_freed;
    let new: Vec<_> = removed(r)
        .filter(|c| !r.told.backups.contains(&c.id))
        .cloned()
        .collect();
    let mut backups = std::mem::take(&mut r.told.backups);
    backups.extend(new.iter().map(|c| c.id.clone()));
    r.told = Told {
        removed: r.done.removed.len(),
        local: r.done.local.len(),
        local_freed: r.done.local_freed,
        kept: r.done.kept.clone(),
        backups,
    };
    let line = Receipt {
        id: r.id.clone(),
        by: r.by.clone(),
        rule: r.rule.clone(),
        at: (site.now)(),
        systems: r.systems().into_iter().map(str::to_owned).collect(),
        backups: new
            .into_iter()
            .map(|c| Backup {
                system: c.system,
                time: c.time,
            })
            .collect(),
        freed: done.freed(),
        done,
        left: r.later(),
        proven,
        note: r.note.clone(),
        cancelled,
    };
    append_jsonl(
        &site.state.join("receipts.jsonl"),
        &serde_json::to_value(line).map_err(|e| e.to_string())?,
    )
}

/// Queued files whose own lock has ended, then the standing rules once a day.
pub fn due(site: &Site<'_>, asked: &Asked<'_>, keys: &Keys) -> Res<Vec<String>> {
    let now = (site.now)();
    let mut said = Vec::new();
    let q = site.queue()?;
    if !q.due(now) && q.rules_note.is_none() {
        return Ok(said);
    }
    let mut e = site.look()?;
    for mut r in site.queue()?.records {
        if r.next().is_some_and(|t| t > now) {
            continue;
        }
        let before = r.done.freed();
        e = advance(site, &mut r, e, keys)?;
        said.push(sentence(&r, r.done.freed() - before));
    }
    let q = site.queue()?;
    if let Err(why) = site.clock() {
        // Not noted as checked: a wrong date there would hold the rules back later.
        if !q.rules.is_empty() {
            let mut q = q;
            q.rules_note = Some(format!("The rules did not run. {why}"));
            site.save(&q)?;
        }
        said.push(why);
        return Ok(said);
    }
    let mut note = None;
    for (n, rule) in q.rules.iter().enumerate() {
        let waiting: BTreeSet<String> = site
            .queue()?
            .records
            .iter()
            .flat_map(|r| r.choices.iter().map(|c| c.id.clone()))
            .collect();
        let f = (site.facts)()?;
        let mut ids = due_by_rule(&e, &f, now, rule);
        ids.retain(|id| !waiting.contains(id));
        if ids.is_empty() {
            continue;
        }
        let plan = plan(&e, &f, now, &ids)?;
        if let Some(why) = plan
            .buckets(true)
            .into_iter()
            .find_map(|b| site.key(keys, b).err())
        {
            note = Some(format!("The rule for {} did not run. {why}", rule.name));
            continue;
        }
        let id = format!("{}-rule-{n}", asked.id);
        let mut r = record(&id, &rule.by, Some(rule), now, plan);
        site.put(&r)?;
        e = advance(site, &mut r, e, keys)?;
        said.push(sentence(&r, r.done.freed()));
    }
    let mut q = site.queue()?;
    q.rules_checked = Some(now);
    q.rules_note = note;
    site.save(&q)?;
    Ok(said)
}

pub fn cancel(site: &Site<'_>, id: &str) -> Res<()> {
    let mut q = site.queue()?;
    let at = q
        .records
        .iter()
        .position(|r| r.id == id)
        .ok_or("That removal is already finished or cancelled.")?;
    let mut r = q.records.remove(at);
    tell(site, &mut r, true, true)?;
    site.save(&q)
}

pub fn set_rule(site: &Site<'_>, asked: &Asked<'_>, scope: &str, days: u32) -> Res<String> {
    let v = read_json(&site.state.join("evidence.json"))?.ok_or("Choose Check again first.")?;
    let e: Evidence = serde_json::from_value(v).map_err(|_| "Choose Check again first.")?;
    let name = Ctx::new(&e, &(site.facts)()?, (site.now)()).rule_name(scope)?;
    let mut q = site.queue()?;
    q.rules.retain(|r| r.scope != scope);
    q.rules.push(Rule {
        scope: scope.into(),
        name: name.clone(),
        days,
        by: asked.by.into(),
        at: (site.now)(),
    });
    q.rules_checked = None;
    site.save(&q)?;
    Ok(name)
}

/// Ends a rule and whatever it queued.
pub fn unset_rule(site: &Site<'_>, scope: &str) -> Res<()> {
    let mut q = site.queue()?;
    let n = q.rules.len();
    q.rules.retain(|r| r.scope != scope);
    if q.rules.len() == n {
        return Err("That rule is already off.".into());
    }
    let (mine, others): (Vec<_>, Vec<_>) = q
        .records
        .into_iter()
        .partition(|r| r.scope.as_deref() == Some(scope));
    q.records = others;
    for mut r in mine {
        tell(site, &mut r, true, true)?;
    }
    site.save(&q)
}

fn size(b: u64) -> String {
    match b {
        0..1_000_000 => format!("{} kB", b.div_ceil(1000)),
        1_000_000..1_000_000_000 => format!("{:.0} MB", b as f64 / 1e6),
        _ => format!("{:.1} GB", b as f64 / 1e9),
    }
}

/// What one run did, for the activity list.
pub fn sentence(r: &Record, freed: u64) -> String {
    let who = match r.systems().len() {
        1 => r.systems().first().copied().unwrap_or_default().to_owned(),
        n => format!("{n} systems"),
    };
    let mut out = format!("{who}: {} freed.", size(freed));
    if let (Some(next), left) = (r.later().first(), r.later().iter().map(|l| l.bytes).sum()) {
        out += &match next.at {
            0 => format!(" {} still to remove.", size(left)),
            t => format!(
                " {} more once their locks end, from {}.",
                size(left),
                &rfc3339(t as u64)[..10]
            ),
        };
    }
    if !r.done.kept.is_empty() {
        let bytes = r.done.kept.iter().map(|k| k.bytes).sum();
        out += &format!(" {} stays after all: {}", size(bytes), r.done.kept[0].why);
    }
    if let Some(note) = &r.note {
        out += &format!(" {note}");
    }
    out
}
