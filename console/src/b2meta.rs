//! What Backblaze's native API tells about the accounts and buckets the backups use, for the
//! Backblaze page: each key's allowance (b2_authorize_account), each bucket it can see
//! (b2_list_buckets) and each bucket's stored bytes, files and versions (one bounded
//! b2_list_file_versions listing). `airgap-console b2-metrics`, as root on its own timer, writes
//! the result to `B2_METRICS`, a file of its own with its own version; the web process reads it
//! for each overview.
//!
//! Every bucket figure is a `Measured`: a value or unknown, when it was read and the key family
//! that read it. A figure this run could not read keeps its last value with that value's own
//! time, so it turns stale where it is shown; it never shows as off or zero.
//!
//! The API has no call for the web console's caps, alerts or daily usage reports, so the page
//! says so and shows what the console itself records instead (docs/DESIGN.md, Backblaze page).

use crate::alertmail;
use crate::measure::Measured;
use crate::sys;
use crate::timefmt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::process::ExitCode;

pub mod archive;

const AUTHORIZE_URL: &str = "https://api.backblazeb2.com/b2api/v4/b2_authorize_account";
/// Where `b2-metrics` writes and the web process reads (root:airgap, 640).
pub const B2_METRICS: &str = "/var/lib/airgap-console/b2-metrics.json";
/// The file's format; a file of another version is not read. Version 3 moved a failed bucket
/// discovery from a signed-in key's `error` to `discovery`; a version 2 file is unknown.
pub const VERSION: u32 = 3;
/// Versions per listing call; each call of up to 1000 is one Class C transaction.
const PAGE: usize = 1000;
/// Listing calls allowed per collection, over every bucket: past it a bucket is not counted.
pub const PAGE_BUDGET: usize = 40;
/// The collection's own deadline, inside the unit's TimeoutStartSec of 5 minutes.
pub const DEADLINE_S: f64 = 240.0;
/// One request's longest wait, and the least time worth starting one with.
const CALL_MAX_S: f64 = 30.0;
const CALL_MIN_S: f64 = 5.0;
/// A reply larger than this is refused by curl.
const MAX_REPLY_BYTES: &str = "16777216";
/// The timer runs hourly; a reading older than this is stale wherever it is shown.
pub const STALE_S: i64 = 3 * 3600;
/// Daily storage samples kept per bucket.
const HISTORY_DAYS: i64 = 90;
const DAY: i64 = 86_400;

/// Backblaze's published pay-as-you-go storage price and where it was read.
pub const PRICE_USD_PER_TB_MONTH: f64 = 6.95;
pub const PRICE_SINCE: &str = "2026-05-01";
pub const PRICE_READ: &str = "2026-11-25";
pub const PRICE_URL: &str = "https://www.backblaze.com/cloud-storage/pricing";
/// The first 10 GB of each account's storage are free.
pub const FREE_BYTES: u64 = 10_000_000_000;

/// The Backblaze state `b2-metrics` writes.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct B2Meta {
    pub version: u32,
    /// When the keys were last asked; None when never (the file is missing or unreadable).
    pub at: Option<i64>,
    /// Seconds after `at` within which the key results are current.
    pub every: i64,
    /// Why nothing was read, when nothing was.
    pub why: String,
    pub keys: Vec<KeyView>,
    pub buckets: Vec<BucketView>,
    /// One sample per bucket per UTC day, the last whole-bucket listing of that day, 90 days.
    pub history: Vec<Sample>,
    /// API calls the last collection made (authorize, bucket and file listings).
    pub calls: usize,
}

/// One application key's allowance, as b2_authorize_account returns it.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct KeyView {
    /// The creds.env family, `B2_VMIMAGES` or `B2_AIRGAP`; never the key id.
    pub label: String,
    /// The bucket creds.env names for this key's job.
    pub bucket: String,
    /// An opaque name of the account (a hash of its id), to group the free allowance.
    pub account: String,
    /// Signed in: `b2_authorize_account` answered; `error` says why not.
    pub ok: bool,
    pub error: String,
    /// Why this key's bucket listing (`b2_list_buckets`) failed, apart from signing in.
    #[serde(default)]
    pub discovery: String,
    pub capabilities: Vec<String>,
    /// Buckets the key is restricted to; None for an account-wide key.
    pub allowed_buckets: Option<Vec<String>>,
    pub name_prefix: Option<String>,
    pub recommended_part_size: Option<u64>,
    pub absolute_minimum_part_size: Option<u64>,
    pub api_url: String,
    pub s3_api_url: String,
    pub download_url: String,
    /// Unix seconds when the key expires; None for a key without an expiry (or not sent).
    pub expires: Option<i64>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct BucketView {
    pub id: String,
    pub name: String,
    pub account: String,
    /// The key families that see it or may list it.
    pub keys: Vec<String>,
    /// This run's errors reading it.
    pub error: String,
    pub bucket_type: Measured<String>,
    pub object_lock: Measured<ObjectLock>,
    pub encryption: Measured<Encryption>,
    pub lifecycle: Measured<Vec<LifecycleRule>>,
    pub replication: Measured<Vec<String>>,
    pub cors_rules: Measured<usize>,
    pub info: Measured<BTreeMap<String, String>>,
    pub options: Measured<Vec<String>>,
    pub revision: Option<u64>,
    /// The whole bucket, from one listing that reached its end.
    pub usage: Measured<Usage>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct ObjectLock {
    pub enabled: bool,
    /// `compliance`, `governance` or empty for no default retention.
    pub default_mode: String,
    /// "14 days"; empty for none.
    pub default_period: String,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Encryption {
    /// `SSE-B2`, `SSE-C` or `none`.
    pub mode: String,
    pub algorithm: String,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct LifecycleRule {
    pub prefix: String,
    pub days_from_uploading_to_hiding: Option<u64>,
    pub days_from_hiding_to_deleting: Option<u64>,
}

/// A bucket's contents from b2_list_file_versions.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Usage {
    /// Every stored version's bytes: what storage is billed on, apart from unfinished uploads.
    pub bytes: u64,
    /// Bytes of the current (newest, not hidden) version of each file.
    pub current_bytes: u64,
    pub files: u64,
    pub versions: u64,
    pub hidden: u64,
    /// Large files started and not finished; their parts are stored but not counted here.
    pub unfinished: u64,
    /// Current objects grouped for the archive browser, available from new complete listings.
    #[serde(default)]
    pub archive: Option<archive::Archive>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Sample {
    pub time: i64,
    pub bucket_id: String,
    pub bucket: String,
    pub bytes: u64,
    pub files: u64,
    pub versions: u64,
}

/// One key family's credentials. Debug is not derived: it would print them.
pub struct KeyCreds {
    pub label: String,
    pub key_id: String,
    pub app_key: String,
    pub bucket: String,
}

/// The key families the console reads: the image job's, always, the engine's Object Lock
/// bucket's when creds.env carries it, and those of the buckets connected in the Console.
pub fn keys_from_env() -> Vec<KeyCreds> {
    let enrolled = crate::connect::registry::read().unwrap_or_else(|e| {
        eprintln!("b2-metrics: {e}");
        Default::default()
    });
    keys_from(&enrolled, |n| {
        sys::credential(n)
            .ok()
            .flatten()
            .map(|v| v.trim().to_string())
    })
}

fn keys_from(
    enrolled: &crate::enrolled::Enrolled,
    get: impl Fn(&str) -> Option<String>,
) -> Vec<KeyCreds> {
    let read = |label: &str, bucket: &str| {
        Some(KeyCreds {
            label: label.into(),
            key_id: get(&format!("{label}_KEY_ID")).filter(|v| !v.is_empty())?,
            app_key: get(&format!("{label}_APP_KEY")).filter(|v| !v.is_empty())?,
            bucket: get(&format!("{bucket}_BUCKET")).unwrap_or_default(),
        })
    };
    let site = ["B2_VMIMAGES", "B2_AIRGAP"]
        .into_iter()
        .filter_map(|f| read(f, f));
    let connected = enrolled.clouds.values().filter_map(|cloud| {
        let crate::cloud::Connection::B2 { credential: f } = &cloud.binding else {
            return None;
        };
        // The viewing key shows lock dates and holds. A pasted key has none, and shows what it can.
        read(&format!("{f}{}", crate::connect::b2::VIEW), f).or_else(|| read(f, f))
    });
    site.chain(connected).collect()
}

/// One HTTPS request to the B2 API. `auth` is the Authorization header's value.
pub struct Req {
    pub method: &'static str,
    pub url: String,
    pub query: Vec<(String, String)>,
    pub body: Option<String>,
    pub auth: String,
    /// The longest the request may take, in seconds.
    pub max_time: u64,
}

/// How a request reaches Backblaze: curl on the VM, a fixture in the tests.
pub trait Transport {
    /// The HTTP status and the body.
    fn call(&mut self, r: &Req) -> Result<(u16, String), String>;
}

/// curl with the Authorization header on stdin, so neither the key nor the token is ever an
/// argument (visible in /proc) or part of a URL.
pub struct Curl {
    pub prog: String,
}

impl Transport for Curl {
    fn call(&mut self, r: &Req) -> Result<(u16, String), String> {
        let mut c = sys::cmd(&self.prog)?;
        let max_time = r.max_time.to_string();
        c.args([
            "-sS",
            "--proto",
            "=https",
            "--max-time",
            &max_time,
            "--max-filesize",
            MAX_REPLY_BYTES,
            "--write-out",
            "\n%{http_code}",
            "-X",
            r.method,
            "-H",
            "@-",
        ]);
        if let Some(body) = &r.body {
            c.args([
                "-H",
                "Content-Type: application/json",
                "--data-binary",
                body,
            ]);
        }
        let mut url = r.url.clone();
        if !r.query.is_empty() {
            url.push('?');
            url.push_str(
                &r.query
                    .iter()
                    .map(|(k, v)| format!("{}={}", pct(k), pct(v)))
                    .collect::<Vec<_>>()
                    .join("&"),
            );
        }
        c.arg(url);
        let out =
            sys::output_with_stdin(&mut c, format!("Authorization: {}\n", r.auth).as_bytes())?;
        let (body, status) = out.trim_end().rsplit_once('\n').unwrap_or(("", out.trim()));
        let status = status
            .trim()
            .parse()
            .map_err(|_| "curl gave no HTTP status".to_string())?;
        Ok((status, body.to_string()))
    }
}

/// Percent-encoding for a query value.
fn pct(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub(crate) fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// An opaque, stable name for an account id: the first 8 hex digits of its SHA-256.
fn account_name(id: &str) -> String {
    let d = ring::digest::digest(&ring::digest::SHA256, id.as_bytes());
    d.as_ref()[..4].iter().map(|b| format!("{b:02x}")).collect()
}

/// A size B2 may send as a number or as a string.
fn num(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| v.as_str()?.parse().ok())
}

fn text(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

/// A list of strings; None when it is not one.
fn strings(v: &Value) -> Option<Vec<String>> {
    v.as_array()?
        .iter()
        .map(|x| x.as_str().map(String::from))
        .collect()
}

/// A number or null (or absent); the outer None when it is neither.
fn opt_u64(v: &Value) -> Option<Option<u64>> {
    match v {
        Value::Null => Some(None),
        _ => v.as_u64().map(Some),
    }
}

/// What a key may do, from b2_authorize_account. The token never leaves the collection.
struct Session {
    label: String,
    account: String,
    account_name: String,
    token: String,
    api_url: String,
    /// The buckets the key is restricted to, id and name; None for an account-wide key.
    allowed: Option<Vec<(String, String)>>,
    prefix: Option<String>,
    list_files: bool,
}

impl Session {
    /// The key may list the whole of bucket `b`: its account, its bucket scope, listFiles and no
    /// name prefix. Whether its bucket listing worked does not matter.
    fn may_list_whole(&self, b: &BucketView) -> bool {
        self.list_files
            && self.prefix.is_none()
            && self.account_name == b.account
            && self
                .allowed
                .as_ref()
                .is_none_or(|a| a.iter().any(|(id, _)| *id == b.id))
    }
}

/// Only a Backblaze host gets the token.
fn backblaze_url(u: &str) -> bool {
    u.strip_prefix("https://")
        .map(|rest| rest.split(['/', ':']).next().unwrap_or(""))
        .is_some_and(|host| host == "backblazeb2.com" || host.ends_with(".backblazeb2.com"))
}

/// B2's error reply as one line: `401 bad_auth_token: message`.
fn api_error(call: &str, status: u16, body: &str) -> String {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let code = v["code"].as_str().unwrap_or("no error code");
    let msg: String = v["message"]
        .as_str()
        .unwrap_or("")
        .chars()
        .take(200)
        .collect();
    format!(
        "{call}: HTTP {status} {code}{}",
        if msg.is_empty() {
            String::new()
        } else {
            format!(": {msg}")
        }
    )
}

/// The allowance from b2_authorize_account: v4 (`allowed.buckets`), v3 (`allowed` with one
/// bucket) and v2 (top level) replies all read. A bucket list that is present but not a list of
/// ids is an error, since the key's scope would otherwise read as the whole account.
fn parse_authorize(v: &Value, label: &str, bucket: &str) -> Result<(KeyView, Session), String> {
    let s = if v["apiInfo"]["storageApi"].is_object() {
        &v["apiInfo"]["storageApi"]
    } else {
        v
    };
    let allowed = if s["allowed"].is_object() {
        &s["allowed"]
    } else {
        s
    };
    let bad =
        || "b2_authorize_account: the reply's allowed buckets are not a list of ids".to_string();
    let scope: Option<Vec<(String, String)>> = match (&allowed["buckets"], &allowed["bucketId"]) {
        (Value::Array(a), _) => Some(
            a.iter()
                .map(|b| Some((b["id"].as_str()?.to_string(), text(&b["name"]))))
                .collect::<Option<_>>()
                .ok_or_else(bad)?,
        ),
        (Value::Null, Value::String(id)) => Some(vec![(id.clone(), text(&allowed["bucketName"]))]),
        (Value::Null, Value::Null) => None,
        _ => return Err(bad()),
    };
    let capabilities = strings(&allowed["capabilities"])
        .ok_or("b2_authorize_account: the reply has no list of capabilities")?;
    let prefix = match &allowed["namePrefix"] {
        Value::Null => None,
        Value::String(p) => Some(p.clone()),
        _ => return Err("b2_authorize_account: the name prefix is not a string".into()),
    };
    let account = v["accountId"]
        .as_str()
        .ok_or("b2_authorize_account: the reply has no account id")?;
    let token = v["authorizationToken"]
        .as_str()
        .filter(|t| !t.is_empty())
        .ok_or("b2_authorize_account: the reply has no token")?;
    let api_url = text(&s["apiUrl"]);
    if !backblaze_url(&api_url) {
        return Err(
            "b2_authorize_account: the API URL is not an HTTPS backblazeb2.com address".into(),
        );
    }
    let key = KeyView {
        label: label.into(),
        bucket: bucket.into(),
        account: account_name(account),
        ok: true,
        error: String::new(),
        discovery: String::new(),
        capabilities: capabilities.clone(),
        allowed_buckets: scope.as_ref().map(|a| {
            a.iter()
                .map(|(id, n)| if n.is_empty() { id } else { n }.clone())
                .collect()
        }),
        name_prefix: prefix.clone(),
        recommended_part_size: num(&s["recommendedPartSize"]),
        absolute_minimum_part_size: num(&s["absoluteMinimumPartSize"]),
        api_url: api_url.clone(),
        s3_api_url: text(&s["s3ApiUrl"]),
        download_url: text(&s["downloadUrl"]),
        expires: v["applicationKeyExpirationTimestamp"]
            .as_i64()
            .map(|ms| ms / 1000),
    };
    let session = Session {
        label: label.into(),
        account: account.into(),
        account_name: key.account.clone(),
        token: token.into(),
        api_url,
        allowed: scope,
        prefix,
        list_files: capabilities.iter().any(|c| c == "listFiles"),
    };
    Ok((key, session))
}

/// A setting B2 guards with `isClientAuthorizedToRead`: unknown, saying why, when the key may
/// not read it, B2 did not send it, or its value is not in a form the console decodes.
fn setting<T>(v: &Value, label: &str, t: i64, decode: impl Fn(&Value) -> Option<T>) -> Measured<T> {
    match v["isClientAuthorizedToRead"].as_bool() {
        Some(false) => Measured::unknown(label, format!("{label}_* may not read it")),
        Some(true) => plain(decode(&v["value"]), label, t),
        None => Measured::unknown(label, "not sent by B2"),
    }
}

fn plain<T>(v: Option<T>, label: &str, t: i64) -> Measured<T> {
    match v {
        Some(v) => Measured::known(v, t, label, STALE_S),
        None => Measured::unknown(label, "not sent, or not in a form the console reads"),
    }
}

fn decode_lock(v: &Value) -> Option<ObjectLock> {
    let enabled = v["isFileLockEnabled"].as_bool()?;
    let r = &v["defaultRetention"];
    let default_mode = match &r["mode"] {
        Value::Null => String::new(),
        Value::String(m) if m == "compliance" || m == "governance" => m.clone(),
        _ => return None,
    };
    let default_period = if default_mode.is_empty() {
        String::new()
    } else {
        let p = &r["period"];
        match (p["duration"].as_u64(), p["unit"].as_str()) {
            (Some(d), Some(u)) => format!("{d} {u}"),
            _ => return None,
        }
    };
    Some(ObjectLock {
        enabled,
        default_mode,
        default_period,
    })
}

fn decode_encryption(v: &Value) -> Option<Encryption> {
    let mode = match v.get("mode")? {
        Value::Null => "none".to_string(),
        Value::String(m) => m.clone(),
        _ => return None,
    };
    let algorithm = match v.get("algorithm") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(a)) => a.clone(),
        _ => return None,
    };
    Some(Encryption { mode, algorithm })
}

fn decode_rule(r: &Value) -> Option<LifecycleRule> {
    Some(LifecycleRule {
        prefix: r["fileNamePrefix"].as_str()?.to_string(),
        days_from_uploading_to_hiding: opt_u64(&r["daysFromUploadingToHiding"])?,
        days_from_hiding_to_deleting: opt_u64(&r["daysFromHidingToDeleting"])?,
    })
}

/// A list of rules, or the single object the API's schema also describes.
fn decode_lifecycle(v: &Value) -> Option<Vec<LifecycleRule>> {
    match v {
        Value::Array(a) => a.iter().map(decode_rule).collect(),
        Value::Object(_) => Some(vec![decode_rule(v)?]),
        _ => None,
    }
}

/// Replication rules; null is none.
fn decode_replication(inner: &Value) -> Option<Vec<String>> {
    let mut out = Vec::new();
    match inner {
        Value::Null => return Some(out),
        Value::Object(_) => {}
        _ => return None,
    }
    match &inner["asReplicationSource"] {
        Value::Null => {}
        src => {
            for r in src["replicationRules"].as_array()? {
                out.push(format!(
                    "source of rule {} to bucket id {}{}",
                    r["replicationRuleName"].as_str()?,
                    r["destinationBucketId"].as_str()?,
                    if r["isEnabled"].as_bool() == Some(false) {
                        " (disabled)"
                    } else {
                        ""
                    }
                ));
            }
        }
    }
    match &inner["asReplicationDestination"] {
        Value::Null => {}
        Value::Object(o) if o.is_empty() => {}
        Value::Object(_) => out.push("destination of replication".into()),
        _ => return None,
    }
    Some(out)
}

/// One bucket of b2_list_buckets; one without an id and a name is an error.
pub fn parse_bucket(b: &Value, label: &str, t: i64) -> Result<BucketView, String> {
    let id = b["bucketId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("b2_list_buckets: a bucket has no id")?;
    let name = b["bucketName"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("b2_list_buckets: a bucket has no name")?;
    Ok(BucketView {
        id: id.into(),
        name: name.into(),
        keys: vec![label.into()],
        bucket_type: plain(b["bucketType"].as_str().map(String::from), label, t),
        object_lock: setting(&b["fileLockConfiguration"], label, t, decode_lock),
        encryption: setting(
            &b["defaultServerSideEncryption"],
            label,
            t,
            decode_encryption,
        ),
        lifecycle: plain(decode_lifecycle(&b["lifecycleRules"]), label, t),
        replication: setting(&b["replicationConfiguration"], label, t, decode_replication),
        cors_rules: plain(b["corsRules"].as_array().map(Vec::len), label, t),
        info: plain(
            b["bucketInfo"].as_object().map(|o| {
                o.iter()
                    .map(|(k, v)| {
                        (
                            k.clone(),
                            v.as_str().map_or_else(|| v.to_string(), String::from),
                        )
                    })
                    .collect()
            }),
            label,
            t,
        ),
        options: plain(strings(&b["options"]), label, t),
        revision: b["revision"].as_u64(),
        usage: Measured::unknown("", "not listed"),
        ..Default::default()
    })
}

/// Keeps `b` where `a` is unknown: the better of two readings of the same figure.
fn better<T>(a: &mut Measured<T>, b: Measured<T>) {
    if a.value.is_none() && b.value.is_some() {
        *a = b;
    }
}

/// A figure this run could not read keeps its last value, with that value's own time and this
/// run's reason; a figure read now replaces it.
fn carry<T: Clone>(now: &mut Measured<T>, old: &Measured<T>) {
    if now.value.is_none() && old.value.is_some() {
        let why = std::mem::take(&mut now.why);
        *now = old.clone();
        now.why = why;
    }
}

/// Applies `f` to every setting of two views of one bucket.
fn each_setting(a: &mut BucketView, b: &BucketView, f: &dyn Fn(&mut dyn SettingPair)) {
    f(&mut (&mut a.bucket_type, &b.bucket_type));
    f(&mut (&mut a.object_lock, &b.object_lock));
    f(&mut (&mut a.encryption, &b.encryption));
    f(&mut (&mut a.lifecycle, &b.lifecycle));
    f(&mut (&mut a.replication, &b.replication));
    f(&mut (&mut a.cors_rules, &b.cors_rules));
    f(&mut (&mut a.info, &b.info));
    f(&mut (&mut a.options, &b.options));
}

/// A setting of one view against the same setting of another, whatever its type.
trait SettingPair {
    fn better(&mut self);
    fn carry(&mut self);
}

impl<T: Clone> SettingPair for (&mut Measured<T>, &Measured<T>) {
    fn better(&mut self) {
        better(self.0, self.1.clone());
    }
    fn carry(&mut self) {
        carry(self.0, self.1);
    }
}

fn add(a: u64, b: u64) -> Result<u64, String> {
    a.checked_add(b)
        .ok_or_else(|| "b2_list_file_versions: a count overflowed".to_string())
}

/// Counts one listing page into `u`. Versions of a name come newest first, so the first seen
/// of each name (`last` carries it across pages) is its current state. A row without a name,
/// an action the console does not know, or an upload without a size fails the listing.
fn count_page(
    u: &mut Usage,
    archive: &mut archive::Rollup,
    files: &Value,
    last: &mut Option<String>,
) -> Result<(), String> {
    let files = files
        .as_array()
        .ok_or("b2_list_file_versions: the reply has no list of files")?;
    for f in files {
        let name = f["fileName"]
            .as_str()
            .ok_or("b2_list_file_versions: a row has no file name")?;
        let action = f["action"]
            .as_str()
            .ok_or("b2_list_file_versions: a row has no action")?;
        if last.as_deref().is_some_and(|previous| previous > name) {
            return Err("b2_list_file_versions: file names went out of order".into());
        }
        let first = last.as_deref() != Some(name);
        match action {
            "upload" => {
                let size = f["contentLength"]
                    .as_u64()
                    .ok_or("b2_list_file_versions: an upload has no size")?;
                u.versions = add(u.versions, 1)?;
                u.bytes = add(u.bytes, size)?;
                if first {
                    u.files = add(u.files, 1)?;
                    u.current_bytes = add(u.current_bytes, size)?;
                    archive.record(name, size, f);
                }
            }
            "hide" => {
                if first {
                    u.hidden = add(u.hidden, 1)?;
                }
            }
            // An unfinished large file has its own id and does not stand for the name's state.
            "start" => {
                u.unfinished = add(u.unfinished, 1)?;
                continue;
            }
            "folder" => {}
            other => return Err(format!("b2_list_file_versions: unknown action {other:?}")),
        }
        *last = Some(name.to_string());
    }
    Ok(())
}

/// Where a listing page says the listing goes: its explicit end (both cursor members present
/// and null) or the next page (both strings, past the last). Anything else, an omitted member
/// included, is no end at all and fails the listing.
#[derive(Debug, PartialEq)]
enum Cursor {
    End,
    Next(String, String),
}

fn cursor(v: &Value, prev: &Option<(String, String)>) -> Result<Cursor, String> {
    match (v.get("nextFileName"), v.get("nextFileId")) {
        (Some(Value::Null), Some(Value::Null)) => Ok(Cursor::End),
        (Some(Value::String(n)), Some(Value::String(id))) => {
            if let Some((pn, pid)) = prev
                && (n.as_str() < pn.as_str() || (n == pn && id == pid))
            {
                return Err("b2_list_file_versions: the cursor did not move forward".into());
            }
            Ok(Cursor::Next(n.clone(), id.clone()))
        }
        _ => Err("b2_list_file_versions: the reply has no complete cursor".into()),
    }
}

struct Collector<'a, T: Transport> {
    tr: &'a mut T,
    calls: usize,
    pages_left: usize,
    secrets: Vec<String>,
    clock: &'a dyn Fn() -> f64,
    deadline: f64,
}

impl<T: Transport> Collector<'_, T> {
    fn call(&mut self, name: &str, mut r: Req) -> Result<Value, String> {
        let left = self.deadline - (self.clock)();
        if left < CALL_MIN_S {
            return Err(format!(
                "{name}: not called; the collection reached its {DEADLINE_S:.0} s deadline"
            ));
        }
        r.max_time = left.min(CALL_MAX_S) as u64;
        self.calls += 1;
        let scrub =
            |s: &str, secrets: &[String]| alertmail::mask_userinfo(&alertmail::scrub(s, secrets));
        let (status, body) = self
            .tr
            .call(&r)
            .map_err(|e| scrub(&format!("{name}: {e}"), &self.secrets))?;
        if status != 200 {
            return Err(scrub(&api_error(name, status, &body), &self.secrets));
        }
        serde_json::from_str(&body).map_err(|_| format!("{name}: the reply is not JSON"))
    }

    /// The whole bucket, published only once a page reaches the listing's explicit end.
    fn usage(&mut self, s: &Session, bucket_id: &str, at: i64) -> Result<Usage, String> {
        let mut u = Usage::default();
        let mut archive = archive::Rollup::new(at);
        let mut last = None;
        let mut start: Option<(String, String)> = None;
        loop {
            if self.pages_left == 0 {
                return Err(format!(
                    "not counted this run: more versions than the {PAGE_BUDGET} listing calls the console allows itself per pass"
                ));
            }
            self.pages_left -= 1;
            let mut query = vec![
                ("bucketId".to_string(), bucket_id.to_string()),
                ("maxFileCount".to_string(), PAGE.to_string()),
            ];
            if let Some((n, id)) = &start {
                query.push(("startFileName".into(), n.clone()));
                query.push(("startFileId".into(), id.clone()));
            }
            let v = self.call(
                "b2_list_file_versions",
                Req {
                    method: "GET",
                    url: format!("{}/b2api/v4/b2_list_file_versions", s.api_url),
                    query,
                    body: None,
                    auth: s.token.clone(),
                    max_time: 0,
                },
            )?;
            count_page(&mut u, &mut archive, &v["files"], &mut last)?;
            match cursor(&v, &start)? {
                Cursor::End => {
                    u.archive = Some(archive.finish());
                    return Ok(u);
                }
                Cursor::Next(n, id) => start = Some((n, id)),
            }
        }
    }

    fn authorize(&mut self, k: &KeyCreds) -> Result<(KeyView, Session), String> {
        let basic = base64(format!("{}:{}", k.key_id, k.app_key).as_bytes());
        let v = self.call(
            "b2_authorize_account",
            Req {
                method: "GET",
                url: AUTHORIZE_URL.into(),
                query: vec![],
                body: None,
                auth: format!("Basic {basic}"),
                max_time: 0,
            },
        )?;
        let (key, s) = parse_authorize(&v, &k.label, &k.bucket)?;
        self.secrets.push(s.token.clone());
        self.secrets.push(s.account.clone());
        Ok((key, s))
    }

    /// The buckets one session may see; a key restricted to buckets names each one.
    fn buckets(&mut self, s: &Session, t: i64) -> (Vec<BucketView>, Vec<String>) {
        let asks: Vec<Value> = match &s.allowed {
            None => vec![serde_json::json!({"accountId": s.account, "bucketTypes": ["all"]})],
            Some(a) => a
                .iter()
                .map(|(id, _)| serde_json::json!({"accountId": s.account, "bucketId": id}))
                .collect(),
        };
        let mut out = Vec::new();
        let mut errors = Vec::new();
        for ask in asks {
            let list = self
                .call(
                    "b2_list_buckets",
                    Req {
                        method: "POST",
                        url: format!("{}/b2api/v4/b2_list_buckets", s.api_url),
                        query: vec![],
                        body: Some(ask.to_string()),
                        auth: s.token.clone(),
                        max_time: 0,
                    },
                )
                .and_then(|v| {
                    v["buckets"].as_array().cloned().ok_or_else(|| {
                        "b2_list_buckets: the reply has no list of buckets".to_string()
                    })
                });
            match list {
                Ok(list) => {
                    for b in &list {
                        match parse_bucket(b, &s.label, t) {
                            Ok(mut view) => {
                                view.account = s.account_name.clone();
                                out.push(view);
                            }
                            Err(e) => errors.push(e),
                        }
                    }
                }
                Err(e) => errors.push(e),
            }
        }
        (out, errors)
    }
}

/// Every key, every bucket a key sees or is restricted to, and a whole listing of each bucket by
/// a key its authorization allows to make one.
fn gather<T: Transport>(
    c: &mut Collector<'_, T>,
    keys: &[KeyCreds],
    t: i64,
) -> (Vec<KeyView>, Vec<BucketView>) {
    let mut views = Vec::new();
    let mut sessions = Vec::new();
    for k in keys {
        match c.authorize(k) {
            Ok((v, s)) => {
                views.push(v);
                sessions.push(s);
            }
            Err(e) => views.push(KeyView {
                label: k.label.clone(),
                bucket: k.bucket.clone(),
                error: e,
                ..Default::default()
            }),
        }
    }
    let mut buckets: Vec<BucketView> = Vec::new();
    for s in &sessions {
        let (seen, errors) = c.buckets(s, t);
        if !errors.is_empty()
            && let Some(v) = views.iter_mut().find(|v| v.label == s.label)
        {
            v.discovery = errors.join("; ");
        }
        for b in seen {
            match buckets.iter_mut().find(|x| x.id == b.id) {
                Some(a) => {
                    if !a.keys.contains(&s.label) {
                        a.keys.push(s.label.clone());
                    }
                    a.revision = a.revision.max(b.revision);
                    each_setting(a, &b, &|p| p.better());
                }
                None => buckets.push(b),
            }
        }
    }
    // A bucket a key is restricted to is known from its authorization even when no key's
    // bucket listing named it.
    for s in &sessions {
        for (id, name) in s.allowed.iter().flatten() {
            if !buckets.iter().any(|b| b.id == *id) {
                const UNREAD: &str = "settings not read: no bucket listing named it";
                buckets.push(BucketView {
                    id: id.clone(),
                    name: if name.is_empty() {
                        id.clone()
                    } else {
                        name.clone()
                    },
                    account: s.account_name.clone(),
                    keys: vec![s.label.clone()],
                    bucket_type: Measured::unknown(&s.label, UNREAD),
                    object_lock: Measured::unknown(&s.label, UNREAD),
                    encryption: Measured::unknown(&s.label, UNREAD),
                    lifecycle: Measured::unknown(&s.label, UNREAD),
                    replication: Measured::unknown(&s.label, UNREAD),
                    cors_rules: Measured::unknown(&s.label, UNREAD),
                    info: Measured::unknown(&s.label, UNREAD),
                    options: Measured::unknown(&s.label, UNREAD),
                    ..Default::default()
                });
            }
        }
    }
    for b in &mut buckets {
        let cands: Vec<&Session> = sessions.iter().filter(|s| s.may_list_whole(b)).collect();
        for s in &cands {
            if !b.keys.contains(&s.label) {
                b.keys.push(s.label.clone());
            }
        }
        let mut errors = Vec::new();
        for s in &cands {
            match c.usage(s, &b.id, t) {
                Ok(u) => {
                    b.usage = Measured::known(u, t, &s.label, STALE_S);
                    break;
                }
                Err(e) => errors.push(format!("{}_*: {e}", s.label)),
            }
        }
        if b.usage.value.is_none() {
            let prefixed: Vec<String> = sessions
                .iter()
                .filter(|s| s.list_files && s.account_name == b.account && s.prefix.is_some())
                .map(|s| {
                    format!(
                        "{}_* may list only the prefix {:?}",
                        s.label,
                        s.prefix.clone().unwrap_or_default()
                    )
                })
                .collect();
            let why = if !errors.is_empty() {
                errors.join("; ")
            } else if !prefixed.is_empty() {
                format!("no key may list the whole bucket: {}", prefixed.join("; "))
            } else {
                "no key may list its files (listFiles)".into()
            };
            b.usage = Measured::unknown("", why);
        }
    }
    (views, buckets)
}

/// One collection over every key. A figure this run could not read keeps its last value with
/// that value's own time; a bucket no answering key reports any more is dropped.
fn collect_with<T: Transport>(
    keys: &[KeyCreds],
    tr: &mut T,
    previous: &B2Meta,
    t: i64,
    clock: &dyn Fn() -> f64,
) -> B2Meta {
    // Unknown credential names: nothing is called and nothing could be redacted, so the last
    // figures stand with their own times and the reason.
    let mut secrets = match sys::cred_values() {
        Ok(v) => v,
        Err(why) => {
            return B2Meta {
                why,
                calls: 0,
                ..previous.clone()
            };
        }
    };
    for k in keys {
        secrets.extend([k.key_id.clone(), k.app_key.clone()]);
    }
    let deadline = clock() + DEADLINE_S;
    let mut c = Collector {
        tr,
        calls: 0,
        pages_left: PAGE_BUDGET,
        secrets,
        clock,
        deadline,
    };
    let (views, mut buckets) = gather(&mut c, keys, t);
    for b in &mut buckets {
        if let Some(old) = previous.buckets.iter().find(|p| p.id == b.id) {
            each_setting(b, old, &|p| p.carry());
            carry(&mut b.usage, &old.usage);
        }
    }
    let failed: Vec<&str> = views
        .iter()
        .filter(|v| !v.ok || !v.discovery.is_empty())
        .map(|v| v.label.as_str())
        .collect();
    for old in &previous.buckets {
        if !buckets.iter().any(|b| b.id == old.id)
            && old.keys.iter().any(|k| failed.contains(&k.as_str()))
        {
            let mut b = old.clone();
            b.error = "not read this run: no key that sees it answered".into();
            buckets.push(b);
        }
    }
    let mut history = previous.history.clone();
    for b in &buckets {
        let Some(u) = b.usage.value.as_ref().filter(|_| b.usage.at == Some(t)) else {
            continue;
        };
        history.retain(|s| !(s.bucket_id == b.id && s.time.div_euclid(DAY) == t.div_euclid(DAY)));
        history.push(Sample {
            time: t,
            bucket_id: b.id.clone(),
            bucket: b.name.clone(),
            bytes: u.bytes,
            files: u.files,
            versions: u.versions,
        });
    }
    history.retain(|s| t - s.time <= HISTORY_DAYS * DAY);
    history.sort_by(|a, b| a.time.cmp(&b.time).then(a.bucket.cmp(&b.bucket)));
    B2Meta {
        version: VERSION,
        at: (!keys.is_empty()).then_some(t),
        every: STALE_S,
        why: if keys.is_empty() {
            "no B2 key in the environment (the unit sources /etc/backups/creds.env)".into()
        } else {
            String::new()
        },
        keys: views,
        buckets,
        history,
        calls: c.calls,
    }
}

/// The collection the timer runs, with curl and the keys creds.env holds.
pub fn collect_live(previous: &B2Meta, t: i64) -> B2Meta {
    let start = std::time::Instant::now();
    let clock = move || start.elapsed().as_secs_f64();
    collect_with(
        &keys_from_env(),
        &mut Curl {
            prog: "curl".into(),
        },
        previous,
        t,
        &clock,
    )
}

/// The metrics file, decoded on its own: missing, unreadable or of another version, it is not
/// read, and nothing else that reads it fails with it.
pub fn load(path: &str) -> B2Meta {
    let not_read = |why: String| B2Meta {
        version: VERSION,
        every: STALE_S,
        why,
        ..Default::default()
    };
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            return not_read(format!(
                "{path}: {e}; airgap-b2-metrics.timer has not written it"
            ));
        }
    };
    match serde_json::from_str::<B2Meta>(&text) {
        Ok(m) if m.version == VERSION => m,
        Ok(m) => not_read(format!(
            "{path} is version {}, this console reads {VERSION}; the next airgap-b2-metrics run rewrites it",
            m.version
        )),
        Err(e) => not_read(format!("{path} is unreadable: {e}")),
    }
}

/// `airgap-console b2-metrics`, as root from airgap-b2-metrics.service: one collection, written
/// to `B2_METRICS`.
pub fn main() -> ExitCode {
    let gid = match crate::inventory::ensure_layout() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("b2-metrics: {e}");
            return ExitCode::FAILURE;
        }
    };
    let m = collect_live(&load(B2_METRICS), timefmt::now());
    let body = match serde_json::to_vec(&m) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("b2-metrics: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) = sys::write_atomic(B2_METRICS, &body, 0o640, gid) {
        eprintln!("b2-metrics: {e}");
        return ExitCode::FAILURE;
    }
    let listed = m.buckets.iter().filter(|b| b.usage.at == m.at).count();
    println!(
        "b2-metrics: {} keys ({} not signed in, {} without bucket discovery), {} buckets, {listed} listed this run, {} calls{}",
        m.keys.len(),
        m.keys.iter().filter(|k| !k.ok).count(),
        m.keys.iter().filter(|k| !k.discovery.is_empty()).count(),
        m.buckets.len(),
        m.calls,
        if m.why.is_empty() {
            String::new()
        } else {
            format!("; {}", m.why)
        }
    );
    ExitCode::SUCCESS
}

/// The storage cost estimate the page shows, from the whole-bucket listings that are current at
/// `now`, naming every bucket left out and the time of its oldest input. No figure when none is.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Estimate {
    pub price_usd_per_tb_month: f64,
    pub price_since: &'static str,
    pub price_read: &'static str,
    pub price_url: &'static str,
    pub free_bytes: u64,
    pub bytes: Option<u64>,
    pub usd_per_month: Option<f64>,
    /// Accounts the free allowance was applied to, one each.
    pub accounts: usize,
    /// When the oldest listing counted was made.
    pub inputs_at: Option<i64>,
    /// Buckets not counted, each with why: unknown or stale.
    pub left_out: Vec<String>,
    /// When the first listing counted stops being current, and the estimate with it.
    pub valid_until: Option<i64>,
}

/// When the first figure of `m` current at `now` stops being current.
pub fn expires(m: &B2Meta, now: i64) -> Option<i64> {
    let file = m.at.filter(|a| now - a <= m.every).map(|a| a + m.every);
    let buckets = m.buckets.iter().flat_map(|b| {
        [
            b.bucket_type.expires(now),
            b.object_lock.expires(now),
            b.encryption.expires(now),
            b.lifecycle.expires(now),
            b.replication.expires(now),
            b.cors_rules.expires(now),
            b.info.expires(now),
            b.options.expires(now),
            b.usage.expires(now),
        ]
    });
    buckets.chain([file]).flatten().min()
}

pub fn estimate(m: &B2Meta, now: i64) -> Estimate {
    let counted: Vec<(&BucketView, &Usage)> = m
        .buckets
        .iter()
        .filter(|b| b.usage.fresh(now))
        .filter_map(|b| Some((b, b.usage.value.as_ref()?)))
        .collect();
    let mut left_out: Vec<String> = m
        .buckets
        .iter()
        .filter(|b| !b.usage.fresh(now))
        .map(|b| match b.usage.at.filter(|_| b.usage.value.is_some()) {
            Some(at) => format!("{}: stale, listed {}", b.name, timefmt::iso(at)),
            None => format!("{}: unknown ({})", b.name, b.usage.why),
        })
        .collect();
    for k in &m.keys {
        if !k.ok {
            left_out.push(format!(
                "any bucket only {}_* sees (the key did not sign in)",
                k.label
            ));
        } else if !k.discovery.is_empty() {
            left_out.push(format!(
                "{}_* bucket discovery failed: {}",
                k.label, k.discovery
            ));
        }
    }
    if m.at.is_none() && !m.why.is_empty() {
        left_out.push(m.why.clone());
    }
    let mut per_account: BTreeMap<&str, u64> = BTreeMap::new();
    for (b, u) in &counted {
        *per_account.entry(b.account.as_str()).or_default() += u.bytes;
    }
    let billable: u64 = per_account
        .values()
        .map(|b| b.saturating_sub(FREE_BYTES))
        .sum();
    let any = !counted.is_empty();
    Estimate {
        price_usd_per_tb_month: PRICE_USD_PER_TB_MONTH,
        price_since: PRICE_SINCE,
        price_read: PRICE_READ,
        price_url: PRICE_URL,
        free_bytes: FREE_BYTES,
        bytes: any.then(|| counted.iter().map(|(_, u)| u.bytes).sum()),
        usd_per_month: any
            .then(|| (billable as f64 / 1e12 * PRICE_USD_PER_TB_MONTH * 100.0).round() / 100.0),
        accounts: per_account.len(),
        inputs_at: counted.iter().filter_map(|(b, _)| b.usage.at).min(),
        valid_until: counted
            .iter()
            .filter_map(|(b, _)| b.usage.expires(now))
            .min(),
        left_out,
    }
}

#[cfg(test)]
pub mod testing {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    pub const KEY_ID: &str = "0045f00dkeyid0000000001";
    pub const APP_KEY: &str = "K004planted-app-key-value-1234";
    pub const TOKEN: &str = "4_planted_auth_token_value_9876";
    pub const TOKEN2: &str = "4_planted_airgap_token_5555";
    pub const ACCOUNT: &str = "5f00daccount";

    pub fn sample(name: &str) -> String {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/samples/b2")
            .join(name);
        std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
    }

    type Answer = Box<dyn FnMut(&Req) -> (u16, String)>;

    /// Answers every request with `answer`, keeps each request, and moves its clock on by `step`
    /// seconds per call.
    pub struct Fixture {
        pub answer: Answer,
        pub seen: Vec<(String, String, String)>,
        pub clock: Rc<Cell<f64>>,
        pub step: f64,
    }

    impl Transport for Fixture {
        fn call(&mut self, r: &Req) -> Result<(u16, String), String> {
            assert!(r.max_time >= 1 && r.max_time <= 30, "{}", r.max_time);
            let q = r
                .query
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("&");
            self.seen
                .push((r.url.clone(), q, r.body.clone().unwrap_or_default()));
            self.clock.set(self.clock.get() + self.step);
            Ok((self.answer)(r))
        }
    }

    pub fn call_of(r: &Req) -> &str {
        r.url.rsplit('/').next().unwrap_or_default()
    }

    /// The image key's Basic header, to tell the two keys apart.
    pub fn is_vmimages(r: &Req) -> bool {
        r.auth == TOKEN
            || r.auth
                .contains(&base64(format!("{KEY_ID}:{APP_KEY}").as_bytes()))
    }

    /// The file-backed answers of `tests/samples/b2/`, by call, key and bucket; a file named in
    /// `fail` answers with B2's 401 reply.
    pub fn files(fail: &[&'static str]) -> Fixture {
        let fail: Vec<&'static str> = fail.to_vec();
        Fixture {
            answer: Box::new(move |r: &Req| {
                let file = match (call_of(r), is_vmimages(r)) {
                    ("b2_authorize_account", true) => "authorize-vmimages.json",
                    ("b2_authorize_account", false) => "authorize-airgap.json",
                    ("b2_list_buckets", true) => "list-buckets-vmimages.json",
                    ("b2_list_buckets", false) => "list-buckets-airgap.json",
                    ("b2_list_file_versions", _) => {
                        let bucket = r
                            .query
                            .iter()
                            .find(|(k, _)| k == "bucketId")
                            .map(|x| x.1.as_str());
                        let page2 = r.query.iter().any(|(k, _)| k == "startFileName");
                        match (bucket, page2) {
                            (Some("bucket-vmimages"), _) => "versions-vmimages.json",
                            (_, false) => "versions-airgap-1.json",
                            (_, true) => "versions-airgap-2.json",
                        }
                    }
                    (other, _) => panic!("no fixture for {other}"),
                };
                if fail.contains(&file) {
                    return (401, sample("error-401.json"));
                }
                (200, sample(file))
            }),
            seen: vec![],
            clock: Rc::new(Cell::new(0.0)),
            step: 0.0,
        }
    }

    /// `files` with `over` answering first where it returns Some.
    pub fn with(over: impl Fn(&Req) -> Option<(u16, String)> + 'static) -> Fixture {
        let mut f = files(&[]);
        let mut inner = std::mem::replace(&mut f.answer, Box::new(|_| (500, String::new())));
        f.answer = Box::new(move |r: &Req| over(r).unwrap_or_else(|| inner(r)));
        f
    }

    pub fn keys() -> Vec<KeyCreds> {
        vec![
            KeyCreds {
                label: "B2_VMIMAGES".into(),
                key_id: KEY_ID.into(),
                app_key: APP_KEY.into(),
                bucket: "lh-vmimages".into(),
            },
            KeyCreds {
                label: "B2_AIRGAP".into(),
                key_id: "0045f00dkeyid0000000002".into(),
                app_key: "K004second-planted-app-key".into(),
                bucket: "lh-airgap-store".into(),
            },
        ]
    }

    /// A collection through `f` at `t`, its clock the fixture's.
    pub fn collect(keys: &[KeyCreds], f: &mut Fixture, previous: &B2Meta, t: i64) -> B2Meta {
        let c = f.clock.clone();
        let clock = move || c.get();
        collect_with(keys, f, previous, t, &clock)
    }

    /// A collection from the sample files at `t`.
    pub fn meta(t: i64) -> B2Meta {
        collect(&keys(), &mut files(&[]), &B2Meta::default(), t)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    const T: i64 = 1_795_600_000;

    fn bucket<'a>(m: &'a B2Meta, name: &str) -> &'a BucketView {
        m.buckets.iter().find(|b| b.name == name).unwrap()
    }

    fn auth_reply(token: &str, buckets: Value, caps: &[&str], prefix: Option<&str>) -> String {
        serde_json::json!({"accountId": ACCOUNT, "authorizationToken": token, "apiInfo": {"storageApi": {
            "apiUrl": "https://api004.backblazeb2.com",
            "allowed": {"buckets": buckets, "capabilities": caps, "namePrefix": prefix}}}})
        .to_string()
    }

    fn page(files: Value, next: Value) -> String {
        let mut v = serde_json::json!({"files": files});
        if let Value::Object(n) = next {
            v.as_object_mut().unwrap().extend(n);
        }
        v.to_string()
    }

    const END: &str = r#"{"nextFileName": null, "nextFileId": null}"#;

    fn end() -> Value {
        serde_json::from_str(END).unwrap()
    }

    #[test]
    fn a_connected_bucket_is_read_with_its_viewing_key() {
        let mut enrolled = crate::enrolled::Enrolled::default();
        for (id, name) in [("dst-00000001", "Made"), ("dst-00000002", "Pasted")] {
            enrolled.clouds.insert(
                id.into(),
                crate::enrolled::Cloud {
                    name: name.into(),
                    binding: crate::cloud::Connection::B2 {
                        credential: crate::credentials::family(id),
                    },
                },
            );
        }
        let set = [
            "B2_AIRGAP_KEY_ID",
            "B2_AIRGAP_APP_KEY",
            "DST_00000001_KEY_ID",
            "DST_00000001_APP_KEY",
            "DST_00000001_BUCKET",
            "DST_00000001_VIEW_KEY_ID",
            "DST_00000001_VIEW_APP_KEY",
            "DST_00000002_KEY_ID",
            "DST_00000002_APP_KEY",
        ];
        let read = |enrolled: &_| -> Vec<_> {
            keys_from(enrolled, |n| set.contains(&n).then(|| n.to_lowercase()))
                .into_iter()
                .map(|k| (k.label, k.key_id, k.bucket))
                .collect()
        };
        let row = |label: &str, bucket: &str| {
            let key_id = format!("{label}_KEY_ID").to_lowercase();
            (label.to_string(), key_id, bucket.to_string())
        };
        assert_eq!(read(&Default::default()), [row("B2_AIRGAP", "")]);
        assert_eq!(
            read(&enrolled),
            [
                row("B2_AIRGAP", ""),
                row("DST_00000001_VIEW", "dst_00000001_bucket"),
                row("DST_00000002", ""),
            ]
        );
    }

    #[test]
    fn base64_matches_the_rfc_vectors() {
        for (i, o) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(i.as_bytes()), o);
        }
    }

    #[test]
    fn collect_reads_allowance_buckets_and_usage() {
        let m = meta(T);
        assert_eq!((m.version, m.at, m.keys.len()), (VERSION, Some(T), 2));
        let v = &m.keys[0];
        assert!(v.ok, "{v:?}");
        assert_eq!(
            v.allowed_buckets.as_deref(),
            Some(&["lh-vmimages".to_string()][..])
        );
        assert_eq!(
            (v.recommended_part_size, v.absolute_minimum_part_size),
            (Some(100_000_000), Some(5_000_000))
        );
        assert_eq!(
            (v.api_url.as_str(), v.account.len()),
            ("https://api004.backblazeb2.com", 8)
        );
        let vm = bucket(&m, "lh-vmimages");
        assert_eq!(vm.bucket_type.value.as_deref(), Some("allPrivate"));
        assert_eq!(
            vm.lifecycle.value.as_ref().unwrap()[0].days_from_hiding_to_deleting,
            Some(1)
        );
        assert_eq!(vm.cors_rules.value, Some(1));
        assert_eq!(vm.info.value.as_ref().unwrap()["purpose"], "vm images");
        // The image job's key may not read the lock or encryption settings: unknown, saying why.
        assert_eq!(vm.object_lock.value, None);
        assert_eq!(vm.object_lock.why, "B2_VMIMAGES_* may not read it");
        let u = vm.usage.value.as_ref().unwrap();
        assert_eq!(
            (vm.usage.at, vm.usage.by.as_str()),
            (Some(T), "B2_VMIMAGES")
        );
        assert_eq!((u.files, u.versions, u.hidden, u.unfinished), (2, 3, 1, 0));
        assert_eq!((u.bytes, u.current_bytes), (5_500, 3_500));
        // authorize twice, one bucket listing per key, one page for vmimages and two for airgap.
        assert_eq!(m.calls, 2 + 2 + 3);
        assert_eq!(m.history.len(), 2);
    }

    #[test]
    fn lock_encryption_and_replication_variants() {
        let m = meta(T);
        let a = bucket(&m, "lh-airgap-store");
        let lock = a.object_lock.value.as_ref().unwrap();
        assert!(lock.enabled);
        assert_eq!(
            (
                lock.default_mode.as_str(),
                lock.default_period.as_str(),
                a.object_lock.by.as_str()
            ),
            ("compliance", "14 days", "B2_AIRGAP")
        );
        let enc = a.encryption.value.as_ref().unwrap();
        assert_eq!(
            (enc.mode.as_str(), enc.algorithm.as_str()),
            ("SSE-B2", "AES256")
        );
        assert_eq!(a.replication.value.as_ref().unwrap().len(), 1);
        assert_eq!(a.lifecycle.value.as_deref(), Some(&[][..]));
        // Versions split over two pages, a large file left unfinished, a name hidden on page one.
        let u = a.usage.value.as_ref().unwrap();
        assert_eq!((u.files, u.versions, u.hidden, u.unfinished), (3, 4, 1, 1));
        assert_eq!((u.bytes, u.current_bytes), (1_000, 800));
    }

    /// A setting B2 sent without a value, or not at all, or in a shape the console does not
    /// know is unknown: never "off", "none" or zero.
    #[test]
    fn absent_or_odd_settings_are_unknown() {
        let b = serde_json::json!({
            "bucketId": "b1", "bucketName": "n1",
            "fileLockConfiguration": {"isClientAuthorizedToRead": true, "value": null},
            "defaultServerSideEncryption": {"isClientAuthorizedToRead": true, "value": {"algorithm": "AES256"}},
            "lifecycleRules": [{"fileNamePrefix": "", "daysFromHidingToDeleting": "one"}],
            "replicationConfiguration": {"isClientAuthorizedToRead": true, "value": {"asReplicationSource": {"replicationRules": "x"}}},
        });
        let v = parse_bucket(&b, "B2_X", T).unwrap();
        assert!(v.object_lock.value.is_none() && v.encryption.value.is_none());
        assert!(v.lifecycle.value.is_none() && v.replication.value.is_none());
        assert!(v.cors_rules.value.is_none() && v.info.value.is_none());
        assert!(v.options.value.is_none() && v.bucket_type.value.is_none());
        assert_eq!(
            v.cors_rules.why,
            "not sent, or not in a form the console reads"
        );
        // An explicit "no encryption", "no default retention" and "no replication" are known.
        let b = serde_json::json!({
            "bucketId": "b1", "bucketName": "n1",
            "fileLockConfiguration": {"isClientAuthorizedToRead": true, "value": {"isFileLockEnabled": false, "defaultRetention": {"mode": null, "period": null}}},
            "defaultServerSideEncryption": {"isClientAuthorizedToRead": true, "value": {"mode": null, "algorithm": null}},
            "replicationConfiguration": {"isClientAuthorizedToRead": true, "value": null},
        });
        let v = parse_bucket(&b, "B2_X", T).unwrap();
        assert_eq!(v.object_lock.value, Some(ObjectLock::default()));
        assert_eq!(v.encryption.value.unwrap().mode, "none");
        assert_eq!(v.replication.value, Some(vec![]));
        assert!(parse_bucket(&serde_json::json!({"bucketName": "n"}), "B2_X", T).is_err());
    }

    /// A listing whose replies are HTTP 200 and still incomplete is never published: the
    /// earlier whole listing stays with its own time, and no history sample is added.
    #[test]
    fn a_listing_is_published_only_at_its_explicit_end() {
        let before = meta(T);
        let upload =
            |n: &str| serde_json::json!({"action": "upload", "fileName": n, "contentLength": 10});
        let cases: Vec<(&str, Vec<String>)> = vec![
            ("no files list", vec![END.into()]),
            (
                "both cursor members omitted",
                vec![page(
                    serde_json::json!([upload("a")]),
                    serde_json::json!({}),
                )],
            ),
            (
                "half a cursor",
                vec![page(
                    serde_json::json!([upload("a")]),
                    serde_json::json!({"nextFileName": "b", "nextFileId": null}),
                )],
            ),
            (
                "an upload without a size",
                vec![page(
                    serde_json::json!([{"action": "upload", "fileName": "a"}]),
                    end(),
                )],
            ),
            (
                "an unknown action",
                vec![page(
                    serde_json::json!([{"action": "copy", "fileName": "a", "contentLength": 1}]),
                    end(),
                )],
            ),
            (
                "a cursor that does not move",
                vec![
                    page(
                        serde_json::json!([upload("a")]),
                        serde_json::json!({"nextFileName": "b", "nextFileId": "1"}),
                    ),
                    page(
                        serde_json::json!([upload("b")]),
                        serde_json::json!({"nextFileName": "b", "nextFileId": "1"}),
                    ),
                ],
            ),
        ];
        for (what, pages) in cases {
            let pages = std::cell::RefCell::new(pages.into_iter());
            let mut f = with(move |r| {
                (call_of(r) == "b2_list_file_versions" && is_vmimages(r))
                    .then(|| (200, pages.borrow_mut().next().unwrap_or_default()))
            });
            let m = collect(&keys(), &mut f, &before, T + DAY);
            let u = &bucket(&m, "lh-vmimages").usage;
            assert_eq!(
                (u.at, u.value.as_ref().map(|u| u.bytes)),
                (Some(T), Some(5_500)),
                "{what}"
            );
            assert_eq!(
                u.value.as_ref().unwrap().archive,
                bucket(&before, "lh-vmimages")
                    .usage
                    .value
                    .as_ref()
                    .unwrap()
                    .archive,
                "{what}"
            );
            assert!(!u.why.is_empty(), "{what}");
            assert!(!u.fresh(T + DAY), "{what}");
            assert!(
                !m.history
                    .iter()
                    .any(|s| s.bucket == "lh-vmimages" && s.time == T + DAY),
                "{what}"
            );
        }
        // Without an earlier listing there is no usage at all, never zero.
        let mut f = with(|r| {
            (call_of(r) == "b2_list_file_versions" && is_vmimages(r)).then(|| (200, "{}".into()))
        });
        let m = collect(&keys(), &mut f, &B2Meta::default(), T);
        assert!(bucket(&m, "lh-vmimages").usage.value.is_none());
        assert_eq!(
            cursor(&serde_json::json!({"nextFileName": null}), &None),
            Err("b2_list_file_versions: the reply has no complete cursor".into())
        );
    }

    #[test]
    fn a_bucket_list_without_buckets_is_a_failure_not_an_empty_account() {
        let before = meta(T);
        let mut f = with(|r| {
            (call_of(r) == "b2_list_buckets" && !is_vmimages(r)).then(|| (200, "{}".into()))
        });
        let m = collect(&keys(), &mut f, &before, T + 900);
        assert!(
            m.keys[1].ok && m.keys[1].discovery.contains("no list of buckets"),
            "{:?}",
            m.keys[1]
        );
        // Known from the key's own restriction, listed whole, its settings the last ones read.
        let b = bucket(&m, "lh-airgap-store");
        assert_eq!(b.usage.at, Some(T + 900));
        assert_eq!(b.object_lock.at, Some(T));
        assert_eq!(
            b.object_lock.why,
            "settings not read: no bucket listing named it"
        );
    }

    /// Two keys that see one bucket: each setting comes from the key that may read it, whichever
    /// key comes first.
    #[test]
    fn the_key_that_may_read_most_wins_per_setting_in_either_order() {
        let shared = |lock_readable: bool| {
            serde_json::json!({"buckets": [{
                "bucketId": "bucket-shared", "bucketName": "shared", "bucketType": "allPrivate",
                "fileLockConfiguration": if lock_readable {
                    serde_json::json!({"isClientAuthorizedToRead": true, "value": {"isFileLockEnabled": true, "defaultRetention": {"mode": null}}})
                } else {
                    serde_json::json!({"isClientAuthorizedToRead": false, "value": null})
                },
                "corsRules": [], "bucketInfo": {}, "lifecycleRules": [], "options": []
            }]})
            .to_string()
        };
        let scope = serde_json::json!([{"id": "bucket-shared", "name": "shared"}]);
        for reversed in [false, true] {
            let mut ks = keys();
            if reversed {
                ks.reverse();
            }
            let (weak, strong) = (
                auth_reply(TOKEN, scope.clone(), &["listBuckets"], None),
                auth_reply(
                    TOKEN2,
                    scope.clone(),
                    &["listBuckets", "listFiles", "readBucketRetentions"],
                    None,
                ),
            );
            let mut f = with(move |r| match (call_of(r), is_vmimages(r)) {
                ("b2_authorize_account", true) => Some((200, weak.clone())),
                ("b2_authorize_account", false) => Some((200, strong.clone())),
                ("b2_list_buckets", v) => Some((200, shared(!v))),
                _ => {
                    assert_eq!(r.auth, TOKEN2, "a key without listFiles was asked to list");
                    Some((
                        200,
                        page(
                            serde_json::json!([{"action": "upload", "fileName": "a", "contentLength": 7}]),
                            end(),
                        ),
                    ))
                }
            });
            let m = collect(&ks, &mut f, &B2Meta::default(), T);
            assert_eq!(m.buckets.len(), 1);
            let b = &m.buckets[0];
            assert_eq!(b.keys.len(), 2);
            assert_eq!(
                (b.object_lock.value.is_some(), b.object_lock.by.as_str()),
                (true, "B2_AIRGAP"),
                "reversed {reversed}"
            );
            assert_eq!(b.usage.by, "B2_AIRGAP");
        }
    }

    /// The listing key is chosen from its authorization (account, bucket scope, listFiles, no
    /// prefix), not from whether its own bucket listing worked.
    #[test]
    fn a_key_allowed_to_list_lists_even_when_its_bucket_listing_fails() {
        let scope = serde_json::json!([{"id": "bucket-vmimages", "name": "lh-vmimages"}]);
        let lister = auth_reply(TOKEN2, scope, &["listFiles"], None);
        let weak = auth_reply(
            TOKEN,
            serde_json::json!([{"id": "bucket-vmimages", "name": "lh-vmimages"}]),
            &["listBuckets"],
            None,
        );
        let mut f = with(move |r| match (call_of(r), is_vmimages(r)) {
            ("b2_authorize_account", true) => Some((200, weak.clone())),
            ("b2_authorize_account", false) => Some((200, lister.clone())),
            // No key's bucket listing works, so the bucket is known only from authorization.
            ("b2_list_buckets", _) => Some((401, sample("error-401.json"))),
            _ => None,
        });
        let m = collect(&keys(), &mut f, &B2Meta::default(), T);
        let b = bucket(&m, "lh-vmimages");
        assert_eq!(
            (b.usage.by.as_str(), b.usage.value.as_ref().map(|u| u.bytes)),
            ("B2_AIRGAP", Some(5_500)),
            "{:?}",
            b.usage
        );
        assert!(b.keys.contains(&"B2_AIRGAP".to_string()));
        // The key signed in; only its bucket discovery failed, and that is said as such.
        let k = m.keys.iter().find(|k| k.label == "B2_AIRGAP").unwrap();
        assert!(
            k.ok && k.error.is_empty() && k.discovery.contains("401"),
            "{k:?}"
        );
        let e = estimate(&m, T);
        assert!(
            e.left_out
                .iter()
                .any(|l| l.starts_with("B2_AIRGAP_* bucket discovery failed"))
                && !e.left_out.iter().any(|l| l.contains("did not sign in")),
            "{:?}",
            e.left_out
        );
    }

    /// A key limited to a name prefix never lists a bucket: a part is not the bucket's usage.
    #[test]
    fn a_prefix_key_is_never_a_whole_listing() {
        let mut f = with(|r| {
            (call_of(r) == "b2_authorize_account" && !is_vmimages(r)).then(|| {
                let mut v: Value = serde_json::from_str(&sample("authorize-airgap.json")).unwrap();
                v["apiInfo"]["storageApi"]["allowed"]["namePrefix"] = "airgap-store/".into();
                (200, v.to_string())
            })
        });
        let m = collect(&keys(), &mut f, &B2Meta::default(), T);
        let a = bucket(&m, "lh-airgap-store");
        assert!(a.usage.value.is_none());
        assert!(
            a.usage.why.contains("may list only the prefix"),
            "{}",
            a.usage.why
        );
        assert!(m.history.iter().all(|s| s.bucket != "lh-airgap-store"));
        let e = estimate(&m, T);
        assert_eq!(e.bytes, Some(5_500));
        assert!(
            e.left_out
                .iter()
                .any(|x| x.starts_with("lh-airgap-store: unknown"))
        );
    }

    #[test]
    fn the_second_page_starts_where_the_first_ended() {
        let mut f = files(&[]);
        collect(&keys(), &mut f, &B2Meta::default(), T);
        let pages: Vec<&String> = f
            .seen
            .iter()
            .filter(|s| s.0.ends_with("b2_list_file_versions"))
            .map(|s| &s.1)
            .collect();
        assert_eq!(pages.len(), 3);
        assert!(
            pages[2].contains("startFileName=packs/bb.pack")
                && pages[2].contains("startFileId=id-bb-1"),
            "{pages:?}"
        );
        assert!(f.seen.iter().any(|s| s.0.ends_with("b2_list_buckets")
            && s.2.contains("\"bucketId\":\"bucket-vmimages\"")));
    }

    #[test]
    fn archive_uses_current_uploads_across_listing_pages() {
        use serde_json::json;

        let hidden = "airgap-store/snapshots/20261212-050000_Hidden.snap";
        let visible = "airgap-store/snapshots/20261213-050000_Visible.snap";
        let pages = [
            page(
                json!([{"fileName": hidden, "action": "hide"}]),
                json!({"nextFileName": hidden, "nextFileId": "hidden-old"}),
            ),
            page(
                json!([
                    {"fileName": hidden, "action": "upload", "contentLength": 10},
                    {"fileName": visible, "action": "start"},
                    {"fileName": visible, "action": "upload", "contentLength": 40,
                     "legalHold": {"isClientAuthorizedToRead": true, "value": "off"}},
                ]),
                json!({"nextFileName": visible, "nextFileId": "visible-old"}),
            ),
            page(
                json!([
                    {"fileName": visible, "action": "upload", "contentLength": 30,
                     "legalHold": {"isClientAuthorizedToRead": true, "value": "on"}},
                    {"fileName": "unknown.gpg", "action": "upload", "contentLength": 35},
                ]),
                end(),
            ),
        ];
        let pages = std::cell::RefCell::new(pages.into_iter());
        let mut fixture = with(move |r| {
            (call_of(r) == "b2_list_file_versions" && !is_vmimages(r))
                .then(|| (200, pages.borrow_mut().next().unwrap()))
        });
        let m = collect(&keys(), &mut fixture, &B2Meta::default(), T);
        let u = bucket(&m, "lh-airgap-store").usage.value.as_ref().unwrap();
        assert_eq!((u.bytes, u.current_bytes, u.files), (115, 75, 2));
        assert_eq!((u.versions, u.hidden, u.unfinished), (4, 1, 1));
        let archive = u.archive.as_ref().unwrap();
        assert!(!archive.truncated);
        let [visible, other] = archive.groups.as_slice() else {
            panic!("expected visible VM and unclassified objects");
        };
        assert_eq!((visible.name.as_str(), visible.bytes), ("Visible", 40));
        assert_eq!(visible.points[0].legal_hold, Some(false));
        assert_eq!((other.kind.as_str(), other.bytes), ("other", 35));
    }

    #[test]
    fn scratch_uses_only_current_versions_and_survives_an_incomplete_listing() {
        use serde_json::json;

        let pack = "airgap-lock-test/packs/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.pack";
        let descriptor = "airgap-lock-test/repository.json";
        let backup = "airgap-store/snapshots/20261213-050000_Visible.snap";
        let pages = [
            page(
                json!([
                    {"fileName":pack,"action":"start"},
                    {"fileName":pack,"action":"upload","contentLength":200}
                ]),
                json!({"nextFileName":pack,"nextFileId":"old-pack"}),
            ),
            page(
                json!([
                    {"fileName":pack,"action":"upload","contentLength":400,
                     "legalHold":{"isClientAuthorizedToRead":true,"value":"on"}},
                    {"fileName":descriptor,"action":"upload","contentLength":20,
                     "legalHold":{"isClientAuthorizedToRead":true,"value":"on"}},
                    {"fileName":backup,"action":"upload","contentLength":40}
                ]),
                end(),
            ),
        ];
        let pages = std::cell::RefCell::new(pages.into_iter());
        let mut fixture = with(move |r| {
            (call_of(r) == "b2_list_file_versions" && !is_vmimages(r))
                .then(|| (200, pages.borrow_mut().next().unwrap()))
        });
        let m = collect(&keys(), &mut fixture, &B2Meta::default(), T);
        let u = bucket(&m, "lh-airgap-store").usage.value.as_ref().unwrap();
        assert_eq!(
            (u.bytes, u.current_bytes, u.files, u.unfinished),
            (660, 260, 3, 1)
        );
        let archive = u.archive.as_ref().unwrap();
        assert_eq!(archive.groups.len(), 1);
        assert_eq!(archive.groups[0].name, "Visible");
        let scratch = serde_json::to_value(archive.scratch.as_ref()).unwrap();
        assert_eq!(scratch["repositories_seen"], 1);
        assert_eq!(scratch["contents"]["packs"]["bytes"], 200);
        assert_eq!(scratch["contents"]["packs"]["unknown_holds"], 1);
        assert_eq!(scratch["contents"]["packs"]["legal_holds"], 0);
        assert_eq!(scratch["contents"]["metadata"]["legal_holds"], 1);
        assert_eq!(scratch["repositories"][0]["descriptor"]["bytes"], 20);

        for broken in [
            page(
                json!([{"fileName":pack,"action":"upload","contentLength":10}]),
                json!({}),
            ),
            page(
                json!([
                    {"fileName":pack,"action":"upload","contentLength":u64::MAX},
                    {"fileName":descriptor,"action":"upload","contentLength":1}
                ]),
                end(),
            ),
            page(
                json!([
                    {"fileName":pack,"action":"upload","contentLength":10},
                    {"fileName":descriptor,"action":"upload","contentLength":20},
                    {"fileName":pack,"action":"upload","contentLength":30}
                ]),
                end(),
            ),
        ] {
            let mut fixture = with(move |r| {
                (call_of(r) == "b2_list_file_versions" && !is_vmimages(r))
                    .then(|| (200, broken.clone()))
            });
            let next = collect(&keys(), &mut fixture, &m, T + 3600);
            let usage = &bucket(&next, "lh-airgap-store").usage;
            assert_eq!(usage.at, Some(T));
            assert!(!usage.why.is_empty());
            assert_eq!(usage.value.as_ref(), Some(u));
        }
    }

    #[test]
    fn old_archive_cache_preserves_generic_rows_until_relisted() {
        let old: Usage = serde_json::from_value(serde_json::json!({
            "bytes": 120, "files": 1, "archive":{
                "truncated": false, "groups":[{
                    "kind":"workstation", "name":"Workstation backup", "prefix":"Repository 3bcc419313b9f17e",
                    "files":1, "bytes":120, "points":[{"id":"20261112-050000-00000000","bytes":120}]
                }]
            }
        })).unwrap();
        let archive = old.archive.as_ref().unwrap();
        assert_eq!(archive.groups[0].kind, "workstation");
        assert!(archive.scratch.is_none());
        assert!(
            serde_json::to_value(old).unwrap()["archive"]
                .get("scratch")
                .is_none()
        );
    }

    #[test]
    fn usage_from_before_the_archive_scan_has_no_rollup() {
        let old: Usage = serde_json::from_str(r#"{"bytes":40,"files":1}"#).unwrap();
        assert_eq!((old.bytes, old.files), (40, 1));
        assert!(old.archive.is_none());
    }

    #[test]
    fn a_failed_key_keeps_the_last_reading_with_its_time() {
        let before = meta(T);
        let m = collect(
            &keys(),
            &mut files(&["authorize-airgap.json"]),
            &before,
            T + 900,
        );
        let k = &m.keys[1];
        assert!(
            !k.ok && k.error.contains("HTTP 401 bad_auth_token"),
            "{k:?}"
        );
        let b = bucket(&m, "lh-airgap-store");
        assert_eq!((b.usage.at, b.object_lock.at), (Some(T), Some(T)));
        assert!(b.error.starts_with("not read this run"));
        // Current at first, stale past the interval wherever it is shown.
        assert!(b.usage.fresh(T + 900) && !b.usage.fresh(T + STALE_S + 1));
    }

    /// A slow Backblaze stops the collection at its own deadline, with what it read so far.
    #[test]
    fn the_collection_stops_at_its_deadline() {
        let mut f = files(&[]);
        f.step = 60.0;
        let m = collect(&keys(), &mut f, &B2Meta::default(), T);
        // 0, 60, 120, 180: the fifth call would start past the deadline's margin.
        assert_eq!(m.calls, 4, "{:?}", f.seen);
        assert!(bucket(&m, "lh-airgap-store").usage.value.is_none());
        assert!(format!("{m:?}").contains("deadline"));
    }

    #[test]
    fn past_the_page_budget_a_bucket_is_not_counted() {
        let mut f = files(&[]);
        let clock = || 0.0;
        let mut c = Collector {
            tr: &mut f,
            calls: 0,
            pages_left: 1,
            secrets: vec![],
            clock: &clock,
            deadline: DEADLINE_S,
        };
        let s = Session {
            label: "B2_AIRGAP".into(),
            account: ACCOUNT.into(),
            account_name: String::new(),
            token: TOKEN2.into(),
            api_url: "https://api004.backblazeb2.com".into(),
            allowed: None,
            prefix: None,
            list_files: true,
        };
        let e = c.usage(&s, "bucket-airgap", T).unwrap_err();
        assert!(e.starts_with("not counted this run"), "{e}");
    }

    /// No key id, application key, token or account id reaches the result, even when B2's
    /// error text repeats one.
    #[test]
    fn no_key_or_token_reaches_the_result() {
        let m = meta(T);
        let failed = collect(
            &keys(),
            &mut files(&["list-buckets-airgap.json"]),
            &B2Meta::default(),
            T,
        );
        assert!(
            failed.keys[1].discovery.contains("[redacted]"),
            "{:?}",
            failed.keys[1].discovery
        );
        for doc in [&m, &failed] {
            let text = serde_json::to_string(doc).unwrap()
                + &serde_json::to_string(&estimate(doc, T)).unwrap();
            for k in keys() {
                assert!(
                    !text.contains(&k.key_id) && !text.contains(&k.app_key),
                    "a key reached the result"
                );
            }
            assert!(
                !text.contains(TOKEN) && !text.contains(TOKEN2) && !text.contains(ACCOUNT),
                "{text}"
            );
            assert!(!text.contains(&base64(format!("{KEY_ID}:{APP_KEY}").as_bytes())));
        }
    }

    #[test]
    fn the_token_goes_only_to_a_backblaze_host() {
        assert!(backblaze_url("https://api004.backblazeb2.com"));
        assert!(!backblaze_url(
            "https://api004.backblazeb2.com.evil.example"
        ));
        assert!(!backblaze_url("http://api004.backblazeb2.com"));
        let v: Value = serde_json::from_str(
            &auth_reply(TOKEN, Value::Null, &[], None)
                .replace("api004.backblazeb2.com", "evil.example"),
        )
        .unwrap();
        assert!(parse_authorize(&v, "B2_VMIMAGES", "b").is_err());
    }

    /// A bucket list that is not a list of ids is refused: read as no restriction, it would
    /// list the whole account under a key's name.
    #[test]
    fn an_odd_allowance_is_an_error_not_an_account_wide_key() {
        for buckets in [
            serde_json::json!([{"name": "x"}]),
            serde_json::json!("x"),
            serde_json::json!({}),
        ] {
            let v: Value = serde_json::from_str(&auth_reply(TOKEN, buckets, &[], None)).unwrap();
            assert!(parse_authorize(&v, "B2_X", "b").is_err(), "{v}");
        }
    }

    #[test]
    fn older_authorize_replies_still_read() {
        let v3 = serde_json::json!({"accountId": ACCOUNT, "authorizationToken": TOKEN, "apiInfo": {"storageApi": {"apiUrl": "https://api004.backblazeb2.com", "allowed": {"bucketId": "b1", "bucketName": "n1", "capabilities": ["listFiles"]}, "recommendedPartSize": 100000000}}});
        let (k, s) = parse_authorize(&v3, "B2_VMIMAGES", "n1").unwrap();
        assert_eq!(k.allowed_buckets, Some(vec!["n1".to_string()]));
        assert_eq!(s.allowed, Some(vec![("b1".to_string(), "n1".to_string())]));
        let v2 = serde_json::json!({"accountId": ACCOUNT, "authorizationToken": TOKEN, "apiUrl": "https://api004.backblazeb2.com", "allowed": {"bucketId": null, "capabilities": ["listBuckets"]}, "absoluteMinimumPartSize": 5000000});
        let (k, s) = parse_authorize(&v2, "B2_VMIMAGES", "").unwrap();
        assert!(k.allowed_buckets.is_none() && s.allowed.is_none());
        assert_eq!(k.absolute_minimum_part_size, Some(5_000_000));
    }

    #[test]
    fn history_keeps_one_sample_a_day_for_ninety_days() {
        let m1 = meta(T);
        let m2 = collect(&keys(), &mut files(&[]), &m1, T + 900);
        assert_eq!(m2.history.len(), 2, "the same day replaces");
        assert!(m2.history.iter().all(|s| s.time == T + 900));
        let m3 = collect(&keys(), &mut files(&[]), &m2, T + 2 * DAY);
        assert_eq!(m3.history.len(), 4);
        let m4 = collect(&keys(), &mut files(&[]), &m3, T + 93 * DAY);
        assert_eq!(m4.history.len(), 2, "{:?}", m4.history);
    }

    fn listed(name: &str, account: &str, bytes: u64, at: i64) -> BucketView {
        BucketView {
            id: name.into(),
            name: name.into(),
            account: account.into(),
            usage: Measured::known(
                Usage {
                    bytes,
                    ..Default::default()
                },
                at,
                "B2_X",
                STALE_S,
            ),
            ..Default::default()
        }
    }

    fn with_buckets(buckets: Vec<BucketView>) -> B2Meta {
        B2Meta {
            version: VERSION,
            at: Some(T),
            every: STALE_S,
            buckets,
            ..Default::default()
        }
    }

    #[test]
    fn the_estimate_bills_past_ten_gigabytes_per_account() {
        let mut m = with_buckets(vec![
            listed("a", "acct1", 1_000_000_000_000, T),
            listed("b", "acct1", 10_000_000_000, T),
        ]);
        let e = estimate(&m, T);
        assert_eq!(
            (e.bytes, e.usd_per_month, e.inputs_at),
            (Some(1_010_000_000_000), Some(6.95), Some(T))
        );
        assert!(e.left_out.is_empty());
        // A second account has its own free allowance: 1 TB less its 10 GB, and 10 GB free.
        m.buckets[1].account = "acct2".into();
        assert_eq!(estimate(&m, T).usd_per_month, Some(6.88));
        m.buckets.truncate(1);
        m.buckets[0].usage.value.as_mut().unwrap().bytes = 5_000_000_000;
        assert_eq!(estimate(&m, T).usd_per_month, Some(0.0));
    }

    /// The estimate is judged when it is asked for: nothing current is no dollar figure, and a
    /// stale or unknown bucket is named.
    #[test]
    fn the_estimate_counts_only_listings_current_at_the_time_asked() {
        let empty = estimate(&B2Meta::default(), T);
        assert_eq!((empty.usd_per_month, empty.bytes), (None, None));
        let mut unread = listed("unlisted", "a", 1, T);
        unread.usage = Measured::unknown("", "no key may list its files (listFiles)");
        let m = with_buckets(vec![
            listed("fresh", "a", 1, T),
            listed("old", "a", 1, T - STALE_S - 1),
            unread,
        ]);
        let e = estimate(&m, T);
        assert_eq!((e.usd_per_month, e.inputs_at), (Some(0.0), Some(T)));
        // The estimate stops being current with its first counted listing.
        assert_eq!(e.valid_until, Some(T + STALE_S));
        // The first figure to expire decides, here the listing read before the file was.
        let mut newer = m.clone();
        newer.at = Some(T + 100);
        assert_eq!(expires(&newer, T + 100), Some(T + STALE_S));
        assert!(
            e.left_out
                .iter()
                .any(|x| x.starts_with("old: stale, listed")),
            "{:?}",
            e.left_out
        );
        assert!(
            e.left_out
                .iter()
                .any(|x| x.starts_with("unlisted: unknown (no key may list"))
        );
        // The same file asked about past the interval has no figure.
        let later = estimate(&m, T + STALE_S + 1);
        assert_eq!((later.usd_per_month, later.bytes), (None, None));
    }

    /// The file decodes on its own: missing, of another version (round 1's had none) or
    /// unreadable, it is not read.
    #[test]
    fn the_metrics_file_is_read_only_at_its_own_version() {
        let d = crate::testdir::TempDir::new("b2-load");
        let p = d.join("b2-metrics.json");
        let path = p.to_str().unwrap();
        let missing = load(path);
        assert_eq!(missing.at, None);
        assert!(missing.why.contains("has not written it"));
        std::fs::write(&p, serde_json::to_vec(&meta(T)).unwrap()).unwrap();
        let current = load(path);
        std::fs::write(&p, r#"{"reading": {"coverage": "complete"}, "buckets": [{"id": "x", "bucket_type": "allPrivate"}]}"#).unwrap();
        let round1 = load(path);
        std::fs::write(&p, format!(r#"{{"version": 1, "at": {T}, "buckets": []}}"#)).unwrap();
        let older = load(path);
        // R4-04: version 2 kept a failed discovery in a signed-in key's `error`.
        std::fs::write(&p, format!(r#"{{"version": 2, "at": {T}, "keys": [{{"label": "B2_AIRGAP", "ok": true, "error": "b2_list_buckets: HTTP 401"}}], "buckets": []}}"#)).unwrap();
        let v2 = load(path);
        std::fs::write(&p, format!("{{\"version\": {VERSION}, \"buckets\": 7}}")).unwrap();
        let broken = load(path);
        assert_eq!((current.at, current.buckets.len()), (Some(T), 2));
        assert!(
            round1.why.contains("is version 0") || round1.why.contains("unreadable"),
            "{}",
            round1.why
        );
        assert!(round1.buckets.is_empty() && round1.at.is_none());
        assert!(broken.why.contains("unreadable") && broken.at.is_none());
        assert!(
            older.why.contains("is version 1") && older.at.is_none(),
            "{}",
            older.why
        );
        assert!(
            v2.why.contains("is version 2") && v2.at.is_none() && v2.keys.is_empty(),
            "{v2:?}"
        );
    }

    /// The live transport hands curl the Authorization header on stdin and never as an argument.
    #[test]
    fn curl_gets_the_header_on_stdin_only() {
        let d = crate::testdir::TempDir::new("b2-curl");
        let curl = d.join("curl");
        crate::testdir::stub(
            &curl,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > {0}/args\ncat > {0}/stdin\nprintf '{{\"buckets\":[]}}\\n200'\n",
                d.display()
            ),
        );
        let mut tr = Curl {
            prog: curl.to_string_lossy().into(),
        };
        let (status, body) = tr
            .call(&Req {
                method: "GET",
                url: "https://api004.backblazeb2.com/b2api/v4/b2_list_file_versions".into(),
                query: vec![
                    ("bucketId".into(), "b 1".into()),
                    ("startFileName".into(), "a/b&c".into()),
                ],
                body: None,
                auth: TOKEN.into(),
                max_time: 17,
            })
            .unwrap();
        assert_eq!((status, body.as_str()), (200, "{\"buckets\":[]}"));
        let args = std::fs::read_to_string(d.join("args")).unwrap();
        let stdin = std::fs::read_to_string(d.join("stdin")).unwrap();
        assert!(!args.contains(TOKEN), "{args}");
        assert_eq!(stdin, format!("Authorization: {TOKEN}\n"));
        assert!(
            args.contains("bucketId=b%201&startFileName=a%2Fb%26c"),
            "{args}"
        );
        assert!(
            args.contains("=https")
                && args.contains("--max-time\n17\n")
                && args.contains("--max-filesize")
        );
    }
}
