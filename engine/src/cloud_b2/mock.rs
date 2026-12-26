//! A B2 account on loopback: the native calls the setup makes and the S3 calls the archive
//! makes, with the same limits Backblaze puts on a key.

use crate::{
    offsite::{
        digest,
        s3::{retention_xml, xml_tag},
        sigv4::sha256_hex,
    },
    store::crypto::to_hex,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex, MutexGuard},
    thread::JoinHandle,
};

pub(super) const MASTER_ID: &str = "0000000master";
pub(super) const MASTER_KEY: &str = "Kmasterfixture0000000000";
const ACCOUNT: &str = "0000account";

#[derive(Clone)]
pub(super) struct Key {
    pub secret: String,
    pub name: String,
    pub caps: Vec<String>,
    /// None reaches every bucket.
    pub bucket: Option<String>,
    pub prefix: Option<String>,
    /// Made with a v4 bucket list, which older authorize calls refuse.
    pub multi: bool,
    /// Asked for with an end.
    pub seconds: Option<u64>,
}

#[derive(Clone)]
pub(super) struct Object {
    pub body: Vec<u8>,
    pub until: String,
    pub version: String,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Fail {
    /// Refuse with this status and code, doing nothing.
    Refuse(u16, &'static str),
    /// Carry the call out, then drop the connection.
    LoseReply,
}

#[derive(Default)]
pub(super) struct Account {
    pub keys: BTreeMap<String, Key>,
    /// Buckets by name, in Backblaze's own shape.
    pub buckets: BTreeMap<String, Value>,
    /// Names other accounts hold.
    pub taken: Vec<String>,
    /// Keys that sign in to a different account.
    pub other_account: Vec<String>,
    pub objects: BTreeMap<String, Object>,
    /// What to do instead of each named call. A number limits how often.
    pub fail: BTreeMap<&'static str, (Fail, usize)>,
    pub calls: Vec<String>,
    serial: usize,
}

pub(super) struct Mock {
    pub url: String,
    state: Arc<Mutex<Account>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.state().calls.push("stop".into());
        let _ = TcpStream::connect(self.url.trim_start_matches("http://"));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Call {
    method: String,
    path: String,
    query: BTreeMap<String, String>,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

type Reply = (u16, Vec<(&'static str, String)>, Vec<u8>);

fn plain(status: u16, body: impl Into<Vec<u8>>) -> Reply {
    (status, vec![], body.into())
}

fn refused(status: u16, code: &str) -> Reply {
    let body = json!({"status":status,"code":code,"message":"fixture"});
    plain(status, body.to_string())
}

fn denied() -> Reply {
    plain(403, "<Error><Code>AccessDenied</Code></Error>")
}

fn decode(s: &str) -> String {
    let (b, mut out, mut i) = (s.as_bytes(), Vec::new(), 0);
    while i < b.len() {
        if b[i] == b'%' {
            out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

fn read_call(stream: &TcpStream) -> Option<Call> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut words = line.split_whitespace();
    let (method, uri) = (words.next()?.to_string(), words.next()?.to_string());
    let mut headers = BTreeMap::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).ok()? == 0 || line == "\r\n" {
            break;
        }
        let (k, v) = line.split_once(':')?;
        headers.insert(k.to_ascii_lowercase(), v.trim().to_string());
    }
    if headers.get("expect").is_some_and(|v| v == "100-continue") {
        (&*stream)
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .ok()?;
    }
    let size = headers
        .get("content-length")
        .map_or(0, |v| v.parse().unwrap());
    let mut body = vec![0; size];
    reader.read_exact(&mut body).ok()?;
    let (path, query) = uri.split_once('?').unwrap_or((&uri, ""));
    let query = query
        .split('&')
        .filter(|s| !s.is_empty())
        .map(|s| s.split_once('=').unwrap_or((s, "")))
        .map(|(k, v)| (decode(k), decode(v)))
        .collect();
    Some(Call {
        method,
        path: decode(path),
        query,
        headers,
        body,
    })
}

impl Account {
    fn authorize(&self, url: &str, version: &str, authorization: &str) -> Reply {
        let found = self
            .keys
            .iter()
            .find(|(id, key)| crate::offsite::s3::basic(id, &key.secret) == authorization);
        let Some((id, key)) = found else {
            return refused(401, "unauthorized");
        };
        if key.multi && version != "v4" {
            return refused(401, "unsupported");
        }
        let buckets = key.bucket.as_ref().map(|name| {
            json!([{"id":self.buckets.get(name).map(|b| b["bucketId"].clone()),"name":name}])
        });
        let account = if self.other_account.contains(id) {
            "0000other"
        } else {
            ACCOUNT
        };
        plain(
            200,
            json!({
                "accountId":account,"authorizationToken":format!("token-{id}"),
                "applicationKeyExpirationTimestamp":null,
                "apiInfo":{"storageApi":{"apiUrl":url,"s3ApiUrl":url,"allowed":{
                    "buckets":buckets,"capabilities":key.caps,"namePrefix":key.prefix}}},
            })
            .to_string(),
        )
    }

    fn native(&mut self, version: &str, op: &str, call: &Call) -> Reply {
        let key = call
            .headers
            .get("authorization")
            .and_then(|token| token.strip_prefix("token-"))
            .and_then(|id| self.keys.get(id))
            .cloned();
        let Some(key) = key else {
            return refused(401, "bad_auth_token");
        };
        let may = |cap: &str| key.caps.iter().any(|c| c == cap);
        let body: Value = serde_json::from_slice(&call.body).unwrap();
        let needs: &[&str] = match op {
            "b2_list_buckets" => &["listBuckets"],
            "b2_create_bucket" if body["fileLockEnabled"] == true => {
                &["writeBuckets", "writeBucketRetentions"]
            }
            "b2_create_bucket" => &["writeBuckets"],
            "b2_delete_bucket" => &["deleteBuckets"],
            "b2_create_key" => &["writeKeys"],
            "b2_delete_key" => &["deleteKeys"],
            "b2_list_keys" => &["listKeys"],
            "b2_list_file_versions" => &["listFiles"],
            _ => return refused(400, "bad_request"),
        };
        if !needs.iter().all(|cap| may(cap)) {
            return refused(401, "unauthorized");
        }
        let by_id = |buckets: &BTreeMap<String, Value>, id: &Value| {
            buckets
                .iter()
                .find(|(_, b)| &b["bucketId"] == id)
                .map(|(name, _)| name.clone())
        };
        self.serial += 1;
        let reply = match op {
            "b2_list_buckets" => {
                let found: Vec<_> = match body["bucketName"].as_str() {
                    Some(name) => self.buckets.get(name).into_iter().collect(),
                    // A key for one bucket has to name it.
                    None if key.bucket.is_some() => return refused(401, "unauthorized"),
                    None => self.buckets.values().collect(),
                };
                json!({"buckets":found})
            }
            "b2_create_bucket" => {
                let name = body["bucketName"].as_str().unwrap().to_string();
                if self.buckets.contains_key(&name) || self.taken.contains(&name) {
                    return refused(400, "duplicate_bucket_name");
                }
                let bucket = json!({
                    "accountId":ACCOUNT,"bucketId":format!("bucket-{}", self.serial),
                    "bucketName":name,"bucketType":body["bucketType"],
                    "bucketInfo":body["bucketInfo"],"lifecycleRules":[],
                    "fileLockConfiguration":{"isClientAuthorizedToRead":true,
                        "value":{"isFileLockEnabled":body["fileLockEnabled"] == true}},
                });
                self.buckets.insert(name, bucket.clone());
                bucket
            }
            "b2_delete_bucket" => {
                let Some(name) = by_id(&self.buckets, &body["bucketId"]) else {
                    return refused(400, "bad_bucket_id");
                };
                if self
                    .objects
                    .keys()
                    .any(|k| k.starts_with(&format!("{name}/")))
                {
                    return refused(400, "cannot_delete_non_empty_bucket");
                }
                self.buckets.remove(&name).unwrap()
            }
            "b2_create_key" => {
                let field = if version == "v4" {
                    &body["bucketIds"][0]
                } else {
                    &body["bucketId"]
                };
                let Some(bucket) = by_id(&self.buckets, field) else {
                    return refused(400, "bad_bucket_id");
                };
                let wanted: Vec<String> =
                    serde_json::from_value(body["capabilities"].clone()).unwrap();
                if !wanted.iter().all(|cap| may(cap)) {
                    return refused(401, "unauthorized");
                }
                let id = format!("key{}", self.serial);
                let made = Key {
                    secret: format!("Klimited{}fixture", self.serial),
                    name: body["keyName"].as_str().unwrap().into(),
                    caps: wanted,
                    bucket: Some(bucket),
                    prefix: body["namePrefix"].as_str().map(str::to_owned),
                    multi: version == "v4",
                    seconds: body["validDurationInSeconds"].as_u64(),
                };
                let reply = json!({"applicationKeyId":id,"applicationKey":made.secret,
                    "keyName":made.name,"capabilities":made.caps});
                self.keys.insert(id, made);
                reply
            }
            "b2_list_file_versions" => {
                let Some(bucket) = by_id(&self.buckets, &body["bucketId"])
                    .filter(|name| key.bucket.as_ref().is_none_or(|own| own == name))
                else {
                    return refused(401, "unauthorized");
                };
                let guarded = |cap: &str, value: Value| {
                    let value = if may(cap) { value } else { Value::Null };
                    json!({"isClientAuthorizedToRead":may(cap),"value":value})
                };
                let files: Vec<_> = self
                    .objects
                    .iter()
                    .filter_map(|(path, o)| Some((path.strip_prefix(&bucket)?, o)))
                    .filter_map(|(path, o)| Some((path.strip_prefix('/')?, o)))
                    .map(|(name, o)| {
                        json!({"fileName":name,"contentLength":o.body.len(),"action":"upload",
                            "fileRetention":guarded("readFileRetentions",
                                json!({"mode":"compliance"})),
                            "legalHold":guarded("readFileLegalHolds", json!("off"))})
                    })
                    .collect();
                json!({"files":files,"nextFileName":null,"nextFileId":null})
            }
            "b2_delete_key" => {
                let id = body["applicationKeyId"].as_str().unwrap();
                if self.keys.remove(id).is_none() {
                    return refused(400, "bad_request");
                }
                json!({"applicationKeyId":id})
            }
            _ => {
                let keys: Vec<_> = self
                    .keys
                    .iter()
                    .map(|(id, key)| json!({"applicationKeyId":id,"keyName":key.name}))
                    .collect();
                json!({"keys":keys,"nextApplicationKeyId":null})
            }
        };
        plain(200, reply.to_string())
    }

    fn s3(&mut self, call: &Call) -> Reply {
        let id = call
            .headers
            .get("authorization")
            .and_then(|a| a.split("Credential=").nth(1))
            .and_then(|a| a.split('/').next())
            .unwrap_or_default();
        let Some(key) = self.keys.get(id).cloned() else {
            return denied();
        };
        let path = call.path.trim_start_matches('/').to_string();
        let (bucket, name) = path.split_once('/').unwrap_or((&path, ""));
        let get = |k: &str| call.query.get(k).map(String::as_str);
        let method = call.method.as_str();
        let need = match method {
            "GET" if get("object-lock").is_some() => "readBucketRetentions",
            "GET" if get("retention").is_some() => "readFileRetentions",
            "PUT" if get("retention").is_some() => "writeFileRetentions",
            "GET" if name.is_empty() => "listFiles",
            "GET" | "HEAD" => "readFiles",
            "PUT" => "writeFiles",
            _ => return denied(),
        };
        let target = if name.is_empty() {
            get("prefix")
        } else {
            Some(name)
        };
        if !key.caps.iter().any(|c| c == need)
            || key.bucket.as_deref().is_some_and(|b| b != bucket)
            || target
                .zip(key.prefix.as_deref())
                .is_some_and(|(target, bound)| !target.starts_with(bound))
        {
            return denied();
        }
        let Some(settings) = self.buckets.get(bucket) else {
            return plain(404, "<Error><Code>NoSuchBucket</Code></Error>");
        };
        let locked = settings["fileLockConfiguration"]["value"]["isFileLockEnabled"] == true;
        if get("object-lock").is_some() {
            return if locked {
                plain(
                    200,
                    "<ObjectLockConfiguration><ObjectLockEnabled>Enabled</ObjectLockEnabled></ObjectLockConfiguration>",
                )
            } else {
                plain(
                    404,
                    "<Error><Code>ObjectLockConfigurationNotFoundError</Code></Error>",
                )
            };
        }
        if name.is_empty() {
            let root = format!("{bucket}/{}", get("prefix").unwrap_or_default());
            let rows: String = self
                .objects
                .iter()
                .filter(|(path, _)| path.starts_with(&root))
                .map(|(path, o)| {
                    format!(
                        "<Contents><Key>{}</Key><Size>{}</Size></Contents>",
                        &path[bucket.len() + 1..],
                        o.body.len()
                    )
                })
                .collect();
            return plain(
                200,
                format!(
                    "<ListBucketResult><IsTruncated>false</IsTruncated>{rows}</ListBucketResult>"
                ),
            );
        }
        if method == "PUT" && need == "writeFiles" {
            self.serial += 1;
            let version = format!("v{}", self.serial);
            let object = Object {
                body: call.body.clone(),
                until: call.headers["x-amz-object-lock-retain-until-date"].clone(),
                version: version.clone(),
            };
            assert_eq!(
                call.headers["x-amz-content-sha256"],
                sha256_hex(&object.body)
            );
            self.objects.insert(path, object);
            return (200, vec![("x-amz-version-id", version)], vec![]);
        }
        let Some(object) = self.objects.get_mut(&path) else {
            return plain(404, "");
        };
        if get("versionId").is_some_and(|v| v != object.version) {
            return plain(404, "");
        }
        if need == "writeFileRetentions" {
            let xml = String::from_utf8_lossy(&call.body).into_owned();
            object.until = xml_tag(&xml, "RetainUntilDate").unwrap().into();
            return plain(200, "");
        }
        if need == "readFileRetentions" {
            return plain(200, retention_xml(&object.until));
        }
        let mut headers = vec![
            ("x-amz-version-id", object.version.clone()),
            (
                "ETag",
                format!("\"{}\"", to_hex(&digest::md5(&object.body))),
            ),
        ];
        if let Some(range) = call.headers.get("range") {
            let (from, to) = range
                .strip_prefix("bytes=")
                .and_then(|r| r.split_once('-'))
                .map(|(a, b)| (a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()))
                .unwrap();
            headers.push((
                "Content-Range",
                format!("bytes {from}-{to}/{}", object.body.len()),
            ));
            return (206, headers, object.body[from..=to].to_vec());
        }
        (200, headers, object.body.clone())
    }

    /// The reply, or None to drop the connection.
    fn answer(&mut self, url: &str, call: &Call) -> Option<Reply> {
        let mut parts = call.path.trim_start_matches('/').split('/');
        let native = parts.next() == Some("b2api");
        let (version, op) = if native {
            (parts.next()?.to_string(), parts.next()?.to_string())
        } else {
            let what = ["object-lock", "retention", "list-type"]
                .into_iter()
                .find(|k| call.query.contains_key(*k))
                .unwrap_or("object");
            (String::new(), format!("{} {what}", call.method))
        };
        self.calls.push(op.clone());
        let fail = self
            .fail
            .get_mut(op.as_str())
            .filter(|(_, left)| *left > 0)
            .map(|(fail, left)| {
                *left -= 1;
                *fail
            });
        if let Some(Fail::Refuse(status, code)) = fail {
            return Some(refused(status, code));
        }
        let reply = if op == "b2_authorize_account" {
            self.authorize(url, &version, &call.headers["authorization"])
        } else if native {
            self.native(&version, &op, call)
        } else {
            self.s3(call)
        };
        (fail != Some(Fail::LoseReply)).then_some(reply)
    }
}

/// A failed assertion that held the lock must not turn into an abort while the server stops.
fn held(state: &Mutex<Account>) -> MutexGuard<'_, Account> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Mock {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(Account::default()));
        held(&state).keys.insert(
            MASTER_ID.into(),
            Key {
                secret: MASTER_KEY.into(),
                name: "Master Application Key".into(),
                caps: [
                    "listKeys",
                    "writeKeys",
                    "deleteKeys",
                    "listBuckets",
                    "writeBuckets",
                    "deleteBuckets",
                    "readBucketRetentions",
                    "writeBucketRetentions",
                    "readBucketEncryption",
                    "readFileRetentions",
                    "writeFileRetentions",
                    "readFileLegalHolds",
                    "listFiles",
                    "readFiles",
                    "writeFiles",
                    "deleteFiles",
                    "bypassGovernance",
                ]
                .map(str::to_owned)
                .into(),
                bucket: None,
                prefix: None,
                multi: false,
                seconds: None,
            },
        );
        let (shared, base) = (Arc::clone(&state), url.clone());
        let thread = std::thread::spawn(move || {
            std::thread::scope(|scope| {
                for stream in listener.incoming() {
                    if shared
                        .lock()
                        .unwrap()
                        .calls
                        .last()
                        .is_some_and(|c| c == "stop")
                    {
                        break;
                    }
                    let (Ok(mut stream), shared, base) = (stream, &shared, &base) else {
                        continue;
                    };
                    scope.spawn(move || {
                        let Some(call) = read_call(&stream) else {
                            return;
                        };
                        let answer = held(shared).answer(base, &call);
                        let Some((status, headers, body)) = answer else {
                            return;
                        };
                        let mut head = format!(
                            "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                            body.len()
                        );
                        for (k, v) in headers {
                            head.push_str(&format!("{k}: {v}\r\n"));
                        }
                        head.push_str("\r\n");
                        let _ = stream.write_all(head.as_bytes());
                        if call.method != "HEAD" {
                            let _ = stream.write_all(&body);
                        }
                    });
                }
            });
        });
        Self {
            url,
            state,
            thread: Some(thread),
        }
    }

    pub fn state(&self) -> MutexGuard<'_, Account> {
        held(&self.state)
    }

    pub fn add_key(&self, id: &str, caps: &[&str], bucket: Option<&str>, prefix: Option<&str>) {
        self.state().keys.insert(
            id.into(),
            Key {
                secret: format!("K{id}secret"),
                name: id.into(),
                caps: caps.iter().map(|c| c.to_string()).collect(),
                bucket: bucket.map(str::to_owned),
                prefix: prefix.map(str::to_owned),
                multi: false,
                seconds: None,
            },
        );
    }

    pub fn add_bucket(&self, name: &str, lock: bool) {
        self.state().buckets.insert(
            name.into(),
            json!({
                "bucketId":format!("id-{name}"),"bucketName":name,"bucketType":"allPrivate",
                "bucketInfo":{},"lifecycleRules":[],
                "fileLockConfiguration":{"isClientAuthorizedToRead":true,
                    "value":{"isFileLockEnabled":lock}},
            }),
        );
    }
}
