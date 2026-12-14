//! The offsite leg: the store's packs, manifests and config copied to B2 through the S3 API.
//!
//! Packs and manifests are immutable once renamed into place, so each is PUT once and never
//! rewritten. The bucket listing under the prefix decides what is missing; each upload carries
//! `Content-MD5` and its signed SHA-256, and is checked afterwards by size and B2's ETag (or a
//! read-back of its first and last 64 KiB when the ETag is not an MD5). Object Lock headers
//! (compliance, 14 days) are set only when the bucket reports Object Lock enabled; then the
//! retention of every object a snapshot in the store still needs is extended daily. Nothing is
//! ever deleted remotely. Progress: `/var/lib/airgap-engine/offsite.json`; one line per run in
//! `runs.jsonl` with `kind: "offsite"`.

pub mod digest;
pub mod s3;
pub mod sigv4;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::paths::CREDS_ENV;
use crate::store::crypto::to_hex;
use crate::util::{
    Res, append_jsonl, gb, log, read_env_file, rfc3339, stamp, unix_now, write_json_atomic,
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
            Lock::Unreadable(why) => format!(
                "the bucket's Object Lock setting could not be read ({why}); uploads carry no lock headers"
            ),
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
    if *lock != Lock::Enabled {
        return Vec::new();
    }
    vec![
        ("x-amz-object-lock-mode".into(), "COMPLIANCE".into()),
        (
            "x-amz-object-lock-retain-until-date".into(),
            rfc3339(now + RETAIN_DAYS * DAY),
        ),
    ]
}

/// The new retain-until for an object, or None when it needs no extension. Compliance retention
/// cannot be shortened, so the result is never earlier than what the object already has.
pub fn extension(
    lock: &Lock,
    referenced: bool,
    retain_until: Option<u64>,
    now: u64,
) -> Option<u64> {
    if *lock != Lock::Enabled || !referenced {
        return None;
    }
    let target = now + RETAIN_DAYS * DAY;
    match retain_until {
        Some(u) if u >= now + EXTEND_BELOW_DAYS * DAY => None,
        Some(u) => Some(target.max(u)),
        None => Some(target),
    }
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
    u64::try_from(days * 86_400 + hh * 3600 + mm * 60 + ss).ok()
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
pub fn scan(root: &Path) -> Res<Vec<Local>> {
    let mut out = Vec::new();
    let size = |p: &Path| -> Res<u64> {
        std::fs::metadata(p)
            .map(|m| m.len())
            .map_err(|e| format!("{}: {e}", p.display()))
    };
    out.push(Local {
        rel: "config.json".into(),
        size: size(&root.join("config.json"))?,
        kind: Kind::Config,
    });
    let read = |d: &Path| -> Res<Vec<PathBuf>> {
        let mut v = Vec::new();
        for e in std::fs::read_dir(d).map_err(|e| format!("{}: {e}", d.display()))? {
            v.push(e.map_err(|e| e.to_string())?.path());
        }
        v.sort();
        Ok(v)
    };
    for sub in read(&root.join("packs"))?
        .into_iter()
        .filter(|p| p.is_dir())
    {
        for p in read(&sub)? {
            if p.extension().and_then(|e| e.to_str()) == Some("pack") {
                out.push(Local {
                    rel: rel_of(root, &p)?,
                    size: size(&p)?,
                    kind: Kind::Pack,
                });
            }
        }
    }
    for p in read(&root.join("snapshots"))? {
        if p.extension().and_then(|e| e.to_str()) == Some("snap") {
            out.push(Local {
                rel: rel_of(root, &p)?,
                size: size(&p)?,
                kind: Kind::Manifest,
            });
        }
    }
    Ok(out)
}

fn rel_of(root: &Path, p: &Path) -> Res<String> {
    let rel = p
        .strip_prefix(root)
        .map_err(|_| format!("{} is outside the store", p.display()))?
        .to_string_lossy()
        .replace('\\', "/");
    if safe_rel(&rel) {
        Ok(rel)
    } else {
        Err(format!("refusing an unexpected store path {rel:?}"))
    }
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

/// Packs holding any chunk a snapshot in the store names, and those snapshots' manifests.
fn referenced() -> Res<BTreeSet<String>> {
    let repo = crate::store::open_default()?;
    let mut live = HashSet::new();
    let mut out = BTreeSet::new();
    out.insert("config.json".to_string());
    for n in repo.list_snapshots()? {
        let s = repo.load_snapshot(&n)?;
        for f in &s.files {
            live.extend(f.chunks.iter().map(|(id, _)| *id));
        }
        out.insert(format!("snapshots/{n}.snap"));
    }
    for p in &repo.packs {
        if p.entries.iter().any(|e| live.contains(&e.id)) {
            out.insert(rel_of(&repo.root, &p.path)?);
        }
    }
    Ok(out)
}

fn verify(c: &Client, key: &str, path: &Path, d: &digest::FileDigest, lock: &Lock) -> Res<String> {
    let h = c.head(key)?;
    if h.status != 200 {
        return Err(format!("HEAD after upload: {}", c.redact(&h.why())));
    }
    let len: Option<u64> = h.header("content-length").and_then(|v| v.parse().ok());
    if len != Some(d.size) {
        return Err(format!(
            "remote size {len:?} differs from the local {} bytes",
            d.size
        ));
    }
    if *lock == Lock::Enabled && h.header("x-amz-object-lock-mode") != Some("COMPLIANCE") {
        return Err("the object has no compliance lock after upload".into());
    }
    match etag_matches(h.header("etag").unwrap_or(""), &d.md5) {
        Some(true) => Ok("size and MD5 ETag".into()),
        Some(false) => Err("ETag differs from the local MD5".into()),
        None => {
            if d.size == 0 {
                return Ok("size".into());
            }
            let mut ranges = vec![(0, SAMPLE.min(d.size) - 1)];
            if d.size > SAMPLE {
                ranges.push((d.size - SAMPLE, d.size - 1));
            }
            for (a, b) in ranges {
                let r = c.get_range(key, a, b)?;
                let want = crate::store::pack::read_at(path, a, (b - a + 1) as usize)?;
                if r.status != 206 || r.body != want {
                    return Err(format!("read-back of bytes {a}-{b} differs"));
                }
            }
            Ok("size and read-back of the first and last 64 KiB".into())
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Retention {
    Extended,
    AlreadyProtected(u64),
}

/// A rejected or ambiguous PUT is safe only if B2 confirms the requested compliance term.
fn retention_result(
    put: Res<s3::Response>,
    until: u64,
    head: impl FnOnce() -> Res<s3::Response>,
) -> Res<Retention> {
    let why = match put {
        Ok(response) if response.status == 200 => return Ok(Retention::Extended),
        Ok(response) => response.why(),
        Err(error) => error,
    };
    if let Ok(response) = head()
        && response.status == 200
        && response.header("x-amz-object-lock-mode") == Some("COMPLIANCE")
        && let Some(held) = response
            .header("x-amz-object-lock-retain-until-date")
            .and_then(parse_rfc3339)
        && held >= until
    {
        return Ok(Retention::AlreadyProtected(held));
    }
    Err(why)
}

fn extend_due(
    client: &Client,
    prefix: &str,
    jobs: usize,
    referenced: &BTreeSet<String>,
    objects: &mut BTreeMap<String, Obj>,
    errors: &mut Vec<String>,
) -> Res<usize> {
    let now = unix_now();
    let due: Vec<_> = objects
        .iter()
        .filter_map(|(key, object)| {
            let current = object.retain_until.as_deref().and_then(parse_rfc3339);
            let until = extension(&Lock::Enabled, referenced.contains(key), current, now)?;
            Some((key.clone(), until))
        })
        .collect();
    let total = due.len();
    if total == 0 {
        log("Object Lock retention: no objects need an extension");
        return Ok(0);
    }
    log(&format!(
        "Object Lock retention: checking {total} referenced objects with {} workers",
        jobs.min(total)
    ));
    let (mut checked, mut extended, mut kept, mut failed) = (0, 0, 0, 0);
    let started = Instant::now();
    let mut last_log = started;
    pool(
        &due,
        jobs,
        |(relative, until)| {
            let key = format!("{prefix}{relative}");
            retention_result(client.put_retention(&key, &rfc3339(*until)), *until, || {
                client.head(&key)
            })
        },
        |(relative, until), result| {
            let confirmed = match result {
                Ok(Retention::Extended) => {
                    extended += 1;
                    Some(*until)
                }
                Ok(Retention::AlreadyProtected(held)) => {
                    kept += 1;
                    Some(held)
                }
                Err(why) => {
                    failed += 1;
                    let message = format!(
                        "{relative}: retention not extended: {}",
                        client.redact(&why)
                    );
                    log(&message);
                    errors.push(message);
                    None
                }
            };
            if let Some(confirmed) = confirmed
                && let Some(object) = objects.get_mut(relative)
            {
                object.retain_until = Some(rfc3339(confirmed));
            }
            checked += 1;
            if checked == total || checked % 100 == 0 || last_log.elapsed().as_secs() >= 30 {
                log(&format!(
                    "Object Lock retention: {checked}/{total} checked, {extended} extended, {kept} already protected, {failed} failed ({:.1} s)",
                    started.elapsed().as_secs_f64()
                ));
                last_log = Instant::now();
            }
            Ok(())
        },
    )?;
    Ok(extended)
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
    let _job = crate::journal::job("offsite", None)?;
    let started = unix_now();
    let creds = read_env_file(CREDS_ENV)?;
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

    let pinned_root = crate::repository::pin_active()?;
    let root_path = pinned_root.io_path();
    let root = root_path.as_path();
    let all = scan(root)?;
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

    let mut errors: Vec<String> = Vec::new();
    let (mut uploaded, mut up_bytes, mut verified) = (0usize, 0u64, 0usize);
    let mut put_secs = 0f64;
    let mut methods: BTreeSet<String> = BTreeSet::new();
    let jobs = o.jobs.max(1);
    let wall = Instant::now();
    let mut held = 0usize;
    // One object: digest, PUT with the lock headers, then HEAD to verify. Runs on a worker.
    let upload_one = |l: &Local| -> Res<(digest::FileDigest, String, f64, Option<String>)> {
        let key = format!("{}{}", o.prefix, l.rel);
        let path = root.join(&l.rel);
        let d = digest::file(&path)?;
        let now = unix_now();
        let headers = lock_headers(&lock, now);
        let until = headers.get(1).map(|(_, v)| v.clone());
        let t = Instant::now();
        let r = c.put_file(&key, &path, &d.md5, &d.sha256, &headers)?;
        let secs = t.elapsed().as_secs_f64();
        if r.status != 200 {
            return Err(format!("PUT: {}", c.redact(&r.why())));
        }
        let how = verify(&c, &key, &path, &d, &lock)?;
        Ok((d, how, secs, until))
    };
    // Each kind is a batch, finished before the next starts, so a manifest never lands before
    // the packs it needs; inside a batch `jobs` workers upload at once. Results come back to
    // this thread, which alone logs and writes the state file.
    for kind in [Kind::Config, Kind::Pack, Kind::Manifest] {
        let batch: Vec<&Local> = p.upload.iter().filter(|l| l.kind == kind).collect();
        if batch.is_empty() {
            continue;
        }
        if hold_back(kind, errors.len()) {
            held = batch.len();
            log(&format!(
                "{held} manifests held back: an upload before them failed, and a manifest must not land before its packs"
            ));
            continue;
        }
        pool(
            &batch,
            jobs,
            |l| upload_one(l),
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
                        methods.insert(how.clone());
                        let now = rfc3339(unix_now());
                        st.objects.insert(
                            l.rel.clone(),
                            Obj {
                                size: d.size,
                                md5: Some(to_hex(&d.md5)),
                                uploaded: Some(now.clone()),
                                verified: Some(format!("{now} {how}")),
                                retain_until: until,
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
    }
    let wall_secs = wall.elapsed().as_secs_f64();

    let extended = if lock == Lock::Enabled && !o.test_subset {
        match referenced() {
            Ok(refs) => extend_due(&c, &o.prefix, jobs, &refs, &mut st.objects, &mut errors)?,
            Err(e) => {
                errors.push(format!("retention: the store could not be read: {e}"));
                0
            }
        }
    } else {
        0
    };

    let finished = unix_now();
    let names: HashSet<&str> = st.objects.keys().map(String::as_str).collect();
    st.local_objects = local.len();
    st.local_bytes = local.iter().map(|l| l.size).sum();
    st.pending = local
        .iter()
        .filter(|l| !names.contains(l.rel.as_str()))
        .count();
    st.pending_since = pending_since(st.pending, st.pending_since.take(), started);
    let ok = errors.is_empty();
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
        "pending": st.pending,
        "pending_since": st.pending_since,
        "errors": errors,
    });
    st.last_run = summary.clone();
    save(&mut st)?;
    append_jsonl(&o.state_dir.join("runs.jsonl"), &summary)?;
    log(&format!(
        "offsite {}: {uploaded} uploaded ({} GB), {verified} verified, {} pending, {} errors",
        if ok { "ok" } else { "FAILED" },
        gb(up_bytes),
        st.pending,
        errors.len()
    ));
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
    fn retention_requires_a_successful_write_or_compliance_readback() {
        let target = 1_794_700_800;
        let make = |status, mode: &str, until| s3::Response {
            status,
            headers: vec![
                ("x-amz-object-lock-mode".into(), mode.into()),
                ("x-amz-object-lock-retain-until-date".into(), rfc3339(until)),
            ],
            body: Vec::new(),
        };
        assert_eq!(
            retention_result(Ok(make(200, "", 0)), target, || panic!("extra HEAD")),
            Ok(Retention::Extended)
        );
        assert_eq!(
            retention_result(Ok(make(403, "", 0)), target, || {
                Ok(make(200, "COMPLIANCE", target + DAY))
            }),
            Ok(Retention::AlreadyProtected(target + DAY))
        );
        for response in [
            make(200, "GOVERNANCE", target + DAY),
            make(403, "COMPLIANCE", target + DAY),
            make(200, "COMPLIANCE", target - 1),
        ] {
            assert_eq!(
                retention_result(Err("ambiguous PUT".into()), target, || Ok(response)),
                Err("ambiguous PUT".into())
            );
        }
        assert_eq!(
            retention_result(Ok(make(403, "", 0)), target, || Err(
                "unreadable HEAD".into()
            )),
            Err("HTTP 403".into())
        );
    }

    #[test]
    fn retention_extension() {
        let now = 1_794_700_800;
        let target = now + 14 * DAY;
        // Not enabled, or not referenced: never.
        assert_eq!(extension(&Lock::Disabled, true, None, now), None);
        assert_eq!(
            extension(&Lock::Unreadable(String::new()), true, None, now),
            None
        );
        assert_eq!(extension(&Lock::Enabled, false, Some(now), now), None);
        // Unknown or running low: out to 14 days.
        assert_eq!(extension(&Lock::Enabled, true, None, now), Some(target));
        assert_eq!(
            extension(&Lock::Enabled, true, Some(now + 12 * DAY), now),
            Some(target)
        );
        // Still 13 days or more: left alone, so a daily run extends it about daily.
        assert_eq!(
            extension(&Lock::Enabled, true, Some(now + 13 * DAY), now),
            None
        );
        // Never shortened.
        assert_eq!(
            extension(&Lock::Enabled, true, Some(now - DAY), now),
            Some(target)
        );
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
        assert_eq!(parse_rfc3339("2026-11-15"), None);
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
        assert_eq!(
            s,
            vec![
                l("config.json", 2, Kind::Config),
                l("packs/ab/ab01.pack", 5, Kind::Pack),
                l("snapshots/20261116-010000_secrets.snap", 3, Kind::Manifest),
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
