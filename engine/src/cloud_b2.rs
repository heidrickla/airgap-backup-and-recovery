//! Independent, version-pinned B2 archives of the encrypted repository.

use crate::copies::LOCK_DAYS;
use crate::hash::Id;
use crate::offsite::{
    self, digest,
    s3::{self, Body, Client, Response, xml_tag, xml_unescape},
    sigv4::sha256_hex,
};
use crate::operation_lock::OperationLock;
use crate::store::{
    Config, Repo,
    crypto::{Keys, load_key, random, to_hex},
    snapshot,
};
use crate::util::{self, Res};
use crate::workspace::Workspace;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions};
use std::io::{Read, Seek, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

#[cfg(test)]
mod mock;
#[cfg(test)]
mod points_tests;
pub(crate) mod setup;

const DAY: u64 = 86_400;
/// Everything the archive writes sits in this folder under the profile's prefix.
const ARCHIVE_DIR: &str = "archive-v1/";
const MAX_COMMIT: u64 = 16 << 20;
const MAX_OBJECT: u64 = 5_000_000_000;
const CHUNK: u64 = 8 << 20;
const MAX_ENTRIES: usize = 100_000;
const RECENT_SETS: usize = 100;
/// The most points one set takes. The rest wait for the next copy.
const MAX_POINTS: usize = 256;
/// How often a copy of a job's points writes down what is already in B2.
const CHECKPOINT: Duration = Duration::from_secs(60);
/// A copy holds off cleanup, and a backup waits for its cleanup, so a long copy stops after
/// this time with its uploads written down and goes on in the next call.
const TURN: Duration = Duration::from_secs(3600);
const TURN_OVER: &str = "the copy's turn is over";
const STAGE_MARKER: &str = ".airgap-stage-work";
const STAGE_WORK: &[u8] = b"airgap-b2-stage-work-v1\n";

/// How long the files of a set are locked. A set has one end, and every file it needs is locked at
/// least until then, its commit and what an earlier set uploaded included.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Term {
    /// Days from the copy to the end of its set.
    set: u64,
    /// Days a file is locked for when it has less left than the set needs. The difference saves a
    /// daily set from extending every file every day.
    renew: u64,
}

/// For what a person was told: each job's copies, and all copies in a bucket connected in the
/// Console.
const PROMISED: Term = Term {
    set: LOCK_DAYS,
    renew: LOCK_DAYS + 7,
};
/// For copies of the whole store to a bucket that the site file names.
const SITE: Term = Term { set: 14, renew: 30 };

impl Term {
    fn end(self, now: u64) -> u64 {
        now + self.set * DAY
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    credential: String,
    prefix: String,
}

impl Profile {
    fn read(value: &Value) -> Res<Self> {
        let profile: Self =
            serde_json::from_value(value.clone()).map_err(|_| "invalid B2 archive profile")?;
        // The site file's logins are named B2_*. A bucket connected in the Console has the login
        // named after its id.
        if !(profile.credential.starts_with("B2_") || profile.connected())
            || profile.credential.len() > 64
            || !profile
                .credential
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            || profile.prefix.len() > 180
            || !offsite::valid_prefix(&profile.prefix)
            || profile.prefix.starts_with(offsite::DEFAULT_PREFIX)
        {
            return Err(
                "B2 archive needs a credential family and a separate safe prefix ending in /"
                    .into(),
            );
        }
        Ok(profile)
    }

    fn connected(&self) -> bool {
        self.credential.strip_prefix("DST_").is_some_and(|id| {
            id.len() == 8
                && id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))
        })
    }

    fn term(&self) -> Term {
        if self.connected() { PROMISED } else { SITE }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    path: String,
    size: u64,
    sha256: String,
    version: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Commit {
    schema: u32,
    id: String,
    created: u64,
    repo_id: String,
    objects: Vec<Entry>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Fingerprint {
    size: u64,
    device: u64,
    inode: u64,
    changed: (i64, i64),
    modified: (i64, i64),
}

impl Fingerprint {
    fn read(meta: &Metadata) -> Res<Self> {
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_OBJECT {
            return Err("archive input is not a supported regular repository file".into());
        }
        Ok(Self {
            size: meta.len(),
            device: meta.dev(),
            inode: meta.ino(),
            changed: (meta.ctime(), meta.ctime_nsec()),
            modified: (meta.mtime(), meta.mtime_nsec()),
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    local: Fingerprint,
    remote: Entry,
    retain_until: u64,
    /// Every chunk of a pack was read and checked in the bytes that are in B2.
    #[serde(default)]
    checked: bool,
}

/// Reads and checks a file before it goes to B2: its digest and whether all of it is good, or
/// nothing when a part that a point needs is damaged.
type Examine<'a> =
    dyn Fn(&offsite::Local, &File) -> Res<Option<(digest::FileDigest, bool)>> + Sync + 'a;

struct Archive {
    client: Client,
    prefix: String,
    cache: PathBuf,
    /// For copies of the whole store.
    term: Term,
}

struct Marker {
    created: u64,
    key: String,
    sha256: String,
    bytes: u64,
}

/// Copies only the named points, and the packs they need, as one set of their own. Asked again
/// for a set that is there, it checks that set and answers for it.
pub fn copy_points(profile: &Value, set: &str, points: &[&str]) -> Res<Value> {
    if !valid_set(set) {
        return Err("Invalid name for the set of copies.".into());
    }
    if points.is_empty()
        || points.len() > MAX_POINTS
        || points
            .iter()
            .any(|name| snapshot::split_name(name).is_none())
    {
        return Err(format!("name 1 to {MAX_POINTS} recovery points to copy"));
    }
    Archive::open(&Profile::read(profile)?, true, false)?.copy_points(set, points)
}

pub fn run(
    operation: &str,
    profile: &Value,
    set: Option<&str>,
    destination: Option<&Path>,
) -> Res<Value> {
    let profile = Profile::read(profile)?;
    if !matches!(
        operation,
        "test" | "audit" | "copy" | "list" | "recent" | "status" | "stage"
    ) || set.is_some_and(|id| !valid_set(id))
        || (matches!(operation, "status" | "stage") && set.is_none())
        || (operation == "stage") != destination.is_some()
        || (matches!(operation, "test" | "audit" | "list" | "recent") && set.is_some())
    {
        return Err("invalid B2 archive operation, set or destination".into());
    }
    let archive = Archive::open(
        &profile,
        matches!(operation, "copy" | "audit"),
        operation == "audit",
    )?;
    match operation {
        "test" => {
            archive.require_lock()?;
            archive.markers(None)?;
            Ok(json!({"status":"available"}))
        }
        "audit" => archive.audit(),
        "copy" => archive.copy(set),
        "list" | "recent" => Ok(list_reply(archive.markers(None)?, operation == "recent")),
        "status" | "stage" => {
            let id = set.ok_or("archive set required")?;
            let marker = archive
                .markers(Some(id))?
                .remove(id)
                .ok_or("B2 archive set not found")?;
            let master = master()?;
            let commit = archive.read_commit(id, &marker, &master)?;
            if let Some(destination) = destination {
                archive.stage(&commit, destination)
            } else {
                archive.status(&commit)
            }
        }
        _ => unreachable!(),
    }
}

fn list_reply(markers: BTreeMap<String, Marker>, recent: bool) -> Value {
    let mut sets: Vec<_> = markers.into_iter().collect();
    sets.sort_by(|a, b| b.1.created.cmp(&a.1.created).then_with(|| a.0.cmp(&b.0)));
    let truncated = recent && sets.len() > RECENT_SETS;
    if truncated {
        sets.truncate(RECENT_SETS);
    }
    let sets: Vec<_> = sets
        .into_iter()
        .map(|(id, marker)| json!({"id":id,"created":marker.created}))
        .collect();
    json!({"sets":sets,"truncated":truncated})
}

impl Archive {
    fn open(profile: &Profile, write: bool, audit: bool) -> Res<Self> {
        let vars = util::read_credentials(crate::paths::CREDS_ENV)?;
        let get = |suffix| {
            let name = format!("{}_{suffix}", profile.credential);
            vars.get(&name)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("{name} is not provisioned"))
        };
        let (key_id, secret, bucket) = (get("KEY_ID")?, get("APP_KEY")?, get("BUCKET")?);
        let endpoint = s3::b2_s3_endpoint(key_id, secret)?;
        let mut archive = Self::connect(
            &endpoint,
            (key_id, secret),
            bucket,
            &profile.prefix,
            write,
            audit,
        )?;
        archive.term = profile.term();
        Ok(archive)
    }

    fn connect(
        endpoint: &str,
        (key_id, secret): (&str, &str),
        bucket: &str,
        profile_prefix: &str,
        write: bool,
        audit: bool,
    ) -> Res<Self> {
        let fixture = cfg!(test) && endpoint.starts_with("http://127.0.0.1:");
        let host = endpoint.strip_prefix("https://").filter(|host| {
            host.starts_with("s3.")
                && host.ends_with(".backblazeb2.com")
                && host
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
        });
        if host.is_none() && !fixture {
            return Err("B2 returned an unsupported S3 endpoint".into());
        }
        let client = Client::new(endpoint, bucket, key_id, secret)?;
        let prefix = format!("{profile_prefix}{ARCHIVE_DIR}");
        let account = client.authorize_account()?;
        check_authority(&account, bucket, &prefix, write)?;
        if audit && !hardened_writer(&account, profile_prefix, &prefix) {
            return Err("Use a B2 writer key bound to the archive prefix with only backup and readback capabilities.".into());
        }
        let identity = sha256_hex(format!("{endpoint}\0{bucket}\0{prefix}").as_bytes());
        Ok(Self {
            client: client.with_pooled_reads(),
            prefix,
            cache: Path::new(crate::paths::STATE_DIR).join(format!("cloud-b2-{identity}.json")),
            term: SITE,
        })
    }

    fn require_lock(&self) -> Res<()> {
        if self.client.lock_state() == offsite::Lock::Enabled {
            Ok(())
        } else {
            Err("B2 archive requires an Object Lock bucket with readable lock configuration".into())
        }
    }

    fn audit(&self) -> Res<Value> {
        self.require_lock()?;
        let check = self.client.send(
            "GET",
            "",
            &[
                ("list-type", "2"),
                ("prefix", &self.prefix),
                ("max-keys", "1"),
            ],
            &[],
            Body::Empty,
        )?;
        require_status(&check, 200, "read archive prefix")?;
        Ok(json!({
            "object_lock_enabled": true, "restricted_writer_credential": true, "read_access": true,
            "configured_mode": "COMPLIANCE", "minimum_retention_days": self.term.set,
            "target_retention_days": self.term.renew, "object_retention_verified": false,
        }))
    }

    fn key(&self, sha256: &str) -> String {
        format!("{}objects/{sha256}", self.prefix)
    }

    fn markers(&self, id: Option<&str>) -> Res<BTreeMap<String, Marker>> {
        let root = format!("{}commits/", self.prefix);
        let prefix = match id {
            Some(id) => format!("{root}{id}/"),
            None => root.clone(),
        };
        let mut out = BTreeMap::new();
        let mut cursors = BTreeSet::new();
        let mut cursor: Option<String> = None;
        for _ in 0..200 {
            let mut query = vec![
                ("list-type", "2"),
                ("prefix", prefix.as_str()),
                ("max-keys", "1000"),
            ];
            if let Some(cursor) = &cursor {
                query.push(("continuation-token", cursor));
            }
            let response = self.client.send("GET", "", &query, &[], Body::Empty)?;
            require_status(&response, 200, "list archive commits")?;
            let xml = response.text();
            for (key, bytes) in s3::parse_list(&xml)? {
                if !key.starts_with(&prefix) {
                    return Err("B2 archive listing returned an object outside its prefix".into());
                }
                let (id, created, sha256) = marker_parts(&root, &key)?;
                let marker = Marker {
                    created,
                    key: key.clone(),
                    sha256: sha256.into(),
                    bytes,
                };
                if bytes == 0 || bytes > MAX_COMMIT || out.insert(id.to_string(), marker).is_some()
                {
                    return Err("B2 archive has an invalid or conflicting commit".into());
                }
            }
            match xml_tag(&xml, "IsTruncated") {
                Some("false") => return Ok(out),
                Some("true") => {
                    let next = xml_unescape(
                        xml_tag(&xml, "NextContinuationToken")
                            .ok_or("B2 archive list lacks a cursor")?,
                    );
                    if next.is_empty() || !cursors.insert(next.clone()) {
                        return Err("B2 archive list repeated its cursor".into());
                    }
                    cursor = Some(next);
                }
                _ => return Err("B2 archive listing has no completion flag".into()),
            }
        }
        Err("B2 archive listing exceeds the page limit".into())
    }

    fn read_commit(&self, id: &str, marker: &Marker, master: &[u8; 32]) -> Res<Commit> {
        let head = self.client.head(&marker.key)?;
        require_status(&head, 200, "read archive commit metadata")?;
        let version = remote_version(&head)?;
        let response = self.client.send(
            "GET",
            &marker.key,
            &[("versionId", version)],
            &[],
            Body::Empty,
        )?;
        require_status(&response, 200, "read archive commit")?;
        if response.body.len() as u64 != marker.bytes || sha256_hex(&response.body) != marker.sha256
        {
            return Err("B2 archive commit checksum differs from its immutable name".into());
        }
        let commit: Commit =
            serde_json::from_slice(&Keys::new(master).open(&response.body, &commit_aad(id))?)
                .map_err(|_| "invalid B2 archive commit encoding")?;
        commit.validate(id, marker.created)?;
        Ok(commit)
    }

    fn copy(&self, set: Option<&str>) -> Res<Value> {
        self.require_lock()?;
        let master = master()?;
        let now = util::unix_now();
        let id = set
            .map(str::to_string)
            .unwrap_or_else(|| format!("{}-{}", util::stamp(now), to_hex(&random::<6>())));
        let _cache = util::state_lock(&self.cache)?;
        let cached = load_receipts(&self.cache)?;
        let prior = self.markers(Some(&id))?.remove(&id);

        let engine = util::engine_lock()?;
        let _gc = util::gc_lock(true)?;
        let repo = Repo::open_active(&master)?;
        let paths = closure(&repo)?;
        let repo_id = repo.cfg.repo_id.clone();
        // The repository keeps every source volume pinned through upload and verification.
        drop(engine);

        if let Some(marker) = prior {
            let commit = self.read_commit(&id, &marker, &master)?;
            if commit.repo_id != repo_id
                || commit
                    .objects
                    .iter()
                    .map(|entry| &entry.path)
                    .ne(paths.iter().map(|source| &source.rel))
            {
                return Err("the B2 set already names a different repository state".into());
            }
            for (entry, source) in commit.objects.iter().zip(&paths) {
                let file = source.open()?;
                let fingerprint = fingerprint(&file)?;
                if !cached
                    .get(&entry.path)
                    .is_some_and(|r| r.local == fingerprint && r.remote == *entry)
                    && !local_matches(file, entry)?
                {
                    return Err("the B2 set already names different repository bytes".into());
                }
            }
            let status = self.status(&commit)?;
            if status["status"] != "online" {
                return Err("the existing B2 archive set is unavailable".into());
            }
            return commit.result("online");
        }

        let mut receipts = BTreeMap::new();
        let store = |source: &offsite::Local, receipt| {
            receipts.insert(source.rel.clone(), receipt);
            Ok(())
        };
        self.upload(&paths, &cached, now, self.term, None, store)?;
        let commit = self.publish(&id, now, self.term, repo_id, &receipts, &master)?;
        // A failed optional cache write cannot revoke a verified remote commit.
        if let Err(error) = save_receipts_locked(&self.cache, &receipts) {
            util::log(&format!("B2 archive receipt cache: {error}"));
        }
        commit.result("online")
    }

    fn copy_points(&self, set: &str, points: &[&str]) -> Res<Value> {
        self.require_lock()?;
        let master = master()?;
        let _cache = util::state_lock(&self.cache)?;
        let engine = util::engine_lock()?;
        let _gc = util::gc_lock(true)?;
        let mut repo = Repo::open_active(&master)?;
        // The shared GC lock keeps every file of the store in place while other backups run.
        drop(engine);
        self.store_points(&mut repo, set, points, &master, TURN)
    }

    fn store_points(
        &self,
        repo: &mut Repo,
        id: &str,
        wanted: &[&str],
        master: &[u8; 32],
        turn: Duration,
    ) -> Res<Value> {
        if let Some(marker) = self.markers(Some(id))?.remove(id) {
            return self.published(repo, id, &marker, master);
        }
        let mut plan = PointPlan::read(repo, wanted)?;
        if plan.points.is_empty() {
            return Ok(plan.reply("nothing"));
        }
        let now = util::unix_now();
        let mut known = load_receipts(&self.cache)?;
        // Other jobs share this cache, so their files stay in it while the store has them.
        let stored = std::mem::take(&mut plan.stored);
        let remember = |known: &BTreeMap<String, Receipt>, receipts: &BTreeMap<_, _>| {
            let mut merged: BTreeMap<&String, &Receipt> = known
                .iter()
                .filter(|(rel, _)| stored.contains(*rel))
                .collect();
            merged.extend(receipts);
            if let Err(error) = save_receipts_locked(&self.cache, &merged) {
                util::log(&format!("B2 archive receipt cache: {error}"));
            }
        };
        let started = Instant::now();
        let mut saved = started;
        let receipts = loop {
            let paths = plan.files(repo)?;
            if plan.points.is_empty() {
                return Ok(plan.reply("nothing"));
            }
            let damaged = Mutex::default();
            let mut receipts = BTreeMap::new();
            let examine = |source: &_, file: &_| plan.examine(repo, source, file, &damaged);
            let done = |source: &offsite::Local, receipt| {
                receipts.insert(source.rel.clone(), receipt);
                if saved.elapsed() >= CHECKPOINT {
                    remember(&known, &receipts);
                    saved = Instant::now();
                }
                if started.elapsed() >= turn && receipts.len() < paths.len() {
                    return Err(TURN_OVER.into());
                }
                Ok(())
            };
            let uploaded = self.upload(&paths, &known, now, PROMISED, Some(&examine), done);
            // A first copy can take days on a home line. What reached B2 is kept, so the next
            // try continues there instead of reading every uploaded file back.
            remember(&known, &receipts);
            match uploaded {
                Err(e) if e == TURN_OVER => {
                    return Ok(plan.reply("continues"));
                }
                uploaded => uploaded?,
            }
            let damaged: Vec<(usize, Vec<Id>)> =
                damaged.into_inner().unwrap_or_else(PoisonError::into_inner);
            if damaged.is_empty() {
                break receipts;
            }
            // Another pack may have the same data undamaged. Points without one are left out of
            // the next plan.
            for (pack, chunks) in damaged {
                repo.forget(pack, &chunks);
            }
            known.extend(receipts);
        };
        let mut result = self
            .publish(id, now, PROMISED, plan.repo_id.clone(), &receipts, master)?
            .result("online")?;
        result["locked_until"] = json!(PROMISED.end(now));
        result["points"] = json!(plan.points);
        result["missing"] = json!(plan.missing);
        result["failed"] = json!(plan.failed);
        Ok(result)
    }

    /// Answers for a set that an earlier try finished without being heard.
    fn published(&self, repo: &Repo, id: &str, marker: &Marker, master: &[u8; 32]) -> Res<Value> {
        let commit = self.read_commit(id, marker, master)?;
        if commit.repo_id != repo.cfg.repo_id {
            return Err("the B2 set belongs to another backup store".into());
        }
        let mut result = self.status(&commit)?;
        if result["status"] != "online" {
            return Ok(json!({"status":"unavailable"}));
        }
        // The try that made it may be long ago.
        let until = PROMISED.end(util::unix_now());
        self.keep_until(marker, &commit, until)?;
        result["locked_until"] = json!(until);
        let points: Vec<_> = (commit.objects.iter())
            .filter_map(|entry| entry.path.strip_prefix("snapshots/")?.strip_suffix(".snap"))
            .collect();
        result["points"] = json!(points);
        result["missing"] = json!([]);
        result["failed"] = json!([]);
        Ok(result)
    }

    /// Locks everything a published set needs at least until then.
    fn keep_until(&self, marker: &Marker, commit: &Commit, until: u64) -> Res<()> {
        let head = self.client.head(&marker.key)?;
        require_status(&head, 200, "read archive commit metadata")?;
        self.ensure_retention(&marker.key, remote_version(&head)?, until)?;
        offsite::pool(
            &commit.objects,
            4,
            |entry| self.ensure_retention(&self.key(&entry.sha256), &entry.version, until),
            |_, locked| locked.map(drop),
        )
    }

    fn upload(
        &self,
        paths: &[offsite::Local],
        cached: &BTreeMap<String, Receipt>,
        now: u64,
        term: Term,
        examine: Option<&Examine>,
        mut done: impl FnMut(&offsite::Local, Receipt) -> Res<()>,
    ) -> Res<()> {
        let minimum = term.end(now);
        let target = now + term.renew * DAY;
        offsite::pool(
            paths,
            4,
            |source| self.upload_local(source, cached.get(&source.rel), minimum, target, examine),
            |source, receipt| receipt?.map_or(Ok(()), |receipt| done(source, receipt)),
        )
    }

    fn publish(
        &self,
        id: &str,
        now: u64,
        term: Term,
        repo_id: String,
        receipts: &BTreeMap<String, Receipt>,
        master: &[u8; 32],
    ) -> Res<Commit> {
        let commit = Commit {
            schema: 1,
            id: id.into(),
            created: now,
            repo_id,
            objects: receipts.values().map(|r| r.remote.clone()).collect(),
        };
        commit.validate(id, now)?;
        self.publish_commit(&commit, master, term.end(now))?;
        Ok(commit)
    }

    fn upload_local(
        &self,
        source: &offsite::Local,
        cached: Option<&Receipt>,
        minimum: u64,
        target: u64,
        examine: Option<&Examine>,
    ) -> Res<Option<Receipt>> {
        let file = source.open()?;
        let local = fingerprint(&file)?;
        let cached = cached.filter(|r| {
            r.local == local
                && r.remote.path == source.rel
                && r.remote.size == local.size
                && valid_entry(&r.remote)
                && r.retain_until > util::unix_now()
        });
        let reuse = |receipt: &Receipt, checked: bool| -> Res<Option<Receipt>> {
            let remote = receipt.remote.clone();
            let retain_until = if receipt.retain_until >= minimum {
                receipt.retain_until
            } else {
                self.ensure_retention(&self.key(&remote.sha256), &remote.version, target)?
            };
            Ok(Some(Receipt {
                local: fingerprint(&file)?,
                remote,
                retain_until,
                checked,
            }))
        };
        if let Some(receipt) = cached.filter(|r| r.checked || examine.is_none()) {
            return reuse(receipt, receipt.checked);
        }
        let mut reader = &file;
        let (digest, checked) = match examine {
            None => (digest::reader(&mut reader)?, false),
            Some(examine) => match examine(source, &file)? {
                Some(read) => read,
                None => return Ok(None),
            },
        };
        if digest.size != local.size || fingerprint(&file)? != local {
            return Err("repository object changed while hashing for B2".into());
        }
        // These very bytes are in B2 already.
        if let Some(receipt) = cached.filter(|r| r.remote.sha256 == digest.sha256) {
            return reuse(receipt, checked);
        }
        reader
            .seek(std::io::SeekFrom::Start(0))
            .map_err(|e| e.to_string())?;
        let key = self.key(&digest.sha256);
        let (version, retain_until) = self.put_or_verify(&key, &file, &digest, target)?;
        if fingerprint(&file)? != local {
            return Err("repository object changed while being copied to B2".into());
        }
        Ok(Some(Receipt {
            remote: Entry {
                path: source.rel.clone(),
                size: digest.size,
                sha256: digest.sha256,
                version,
            },
            local,
            retain_until,
            checked,
        }))
    }

    fn put_or_verify(
        &self,
        key: &str,
        file: &File,
        digest: &digest::FileDigest,
        until: u64,
    ) -> Res<(String, u64)> {
        let head = self.client.head(key)?;
        let (version, uploaded) = match head.status {
            200 => (remote_version(&head)?.to_string(), false),
            404 => {
                let headers = compliance(until);
                match self
                    .client
                    .put_fd_once(key, file, &digest.md5, &digest.sha256, &headers)
                {
                    Ok(reply) if reply.status == 200 => (remote_version(&reply)?.to_string(), true),
                    incomplete => (recover_version(incomplete, self.client.head(key))?, false),
                }
            }
            _ => return Err(format!("look up B2 archive object: HTTP {}", head.status)),
        };
        let head = self.head_version(key, &version)?;
        if !matches_size(&head, digest.size) {
            return Err("B2 archive version has the wrong size".into());
        }
        match offsite::etag_matches(head.header("etag").unwrap_or(""), &digest.md5) {
            Some(true) if uploaded => {}
            Some(false) => return Err("B2 archive version has the wrong ETag".into()),
            _ => self.download(
                key,
                &version,
                digest.size,
                &digest.sha256,
                &mut std::io::sink(),
            )?,
        }
        let retain_until = self.ensure_retention(key, &version, until)?;
        Ok((version, retain_until))
    }

    fn ensure_retention(&self, key: &str, version: &str, target: u64) -> Res<u64> {
        let query = [("retention", ""), ("versionId", version)];
        let read = || -> Res<u64> {
            let reply = self.client.send("GET", key, &query, &[], Body::Empty)?;
            require_status(&reply, 200, "read B2 archive version retention")?;
            let xml = reply.text();
            if xml_tag(&xml, "Mode") != Some("COMPLIANCE") {
                return Err("B2 archive version lacks compliance retention".into());
            }
            xml_tag(&xml, "RetainUntilDate")
                .and_then(offsite::parse_rfc3339)
                .ok_or_else(|| "B2 archive version lacks a retention date".into())
        };
        let existing = read()?;
        if existing >= target {
            return Ok(existing);
        }
        let xml = s3::retention_xml(&util::rfc3339(target));
        let headers = [(
            "content-md5".into(),
            digest::base64(&digest::md5(xml.as_bytes())),
        )];
        let reply = self
            .client
            .send("PUT", key, &query, &headers, Body::Bytes(xml.as_bytes()))?;
        let checked = read()?;
        if checked < target {
            require_status(&reply, 200, "extend B2 archive version retention")?;
            return Err("B2 archive version retention readback is too short".into());
        }
        Ok(checked)
    }

    fn publish_commit(&self, commit: &Commit, master: &[u8; 32], until: u64) -> Res<()> {
        let plain = serde_json::to_vec(commit).map_err(|_| "cannot encode B2 archive commit")?;
        let sealed = Keys::new(master).seal(&plain, &commit_aad(&commit.id));
        if sealed.len() as u64 > MAX_COMMIT {
            return Err("B2 archive commit is too large".into());
        }
        let sha256 = sha256_hex(&sealed);
        let key = format!(
            "{}commits/{}/{:020}-{sha256}.commit",
            self.prefix, commit.id, commit.created
        );
        let file = commit_file(&sealed)?;
        let digest = digest::FileDigest {
            size: sealed.len() as u64,
            md5: digest::md5(&sealed),
            sha256,
        };
        let (version, _) = self.put_or_verify(&key, &file, &digest, until)?;
        let reply = self
            .client
            .send("GET", &key, &[("versionId", &version)], &[], Body::Empty)?;
        require_status(&reply, 200, "read back committed B2 archive")?;
        if reply.body != sealed {
            return Err("B2 archive commit readback differs".into());
        }
        let marker = self
            .markers(Some(&commit.id))?
            .remove(&commit.id)
            .ok_or("committed B2 archive did not appear in the listing")?;
        if marker.key != key {
            return Err("B2 archive commit was superseded by a concurrent writer".into());
        }
        Ok(())
    }

    fn head_version(&self, key: &str, version: &str) -> Res<Response> {
        let reply = self
            .client
            .send("HEAD", key, &[("versionId", version)], &[], Body::Empty)?;
        if reply.status == 200 && remote_version(&reply)? != version {
            return Err("B2 returned a different archive object version".into());
        }
        Ok(reply)
    }

    fn status(&self, commit: &Commit) -> Res<Value> {
        let mut online = 0;
        offsite::pool(
            &commit.objects,
            4,
            |entry| self.head_version(&self.key(&entry.sha256), &entry.version),
            |entry, reply| {
                let reply = reply?;
                if matches_size(&reply, entry.size) {
                    online += 1;
                }
                Ok(())
            },
        )?;
        let mut result = commit.result(if online == commit.objects.len() {
            "online"
        } else {
            "unavailable"
        })?;
        result["online"] = json!(online);
        result["offline"] = json!(0);
        result["rehydrating"] = json!(0);
        result["unavailable"] = json!(commit.objects.len() - online);
        Ok(result)
    }

    fn download(
        &self,
        key: &str,
        version: &str,
        size: u64,
        sha256: &str,
        output: &mut dyn Write,
    ) -> Res<()> {
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        let mut offset = 0;
        while offset < size {
            let end = (offset + CHUNK).min(size) - 1;
            let reply = self.client.send(
                "GET",
                key,
                &[("versionId", version)],
                &[("range".into(), format!("bytes={offset}-{end}"))],
                Body::Empty,
            )?;
            require_status(&reply, 206, "read exact B2 archive range")?;
            let span = format!("bytes {offset}-{end}/{size}");
            if reply.header("content-range") != Some(span.as_str())
                || reply.body.len() as u64 != end - offset + 1
                || remote_version(&reply)? != version
            {
                return Err(
                    "B2 archive range differs from the requested version and length".into(),
                );
            }
            hash.update(&reply.body);
            output.write_all(&reply.body).map_err(|e| e.to_string())?;
            offset = end + 1;
        }
        if to_hex(hash.finish().as_ref()) != sha256 {
            return Err("B2 archive object SHA-256 differs".into());
        }
        Ok(())
    }

    fn stage(&self, commit: &Commit, destination: &Path) -> Res<Value> {
        let mut result = commit.result("staged")?;
        stage_files(destination, commit.bytes()?, |work| {
            for folder in ["packs", "snapshots", "tmp"] {
                fs::create_dir(work.join(folder)).map_err(|e| e.to_string())?;
            }
            offsite::pool(
                &commit.objects,
                4,
                |entry| {
                    let path = work.join(&entry.path);
                    fs::create_dir_all(path.parent().ok_or("archive file lacks a parent")?)
                        .map_err(|e| e.to_string())?;
                    let mut output = OpenOptions::new()
                        .create_new(true)
                        .write(true)
                        .mode(0o600)
                        .open(&path)
                        .map_err(|e| e.to_string())?;
                    self.download(
                        &self.key(&entry.sha256),
                        &entry.version,
                        entry.size,
                        &entry.sha256,
                        &mut output,
                    )?;
                    output.sync_all().map_err(|e| e.to_string())
                },
                |_, result| result,
            )
        })?;
        result["destination"] = json!(destination);
        Ok(result)
    }
}

fn master() -> Res<[u8; 32]> {
    load_key(Path::new(crate::paths::STORE_KEY))
}

fn commit_aad(id: &str) -> Vec<u8> {
    format!("airgap-b2-archive-commit-v1:{id}").into_bytes()
}

fn compliance(until: u64) -> [(String, String); 2] {
    [
        ("x-amz-object-lock-mode".into(), "COMPLIANCE".into()),
        (
            "x-amz-object-lock-retain-until-date".into(),
            util::rfc3339(until),
        ),
    ]
}

fn allowed(account: &Value) -> &Value {
    account
        .pointer("/apiInfo/storageApi/allowed")
        .filter(|value| value.is_object())
        .unwrap_or(&account["allowed"])
}

/// What a key may do that adding and reading copies does not need.
fn beyond_writer(account: &Value) -> Vec<&str> {
    const WRITER_CAPABILITIES: &[&str] = &[
        "listBuckets",
        "listAllBucketNames",
        "readBuckets",
        "readBucketEncryption",
        "readBucketRetentions",
        "listFiles",
        "readFiles",
        "writeFiles",
        "readFileRetentions",
        "writeFileRetentions",
    ];
    let caps = allowed(account)["capabilities"].as_array();
    caps.into_iter()
        .flatten()
        .map(|cap| cap.as_str().unwrap_or("unknown"))
        .filter(|cap| !WRITER_CAPABILITIES.contains(cap))
        .collect()
}

fn hardened_writer(account: &Value, profile_prefix: &str, archive_prefix: &str) -> bool {
    if !allowed(account)["capabilities"].is_array() || !beyond_writer(account).is_empty() {
        return false;
    }
    allowed(account)["namePrefix"]
        .as_str()
        .is_some_and(|bound| bound.starts_with(profile_prefix) && archive_prefix.starts_with(bound))
}

fn check_authority(account: &Value, bucket: &str, prefix: &str, write: bool) -> Res<()> {
    let allowed = allowed(account);
    let buckets = allowed["buckets"]
        .as_array()
        .ok_or("B2 archive credential has no restricted bucket list")?;
    let caps = allowed["capabilities"]
        .as_array()
        .ok_or("B2 archive credential has no capabilities")?;
    let has = |cap| caps.iter().any(|v| v.as_str() == Some(cap));
    if buckets.len() != 1
        || buckets[0]["name"].as_str() != Some(bucket)
        || allowed["namePrefix"]
            .as_str()
            .is_some_and(|bound| !prefix.starts_with(bound))
        || ["deleteFiles", "bypassGovernance", "writeBucketRetentions"]
            .into_iter()
            .any(has)
        || !["readFiles", "listFiles", "readFileRetentions"]
            .into_iter()
            .all(has)
        || (write && !["writeFiles", "writeFileRetentions"].into_iter().all(has))
    {
        return Err(
            "B2 archive credential has an incorrect bucket, prefix or capability scope".into(),
        );
    }
    Ok(())
}

pub(crate) fn valid_set(id: &str) -> bool {
    id.len() <= 96
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn valid_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn marker_parts<'a>(root: &str, key: &'a str) -> Res<(&'a str, u64, &'a str)> {
    let (id, leaf) = key
        .strip_prefix(root)
        .and_then(|tail| tail.split_once('/'))
        .ok_or("invalid B2 archive commit key")?;
    let (time, hash) = leaf
        .strip_suffix(".commit")
        .and_then(|leaf| leaf.split_once('-'))
        .ok_or("invalid B2 archive commit key")?;
    if !valid_set(id)
        || !valid_hash(hash)
        || time.len() != 20
        || !time.bytes().all(|b| b.is_ascii_digit())
    {
        return Err("invalid B2 archive commit key".into());
    }
    Ok((
        id,
        time.parse().map_err(|_| "invalid B2 archive timestamp")?,
        hash,
    ))
}

fn valid_version(version: &str) -> bool {
    !version.is_empty()
        && version != "null"
        && version.len() <= 256
        && version.bytes().all(|b| b.is_ascii_graphic())
}

// A lost response can still mean the immutable object was committed. If the
// lookup fails too, retain the original status without logging a response body.
fn recover_version(put: Res<Response>, lookup: Res<Response>) -> Res<String> {
    let failure = match put {
        Ok(r) => format!("B2 archive PUT returned HTTP {}", r.status),
        Err(_) => "B2 archive PUT did not complete".to_string(),
    };
    lookup
        .and_then(|head| {
            require_status(&head, 200, "find immutable object after incomplete PUT")?;
            remote_version(&head).map(str::to_owned)
        })
        .map_err(|e| format!("{failure}. {e}"))
}

fn remote_version(response: &Response) -> Res<&str> {
    response
        .header("x-amz-version-id")
        .filter(|v| valid_version(v))
        .ok_or_else(|| "B2 archive response has no immutable version ID".into())
}

fn matches_size(response: &Response, size: u64) -> bool {
    response.status == 200
        && response
            .header("content-length")
            .and_then(|n| n.parse().ok())
            == Some(size)
}

fn require_status(response: &Response, wanted: u16, what: &str) -> Res<()> {
    if response.status != wanted {
        return Err(format!("{what}: B2 returned HTTP {}", response.status));
    }
    Ok(())
}

fn valid_repo_path(path: &str) -> bool {
    path == "config.json"
        || path
            .strip_prefix("snapshots/")
            .and_then(|s| s.strip_suffix(".snap"))
            .is_some_and(|n| snapshot::split_name(n).is_some())
        || path
            .strip_prefix("packs/")
            .and_then(|last| last.split_once('/'))
            .is_some_and(|(dir, file)| {
                let name = file.strip_suffix(".pack").unwrap_or("");
                dir.len() == 2
                    && name.len() >= 2
                    && name.starts_with(dir)
                    && name.len() <= 128
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
}

fn valid_entry(entry: &Entry) -> bool {
    valid_repo_path(&entry.path)
        && entry.size > 0
        && entry.size <= MAX_OBJECT
        && valid_hash(&entry.sha256)
        && valid_version(&entry.version)
}

impl Commit {
    fn validate(&self, id: &str, created: u64) -> Res<()> {
        if self.schema != 1
            || self.id != id
            || self.created != created
            || !valid_set(&self.repo_id)
            || self.objects.len() > MAX_ENTRIES
            || self.objects.first().map(|entry| entry.path.as_str()) != Some("config.json")
            || !self
                .objects
                .iter()
                .any(|entry| entry.path.starts_with("snapshots/"))
            || !self.objects.iter().all(valid_entry)
            || self
                .objects
                .windows(2)
                .any(|two| two[0].path >= two[1].path)
        {
            return Err(
                "B2 archive commit is invalid, incomplete or uses an unsupported format".into(),
            );
        }
        Ok(())
    }

    fn bytes(&self) -> Res<u64> {
        self.objects.iter().try_fold(0u64, |total, entry| {
            total
                .checked_add(entry.size)
                .ok_or_else(|| "B2 archive size overflow".into())
        })
    }

    fn result(&self, status: &str) -> Res<Value> {
        Ok(
            json!({"id":self.id,"created":self.created,"status":status,"objects":self.objects.len(),"bytes":self.bytes()?}),
        )
    }
}

/// The files one set of points needs, and every file the store holds now.
struct PointPlan {
    points: Vec<String>,
    /// Points that were deleted here before they could be copied.
    missing: Vec<String>,
    /// Points that are here and cannot be copied.
    failed: Vec<Value>,
    stored: BTreeSet<String>,
    /// Which pack of the store a file is.
    packs: BTreeMap<String, usize>,
    repo_id: String,
}

impl PointPlan {
    fn read(repo: &Repo, wanted: &[&str]) -> Res<Self> {
        let snapshots = repo.list_snapshots()?;
        let wanted: BTreeSet<_> = wanted.iter().map(|name| name.to_string()).collect();
        let (points, missing): (Vec<_>, Vec<_>) = wanted
            .into_iter()
            .partition(|name| snapshots.contains(name));
        let mut stored: BTreeSet<_> = snapshots
            .iter()
            .map(|name| format!("snapshots/{name}.snap"))
            .collect();
        stored.insert("config.json".into());
        let mut packs = BTreeMap::new();
        for (index, pack) in repo.packs.iter().enumerate() {
            if let Some(rel) = repo.relative(&pack.path)?.to_str() {
                packs.insert(rel.to_owned(), index);
            }
        }
        stored.extend(packs.keys().cloned());
        Ok(Self {
            points,
            missing,
            failed: Vec::new(),
            stored,
            packs,
            repo_id: repo.cfg.repo_id.clone(),
        })
    }

    fn reply(&self, status: &str) -> Value {
        json!({"status":status,"points":[],"missing":self.missing,"failed":self.failed})
    }

    fn fail(&mut self, name: &str, why: &str) {
        self.points.retain(|point| point != name);
        self.failed.push(crate::destinations::refused(name, why));
    }

    /// The files these points need. A point whose data is not all here is left out and named.
    fn files(&mut self, repo: &Repo) -> Res<Vec<offsite::Local>> {
        let whole = offsite::closure_of(repo, self.points.clone());
        let Err(why) = whole else {
            return supported(whole?);
        };
        let before = self.points.len();
        for name in self.points.clone() {
            if let Err(why) = offsite::snapshot_packs(repo, &name) {
                self.fail(&name, &why);
            }
        }
        if self.points.len() == before {
            return Err(why);
        }
        if self.points.is_empty() {
            return Ok(Vec::new());
        }
        supported(offsite::closure_of(repo, self.points.clone())?)
    }

    /// See `Examine`. Damaged chunks that a point needs are added to `damaged` with their pack.
    fn examine(
        &self,
        repo: &Repo,
        source: &offsite::Local,
        file: &File,
        damaged: &Mutex<Vec<(usize, Vec<Id>)>>,
    ) -> Res<Option<(digest::FileDigest, bool)>> {
        let Some(&pack) = self.packs.get(&source.rel) else {
            let mut bytes = Vec::new();
            let mut file = file;
            file.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
            match source.rel.strip_prefix("snapshots/") {
                Some(name) => drop(repo.open_snapshot(name.trim_end_matches(".snap"), &bytes)?),
                None if serde_json::from_slice(&bytes).is_ok_and(|cfg: Config| cfg == repo.cfg) => {
                }
                None => return Err("The settings of the backup store changed.".into()),
            }
            return Ok(Some((digest::reader(&bytes[..])?, true)));
        };
        let mut reading = repo.reading(pack, file.try_clone().map_err(|e| e.to_string())?);
        let digest = digest::reader(&mut reading);
        let bad: BTreeSet<Id> = match &digest {
            Ok(_) => reading.damaged().into_iter().collect(),
            Err(_) => repo.packs[pack].entries.iter().map(|e| e.id).collect(),
        };
        if !bad.is_empty() {
            let mut needed = BTreeSet::new();
            for name in &self.points {
                let files = repo.load_snapshot(name)?.files;
                let chunks = files.into_iter().flat_map(|file| file.chunks);
                needed.extend(chunks.map(|(id, _)| id).filter(|id| {
                    bad.contains(id) && repo.index.get(id).is_some_and(|loc| loc.pack == pack)
                }));
            }
            if !needed.is_empty() {
                let found = (pack, needed.into_iter().collect());
                damaged
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(found);
                return Ok(None);
            }
        }
        Ok(Some((digest?, bad.is_empty())))
    }
}

fn closure(repo: &Repo) -> Res<Vec<offsite::Local>> {
    supported(offsite::archive_closure(repo)?)
}

fn supported(paths: Vec<offsite::Local>) -> Res<Vec<offsite::Local>> {
    if paths.len() > MAX_ENTRIES || !paths.iter().all(|p| valid_repo_path(&p.rel)) {
        return Err(
            "local repository has no complete archivable set or exceeds archive limits".into(),
        );
    }
    Ok(paths)
}

fn fingerprint(file: &File) -> Res<Fingerprint> {
    Fingerprint::read(&file.metadata().map_err(|e| e.to_string())?)
}

fn local_matches(file: File, entry: &Entry) -> Res<bool> {
    let digest = digest::reader(file.take(entry.size + 1))?;
    Ok(digest.size == entry.size && digest.sha256 == entry.sha256)
}

// The copy holds state_lock from before reading the cache until publication
// completes. Opening the same lock again would wait forever on our own copy.
fn save_receipts_locked(path: &Path, receipts: &impl Serialize) -> Res<()> {
    let state = serde_json::to_value(receipts).map_err(|e| e.to_string())?;
    util::write_json_locked(path, &state)
}

fn load_receipts(path: &Path) -> Res<BTreeMap<String, Receipt>> {
    let Some(value) = util::read_json(path)? else {
        return Ok(BTreeMap::new());
    };
    serde_json::from_value(value).map_err(|_| "invalid B2 archive receipt cache".into())
}

fn commit_file(bytes: &[u8]) -> Res<File> {
    // The kernel returns a new anonymous descriptor or -1. File takes ownership once.
    let fd = unsafe { libc::memfd_create(c"airgap-b2-commit".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(format!(
            "create anonymous B2 commit: {}",
            std::io::Error::last_os_error()
        ));
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(bytes).map_err(|e| e.to_string())?;
    file.rewind().map_err(|e| e.to_string())?;
    Ok(file)
}

fn stage_files(destination: &Path, bytes: u64, write: impl FnOnce(&Path) -> Res<()>) -> Res<()> {
    if !destination.is_absolute()
        || destination
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err("archive staging destination must be a new plain absolute directory".into());
    }
    let parent = destination
        .parent()
        .ok_or("archive staging destination has no parent")?;
    if parent.canonicalize().map_err(|e| e.to_string())? != parent
        || !matches!(fs::symlink_metadata(destination),Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    {
        return Err("archive staging destination already exists or crosses a symbolic link".into());
    }
    let parent_meta = fs::metadata(parent).map_err(|e| e.to_string())?;
    // geteuid has no side effects and identifies the process creating the private archive.
    if !parent_meta.is_dir()
        || parent_meta.uid() != unsafe { libc::geteuid() }
        || parent_meta.mode() & 0o022 != 0
    {
        return Err("archive staging parent must be owned by the engine user and protected from other writers".into());
    }
    let free = crate::space::free_bytes(parent)?;
    let reserve = Workspace::rules_at(parent)?.1.max(1 << 30);
    crate::space::require("archive staging filesystem", free, bytes, reserve)?;
    let managed = parent == Workspace::current()?.restore();
    let token = to_hex(&random::<8>());
    let work = if managed {
        parent.join(format!(".airgap-b2-work-v1-{token}.partial"))
    } else {
        parent.join(format!(".airgap-b2-{token}.partial"))
    };
    DirBuilder::new()
        .mode(0o700)
        .create(&work)
        .map_err(|e| e.to_string())?;
    let marker = work.join(STAGE_MARKER);
    let _lease = if managed {
        let lease = lock_stage_work(&work)?;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&marker)
            .and_then(|mut f| f.write_all(STAGE_WORK).and_then(|()| f.sync_all()))
            .map_err(|e| format!("Cannot mark B2 staging workspace: {e}"))?;
        Some(lease)
    } else {
        None
    };
    if let Err(error) = write(&work) {
        let _ = fs::remove_dir_all(&work);
        return Err(error);
    }
    // Retire the reclaimable marker while still holding the lease. A completed copy
    // can then survive either an interrupted publication or a destination collision.
    if managed {
        fs::remove_file(&marker).map_err(|e| format!("Cannot retire B2 staging marker: {e}"))?;
    }
    let verified = parent.join(format!(".airgap-b2-verified-{token}"));
    rename_new(&work, &verified)
        .map_err(|e| format!("{e}. B2 stage could not be parked at {}", work.display()))?;
    rename_new(&verified, destination)
        .map_err(|e| format!("{e}. Verified B2 stage retained at {}", verified.display()))
}

fn lock_stage_work(work: &Path) -> Res<OperationLock> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(work)
        .map_err(|e| e.to_string())?;
    let dir = OperationLock::of(dir);
    dir.lock_shared().map_err(|e| e.to_string())?;
    let opened = dir.metadata().map_err(|e| e.to_string())?;
    let named = fs::symlink_metadata(work).map_err(|e| e.to_string())?;
    if (opened.dev(), opened.ino()) != (named.dev(), named.ino()) {
        return Err("B2 staging directory changed before it was locked".into());
    }
    Ok(dir)
}

fn rename_new(source: &Path, target: &Path) -> Res<()> {
    crate::workspace::rename_new(source, target)
        .map_err(|e| format!("publish private archive stage: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;

    fn entry(path: &str) -> Entry {
        Entry {
            path: path.into(),
            size: 3,
            sha256: sha256_hex(b"abc"),
            version: "fixture-version".into(),
        }
    }

    #[test]
    fn recent_lists_newest_by_timestamp_without_capping_the_standalone_list() {
        let fixture = |count: usize| {
            (0..count)
                .map(|i| {
                    (
                        format!("set-{i:03}"),
                        Marker {
                            created: i as u64,
                            key: String::new(),
                            sha256: String::new(),
                            bytes: 1,
                        },
                    )
                })
                .collect()
        };
        let recent = list_reply(fixture(101), true);
        assert_eq!(recent["truncated"], true);
        assert_eq!(recent["sets"].as_array().unwrap().len(), 100);
        assert_eq!(recent["sets"][0]["id"], "set-100");
        assert_eq!(recent["sets"][99]["id"], "set-001");

        let full = list_reply(fixture(101), false);
        assert_eq!(full["truncated"], false);
        assert_eq!(full["sets"].as_array().unwrap().len(), 101);
        assert_eq!(full["sets"][100]["id"], "set-000");
        assert_eq!(list_reply(fixture(100), true)["truncated"], false);
    }

    #[test]
    fn lost_put_ack_checks_the_version_and_retains_the_original_error() {
        let reply = |status| {
            Ok(Response {
                status,
                headers: vec![("x-amz-version-id".into(), "existing-version".into())],
                body: b"private".to_vec(),
            })
        };
        let error = recover_version(reply(403), reply(404)).unwrap_err();
        assert!(
            error.contains("HTTP 403") && error.contains("HTTP 404") && !error.contains("private")
        );
        assert_eq!(
            recover_version(Err("unavailable".into()), reply(200)).unwrap(),
            "existing-version"
        );
    }

    #[test]
    fn publication_finishes_while_holding_the_copy_lock() {
        let tmp = TempDir::new("b2-publish-cache");
        let cache = tmp.join("receipts.json");
        let lock = util::state_lock(&cache).unwrap();
        let path = cache.clone();
        let source = tmp.join("input");
        std::fs::write(&source, b"abc").unwrap();
        let data = Receipt {
            local: fingerprint(&File::open(source).unwrap()).unwrap(),
            remote: entry("config.json"),
            retain_until: 100,
            checked: false,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            let receipts = BTreeMap::from([("config.json".to_string(), data)]);
            tx.send(save_receipts_locked(&path, &receipts)).unwrap();
        });
        // Release on timeout so a regression fails this test without hanging CI.
        let result = rx.recv_timeout(std::time::Duration::from_secs(5));
        drop(lock);
        writer.join().unwrap();
        result
            .expect("cache writer tried to acquire the copy lock twice")
            .unwrap();
        assert_eq!(
            load_receipts(&cache).unwrap()["config.json"].remote,
            entry("config.json")
        );
    }

    #[test]
    fn checks_scope_and_keeps_the_existing_offsite_prefix_separate() {
        assert!(Profile::read(&json!({"credential":"B2_TEST", "prefix":"new-archive/"})).is_ok());
        // The login of a bucket connected in the Console, and nothing that only looks like one.
        for (credential, ok) in [
            (crate::credentials::family("dst-1a2b3c4d").as_str(), true),
            ("DST_1A2B3C4D_VIEW", false),
            ("DST_1a2b3c4d", false),
            ("DST_", false),
            ("SYS_1A2B3C4D", false),
            ("VCENTER", false),
        ] {
            let read = Profile::read(&json!({"credential":credential, "prefix":"new-archive/"}));
            assert_eq!(read.is_ok(), ok, "{credential}");
            // Its copies are locked for as long as the person was told.
            if let Ok(profile) = read {
                assert_eq!(profile.term(), PROMISED);
            }
        }
        let site = Profile::read(&json!({"credential":"B2_TEST", "prefix":"new-archive/"}));
        assert_eq!(site.unwrap().term(), SITE);
        for prefix in [
            "airgap-store/",
            "airgap-store/nested/",
            "../archive/",
            "archive",
        ] {
            assert!(Profile::read(&json!({"credential":"B2_TEST", "prefix":prefix})).is_err());
        }
        let mut reply = json!({"apiInfo":{"storageApi":{"allowed":{
            "buckets":[{"name":"fixture"}],"namePrefix":"archive/",
            "capabilities":["readFiles","listFiles","readFileRetentions","writeFiles","writeFileRetentions"]
        }}}});
        assert!(check_authority(&reply, "fixture", "archive/archive-v1/", true).is_ok());
        assert!(hardened_writer(&reply, "archive/", "archive/archive-v1/"));
        assert!(check_authority(&reply, "elsewhere", "archive/archive-v1/", true).is_err());
        assert!(check_authority(&reply, "fixture", "outside/archive-v1/", true).is_err());
        assert!(!hardened_writer(
            &reply,
            "archive/tenant/",
            "archive/tenant/archive-v1/"
        ));
        reply["apiInfo"]["storageApi"]["allowed"]["capabilities"]
            .as_array_mut()
            .unwrap()
            .push(json!("deleteFiles"));
        assert!(check_authority(&reply, "fixture", "archive/archive-v1/", false).is_err());
        assert!(!hardened_writer(&reply, "archive/", "archive/archive-v1/"));
    }

    #[test]
    fn retention_audit_only_reads_bucket_lock_and_one_prefix_page() {
        use std::{
            io::{BufRead, BufReader},
            net::TcpListener,
            time::Duration,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for (query, body) in [
                (
                    "object-lock=",
                    "<ObjectLockConfiguration><ObjectLockEnabled>Enabled</ObjectLockEnabled></ObjectLockConfiguration>",
                ),
                (
                    "max-keys=1",
                    "<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>",
                ),
            ] {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(4)))
                    .unwrap();
                let mut request = BufReader::new(socket.try_clone().unwrap());
                let mut line = String::new();
                request.read_line(&mut line).unwrap();
                assert!(line.starts_with("GET ") && line.contains(query), "{line}");
                if query == "max-keys=1" {
                    assert!(line.contains("prefix=fixture%2Farchive-v1%2F"), "{line}");
                }
                loop {
                    line.clear();
                    if request.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let archive = Archive {
            client: Client::new(&endpoint, "fixture-bucket", "fixture-key", "fixture-secret")
                .unwrap(),
            prefix: "fixture/archive-v1/".into(),
            cache: PathBuf::new(),
            term: SITE,
        };
        let report = archive.audit().unwrap();
        server.join().unwrap();
        assert_eq!(report["object_lock_enabled"], true);
        assert_eq!(report["object_retention_verified"], false);
        assert_eq!(report["minimum_retention_days"], 14);
    }

    #[test]
    fn archive_commit_binds_identity_version_and_path() {
        let mut commit = Commit {
            schema: 1,
            id: "set1".into(),
            created: 42,
            repo_id: "fixture-repository".into(),
            objects: vec![
                entry("config.json"),
                entry("snapshots/20261212-010100_vm.snap"),
            ],
        };
        assert!(commit.validate("set1", 42).is_ok());
        assert!(commit.validate("other", 42).is_err());
        let key = Keys::new(&[7; 32]);
        let sealed = key.seal(&serde_json::to_vec(&commit).unwrap(), &commit_aad("set1"));
        assert!(key.open(&sealed, &commit_aad("other")).is_err());
        assert!(key.open(&sealed, &commit_aad("set1")).is_ok());
        commit.objects[1].path = "snapshots/../../passwd.snap".into();
        assert!(commit.validate("set1", 42).is_err());
        commit.objects[1] = entry("snapshots/20261212-010100_vm.snap");
        commit.objects[1].version = "null".into();
        assert!(commit.validate("set1", 42).is_err());
        let root = "archive/commits/";
        let marker = format!("{root}set1/{:020}-{}.commit", 42, sha256_hex(&sealed));
        assert_eq!(marker_parts(root, &marker).unwrap().0, "set1");
        assert!(marker_parts("elsewhere/", &marker).is_err());
    }

    #[test]
    fn local_closure_requires_referenced_chunks_and_ignores_unreferenced_packs() {
        use crate::store::{IngestStats, snapshot::Snapshot};
        let tmp = TempDir::new("b2-closure");
        let master = [9; 32];
        Repo::init(&tmp, &master, 16 * 1024, 256 * 1024).unwrap();
        let mut repo = Repo::open(&tmp, &master).unwrap();
        assert!(closure(&repo).is_err());
        let extra = TempDir::new("b2-volume");
        repo.add_test_volume(&extra, 0, true);
        let primary = repo.root.clone();
        repo.space.free = std::sync::Arc::new(move |root| {
            Ok(if root == primary.as_path() {
                32 << 10
            } else {
                1 << 40
            })
        });
        let mut writer = repo.writer();
        let data = crate::hash::pseudo_random(1, 64 * 1024);
        let file = writer
            .ingest(
                "disk.raw",
                &data[..],
                &crate::hash::Cpu,
                &mut IngestStats::default(),
            )
            .unwrap();
        let referenced = file.chunks[0].0;
        let snap = Snapshot {
            vm: "fixture".into(),
            run: "20261212-010100".into(),
            time: "2026-12-12T01:01:00Z".into(),
            meta: json!({}),
            files: vec![file],
        };
        writer.commit(&snap).unwrap();
        let paths = closure(&repo).unwrap();
        assert_eq!(paths.first().unwrap().rel, "config.json");
        assert_eq!(
            paths.last().unwrap().rel,
            "snapshots/20261212-010100_fixture.snap"
        );
        let pack = &repo.packs[repo.index[&referenced].pack].path;
        assert!(
            pack.canonicalize()
                .unwrap()
                .starts_with(extra.0.canonicalize().unwrap())
        );
        let rel = repo.relative(pack).unwrap();
        let object = paths
            .iter()
            .find(|p| Path::new(&p.rel) == rel.as_path())
            .unwrap();
        let encrypted = fs::read(pack).unwrap();
        let mut contents = Vec::new();
        use std::io::Read;
        object.open().unwrap().read_to_end(&mut contents).unwrap();
        assert_eq!(contents, encrypted);
        fs::remove_file(pack).unwrap();
        let impostor = tmp.join(&rel);
        fs::create_dir_all(impostor.parent().unwrap()).unwrap();
        fs::write(impostor, &encrypted).unwrap();
        assert!(object.open().is_err(), "must keep the assigned pack volume");
        repo.index.remove(&referenced);
        assert!(closure(&repo).is_err());
    }

    #[test]
    fn stage_rename_never_replaces_an_existing_directory() {
        let tmp = TempDir::new("b2-stage");
        let work = tmp.join("work");
        let dest = tmp.join("dest");
        fs::create_dir(&work).unwrap();
        fs::create_dir(&dest).unwrap();
        fs::write(work.join("config.json"), b"fixture").unwrap();
        assert!(rename_new(&work, &dest).is_err());
        assert!(work.join("config.json").exists());
        fs::remove_dir(&dest).unwrap();
        rename_new(&work, &dest).unwrap();
        assert_eq!(fs::read(dest.join("config.json")).unwrap(), b"fixture");
    }

    #[test]
    fn stage_publish_collision_preserves_the_verified_copy() {
        let tmp = TempDir::new("stage-collision");
        let permitted = tmp.join("private");
        DirBuilder::new().mode(0o700).create(&permitted).unwrap();
        let destination = permitted.join("stage");
        let error = stage_files(&destination, 8, |work| {
            fs::write(work.join("config.json"), b"verified").unwrap();
            fs::create_dir(&destination).unwrap();
            fs::write(destination.join("config.json"), b"existing").unwrap();
            Ok(())
        })
        .unwrap_err();
        assert!(error.contains("Verified B2 stage retained"), "{error}");
        let parked = fs::read_dir(&permitted)
            .unwrap()
            .flatten()
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".airgap-b2-verified-")
            })
            .unwrap()
            .path();
        assert_eq!(fs::read(parked.join("config.json")).unwrap(), b"verified");
        assert_eq!(
            fs::read(destination.join("config.json")).unwrap(),
            b"existing"
        );
    }

    #[test]
    fn publishing_reads_back_the_locked_commit_version_and_listing() {
        use std::{
            io::{BufRead, BufReader},
            net::TcpListener,
            time::Duration,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let fixture = std::thread::spawn(move || {
            let mut key = String::new();
            let mut sealed = Vec::new();
            for step in 0..6 {
                let (mut conn, _) = listener.accept().unwrap();
                conn.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                let mut headers = BTreeMap::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    let (name, value) = line.split_once(':').unwrap();
                    headers.insert(name.to_ascii_lowercase(), value.trim().to_string());
                }
                let body = match step {
                    0 => {
                        assert!(request.starts_with("HEAD "));
                        write!(conn,"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                        continue;
                    }
                    1 => {
                        assert!(request.starts_with("PUT "));
                        assert_eq!(
                            headers.get("x-amz-object-lock-mode").map(String::as_str),
                            Some("COMPLIANCE")
                        );
                        key = request
                            .split_whitespace()
                            .nth(1)
                            .unwrap()
                            .strip_prefix("/fixture-bucket/")
                            .unwrap()
                            .to_string();
                        if headers.get("expect").is_some_and(|v| v == "100-continue") {
                            conn.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
                        }
                        sealed.resize(headers["content-length"].parse().unwrap(), 0);
                        reader.read_exact(&mut sealed).unwrap();
                        assert!(key.ends_with(&format!("{}.commit", sha256_hex(&sealed))));
                        Vec::new()
                    }
                    2 => {
                        assert!(
                            request.starts_with("HEAD ")
                                && request.contains("versionId=fixture-version")
                        );
                        write!(conn,"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nx-amz-version-id: fixture-version\r\nETag: \"{}\"\r\nConnection: close\r\n\r\n",
                            sealed.len(),to_hex(&digest::md5(&sealed))).unwrap();
                        continue;
                    }
                    3 => {
                        assert!(
                            request.contains("retention=")
                                && request.contains("versionId=fixture-version")
                        );
                        s3::retention_xml("2099-01-01T00:00:00Z").into_bytes()
                    }
                    4 => {
                        assert!(request.contains("versionId=fixture-version"));
                        sealed.clone()
                    }
                    _ => {
                        assert!(request.contains("list-type=2"));
                        format!("<ListBucketResult><IsTruncated>false</IsTruncated><Contents><Key>{key}</Key><Size>{}</Size></Contents></ListBucketResult>",sealed.len()).into_bytes()
                    }
                };
                write!(conn,"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nx-amz-version-id: fixture-version\r\nConnection: close\r\n\r\n",body.len()).unwrap();
                conn.write_all(&body).unwrap();
            }
        });
        let archive = Archive {
            client: Client::new(&endpoint, "fixture-bucket", "fixture-key", "fixture-secret")
                .unwrap(),
            prefix: "fixture/archive-v1/".into(),
            cache: PathBuf::new(),
            term: SITE,
        };
        let commit = Commit {
            schema: 1,
            id: "set1".into(),
            created: 42,
            repo_id: "fixture-repository".into(),
            objects: vec![
                entry("config.json"),
                entry("snapshots/20261212-010100_vm.snap"),
            ],
        };
        archive.publish_commit(&commit, &[8; 32], 43).unwrap();
        fixture.join().unwrap();
    }

    #[test]
    fn staged_reads_require_the_exact_b2_version_range_and_digest() {
        use std::{
            io::{BufRead, BufReader},
            net::TcpListener,
            time::Duration,
        };
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", server.local_addr().unwrap());
        let fixture = std::thread::spawn(move || {
            for version in ["fixture-version", "different-version", "fixture-version"] {
                let (mut stream, _) = server.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(4)))
                    .unwrap();
                let mut reader = BufReader::new(&stream);
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                assert!(request.contains("versionId=fixture-version"), "{request}");
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                write!(stream,"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 0-2/3\r\nx-amz-version-id: {version}\r\nConnection: close\r\n\r\nabc").unwrap();
            }
        });
        let archive = Archive {
            client: Client::new(&endpoint, "fixture-bucket", "fixture-key", "fixture-secret")
                .unwrap(),
            prefix: "fixture/archive-v1/".into(),
            cache: PathBuf::new(),
            term: SITE,
        };
        let mut output = Vec::new();
        archive
            .download(
                "object",
                "fixture-version",
                3,
                &sha256_hex(b"abc"),
                &mut output,
            )
            .unwrap();
        assert_eq!(output, b"abc");
        assert!(
            archive
                .download(
                    "object",
                    "fixture-version",
                    3,
                    &sha256_hex(b"abc"),
                    &mut std::io::sink()
                )
                .is_err()
        );
        assert!(
            archive
                .download(
                    "object",
                    "fixture-version",
                    3,
                    &sha256_hex(b"bad"),
                    &mut std::io::sink()
                )
                .is_err()
        );
        fixture.join().unwrap();
    }
}
