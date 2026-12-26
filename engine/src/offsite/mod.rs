//! The offsite leg: the store's packs, manifests and config copied to B2 through the S3 API.
//!
//! Packs and manifests are immutable once renamed into place, so each is PUT once and never
//! rewritten. The bucket listing under the prefix decides what is missing; each upload carries
//! `Content-MD5` and its signed SHA-256, and is checked afterwards by size and B2's ETag (or a
//! full read-back of locked versions with opaque ETags, sampling for unlocked copies). Object Lock headers
//! (compliance, 14 days) are set only when the bucket reports Object Lock enabled. Each managed
//! manifest waits for its config and pack retention to be verified. Nothing is ever deleted
//! remotely. Progress: `/var/lib/airgap-engine/offsite.json`; one line per run in
//! `runs.jsonl` with `kind: "offsite"`.

pub(crate) mod cleanup;
pub mod digest;
mod files;
mod rollup;
pub mod s3;

pub(crate) use files::{archive_closure, closure_of, snapshot_packs};
pub mod sigv4;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::paths::CREDS_ENV;
use crate::store::crypto::to_hex;
use crate::util::{
    Res, append_jsonl, gb, log, read_credentials, rfc3339, stamp, unix_now, write_json_atomic,
};
use s3::{Client, xml_tag};

pub const DEFAULT_PREFIX: &str = "airgap-store/";
pub const DEFAULT_CREDS: &str = "B2_VMIMAGES";
/// The creds.env family that names the production copy's bucket (the Object Lock bucket).
pub const PRODUCTION_CREDS: &str = "B2_AIRGAP";
pub const RETAIN_DAYS: u64 = 14;
/// Retention is pushed back out to 14 days once fewer than 13 remain, so a daily run extends it.
pub const EXTEND_BELOW_DAYS: u64 = 13;
const DAY: u64 = 86_400;
const SAMPLE: u64 = 64 << 10;

#[derive(Debug, Clone, PartialEq)]
pub enum Lock {
    Enabled,
    Disabled,
    /// The key may not read the setting, or the request failed; treated as not enabled.
    Unreadable(String),
}

impl Lock {
    pub fn label(&self) -> &'static str {
        match self {
            Lock::Enabled => "enabled",
            Lock::Disabled => "disabled",
            Lock::Unreadable(_) => "unreadable",
        }
    }
    pub fn detail(&self) -> String {
        match self {
            Lock::Enabled => {
                "the bucket reports Object Lock enabled; uploads carry compliance retention".into()
            }
            Lock::Disabled => {
                "the bucket reports no Object Lock; uploads carry no lock headers".into()
            }
            Lock::Unreadable(why) => {
                format!("the bucket's Object Lock setting could not be read ({why})")
            }
        }
    }
}

/// The reply to `GET /<bucket>?object-lock`.
pub fn lock_from_reply(status: u16, body: &str) -> Lock {
    let code = xml_tag(body, "Code").unwrap_or("").trim();
    match status {
        200 if xml_tag(body, "ObjectLockEnabled").map(str::trim) == Some("Enabled") => {
            Lock::Enabled
        }
        200 => Lock::Disabled,
        404 if code == "ObjectLockConfigurationNotFoundError" => Lock::Disabled,
        _ => Lock::Unreadable(format!("HTTP {status} {code}").trim().to_string()),
    }
}

/// The lock headers for a new object: compliance until `now` plus 14 days, and only when the
/// bucket reports Object Lock enabled. Any other state gets none.
pub fn lock_headers(lock: &Lock, now: u64) -> Vec<(String, String)> {
    lock_through(lock, retain_until(now))
}

fn lock_through(lock: &Lock, until: u64) -> Vec<(String, String)> {
    if *lock != Lock::Enabled {
        return Vec::new();
    }
    vec![
        ("x-amz-object-lock-mode".into(), "COMPLIANCE".into()),
        ("x-amz-object-lock-retain-until-date".into(), rfc3339(until)),
    ]
}

fn retain_until(now: u64) -> u64 {
    now + RETAIN_DAYS * DAY
}

/// Parses `2026-11-30T01:30:00Z` (and fractional seconds or `.000Z`) to Unix seconds.
pub fn parse_rfc3339(s: &str) -> Option<u64> {
    let b = s.trim();
    if b.len() < 20 || !b.ends_with('Z') {
        return None;
    }
    let num = |r: std::ops::Range<usize>| b.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hh, mm, ss) = (num(11..13)?, num(14..16)?, num(17..19)?);
    // Howard Hinnant's days_from_civil.
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let t = u64::try_from(days * 86_400 + hh * 3600 + mm * 60 + ss).ok()?;
    // A retention date must be a real UTC instant. Never normalize a bogus
    // month or day into a different, potentially much longer lock.
    let fraction = b.get(19..b.len() - 1)?;
    if !fraction.is_empty() {
        let digits = fraction.strip_prefix('.')?;
        if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
    }
    (rfc3339(t).strip_suffix('Z')? == b.get(..19)?).then_some(t)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Config,
    Pack,
    Manifest,
}

/// One file of the store, by its path relative to the store root.
#[derive(Debug, Clone, PartialEq)]
pub struct Local {
    pub rel: String,
    pub size: u64,
    pub kind: Kind,
    root: PathBuf,
}

fn safe_rel(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.starts_with('/')
        && rel
            .split('/')
            .all(|s| !s.is_empty() && s != "." && s != "..")
        && rel
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))
}

/// The prefix every key goes under: relative, ends in `/`, plain characters.
pub fn valid_prefix(p: &str) -> bool {
    p.ends_with('/') && safe_rel(p.trim_end_matches('/')) && !p.contains("//")
}

/// config.json, every pack and every manifest under the store root.
#[cfg(test)]
fn scan(root: &Path) -> Res<Vec<Local>> {
    files::scan_volumes(&[root.to_path_buf()])
}

/// What a run uploads: local files missing remotely or whose remote size differs, config first,
/// then packs, then manifests, so a manifest never lands before the packs it needs.
#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    pub upload: Vec<Local>,
    pub present: usize,
    /// Remote copies whose size differs from the local file; uploaded again as a new version.
    pub replaced: Vec<String>,
    /// Remote objects with no local file (a pack GC removed, say). Left alone: never deleted.
    pub remote_only: usize,
}

/// `remote` is keyed by the path relative to the prefix.
pub fn plan(local: &[Local], remote: &BTreeMap<String, u64>) -> Plan {
    let mut p = Plan::default();
    for l in local {
        match remote.get(&l.rel) {
            Some(&s) if s == l.size => p.present += 1,
            Some(_) => {
                p.replaced.push(l.rel.clone());
                p.upload.push(l.clone());
            }
            None => p.upload.push(l.clone()),
        }
    }
    let names: HashSet<&str> = local.iter().map(|l| l.rel.as_str()).collect();
    p.remote_only = remote
        .keys()
        .filter(|k| !names.contains(k.as_str()))
        .count();
    p.upload
        .sort_by(|a, b| a.kind.cmp(&b.kind).then(a.rel.cmp(&b.rel)));
    p
}

/// The live-check subset: the newest manifest and the first two packs by name. No config.
pub fn test_subset(local: &[Local]) -> Vec<Local> {
    let mut v: Vec<Local> = local
        .iter()
        .filter(|l| l.kind == Kind::Pack)
        .take(2)
        .cloned()
        .collect();
    v.extend(
        local
            .iter()
            .filter(|l| l.kind == Kind::Manifest)
            .max_by(|a, b| a.rel.cmp(&b.rel))
            .cloned(),
    );
    v
}

/// The ETag of a single-part upload is the body's MD5 in hex. None: not MD5-shaped (multipart
/// or another scheme), so it proves nothing either way.
pub fn etag_matches(etag: &str, md5: &[u8; 16]) -> Option<bool> {
    let e = etag.trim().trim_matches('"').to_ascii_lowercase();
    (e.len() == 32 && e.bytes().all(|c| c.is_ascii_hexdigit())).then(|| e == to_hex(md5))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Obj {
    pub size: u64,
    #[serde(default)]
    pub md5: Option<String>,
    /// When this engine uploaded it; None for a copy found already in the bucket.
    #[serde(default)]
    pub uploaded: Option<String>,
    #[serde(default)]
    pub verified: Option<String>,
    #[serde(default)]
    pub retain_until: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct State {
    pub schema: u32,
    pub updated: String,
    /// The destination: bucket and prefix. A file written before the bucket was recorded has
    /// an empty one and is not carried on from.
    #[serde(default)]
    pub bucket: String,
    pub prefix: String,
    pub endpoint: String,
    /// The creds.env names the run used (`<CREDS>_KEY_ID` and so on), never a value.
    pub creds: String,
    pub lock: String,
    pub lock_detail: String,
    #[serde(default)]
    lock_required: bool,
    pub local_objects: usize,
    pub local_bytes: u64,
    pub remote_objects: usize,
    pub remote_bytes: u64,
    pub pending: usize,
    /// The start of the first run that found objects pending, kept until a run finds none.
    #[serde(default)]
    pub pending_since: Option<String>,
    #[serde(default)]
    pub last_run: serde_json::Value,
    #[serde(default)]
    pub objects: BTreeMap<String, Obj>,
}

pub struct Options {
    pub prefix: String,
    pub creds: String,
    pub test_subset: bool,
    pub state_dir: PathBuf,
    /// Uploads at once inside a batch (config, packs, manifests); 1 is the old one-at-a-time.
    pub jobs: usize,
}

/// Uploads at once when `--jobs` is not given: 4 reached 82 MB/s and 8 reached 91 MB/s against
/// 16 MB/s for 1 (rclone to the lock bucket), near the backups VM host's 1 Gb NIC.
pub const DEFAULT_JOBS: usize = 8;

/// Manifests wait for a later run when anything before them failed: a manifest that lands
/// while one of its packs is missing names data the bucket does not hold.
pub fn hold_back(kind: Kind, earlier_errors: usize) -> bool {
    kind == Kind::Manifest && earlier_errors > 0
}

/// Run up to `jobs` items concurrently and present results to the caller in completion order.
/// Each worker waits for its result to be accepted before taking another item. On error the
/// caller drops the assignment channels and joins the workers already in flight.
pub fn pool<T: Sync, R: Send>(
    items: &[T],
    jobs: usize,
    work: impl Fn(&T) -> R + Sync,
    mut each: impl FnMut(&T, R) -> Res<()>,
) -> Res<()> {
    let (done, results) = mpsc::channel();
    std::thread::scope(|scope| {
        let mut pending = items.iter();
        let mut workers = Vec::new();
        for (id, first) in pending.by_ref().take(jobs.max(1)).enumerate() {
            let (assign, next) = mpsc::channel::<Option<&T>>();
            workers.push(assign);
            let (done, work) = (done.clone(), &work);
            scope.spawn(move || {
                let mut current = Some(first);
                while let Some(item) = current {
                    if done.send((id, item, work(item))).is_err() {
                        break;
                    }
                    current = next.recv().unwrap_or(None);
                }
            });
        }
        drop(done);
        for (id, item, result) in results {
            each(item, result)?;
            workers[id]
                .send(pending.next())
                .map_err(|_| "offsite worker stopped")?;
        }
        Ok(())
    })
}

fn checked_head(c: &Client, key: &str, size: u64) -> Res<s3::Response> {
    let head = c.head(key)?;
    if head.status != 200 {
        return Err(format!("HEAD: {}", c.redact(&head.why())));
    }
    let length = head
        .header("content-length")
        .and_then(|value| value.parse().ok());
    if length != Some(size) {
        return Err(format!(
            "remote size {length:?} differs from the local {size} bytes"
        ));
    }
    Ok(head)
}

fn compliance_until(head: &s3::Response) -> Option<u64> {
    if head.header("x-amz-object-lock-mode") != Some("COMPLIANCE") {
        return None;
    }
    head.header("x-amz-object-lock-retain-until-date")
        .and_then(parse_rfc3339)
}

fn immutable_version(reply: &s3::Response) -> Res<&str> {
    reply
        .header("x-amz-version-id")
        .filter(|v| !v.is_empty() && *v != "null")
        .ok_or_else(|| "no immutable object version reported".into())
}

fn verify_ranges(
    c: &Client,
    key: &str,
    file: &File,
    size: u64,
    version: Option<&str>,
) -> Res<&'static str> {
    if size == 0 {
        return Ok("size");
    }
    let full = version.is_some();
    let mut ranges = Vec::new();
    if full {
        // Multipart or opaque ETags carry no content digest. Compare all bytes of a
        // managed version in bounded reads before relying on that version for expiry.
        let step = s3::MAX_GET_BYTES as u64;
        let mut start = 0;
        while start < size {
            let last = (size - start).min(step) + start - 1;
            ranges.push((start, last));
            start = last + 1;
        }
    } else {
        ranges.push((0, SAMPLE.min(size) - 1));
        if size > SAMPLE {
            ranges.push((size - SAMPLE, size - 1));
        }
    }
    for (start, end) in ranges {
        let reply = c.get_range(key, start, end, version)?;
        if let Some(expected) = version
            && immutable_version(&reply)? != expected
        {
            return Err("object version changed during range verification".into());
        }
        let mut expected = vec![0; (end - start + 1) as usize];
        file.read_exact_at(&mut expected, start)
            .map_err(|e| e.to_string())?;
        if reply.status != 206 || reply.body != expected {
            return Err(format!("read-back of bytes {start}-{end} differs"));
        }
    }
    Ok(if full {
        "size and full version read-back"
    } else {
        "size and read-back of the first and last 64 KiB"
    })
}

fn verify(
    c: &Client,
    key: &str,
    file: &File,
    digest: &digest::FileDigest,
    until: Option<u64>,
    uploaded_version: Option<&str>,
) -> Res<(&'static str, Option<u64>)> {
    let head = checked_head(c, key, digest.size)?;
    if let Some(expected) = uploaded_version
        && immutable_version(&head)? != expected
    {
        return Err("current object version differs from upload receipt".into());
    }
    let held = compliance_until(&head);
    if until.is_some_and(|until| held.is_none_or(|held| held < until)) {
        return Err(
            "compliance retention readback is below the required deadline after upload".into(),
        );
    }
    let how = match etag_matches(head.header("etag").unwrap_or(""), &digest.md5) {
        Some(true) => "size and MD5 ETag",
        Some(false) => return Err("ETag differs from the local MD5".into()),
        None => verify_ranges(c, key, file, digest.size, uploaded_version)?,
    };
    Ok((how, held))
}

struct LockBucket<'a> {
    client: &'a Client,
    prefix: &'a str,
    objects: &'a BTreeMap<String, Obj>,
    versions: std::sync::Mutex<BTreeMap<String, String>>,
    digests: std::sync::Mutex<BTreeMap<String, String>>,
}

impl LockBucket<'_> {
    fn observe(&self, path: &str, version: &str) -> Res<()> {
        let mut versions = self
            .versions
            .lock()
            .map_err(|_| "version tracking interrupted")?;
        let first = versions
            .entry(path.into())
            .or_insert_with(|| version.to_string());
        if first != version {
            return Err("object version changed while checking retention".into());
        }
        Ok(())
    }
}

impl rollup::Storage for LockBucket<'_> {
    fn retained(&self, object: &Local) -> Res<Option<u64>> {
        let key = format!("{}{}", self.prefix, object.rel);
        let head = checked_head(self.client, &key, object.size)?;
        let version = immutable_version(&head)?;
        self.observe(&object.rel, version)?;
        let etag = head.header("etag").unwrap_or("").trim().trim_matches('"');
        let is_md5 = etag.len() == 32 && etag.bytes().all(|byte| byte.is_ascii_hexdigit());
        let verified_md5 = self
            .objects
            .get(&object.rel)
            .filter(|stamp| stamp.verified.is_some())
            .and_then(|stamp| stamp.md5.as_deref());
        // Config and manifests can change under a stable filename. A pack name
        // is immutable, so only the first verification needs to hash legacy packs.
        if is_md5 {
            let expected = if object.kind == Kind::Pack
                && let Some(expected) = verified_md5
            {
                expected.to_owned()
            } else {
                let cached = self
                    .digests
                    .lock()
                    .map_err(|_| "digest tracking interrupted")?
                    .get(&object.rel)
                    .cloned();
                if let Some(digest) = cached {
                    digest
                } else {
                    let digest = to_hex(&digest::reader(object.open()?)?.md5);
                    self.digests
                        .lock()
                        .map_err(|_| "digest tracking interrupted")?
                        .insert(object.rel.clone(), digest.clone());
                    digest
                }
            };
            if !etag.eq_ignore_ascii_case(&expected) {
                return Err("ETag differs from the verified MD5".into());
            }
        } else {
            verify_ranges(
                self.client,
                &key,
                &object.open()?,
                object.size,
                Some(version),
            )?;
        }
        Ok(compliance_until(&head))
    }

    fn extend(&self, object: &Local, until: u64) -> Res<()> {
        let version = self
            .versions
            .lock()
            .map_err(|_| "version tracking interrupted")?
            .get(&object.rel)
            .cloned()
            .ok_or("no checked version to protect")?;
        let reply = self.client.put_retention(
            &format!("{}{}", self.prefix, object.rel),
            &version,
            &rfc3339(until),
        )?;
        if reply.status != 200 {
            return Err(self.client.redact(&reply.why()));
        }
        Ok(())
    }
}

pub fn run(o: &Options) -> Res<bool> {
    if !valid_prefix(&o.prefix) {
        return Err(format!(
            "bad prefix {:?}: relative, ending in /, letters, digits, - _ . only",
            o.prefix
        ));
    }
    if o.test_subset && o.prefix == DEFAULT_PREFIX {
        return Err("--test-subset needs a scratch --prefix, not the store's own".into());
    }
    crate::reconnect::store()?;
    let _job = crate::journal::job("offsite", None)?;
    let started = unix_now();
    let creds = read_credentials(CREDS_ENV)?;
    let get = |suffix: &str| -> Res<String> {
        let name = format!("{}_{suffix}", o.creds);
        creds
            .get(&name)
            .filter(|v| !v.is_empty())
            .cloned()
            .ok_or_else(|| format!("{name} is missing from {CREDS_ENV}"))
    };
    let (key_id, secret, bucket) = (get("KEY_ID")?, get("APP_KEY")?, get("BUCKET")?);
    let endpoint = s3::b2_s3_endpoint(&key_id, &secret)?;
    let c = Client::new(&endpoint, &bucket, &key_id, &secret)?;
    let lock = c.lock_state();
    log(&format!("{}: {}", c.endpoint(), lock.detail()));

    let pinned = crate::repository::pin_all()?;
    let roots = pinned
        .iter()
        .map(|volume| volume.io_path())
        .collect::<Vec<_>>();
    let all = files::scan_volumes(&roots)?;
    let local = if o.test_subset {
        test_subset(&all)
    } else {
        all
    };
    let remote: BTreeMap<String, u64> = c
        .list(&o.prefix)?
        .into_iter()
        .filter_map(|(k, s)| k.strip_prefix(&o.prefix).map(|r| (r.to_string(), s)))
        .collect();
    let p = plan(&local, &remote);
    log(&format!(
        "{} local objects ({} GB): {} already offsite, {} to upload ({} GB), {} size mismatches, {} remote-only left alone",
        local.len(),
        gb(local.iter().map(|l| l.size).sum()),
        p.present,
        p.upload.len(),
        gb(p.upload.iter().map(|l| l.size).sum()),
        p.replaced.len(),
        p.remote_only
    ));

    let production = is_production(&bucket, &o.prefix, &creds);
    let state_path = state_path(&o.state_dir, production, &bucket, &o.prefix);
    let mut st = load_state(&state_path, &bucket, &o.prefix)?;
    let managed = !o.test_subset && lock == Lock::Enabled;
    // An interrupted run must never lend its predecessor's proof to partial updates.
    if let Some(last) = st.last_run.as_object_mut() {
        last.remove("dependency_locks_verified");
        last.remove("verified_maps");
        last.remove("map_fingerprints");
    }
    st.lock_required |= !o.test_subset && (managed || st.lock == Lock::Enabled.label());
    let lock_unavailable = !o.test_subset
        && !managed
        && (st.lock_required || production && matches!(lock, Lock::Unreadable(_)));
    st.objects.retain(|k, v| remote.get(k) == Some(&v.size));
    for (k, s) in &remote {
        st.objects.entry(k.clone()).or_insert(Obj {
            size: *s,
            ..Obj::default()
        });
    }
    let save = |st: &mut State| -> Res<()> {
        st.schema = 1;
        st.updated = rfc3339(unix_now());
        st.bucket = bucket.clone();
        st.prefix = o.prefix.clone();
        st.endpoint = c.endpoint();
        st.creds = format!("{}_*", o.creds);
        st.lock = lock.label().into();
        st.lock_detail = lock.detail();
        st.remote_objects = st.objects.len();
        st.remote_bytes = st.objects.values().map(|v| v.size).sum();
        write_json_atomic(
            &state_path,
            &serde_json::to_value(&*st).map_err(|e| e.to_string())?,
        )
    };

    save(&mut st)?;
    let mut errors = Vec::new();
    if lock_unavailable {
        errors.push(format!(
            "required Object Lock is unavailable: {}",
            lock.detail()
        ));
    }
    let (mut uploaded, mut up_bytes, mut verified) = (0usize, 0u64, 0usize);
    let (mut put_secs, mut wall_secs) = (0f64, 0f64);
    let mut methods = BTreeSet::new();
    let jobs = o.jobs.max(1);
    let mut held = 0usize;
    let mut extended = 0;
    let mut publish = BTreeMap::<String, u64>::new();
    let mut fingerprints = BTreeMap::new();
    // One object: digest, PUT with the lock headers, then HEAD to verify. Runs on a worker.
    let upload_one = |l: &Local,
                      requested: Option<u64>|
     -> Res<(digest::FileDigest, &'static str, f64, Option<u64>)> {
        let deadline =
            (lock == Lock::Enabled).then(|| requested.unwrap_or_else(|| retain_until(started)));
        let headers = requested.map_or_else(
            || lock_headers(&lock, started),
            |until| lock_through(&lock, until),
        );
        let key = format!("{}{}", o.prefix, l.rel);
        let file = l.open()?;
        let d = digest::reader(&file)?;
        if d.size != l.size {
            return Err("archive object changed while hashing".into());
        }
        let t = Instant::now();
        let r = c.put_fd(&key, &file, &d.md5, &d.sha256, &headers)?;
        let secs = t.elapsed().as_secs_f64();
        if r.status != 200 {
            return Err(format!("PUT: {}", c.redact(&r.why())));
        }
        let version = deadline.map(|_| immutable_version(&r)).transpose()?;
        let (how, retained) = verify(&c, &key, &file, &d, deadline, version)?;
        if let (Some(requested), Some(held)) = (requested, retained)
            && held > requested
        {
            return Err(
                "manifest lock exceeds the checked dependency window, retry to extend its packs"
                    .into(),
            );
        }
        Ok((d, how, secs, retained))
    };
    // Upload config and packs first. Both new and existing managed manifests use the same
    // retention barrier before they are published or extended.
    for kind in [Kind::Config, Kind::Pack, Kind::Manifest] {
        let batch: Vec<&Local> = p.upload.iter().filter(|l| l.kind == kind).collect();
        if kind == Kind::Manifest
            && managed
            && errors.is_empty()
            && local.iter().any(|object| object.kind == Kind::Manifest)
        {
            let checked = (|| {
                let repo = crate::store::open_default()?;
                let dependencies = rollup::dependencies(&repo)?;
                for name in repo.list_snapshots()? {
                    fingerprints.insert(
                        format!("snapshots/{name}.snap"),
                        repo.map_fingerprint(&name)?,
                    );
                }
                let bucket = LockBucket {
                    client: &c,
                    prefix: &o.prefix,
                    objects: &st.objects,
                    versions: Default::default(),
                    digests: Default::default(),
                };
                let protected =
                    rollup::protect(&bucket, &dependencies, &local, &batch, jobs, started)?;
                let digests = bucket
                    .digests
                    .into_inner()
                    .map_err(|_| "digest tracking interrupted")?;
                Ok::<_, String>((protected, digests))
            })();
            match checked {
                Ok((protected, digests)) => {
                    for (path, md5) in digests {
                        let stamp = st
                            .objects
                            .get_mut(&path)
                            .ok_or("checked object is absent")?;
                        stamp.md5 = Some(md5);
                        stamp.verified = Some(format!("{} size and MD5 ETag", rfc3339(unix_now())));
                    }
                    publish = protected.publish;
                    extended = protected.extended;
                    log(&format!(
                        "Object Lock retention: {} confirmed, {extended} extended",
                        protected.deadlines.len(),
                    ));
                    for (relative, until) in protected.deadlines {
                        if let Some(object) = st.objects.get_mut(&relative) {
                            object.retain_until = Some(rfc3339(until));
                        }
                    }
                }
                Err(why) => {
                    let error = format!("Object Lock retention: {}", c.redact(&why));
                    log(&error);
                    errors.push(error);
                }
            }
        }
        if hold_back(kind, errors.len()) {
            held = batch.len();
            if held > 0 {
                log(&format!(
                    "{held} manifests held back after an upload or retention failure"
                ));
            }
            continue;
        }
        if batch.is_empty() || lock_unavailable {
            continue;
        }
        let wall = Instant::now();
        pool(
            &batch,
            jobs,
            |l| {
                if managed && l.kind == Kind::Manifest && !publish.contains_key(&l.rel) {
                    return Err("missing verified retention plan".into());
                }
                upload_one(l, publish.get(&l.rel).copied())
            },
            |l, res| {
                match res {
                    Ok((d, how, secs, until)) => {
                        uploaded += 1;
                        verified += 1;
                        up_bytes += d.size;
                        put_secs += secs;
                        log(&format!(
                            "{}: {} bytes in {secs:.1} s ({:.1} MB/s), verified by {how}",
                            l.rel,
                            d.size,
                            d.size as f64 / secs.max(1e-9) / 1e6
                        ));
                        methods.insert(how);
                        let now = rfc3339(unix_now());
                        st.objects.insert(
                            l.rel.clone(),
                            Obj {
                                size: d.size,
                                md5: Some(to_hex(&d.md5)),
                                uploaded: Some(now.clone()),
                                verified: Some(format!("{now} {how}")),
                                retain_until: until.map(rfc3339),
                            },
                        );
                        save(&mut st)?;
                    }
                    Err(e) => {
                        let e = c.redact(&e);
                        log(&format!("{}: FAILED {e}", l.rel));
                        errors.push(format!("{}: {e}", l.rel));
                    }
                }
                Ok(())
            },
        )?;
        wall_secs += wall.elapsed().as_secs_f64();
    }

    let finished = unix_now();
    st.local_objects = local.len();
    st.local_bytes = local.iter().map(|l| l.size).sum();
    st.pending = local
        .iter()
        .filter(|l| {
            st.objects
                .get(&l.rel)
                .is_none_or(|object| object.size != l.size)
        })
        .count();
    st.pending_since = pending_since(st.pending, st.pending_since.take(), started);
    let ok = errors.is_empty() && st.pending == 0;
    let verified_maps: BTreeMap<_, _> = if managed && ok && production {
        local
            .iter()
            .filter(|item| item.kind == Kind::Manifest)
            .filter_map(|item| Some((&item.rel, st.objects.get(&item.rel)?.retain_until.as_ref()?)))
            .collect()
    } else {
        BTreeMap::new()
    };
    let summary = json!({
        "kind": "offsite",
        "run": stamp(started),
        "started": rfc3339(started),
        "finished": rfc3339(finished),
        "seconds": finished - started,
        "ok": ok,
        "bucket": bucket,
        "prefix": o.prefix,
        "production": production,
        "test_subset": o.test_subset,
        "lock": lock.label(),
        "local_objects": local.len(),
        "present": p.present,
        "uploaded": uploaded,
        "uploaded_bytes": up_bytes,
        "jobs": jobs,
        "upload_seconds": (put_secs * 10.0).round() / 10.0,
        "wall_seconds": (wall_secs * 10.0).round() / 10.0,
        "mb_per_s": if wall_secs > 0.0 && uploaded > 0 { ((up_bytes as f64 / wall_secs / 1e6) * 10.0).round() / 10.0 } else { 0.0 },
        "held_back": held,
        "verified": verified,
        "verified_by": methods,
        "replaced": p.replaced,
        "remote_only": p.remote_only,
        "extended": extended,
        "dependency_locks_verified": !verified_maps.is_empty(),
        "pending": st.pending,
        "pending_since": st.pending_since,
        "errors": errors,
    });
    st.last_run = summary.clone();
    if !verified_maps.is_empty() {
        st.last_run["map_fingerprints"] = json!(fingerprints);
        st.last_run["verified_maps"] = json!(verified_maps);
    }
    save(&mut st)?;
    append_jsonl(&o.state_dir.join("runs.jsonl"), &summary)?;
    log(&format!(
        "offsite {}: {uploaded} uploaded ({} GB), {verified} verified, {} pending, {} errors",
        if ok { "ok" } else { "FAILED" },
        gb(up_bytes),
        st.pending,
        errors.len()
    ));
    if production && ok && o.state_dir == Path::new(crate::paths::STATE_DIR) {
        cleanup::retry_cleanup()?;
    }
    Ok(ok)
}

/// The production copy is the store's own prefix in the bucket `B2_AIRGAP_BUCKET` names; a
/// run to any other bucket or prefix is not, whatever its creds family.
fn is_production(bucket: &str, prefix: &str, creds: &BTreeMap<String, String>) -> bool {
    prefix == DEFAULT_PREFIX
        && creds
            .get(&format!("{PRODUCTION_CREDS}_BUCKET"))
            .is_some_and(|b| !b.is_empty() && b == bucket)
}

/// The state file of a run: `offsite.json`, which the console reads, belongs to the production
/// copy; a run to any other destination keeps its own file, named by bucket and prefix.
fn state_path(dir: &Path, production: bool, bucket: &str, prefix: &str) -> PathBuf {
    if production {
        dir.join("offsite.json")
    } else {
        let name = format!("{bucket}_{}", prefix.trim_end_matches('/')).replace('/', "_");
        dir.join(format!("offsite-{name}.json"))
    }
}

/// The state a run to `bucket`/`prefix` carries on from (`pending_since` above all). Missing is
/// a first run; unreadable is an error, so a run never starts over and drops what the file
/// carried. A file another destination wrote holds nothing of this one's, nor does one written
/// before the bucket was recorded: whose it was is unknown, so the run starts afresh.
fn load_state(path: &Path, bucket: &str, prefix: &str) -> Res<State> {
    let Some(v) = crate::util::read_json(path)? else {
        return Ok(State::default());
    };
    let st: State = serde_json::from_value(v).map_err(|e| {
        format!(
            "state file {} is unreadable ({e}); repair or remove it first",
            path.display()
        )
    })?;
    if st.prefix != prefix || st.bucket != bucket {
        log(&format!(
            "{} holds {}/{}, not {bucket}/{prefix}; starting this destination's state afresh",
            path.display(),
            st.bucket,
            st.prefix
        ));
        return Ok(State::default());
    }
    Ok(st)
}

/// When objects first became pending: kept while any are, set to this run's start when some
/// first are, cleared when none are.
fn pending_since(pending: usize, prev: Option<String>, started: u64) -> Option<String> {
    if pending == 0 {
        None
    } else {
        prev.or_else(|| Some(rfc3339(started)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_mirror_pins_ranges_and_lock_writes_to_the_observed_version() {
        use super::rollup::Storage;
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use std::time::Duration;

        let root = crate::testdir::TempDir::new("mirror-version");
        std::fs::write(root.0.join("fixture"), b"pack").unwrap();
        let item = Local::load(&root.0, "fixture".into(), Kind::Pack).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let client = Client::new(&endpoint, "bucket", "fixture", "fixture").unwrap();
        let server = std::thread::spawn(move || {
            let mut lines = Vec::new();
            for (verb, version) in [
                ("HEAD", "a+1"),
                ("GET", "a+1"),
                ("PUT", "a+1"),
                ("HEAD", "a+2"),
                ("HEAD", "a+1"),
                ("GET", "a+2"),
                ("HEAD", "a+2"),
                ("HEAD", "null"),
            ] {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(4)))
                    .unwrap();
                let mut input = BufReader::new(stream);
                let mut request = String::new();
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    assert_ne!(input.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(size) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = size.trim().parse().unwrap();
                    }
                    request.push_str(&line);
                }
                lines.push(request.lines().next().unwrap().to_owned());
                let mut body = vec![0; length];
                input.read_exact(&mut body).unwrap();
                if verb == "PUT" {
                    assert!(
                        String::from_utf8(body)
                            .unwrap()
                            .contains("2026-11-15T00:00:00Z")
                    );
                }
                let (status, size, payload) = match verb {
                    "GET" => ("206 Partial Content", 4, "pack"),
                    "PUT" => ("200 OK", 0, ""),
                    _ => ("200 OK", 4, ""),
                };
                write!(input.get_mut(),"HTTP/1.1 {status}\r\nContent-Length: {size}\r\nx-amz-version-id: {version}\r\nConnection: close\r\n\r\n{payload}").unwrap();
            }
            lines
        });
        let bucket = LockBucket {
            client: &client,
            prefix: "copy/",
            objects: &BTreeMap::new(),
            versions: Default::default(),
            digests: Default::default(),
        };
        assert_eq!(bucket.retained(&item).unwrap(), None);
        bucket.extend(&item, 1_794_700_800).unwrap();
        assert!(
            bucket
                .retained(&item)
                .unwrap_err()
                .contains("version changed while checking")
        );
        assert!(
            bucket
                .retained(&item)
                .unwrap_err()
                .contains("changed during range")
        );
        let file = item.open().unwrap();
        let hash = digest::reader(&file).unwrap();
        assert!(
            verify(
                &client,
                "copy/fixture",
                &file,
                &hash,
                Some(1_794_700_800),
                Some("a+1")
            )
            .unwrap_err()
            .contains("differs from upload")
        );
        assert!(bucket.retained(&item).unwrap_err().contains("no immutable"));
        let lines = server.join().unwrap();
        assert_eq!(
            lines[1],
            "GET /bucket/copy/fixture?versionId=a%2B1 HTTP/1.1"
        );
        assert_eq!(
            lines[2],
            "PUT /bucket/copy/fixture?retention=&versionId=a%2B1 HTTP/1.1"
        );
    }

    #[test]
    fn pending_since_holds_until_nothing_is_pending() {
        let a = pending_since(4, None, 1_800_000_000);
        assert_eq!(a.as_deref(), Some(rfc3339(1_800_000_000).as_str()));
        let b = pending_since(2, a.clone(), 1_800_086_400);
        assert_eq!(b, a);
        assert_eq!(pending_since(0, b, 1_800_172_800), None);
    }

    fn l(rel: &str, size: u64, kind: Kind) -> Local {
        Local {
            rel: rel.into(),
            size,
            kind,
            root: PathBuf::new(),
        }
    }

    /// offsite.json is the production copy's state, which the console reads: only the store's
    /// prefix in the production bucket is production, a run to any other destination never
    /// replaces it, and an unreadable file is an error, never a fresh start that drops
    /// `pending_since` and with it the console's offsite-pending alert.
    #[test]
    fn only_the_production_destination_owns_the_store_copy_state() {
        let creds: BTreeMap<String, String> =
            [("B2_AIRGAP_BUCKET".to_string(), "lock".to_string())].into();
        assert!(is_production("lock", DEFAULT_PREFIX, &creds));
        // Another bucket with the same prefix, or the same bucket elsewhere, is not.
        assert!(!is_production("vmimages", DEFAULT_PREFIX, &creds));
        assert!(!is_production("lock", "airgap-offsite-test/", &creds));
        assert!(!is_production("lock", DEFAULT_PREFIX, &BTreeMap::new()));
        let t = crate::testdir::TempDir::new("offsite-state");
        let store = state_path(&t.0, true, "lock", DEFAULT_PREFIX);
        let other = state_path(&t.0, false, "vmimages", DEFAULT_PREFIX);
        assert_eq!(
            store,
            t.0.join("offsite.json"),
            "the console reads this one"
        );
        assert_eq!(other, t.0.join("offsite-vmimages_airgap-store.json"));
        let st = State {
            bucket: "lock".into(),
            prefix: DEFAULT_PREFIX.into(),
            pending: 3,
            pending_since: Some("2026-11-14T06:00:00Z".into()),
            ..Default::default()
        };
        std::fs::write(&store, serde_json::to_vec(&st).unwrap()).unwrap();
        let back = load_state(&store, "lock", DEFAULT_PREFIX).unwrap();
        assert_eq!(back.pending_since, st.pending_since);
        let elsewhere = load_state(&store, "vmimages", DEFAULT_PREFIX).unwrap();
        assert!(elsewhere.pending_since.is_none());
        // Written before the bucket was recorded: whose it was is unknown, so nothing carries.
        let old = State {
            prefix: DEFAULT_PREFIX.into(),
            pending: 3,
            pending_since: st.pending_since.clone(),
            ..Default::default()
        };
        std::fs::write(&store, serde_json::to_vec(&old).unwrap()).unwrap();
        let fresh = load_state(&store, "lock", DEFAULT_PREFIX).unwrap();
        assert!(fresh.pending_since.is_none() && fresh.pending == 0);
        std::fs::write(&store, b"{\"prefix\": \"airgap-st").unwrap();
        assert!(load_state(&store, "lock", DEFAULT_PREFIX).is_err());
    }

    #[test]
    fn plan_uploads_missing_and_mismatched_in_dependency_order() {
        let local = vec![
            l("snapshots/20261116-010000_secrets.snap", 5, Kind::Manifest),
            l("packs/bb/b.pack", 20, Kind::Pack),
            l("config.json", 1, Kind::Config),
            l("packs/aa/a.pack", 10, Kind::Pack),
            l("packs/cc/c.pack", 30, Kind::Pack),
        ];
        let remote: BTreeMap<String, u64> = [
            ("packs/aa/a.pack".to_string(), 10),
            ("packs/cc/c.pack".to_string(), 29),
            ("packs/dd/gone.pack".to_string(), 40),
        ]
        .into_iter()
        .collect();
        let p = plan(&local, &remote);
        let order: Vec<&str> = p.upload.iter().map(|x| x.rel.as_str()).collect();
        assert_eq!(
            order,
            [
                "config.json",
                "packs/bb/b.pack",
                "packs/cc/c.pack",
                "snapshots/20261116-010000_secrets.snap"
            ]
        );
        assert_eq!(p.present, 1);
        assert_eq!(p.replaced, ["packs/cc/c.pack"]);
        assert_eq!(p.remote_only, 1);
        // Everything present: nothing to do.
        let all: BTreeMap<String, u64> = local.iter().map(|x| (x.rel.clone(), x.size)).collect();
        let p = plan(&local, &all);
        assert!(p.upload.is_empty());
        assert_eq!(p.present, 5);
    }

    #[test]
    fn subset_is_one_manifest_and_two_packs() {
        let local = vec![
            l("config.json", 1, Kind::Config),
            l("packs/aa/a.pack", 10, Kind::Pack),
            l("packs/bb/b.pack", 20, Kind::Pack),
            l("packs/cc/c.pack", 30, Kind::Pack),
            l("snapshots/20261115-010000_secrets.snap", 5, Kind::Manifest),
            l("snapshots/20261116-010000_secrets.snap", 5, Kind::Manifest),
        ];
        let s: Vec<String> = test_subset(&local).into_iter().map(|x| x.rel).collect();
        assert_eq!(
            s,
            [
                "packs/aa/a.pack",
                "packs/bb/b.pack",
                "snapshots/20261116-010000_secrets.snap"
            ]
        );
    }

    /// The guard: lock headers only when the bucket says Object Lock is enabled. An unreadable
    /// setting (the current key) or a bucket without it gets a plain PUT.
    #[test]
    fn lock_headers_only_when_enabled() {
        let now = 1_794_700_800; // 2026-11-15T00:00:00Z
        assert!(lock_headers(&Lock::Disabled, now).is_empty());
        assert!(lock_headers(&Lock::Unreadable("HTTP 403 AccessDenied".into()), now).is_empty());
        assert_eq!(
            lock_headers(&Lock::Enabled, now),
            vec![
                (
                    "x-amz-object-lock-mode".to_string(),
                    "COMPLIANCE".to_string()
                ),
                (
                    "x-amz-object-lock-retain-until-date".to_string(),
                    "2026-11-29T00:00:00Z".to_string()
                ),
            ]
        );
    }

    #[test]
    fn lock_replies() {
        assert_eq!(
            lock_from_reply(
                200,
                "<ObjectLockConfiguration><ObjectLockEnabled>Enabled</ObjectLockEnabled></ObjectLockConfiguration>"
            ),
            Lock::Enabled
        );
        assert_eq!(
            lock_from_reply(200, "<ObjectLockConfiguration/>"),
            Lock::Disabled
        );
        assert_eq!(
            lock_from_reply(
                404,
                "<Error><Code>ObjectLockConfigurationNotFoundError</Code></Error>"
            ),
            Lock::Disabled
        );
        assert_eq!(
            lock_from_reply(403, "<Error><Code>AccessDenied</Code></Error>"),
            Lock::Unreadable("HTTP 403 AccessDenied".into())
        );
        assert!(matches!(
            lock_from_reply(404, "<Error><Code>NoSuchBucket</Code></Error>"),
            Lock::Unreadable(_)
        ));
    }

    #[test]
    fn prefixes_and_paths() {
        assert!(valid_prefix("airgap-store/"));
        assert!(valid_prefix("airgap-offsite-test/"));
        assert!(valid_prefix("a/b/"));
        for bad in [
            "",
            "/",
            "airgap-store",
            "/abs/",
            "../up/",
            "a//b/",
            "a b/",
            "a/./",
        ] {
            assert!(!valid_prefix(bad), "{bad:?}");
        }
        assert!(safe_rel("packs/aa/0123.pack"));
        assert!(!safe_rel("packs/../x"));
    }

    #[test]
    fn etags() {
        let m = digest::md5(b"abc");
        assert_eq!(
            etag_matches("\"900150983cd24fb0d6963f7d28e17f72\"", &m),
            Some(true)
        );
        assert_eq!(
            etag_matches("900150983CD24FB0D6963F7D28E17F72", &m),
            Some(true)
        );
        assert_eq!(
            etag_matches("\"00000000000000000000000000000000\"", &m),
            Some(false)
        );
        assert_eq!(
            etag_matches("\"900150983cd24fb0d6963f7d28e17f72-2\"", &m),
            None
        );
        assert_eq!(etag_matches("", &m), None);
    }

    #[test]
    fn rfc3339_round_trip() {
        for t in [0u64, 951_782_400, 1_794_700_800, 1_794_706_201] {
            assert_eq!(parse_rfc3339(&rfc3339(t)), Some(t));
        }
        assert_eq!(
            parse_rfc3339("2026-11-15T00:00:00.000Z"),
            Some(1_794_700_800)
        );
        for date in [
            "2026-11-15",
            "2026-02-29T00:00:00Z",
            "2026-13-14T10:10:10Z",
            "2026-12-31T24:00:00Z",
            "2026-12-31T23:60:00Z",
            "2026-12-31T00:00:60Z",
            "2026-12-31T00:00:00.Z",
            "2026-12-31T00:00:00.0xZ",
            "2026-12-31T00:00:00xZ",
            "2026/12/31 00:00:00Z",
        ] {
            assert_eq!(parse_rfc3339(date), None, "{date}");
        }
    }

    #[test]
    fn scan_finds_store_files() {
        let d = crate::testdir::TempDir::new("offsite-scan");
        std::fs::create_dir_all(d.join("packs/ab")).unwrap();
        std::fs::create_dir_all(d.join("snapshots")).unwrap();
        std::fs::create_dir_all(d.join("tmp")).unwrap();
        std::fs::write(d.join("config.json"), b"{}").unwrap();
        std::fs::write(d.join("packs/ab/ab01.pack"), b"12345").unwrap();
        std::fs::write(d.join("packs/ab/ab02.tmp"), b"x").unwrap();
        std::fs::write(d.join("snapshots/20261116-010000_secrets.snap"), b"123").unwrap();
        std::fs::write(d.join("tmp/half.pack"), b"x").unwrap();
        let s = scan(&d).unwrap();
        assert!(s.iter().all(|file| file.root == d.0));
        assert_eq!(
            s.iter()
                .map(|file| (file.rel.as_str(), file.size, file.kind))
                .collect::<Vec<_>>(),
            [
                ("config.json", 2, Kind::Config),
                ("packs/ab/ab01.pack", 5, Kind::Pack),
                ("snapshots/20261116-010000_secrets.snap", 3, Kind::Manifest),
            ]
        );
    }

    #[test]
    fn manifests_are_held_back_only_after_an_earlier_failure() {
        assert!(hold_back(Kind::Manifest, 1));
        assert!(!hold_back(Kind::Manifest, 0));
        assert!(!hold_back(Kind::Pack, 3));
        assert!(!hold_back(Kind::Config, 3));
    }

    #[test]
    fn the_pool_runs_every_item_once_with_at_most_jobs_at_a_time() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let first = std::sync::Barrier::new(4);
        let items: Vec<usize> = (0..40).collect();
        let (live, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let main = std::thread::current().id();
        let mut seen = Vec::new();
        pool(
            &items,
            4,
            |&i| {
                let n = live.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(n, Ordering::SeqCst);
                if i < 4 {
                    first.wait();
                }
                live.fetch_sub(1, Ordering::SeqCst);
                i * 2
            },
            |&i, r| {
                assert_eq!(
                    std::thread::current().id(),
                    main,
                    "results come back on the caller"
                );
                assert_eq!(r, i * 2);
                seen.push(i);
                Ok(())
            },
        )
        .unwrap();
        seen.sort();
        assert_eq!(seen, items);
        assert_eq!(peak.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn an_error_from_the_caller_stops_the_pool_before_the_rest_start() {
        use std::time::Duration;
        let items: Vec<usize> = (0..200).collect();
        let (started, starts) = mpsc::channel();
        let mut callbacks = 0;
        let r = pool(
            &items,
            2,
            |&i| started.send(i).unwrap(),
            |_, ()| {
                callbacks += 1;
                // Keep the first save pending. Both workers can run, but neither
                // gets a third item until the caller accepts a result.
                let started_one = || starts.recv_timeout(Duration::from_secs(5)).unwrap();
                let mut batch = [started_one(), started_one()];
                batch.sort();
                assert_eq!(batch, [0, 1]);
                assert_eq!(
                    starts.recv_timeout(Duration::from_millis(50)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );
                Err("state file not written".to_string())
            },
        );
        assert_eq!(r, Err("state file not written".to_string()));
        assert_eq!(callbacks, 1);
        assert!(starts.try_recv().is_err());
    }

    #[test]
    fn a_later_save_error_limits_work_to_accepted_items_plus_one_per_worker() {
        for jobs in [0, 1, 2, 4, 17] {
            let (started, starts) = mpsc::channel();
            let items: Vec<_> = (0..12).collect();
            let mut saved = Vec::new();
            let result = pool(
                &items,
                jobs,
                |&i| started.send(i).unwrap(),
                |&i, ()| {
                    if saved.len() == 3 {
                        return Err("cannot save".into());
                    }
                    saved.push(i);
                    Ok(())
                },
            );
            assert_eq!(result, Err("cannot save".into()));
            let mut seen: Vec<_> = starts.try_iter().collect();
            seen.sort();
            assert_eq!(seen, items[..(3 + jobs.max(1)).min(items.len())]);
            assert_eq!(saved.len(), 3);
        }
    }

    #[test]
    fn one_job_is_the_old_one_at_a_time_order() {
        let items = ["a", "b", "c", "d"];
        let mut order = Vec::new();
        pool(
            &items,
            1,
            |s| s.to_string(),
            |_, r| {
                order.push(r);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(order, ["a", "b", "c", "d"]);
    }
}
