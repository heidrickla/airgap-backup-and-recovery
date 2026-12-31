//! The few native B2 calls a cleanup needs. The S3 side has no way to delete an exact version
//! and to read its lock and hold in one listing; this one has. Credentials reach curl on stdin.

use std::collections::BTreeSet;
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::cleanup_plan::{File, Lock, Version};
use crate::offsite::s3::{Response, cfg_quote, curl, parse_response};
use crate::offsite::sigv4::uri_encode;
use crate::util::Res;

pub const AUTHORIZE: &str = "https://api.backblazeb2.com/b2api/v4/b2_authorize_account";
const PAGE: usize = 1000;
const TRIES: u32 = 5;

/// An application key. Never printed, and wiped when dropped.
pub struct Key {
    pub id: Zeroizing<String>,
    pub secret: Zeroizing<String>,
}

struct Session {
    token: Zeroizing<String>,
    account: String,
    api: String,
    download: String,
    can: BTreeSet<String>,
    /// Buckets the key is limited to, id and name; `None` for every bucket.
    only: Option<Vec<(String, String)>>,
    prefix: Option<String>,
}

pub struct Api {
    authorize: String,
    key: Key,
    session: RwLock<Session>,
    /// The time B2 put on its last answer, and when that came.
    told: Mutex<Option<(i64, Instant)>>,
    #[cfg(test)]
    pub(super) tick: Option<Instant>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Bucket {
    pub id: String,
    pub name: String,
    /// `Some(false)` when B2 says this bucket has no Object Lock at all.
    pub locks: Option<bool>,
}

#[derive(Debug, PartialEq)]
pub enum Deleted {
    Now,
    Already,
}

/// Only Backblaze gets a key or a token.
fn trusted(url: &str) -> bool {
    if cfg!(test) && url.starts_with("http://127.0.0.1:") {
        return true;
    }
    url.strip_prefix("https://")
        .and_then(|rest| rest.split(['/', ':', '?', '#']).next())
        .is_some_and(|host| host.ends_with(".backblazeb2.com"))
}

fn send(
    method: &str,
    url: &str,
    auth: &str,
    body: Option<&str>,
    range: Option<(u64, u64)>,
) -> Res<Response> {
    if !trusted(url) {
        return Err("B2 named an address outside backblazeb2.com. Nothing was sent there.".into());
    }
    let mut config = Zeroizing::new(format!(
        "url = {}\nrequest = {method}\nsilent\nshow-error\ninclude\nsuppress-connect-headers\nconnect-timeout = 20\nspeed-limit = 1024\nspeed-time = 60\nheader = {}\n",
        cfg_quote(url),
        cfg_quote(&format!("Authorization: {auth}")),
    ));
    if let Some(body) = body {
        config.push_str(&format!("data = {}\n", cfg_quote(body)));
        config.push_str("header = \"Content-Type: application/json\"\n");
    }
    if let Some((from, to)) = range {
        config.push_str(&format!("header = \"Range: bytes={from}-{to}\"\n"));
    }
    parse_response(&curl(&config, None)?)
}

fn code(r: &Response) -> String {
    serde_json::from_slice::<Value>(&r.body)
        .ok()
        .and_then(|v| v["code"].as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// One line without the reply's own message, which can quote a request.
fn refused(call: &str, r: &Response) -> String {
    match (r.status, code(r).as_str()) {
        (401, "unauthorized") => format!("B2 did not allow {call} with this key"),
        (401, _) => format!("B2 did not accept the key for {call}"),
        (status, "") => format!("B2 answered {status} to {call}"),
        (status, code) => format!("B2 answered {status} ({code}) to {call}"),
    }
}

/// Repeats what B2 asks to be repeated. Every call here gives the same result when sent twice.
fn patiently(mut go: impl FnMut() -> Res<Response>) -> Res<Response> {
    let mut wait = if cfg!(test) { 1 } else { 1000 };
    for _ in 1..TRIES {
        match go() {
            Ok(r) if r.status != 408 && r.status != 429 && r.status < 500 => return Ok(r),
            Err(why) if why.contains("outside backblazeb2.com") => return Err(why),
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(wait));
        wait *= 2;
    }
    go()
}

fn log_in(authorize: &str, key: &Key) -> Res<Session> {
    let login = Zeroizing::new(format!("{}:{}", *key.id, *key.secret));
    let auth = Zeroizing::new(format!("Basic {}", *base64(login.as_bytes())));
    let r = patiently(|| send("GET", authorize, &auth, None, None))?;
    if r.status != 200 {
        return Err(match r.status {
            401 => "B2 did not accept this key. Check the key ID and the key, and that it was not deleted or expired.".into(),
            _ => refused("sign in", &r),
        });
    }
    let v: Value =
        serde_json::from_slice(&r.body).map_err(|_| "B2 sent an unreadable sign-in reply")?;
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let s = &v["apiInfo"]["storageApi"];
    let allowed = if s["allowed"].is_object() {
        &s["allowed"]
    } else {
        s
    };
    let bad = "B2's sign-in reply does not say what this key may do";
    let only = match (&allowed["buckets"], &allowed["bucketId"]) {
        (Value::Array(list), _) => Some(
            list.iter()
                .map(|b| Some((b["id"].as_str()?.to_owned(), text(&b["name"]))))
                .collect::<Option<Vec<_>>>()
                .ok_or(bad)?,
        ),
        (Value::Null, Value::String(id)) => Some(vec![(id.clone(), text(&allowed["bucketName"]))]),
        (Value::Null, Value::Null) => None,
        _ => return Err(bad.into()),
    };
    let can = allowed["capabilities"]
        .as_array()
        .ok_or(bad)?
        .iter()
        .filter_map(|c| c.as_str().map(str::to_owned))
        .collect();
    let session = Session {
        token: Zeroizing::new(text(&v["authorizationToken"])),
        account: text(&v["accountId"]),
        api: text(&s["apiUrl"]),
        download: text(&s["downloadUrl"]),
        can,
        only,
        prefix: allowed["namePrefix"]
            .as_str()
            .filter(|p| !p.is_empty())
            .map(str::to_owned),
    };
    if session.token.is_empty() || !trusted(&session.api) || !trusted(&session.download) {
        return Err(bad.into());
    }
    Ok(session)
}

pub(super) fn base64(bytes: &[u8]) -> Zeroizing<String> {
    const SET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Zeroizing::new(String::with_capacity(bytes.len().div_ceil(3) * 4));
    for c in bytes.chunks(3) {
        let n = c.iter().fold(0u32, |n, b| n << 8 | u32::from(*b)) << (8 * (3 - c.len()));
        for i in 0..4 {
            out.push(if i <= c.len() {
                char::from(SET[(n >> (18 - 6 * i)) as usize & 63])
            } else {
                '='
            });
        }
    }
    out
}

impl Api {
    pub fn connect(authorize: &str, key: Key) -> Res<Self> {
        let session = RwLock::new(log_in(authorize, &key)?);
        Ok(Self {
            authorize: authorize.into(),
            key,
            session,
            told: Mutex::default(),
            #[cfg(test)]
            tick: None,
        })
    }

    fn with<T>(&self, f: impl FnOnce(&Session) -> T) -> T {
        f(&self.session.read().unwrap_or_else(|e| e.into_inner()))
    }

    fn tick(&self) -> Instant {
        #[cfg(test)]
        if let Some(tick) = self.tick {
            return tick;
        }
        Instant::now()
    }

    /// What time it is by B2's own clock, once it has answered anything.
    pub fn time(&self) -> Option<i64> {
        let told = *self.told.lock().unwrap_or_else(|e| e.into_inner());
        told.map(|(at, since)| at + self.tick().duration_since(since).as_secs() as i64)
    }

    fn call(&self, name: &str, go: impl Fn(&Session) -> Res<Response>) -> Res<Response> {
        let r = patiently(|| self.with(&go))?;
        let date = r
            .header("date")
            .and_then(|d| httpdate::parse_http_date(d).ok());
        let date = date.and_then(|d| d.duration_since(UNIX_EPOCH).ok());
        *self.told.lock().unwrap_or_else(|e| e.into_inner()) =
            date.map(|d| (d.as_secs() as i64, self.tick()));
        // A token lasts a day; a long removal can outlive it.
        if r.status == 401 && matches!(code(&r).as_str(), "expired_auth_token" | "bad_auth_token") {
            let fresh = log_in(&self.authorize, &self.key)?;
            *self.session.write().unwrap_or_else(|e| e.into_inner()) = fresh;
            return patiently(|| self.with(&go)).map_err(|e| format!("{name}: {e}"));
        }
        Ok(r)
    }

    fn post(&self, name: &str, body: &Value) -> Res<Response> {
        let body = body.to_string();
        self.call(name, |s| {
            let url = format!("{}/b2api/v4/{name}", s.api);
            send("POST", &url, &s.token, Some(&body), None)
        })
    }

    fn ask(&self, name: &str, what: &str, body: &Value) -> Res<Value> {
        let r = self.post(name, body)?;
        if r.status != 200 {
            return Err(refused(what, &r));
        }
        serde_json::from_slice(&r.body)
            .map_err(|_| format!("B2 sent an unreadable reply to {what}"))
    }

    pub fn can(&self, capability: &str) -> bool {
        self.with(|s| s.can.contains(capability))
    }

    /// The key reaches this bucket and all of its files.
    pub fn covers(&self, bucket: &Bucket) -> bool {
        self.with(|s| {
            s.prefix.is_none()
                && s.only
                    .as_ref()
                    .is_none_or(|only| only.iter().any(|(id, _)| *id == bucket.id))
        })
    }

    /// The key reaches this bucket and no other, so keeping it risks nothing else.
    pub fn only_covers(&self, bucket: &Bucket) -> bool {
        self.with(|s| matches!(s.only.as_deref(), Some([(id, _)]) if *id == bucket.id))
    }

    pub fn bucket(&self, name: &str) -> Res<Bucket> {
        let account = self.with(|s| s.account.clone());
        let v = self.ask(
            "b2_list_buckets",
            "look up the bucket",
            &json!({"accountId": account, "bucketName": name}),
        )?;
        let row = v["buckets"]
            .as_array()
            .and_then(|b| b.iter().find(|b| b["bucketName"] == name))
            .ok_or_else(|| format!("This key does not reach the B2 bucket {name}."))?;
        let lock = &row["fileLockConfiguration"];
        Ok(Bucket {
            id: row["bucketId"]
                .as_str()
                .ok_or("B2 named a bucket without an id")?
                .into(),
            name: name.into(),
            locks: (lock["isClientAuthorizedToRead"] == true)
                .then(|| lock["value"]["isFileLockEnabled"].as_bool())
                .flatten(),
        })
    }

    /// List every version in a bucket or below a prefix. A listing that does not reach
    /// its explicit end is an error, never a shorter list.
    pub(super) fn versions(&self, bucket: &Bucket, prefix: Option<&str>) -> Res<Vec<File>> {
        let what = "list the bucket";
        let mut files: Vec<File> = Vec::new();
        let mut start: Option<(String, String)> = None;
        loop {
            let mut ask = json!({"bucketId": bucket.id, "maxFileCount": PAGE});
            if let Some(prefix) = prefix {
                ask["prefix"] = json!(prefix);
            }
            if let Some((name, id)) = &start {
                ask["startFileName"] = json!(name);
                ask["startFileId"] = json!(id);
            }
            let v = self.ask("b2_list_file_versions", what, &ask)?;
            for row in v["files"].as_array().ok_or("B2's listing has no files")? {
                let name = row["fileName"]
                    .as_str()
                    .ok_or("B2 listed a file without a name")?;
                let Some(version) = version(row, bucket.locks)? else {
                    continue;
                };
                match files.last_mut() {
                    Some(f) if f.key == name => f.versions.push(version),
                    Some(f) if f.key.as_str() > name => {
                        return Err("B2's listing went out of order. Try again.".into());
                    }
                    _ => files.push(File {
                        bucket: bucket.name.clone(),
                        key: name.into(),
                        versions: vec![version],
                    }),
                }
            }
            let next = match (v.get("nextFileName"), v.get("nextFileId")) {
                (Some(Value::Null), Some(Value::Null)) => break,
                (Some(Value::String(n)), Some(Value::String(i))) => (n.clone(), i.clone()),
                _ => return Err("B2's listing did not say where it ends. Try again.".into()),
            };
            if start.as_ref().is_some_and(|s| next.0 < s.0 || next == *s) {
                return Err("B2's listing did not move on. Try again.".into());
            }
            start = Some(next);
        }
        if files
            .iter()
            .any(|f| prefix.is_some_and(|p| !f.key.starts_with(p)))
        {
            return Err("B2 listed files outside the requested folder.".into());
        }
        for f in &mut files {
            // B2 lists the newest first.
            f.versions.reverse();
            f.versions.sort_by_key(|v| v.uploaded);
        }
        Ok(files)
    }

    pub fn list(&self, bucket: &Bucket) -> Res<Vec<File>> {
        self.versions(bucket, None)
    }

    pub fn look(&self, bucket: &Bucket, key: &str) -> Res<Option<File>> {
        Ok(self
            .versions(bucket, Some(key))?
            .into_iter()
            .find(|f| f.key == key))
    }

    /// Deletes one exact version. Never asks to bypass a governance lock.
    pub fn delete(&self, key: &str, version: &str) -> Res<Deleted> {
        let r = self.post(
            "b2_delete_file_version",
            &json!({"fileName": key, "fileId": version}),
        )?;
        match (r.status, code(&r).as_str()) {
            (200, _) => Ok(Deleted::Now),
            (400 | 404, "file_not_present" | "not_found") => Ok(Deleted::Already),
            _ => Err(refused("delete a file", &r)),
        }
    }

    /// Part of one exact version.
    pub fn read(&self, version: &str, from: u64, len: u64) -> Res<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let r = self.call("download", |s| {
            let url = format!(
                "{}/b2api/v4/b2_download_file_by_id?fileId={}",
                s.download,
                uri_encode(version, false)
            );
            send("GET", &url, &s.token, None, Some((from, from + len - 1)))
        })?;
        if !matches!(r.status, 200 | 206) {
            return Err(refused("read a file", &r));
        }
        if r.body.len() as u64 != len {
            return Err("B2 sent a different number of bytes than it lists. Try again.".into());
        }
        Ok(r.body)
    }
}

fn seconds(v: &Value, up: bool) -> Option<i64> {
    let ms = v.as_i64().filter(|ms| *ms >= 0)?;
    Some(ms / 1000 + i64::from(up && ms % 1000 > 0))
}

/// `None` for a large file still being uploaded, which stands for no object yet.
fn version(row: &Value, locks: Option<bool>) -> Res<Option<Version>> {
    let hide = match row["action"].as_str() {
        Some("upload") => false,
        Some("hide") => true,
        Some("start" | "folder") => return Ok(None),
        _ => return Err("B2 listed something this version of Airgap does not know.".into()),
    };
    let (lock, hold) = if hide || locks == Some(false) {
        (Lock::Free, Some(false))
    } else {
        (lock(&row["fileRetention"]), hold(&row["legalHold"]))
    };
    Ok(Some(Version {
        id: row["fileId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or("B2 listed a version without an id")?
            .into(),
        bytes: match row["contentLength"].as_u64() {
            Some(n) => n,
            None if hide => 0,
            None => return Err("B2 listed a version without a size.".into()),
        },
        uploaded: seconds(&row["uploadTimestamp"], false)
            .ok_or("B2 listed a version without a date.")?,
        hide,
        lock,
        compliance_until_ms: match lock {
            Lock::Until(_) if row["fileRetention"]["value"]["mode"] == "compliance" => {
                row["fileRetention"]["value"]["retainUntilTimestamp"].as_u64()
            }
            _ => None,
        },
        hold,
    }))
}

/// Governance counts as locked: this never uses the right to bypass it.
fn lock(v: &Value) -> Lock {
    if v["isClientAuthorizedToRead"] != true {
        return Lock::Unknown;
    }
    let value = &v["value"];
    match (value.get("mode"), value.get("retainUntilTimestamp")) {
        (Some(Value::Null), Some(Value::Null)) => Lock::Free,
        (Some(Value::String(mode)), Some(until))
            if matches!(mode.as_str(), "governance" | "compliance") =>
        {
            seconds(until, true).map_or(Lock::Unknown, Lock::Until)
        }
        _ => Lock::Unknown,
    }
}

fn hold(v: &Value) -> Option<bool> {
    match (v["isClientAuthorizedToRead"] == true, v.get("value")) {
        (true, Some(Value::String(s))) if s == "on" => Some(true),
        // A file whose hold was never set reads as null.
        (true, Some(Value::Null)) => Some(false),
        (true, Some(Value::String(s))) if s == "off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_without_a_date_is_not_an_old_one() {
        let mut row =
            json!({"action": "upload", "fileId": "a", "contentLength": 1, "uploadTimestamp": 5000});
        assert_eq!(version(&row, None).unwrap().unwrap().uploaded, 5);
        row["uploadTimestamp"] = Value::Null;
        assert!(version(&row, None).unwrap_err().contains("without a date"));
    }

    #[test]
    fn only_backblaze_gets_a_key() {
        for ok in [
            "https://api005.backblazeb2.com",
            "https://f005.backblazeb2.com/x",
        ] {
            assert!(trusted(ok), "{ok}");
        }
        for bad in [
            "http://api.backblazeb2.com",
            "https://backblazeb2.com.example.net/",
            "https://example.net/?.backblazeb2.com",
            "https://evilbackblazeb2.com",
        ] {
            assert!(!trusted(bad), "{bad}");
        }
    }

    #[test]
    fn base64_matches_the_known_vectors() {
        for (plain, coded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
        ] {
            assert_eq!(*base64(plain.as_bytes()), coded);
        }
    }

    #[test]
    fn a_lock_or_hold_b2_does_not_state_is_unknown() {
        let read = |v: Value| json!({"isClientAuthorizedToRead": true, "value": v});
        let hidden = json!({"isClientAuthorizedToRead": false, "value": null});
        assert_eq!(
            lock(&read(json!({"mode": null, "retainUntilTimestamp": null}))),
            Lock::Free
        );
        assert_eq!(
            lock(&read(
                json!({"mode": "compliance", "retainUntilTimestamp": 1_800_000_000_001_i64})
            )),
            Lock::Until(1_800_000_001)
        );
        assert_eq!(
            lock(&read(
                json!({"mode": "governance", "retainUntilTimestamp": 5_000})
            )),
            Lock::Until(5)
        );
        for v in [
            hidden.clone(),
            Value::Null,
            read(json!({})),
            read(json!({"mode": "compliance"})),
            read(json!({"mode": null})),
            read(json!({"mode": "future", "retainUntilTimestamp": 5_000})),
            read(json!({"mode": null, "retainUntilTimestamp": 5_000})),
            read(json!({"mode": "governance", "retainUntilTimestamp": -1})),
        ] {
            assert_eq!(lock(&v), Lock::Unknown, "{v}");
        }
        assert_eq!(hold(&read(json!("on"))), Some(true));
        assert_eq!(hold(&read(json!("off"))), Some(false));
        assert_eq!(hold(&read(Value::Null)), Some(false));
        for v in [
            hidden,
            Value::Null,
            read(json!("new state")),
            json!({"isClientAuthorizedToRead": true}),
        ] {
            assert_eq!(hold(&v), None, "{v}");
        }
    }
}
