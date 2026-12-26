//! Sets up a B2 destination from a key a person pastes once. A key that may create keys is used
//! to make a private Object Lock bucket, a key that can only add to one folder in it, and a key
//! that only shows what the bucket holds and until when it is locked. A key that is already
//! limited to adding is used as it is. Only limited keys are returned, and whatever a failed
//! attempt created is removed again.

use super::{ARCHIVE_DIR, Archive, check_authority};
use crate::{
    offsite::{self, Lock, s3},
    store::crypto::{random, to_hex},
    util::{self, Res},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::{IsTerminal, Read, Write},
    time::Duration,
};
use zeroize::Zeroizing;

const MAX_REQUEST: u64 = 16 * 1024;
/// What the limited key may do: look at its bucket, and add, read and lock files. It cannot
/// delete a file, shorten a lock or change the bucket.
const LIMITED: [&str; 8] = [
    "listBuckets",
    "readBucketEncryption",
    "readBucketRetentions",
    "listFiles",
    "readFiles",
    "writeFiles",
    "readFileRetentions",
    "writeFileRetentions",
];
/// What the Console's own key may do: list the bucket's files with their lock dates and legal
/// holds, and read the bucket's settings. It cannot open, add or delete a file.
const READER: [&str; 6] = [
    "listBuckets",
    "readBucketEncryption",
    "readBucketRetentions",
    "listFiles",
    "readFileRetentions",
    "readFileLegalHolds",
];
/// What a clean-up's own key may do: find, check and delete the files of one bucket.
const CLEANER: [&str; 6] = [
    "listBuckets",
    "listFiles",
    "readFiles",
    "deleteFiles",
    "readFileRetentions",
    "readFileLegalHolds",
];
/// Backblaze ends a key after less than 1000 days.
const LONGEST: u64 = 999 * 86_400;
/// Ends every refusal of a key with the one to paste instead.
macro_rules! which_key {
    ($why:literal) => {
        concat!(
            $why,
            " Sign in at backblaze.com, open Application Keys under B2 Cloud Storage, choose Generate New Master Application Key and paste both parts of that key here (it replaces the account's previous master key, and Airgap uses it once without keeping it)."
        )
    };
}
const WHICH_CLEANER: &str = which_key!("This key cannot delete old backups.");
const WHICH_KEY: &str = which_key!("This key cannot set up a backup destination.");
const TOO_WIDE: &str = which_key!("Airgap keeps no key that can do that.");
/// What a key needs that makes others, so that a failed setup can also take them back.
const MAKER: [&str; 4] = ["writeKeys", "listKeys", "deleteKeys", "listBuckets"];
/// Marks a bucket with the attempt that made it, so only that attempt can remove it.
const MADE_BY: &str = "airgap-setup";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    key_id: Pasted,
    application_key: Pasted,
    #[serde(default)]
    bucket: Option<String>,
    /// The folder for this server's copies. One is made up when none is given.
    #[serde(default)]
    prefix: Option<String>,
    /// Ends the names of the new keys, so a person can tell which destination uses them.
    #[serde(default)]
    label: Option<String>,
}

/// Takes back what a setup made, once the destination is given up.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Removal {
    /// The keys Airgap made and still holds.
    keys: Vec<Login>,
    /// A pasted key that may delete keys. Without it the call only looks.
    #[serde(default)]
    with: Option<Login>,
    #[serde(default)]
    label: Option<String>,
    /// Also every key and every empty bucket that a setup with this label made, for one that
    /// was cut off before anyone knew what it had made.
    #[serde(default)]
    everything: bool,
}

/// Whose key was pasted, and whether a setup with it makes keys of its own.
#[derive(Serialize)]
struct Owner {
    account: String,
    makes: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Login {
    key_id: Pasted,
    application_key: Pasted,
}

#[derive(Serialize)]
struct Removed {
    /// How many of the keys still work.
    working: usize,
}

/// A clean-up needs keys that delete in these buckets.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Cleaning {
    key: Login,
    buckets: Vec<Target>,
    label: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    name: String,
    /// How long the new key works. Backblaze then ends it by itself, which matters because a
    /// key for one bucket cannot delete itself and the pasted one is forgotten.
    seconds: u64,
}

#[derive(Serialize)]
struct Cleaners {
    made: Vec<Cleaner>,
    /// The buckets the pasted key deletes in itself, when it could not make keys.
    reaches: Vec<String>,
}

#[derive(Serialize)]
struct Cleaner {
    bucket: String,
    #[serde(flatten)]
    key: Key,
    /// Unix seconds.
    expires: u64,
}

struct Pasted(Zeroizing<String>);

impl<'de> Deserialize<'de> for Pasted {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // Pasted text often brings a space or a line end with it.
        let raw = Zeroizing::new(String::deserialize(d)?);
        Ok(Self(Zeroizing::new(raw.trim().to_owned())))
    }
}

/// A key Airgap keeps. It goes to the caller only.
#[derive(Serialize)]
struct Key {
    key_id: String,
    /// The name Backblaze shows, for removing the key there later. Unknown for a pasted key.
    key_name: Option<String>,
    #[serde(serialize_with = "secret")]
    application_key: Zeroizing<String>,
}

/// The limited keys and where they reach.
#[derive(Serialize)]
struct Ready {
    /// `created` or `as-is`.
    outcome: &'static str,
    bucket: String,
    bucket_created: bool,
    prefix: String,
    /// Unix seconds, for a pasted key that stops working by itself.
    expires: Option<u64>,
    /// Copies already in this folder, made by an earlier installation.
    sets: usize,
    writer: Key,
    /// Shows the Console lock dates and legal holds. A pasted limited key cannot make one.
    reader: Option<Key>,
}

fn secret<S: serde::Serializer>(value: &Zeroizing<String>, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(value)
}

pub(crate) fn command() -> Res<bool> {
    answer(|input: Input| Setup::live(input.label.as_deref())?.run(input))
}

pub(crate) fn account_command() -> Res<bool> {
    answer(|input: Login| Setup::live(None)?.owner(&input))
}

pub(crate) fn remove_command() -> Res<bool> {
    answer(|input: Removal| Setup::live(input.label.as_deref())?.remove(input))
}

pub(crate) fn delete_command() -> Res<bool> {
    answer(|input: Cleaning| Setup::live(Some(&input.label))?.cleaners(&input))
}

/// Reads one request on standard input and answers with one JSON line, the result or a sentence
/// in `error`. Both ends are pipes to the console: a key never goes to a terminal.
fn answer<I: serde::de::DeserializeOwned, O: Serialize>(
    work: impl FnOnce(I) -> Res<O>,
) -> Res<bool> {
    let mut stdout = std::io::stdout();
    if stdout.is_terminal() {
        return Err("this command answers with a key and only writes to a pipe".into());
    }
    let mut raw = Zeroizing::new(Vec::new());
    std::io::stdin()
        .take(MAX_REQUEST + 1)
        .read_to_end(&mut raw)
        .map_err(|_| "cannot read the B2 request")?;
    let done = if raw.len() as u64 > MAX_REQUEST {
        Err("The request is too large.".into())
    } else {
        serde_json::from_slice(&raw)
            .map_err(|_| "The request is not valid.".to_string())
            .and_then(work)
    };
    let ok = done.is_ok();
    let line = Zeroizing::new(
        match done {
            Ok(done) => serde_json::to_string(&done),
            Err(error) => serde_json::to_string(&json!({"error":error})),
        }
        .map_err(|_| "cannot encode the B2 reply")?,
    );
    writeln!(stdout, "{}", *line)
        .and_then(|()| stdout.flush())
        .map_err(|_| "cannot return the B2 reply")?;
    Ok(ok)
}

/// Why a call failed. After `Lost` it may still have been carried out.
enum Fault {
    Refused(String),
    Lost,
}

impl Fault {
    /// What signing in says for a key that was deleted, has expired or was mistyped.
    fn no_such_key(&self) -> bool {
        matches!(self, Self::Refused(code) if code == "unauthorized" || code == "bad_auth_token")
    }

    fn say(&self, doing: &str) -> String {
        match self {
            Self::Lost => format!(
                "Backblaze did not answer while Airgap tried to {doing}. Check this server's internet connection, then try again."
            ),
            Self::Refused(code) => match code.as_str() {
                "unauthorized" => format!("Backblaze does not let this key {doing}. {WHICH_KEY}"),
                "transaction_cap_exceeded" | "cap_exceeded" | "storage_cap_exceeded" => {
                    "Your Backblaze account has reached one of its caps. Raise it under Caps & Alerts at backblaze.com, then try again.".into()
                }
                "too_many_buckets" => {
                    "Your Backblaze account has no room for another bucket. Remove one you no longer need at backblaze.com, or enter the name of an existing bucket with Object Lock.".into()
                }
                code => format!("Backblaze refused to {doing} ({code}). Try again in a few minutes."),
            },
        }
    }
}

struct Session {
    account: String,
    token: Zeroizing<String>,
    api: String,
    reply: Value,
}

impl Session {
    fn allowed(&self) -> &Value {
        super::allowed(&self.reply)
    }

    fn may(&self, capability: &str) -> bool {
        self.allowed()["capabilities"]
            .as_array()
            .is_some_and(|caps| caps.iter().any(|cap| cap == capability))
    }
}

struct Bucket {
    id: String,
    name: String,
    created: bool,
}

/// What to ask Backblaze for.
struct Wanted<'a> {
    role: &'a str,
    capabilities: &'a [&'a str],
    prefix: Option<&'a str>,
    seconds: Option<u64>,
}

/// A key this attempt asked for. The id is unknown when the reply was lost.
struct NewKey {
    id: Option<String>,
    name: String,
}

struct Setup {
    api: String,
    /// The unit of waiting between tries.
    pause: Duration,
    attempt: String,
}

impl Setup {
    fn live(label: Option<&str>) -> Res<Self> {
        Self::at(s3::B2_API, Duration::from_secs(2)).labelled(label)
    }

    fn labelled(mut self, label: Option<&str>) -> Res<Self> {
        if let Some(label) = label {
            let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
            if !(1..=40).contains(&label.len()) || !label.bytes().all(plain) {
                return Err("The label for the new keys is not valid.".into());
            }
            self.attempt = label.into();
        }
        Ok(self)
    }

    fn at(api: &str, pause: Duration) -> Self {
        Self {
            api: api.into(),
            pause,
            attempt: to_hex(&random::<8>()),
        }
    }

    fn run(&self, input: Input) -> Res<Ready> {
        let (key_id, key) = (&*input.key_id.0, &*input.application_key.0);
        whole_key(key_id, key)?;
        let prefix = match input.prefix {
            Some(prefix) => prefix,
            None => format!("airgap/{}/", to_hex(&random::<4>())),
        };
        if !usable_prefix(&prefix) {
            return Err("The folder name for the copies is not valid.".into());
        }
        let session = self.authorize(key_id, key)?;
        if may_make(&session)? {
            return self.create(&session, input.bucket.as_deref(), prefix);
        }
        let key = input.application_key.0.clone();
        self.use_as_is(&session, key_id, key, input.bucket.as_deref())
    }

    fn owner(&self, key: &Login) -> Res<Owner> {
        whole_key(&key.key_id.0, &key.application_key.0)?;
        let session = self.authorize(&key.key_id.0, &key.application_key.0)?;
        Ok(Owner {
            makes: may_make(&session)?,
            account: session.account,
        })
    }

    /// One delete key for each bucket, or none and nothing left behind. A key that cannot make
    /// keys but may delete is good for the buckets it reaches.
    fn cleaners(&self, input: &Cleaning) -> Res<Cleaners> {
        let (key_id, key) = (&*input.key.key_id.0, &*input.key.application_key.0);
        whole_key(key_id, key)?;
        let targets = &input.buckets;
        if !(1..=8).contains(&targets.len())
            || targets.iter().any(|t| !(1..=LONGEST).contains(&t.seconds))
        {
            return Err("The request is not valid.".into());
        }
        let session = self.authorize(key_id, key)?;
        if !["writeKeys", "deleteKeys", "listBuckets"]
            .iter()
            .all(|cap| session.may(cap))
        {
            return Ok(Cleaners {
                made: vec![],
                reaches: reaches(&session, targets)?,
            });
        }
        let mut found = Vec::new();
        for target in targets {
            let bucket = self.find_bucket(&session, &target.name)?.ok_or_else(|| {
                format!(
                    "This key's Backblaze account has no bucket {}. Paste a key of the account the bucket is in.",
                    target.name
                )
            })?;
            found.push(Bucket {
                id: text(&bucket["bucketId"]),
                name: target.name.clone(),
                created: false,
            });
        }
        let mut made = Vec::new();
        let mut keys = Vec::new();
        for (n, (bucket, target)) in found.iter().zip(targets).enumerate() {
            match self.cleaner(&session, bucket, n + 1, target.seconds, &mut made) {
                Ok(key) => keys.push(key),
                Err(why) => return Err(self.undo(&session, &made, None, why)),
            }
        }
        Ok(Cleaners {
            made: keys,
            reaches: vec![],
        })
    }

    fn cleaner(
        &self,
        session: &Session,
        bucket: &Bucket,
        n: usize,
        seconds: u64,
        made: &mut Vec<NewKey>,
    ) -> Res<Cleaner> {
        // Read first, so the date kept here is never later than Backblaze's own.
        let expires = util::unix_now() + seconds;
        let wanted = Wanted {
            role: &format!("cleanup-{n}"),
            capabilities: &CLEANER,
            prefix: None,
            seconds: Some(seconds),
        };
        let key = self.create_key(session, bucket, &wanted, made)?;
        self.settle(|| self.check_listing(&key, &CLEANER, &bucket.id))
            .map_err(|e| self.explain_check(&bucket.name, &e, &key.application_key))?;
        Ok(Cleaner {
            bucket: bucket.name.clone(),
            key,
            expires,
        })
    }

    /// Deletes the keys at Backblaze, and says how many still work when it was given no key to
    /// do that with. A key that no longer signs in is already gone.
    fn remove(&self, input: Removal) -> Res<Removed> {
        let mut found = Vec::new();
        for key in &input.keys {
            match self.sign_in(&key.key_id.0, &key.application_key.0) {
                Ok(session) => found.push((&*key.key_id.0, session.account)),
                Err(fault) if fault.no_such_key() => {}
                Err(fault) => return Err(fault.say("check the key")),
            }
        }
        let Some(with) = &input.with else {
            return Ok(Removed {
                working: found.len(),
            });
        };
        let session = self.authorize(&with.key_id.0, &with.application_key.0)?;
        if found.iter().any(|(_, account)| *account != session.account) {
            return Err("This key belongs to another Backblaze account than the one the copies are in. Paste a key of that account.".into());
        }
        if !session.may("deleteKeys") {
            return Err(
                "This key may not delete keys. Paste the account's Master Application Key.".into(),
            );
        }
        for (id, _) in &found {
            self.post(
                &session,
                "v4",
                "b2_delete_key",
                json!({"applicationKeyId":id}),
            )
            .map_err(|fault| fault.say("delete the key it made"))?;
        }
        if input.everything {
            self.remove_attempt(&session)?;
        }
        Ok(Removed { working: 0 })
    }

    /// Deletes what any setup with this label made, by the marks it left.
    fn remove_attempt(&self, session: &Session) -> Res<()> {
        for role in ["backup", "view"] {
            let name = format!("airgap-{role}-{}", self.attempt);
            let keys = self.find_keys(session, &name);
            for id in keys.map_err(|fault| fault.say("look for the key it made"))? {
                let body = json!({"applicationKeyId":id});
                self.post(session, "v4", "b2_delete_key", body)
                    .map_err(|fault| fault.say("delete the key it made"))?;
            }
        }
        let body = json!({"accountId":session.account,"bucketTypes":["all"]});
        let reply = self
            .post(session, "v4", "b2_list_buckets", body)
            .map_err(|fault| fault.say("look for the bucket it made"))?;
        let buckets = reply["buckets"].as_array().into_iter().flatten();
        for bucket in buckets.filter(|b| b["bucketInfo"][MADE_BY] == self.attempt) {
            let body = json!({"accountId":session.account,"bucketId":bucket["bucketId"]});
            match self.post(session, "v4", "b2_delete_bucket", body) {
                Ok(_) => {}
                // Someone put files in it since, so it is theirs now.
                Err(Fault::Refused(code)) if code == "cannot_delete_non_empty_bucket" => {}
                Err(fault) => return Err(fault.say("delete the empty bucket it made")),
            }
        }
        Ok(())
    }

    fn authorize(&self, key_id: &str, key: &str) -> Res<Session> {
        self.sign_in(key_id, key).map_err(|fault| {
            if fault.no_such_key() {
                "Backblaze did not accept this key. Copy the keyID and the applicationKey again and paste both in full.".into()
            } else {
                fault.say("check the key")
            }
        })
    }

    fn sign_in(&self, key_id: &str, key: &str) -> Result<Session, Fault> {
        let url = format!("{}/b2api/v4/b2_authorize_account", self.api);
        let mut reply = self.call(&url, &Zeroizing::new(s3::basic(key_id, key)), None, 3)?;
        let unexpected = || Fault::Refused("unexpected_answer".into());
        let token = match reply["authorizationToken"].take() {
            Value::String(token) => Zeroizing::new(token),
            _ => return Err(unexpected()),
        };
        let api = reply["apiInfo"]["storageApi"]["apiUrl"]
            .as_str()
            .filter(|url| self.trusted(url))
            .ok_or_else(unexpected)?
            .to_string();
        let account = reply["accountId"]
            .as_str()
            .ok_or_else(unexpected)?
            .to_string();
        Ok(Session {
            account,
            token,
            api,
            reply,
        })
    }

    /// The token only ever goes to Backblaze.
    fn trusted(&self, url: &str) -> bool {
        (cfg!(test) && url == self.api)
            || url
                .strip_prefix("https://")
                .and_then(|host| host.strip_suffix(".backblazeb2.com"))
                .is_some_and(|host| {
                    !host.is_empty()
                        && host
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
                })
    }

    fn call(
        &self,
        url: &str,
        authorization: &str,
        body: Option<&Value>,
        tries: u32,
    ) -> Result<Value, Fault> {
        let body = body.map(Value::to_string);
        for attempt in 0..tries {
            if attempt > 0 {
                std::thread::sleep(self.pause * attempt);
            }
            let Ok(reply) = s3::native(url, authorization, body.as_deref()) else {
                continue;
            };
            // The reply can hold the new key.
            let bytes = Zeroizing::new(reply.body);
            let value = serde_json::from_slice::<Value>(&bytes);
            match (reply.status, value) {
                (200, Ok(value)) => return Ok(value),
                (400..=499, Ok(value)) if !matches!(reply.status, 408 | 429) => {
                    let code: String = value["code"]
                        .as_str()
                        .unwrap_or("unknown")
                        .chars()
                        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
                        .take(60)
                        .collect();
                    return Err(Fault::Refused(code));
                }
                _ => {}
            }
        }
        Err(Fault::Lost)
    }

    fn post(&self, s: &Session, version: &str, op: &str, body: Value) -> Result<Value, Fault> {
        // A second try of a call that creates something could create it twice.
        let tries = if op.starts_with("b2_create") { 1 } else { 3 };
        let url = format!("{}/b2api/{version}/{op}", s.api);
        self.call(&url, &s.token, Some(&body), tries)
    }

    fn use_as_is(
        &self,
        session: &Session,
        key_id: &str,
        key: Zeroizing<String>,
        chosen: Option<&str>,
    ) -> Res<Ready> {
        let allowed = session.allowed();
        let buckets = allowed["buckets"].as_array().map_or(&[][..], Vec::as_slice);
        // A key for one folder in one bucket. Any other could add files outside of it.
        let ([bucket], Some(bound)) = (buckets, allowed["namePrefix"].as_str()) else {
            return Err(WHICH_KEY.into());
        };
        let bucket = bucket["name"].as_str().unwrap_or_default();
        let folder = bound.strip_suffix(ARCHIVE_DIR).unwrap_or(bound);
        let prefix = format!("{}/", folder.trim_end_matches('/'));
        let extra = super::beyond_writer(&session.reply);
        if !extra.is_empty() {
            return Err(format!(
                "This key can do more than add and read copies ({}). {TOO_WIDE}",
                extra.join(", ")
            ));
        }
        let archive = format!("{prefix}{ARCHIVE_DIR}");
        if !usable_prefix(&prefix)
            || !session.may("listBuckets")
            || check_authority(&session.reply, bucket, &archive, true).is_err()
        {
            return Err(WHICH_KEY.into());
        }
        if chosen != Some(bucket) {
            return Err(format!(
                "This key only reaches the bucket {bucket}, and you chose another one. Enter {bucket} as the bucket to use this key, or paste the account's Master Application Key."
            ));
        }
        let found = self.find_bucket(session, bucket)?.ok_or(WHICH_KEY)?;
        reuse(&found, bucket, &prefix)?;
        let sets = self
            .check(key_id, &key, bucket, &prefix)
            .map_err(|e| self.explain_check(bucket, &e, &key))?;
        Ok(Ready {
            outcome: "as-is",
            bucket: bucket.into(),
            bucket_created: false,
            prefix,
            expires: session.reply["applicationKeyExpirationTimestamp"]
                .as_u64()
                .map(|ms| ms / 1000),
            sets,
            writer: Key {
                key_id: key_id.into(),
                key_name: None,
                application_key: key,
            },
            reader: None,
        })
    }

    fn create(&self, session: &Session, name: Option<&str>, prefix: String) -> Res<Ready> {
        let suggested = format!("airgap-{}", self.attempt);
        let name = name.unwrap_or(&suggested);
        let bucket = match self.find_bucket(session, name)? {
            Some(found) => reuse(&found, name, &prefix)?,
            // One that could not be deleted again would stay behind after a failure.
            None if !session.may("deleteBuckets") => return Err(WHICH_KEY.into()),
            None => self.create_bucket(session, name)?,
        };
        let mut made = Vec::new();
        match self.make_keys(session, &bucket, &prefix, &mut made) {
            Ok((writer, reader, sets)) => Ok(Ready {
                outcome: "created",
                bucket: bucket.name,
                bucket_created: bucket.created,
                prefix,
                expires: None,
                sets,
                writer,
                reader: Some(reader),
            }),
            Err(why) => Err(self.undo(session, &made, Some(&bucket), why)),
        }
    }

    /// `made` gets every key that may exist now, whether or not this succeeds.
    fn make_keys(
        &self,
        session: &Session,
        bucket: &Bucket,
        prefix: &str,
        made: &mut Vec<NewKey>,
    ) -> Res<(Key, Key, usize)> {
        let wanted = Wanted {
            role: "backup",
            capabilities: &LIMITED,
            prefix: Some(prefix),
            seconds: None,
        };
        let writer = self.create_key(session, bucket, &wanted, made)?;
        // The Console counts the whole bucket, so its key is not held to one folder.
        let wanted = Wanted {
            role: "view",
            capabilities: &READER,
            prefix: None,
            seconds: None,
        };
        let reader = self.create_key(session, bucket, &wanted, made)?;
        let sets = self
            .settle(|| {
                self.check(
                    &writer.key_id,
                    &writer.application_key,
                    &bucket.name,
                    prefix,
                )
            })
            .map_err(|e| self.explain_check(&bucket.name, &e, &writer.application_key))?;
        self.settle(|| self.check_listing(&reader, &READER, &bucket.id))
            .map_err(|e| self.explain_check(&bucket.name, &e, &reader.application_key))?;
        Ok((writer, reader, sets))
    }

    /// A new key and bucket can take a moment to work everywhere at Backblaze.
    fn settle<T>(&self, test: impl Fn() -> Res<T>) -> Res<T> {
        let mut tested = test();
        for wait in 1..=4 {
            if tested.is_ok() {
                break;
            }
            std::thread::sleep(self.pause * wait);
            tested = test();
        }
        tested
    }

    /// Lists the bucket once with a new key that may do all of `capabilities`.
    fn check_listing(&self, key: &Key, capabilities: &[&str], bucket_id: &str) -> Res<()> {
        let session = self.authorize(&key.key_id, &key.application_key)?;
        if !capabilities.iter().all(|cap| session.may(cap)) {
            return Err("the new key lacks a capability".into());
        }
        let body = json!({"bucketId":bucket_id,"maxFileCount":1});
        self.post(&session, "v4", "b2_list_file_versions", body)
            .map(|_| ())
            .map_err(|fault| fault.say("list the bucket"))
    }

    fn find_bucket(&self, s: &Session, name: &str) -> Res<Option<Value>> {
        let reply = self
            .post(
                s,
                "v4",
                "b2_list_buckets",
                json!({"accountId":s.account,"bucketName":name,"bucketTypes":["all"]}),
            )
            .map_err(|fault| match fault {
                Fault::Refused(code) if code == "bad_request" => bad_name(),
                fault => fault.say("look for the bucket"),
            })?;
        let buckets = reply["buckets"]
            .as_array()
            .ok_or("Backblaze sent an unexpected answer. Try again later.")?;
        Ok(buckets
            .iter()
            .find(|b| {
                b["bucketName"]
                    .as_str()
                    .is_some_and(|found| found.eq_ignore_ascii_case(name))
            })
            .cloned())
    }

    fn create_bucket(&self, s: &Session, name: &str) -> Res<Bucket> {
        if !valid_bucket(name) {
            return Err(bad_name());
        }
        // Backblaze encrypts new private buckets with its own keys unless told otherwise. The
        // lock dates are set on each file by the copy itself.
        let made = self.post(
            s,
            "v4",
            "b2_create_bucket",
            json!({
                "accountId":s.account,"bucketName":name,"bucketType":"allPrivate",
                "fileLockEnabled":true,"bucketInfo":{MADE_BY:self.attempt},
            }),
        );
        let made = match made {
            Ok(made) => made,
            Err(Fault::Refused(code)) if code == "duplicate_bucket_name" => {
                return Err(format!(
                    "Someone else already uses the bucket name {name} at Backblaze. Choose another name."
                ));
            }
            Err(Fault::Lost) => match self.find_bucket(s, name) {
                Ok(Some(found)) if found["bucketInfo"][MADE_BY] == self.attempt => found,
                Ok(_) => return Err(Fault::Lost.say("create the bucket")),
                Err(_) => {
                    return Err(format!(
                        "{} Then look at backblaze.com for an empty bucket named {name} and delete it if it is there.",
                        Fault::Lost.say("create the bucket")
                    ));
                }
            },
            Err(fault) => return Err(fault.say("create a bucket with Object Lock")),
        };
        let bucket = Bucket {
            id: text(&made["bucketId"]),
            name: name.into(),
            created: true,
        };
        if made["bucketType"] != "allPrivate" || lock_enabled(&made) == Some(false) {
            let why = "Backblaze made the bucket without Object Lock, so Airgap did not use it. Try again.".into();
            return Err(self.undo(s, &[], Some(&bucket), why));
        }
        Ok(bucket)
    }

    fn create_key(
        &self,
        s: &Session,
        bucket: &Bucket,
        wanted: &Wanted<'_>,
        made: &mut Vec<NewKey>,
    ) -> Res<Key> {
        let name = format!("airgap-{}-{}", wanted.role, self.attempt);
        // v3 makes a key for one bucket. A v4 key for a list of buckets is refused by the older
        // calls the engine and other tools still make, even when the list has one entry.
        let mut body = json!({
            "accountId":s.account,"capabilities":wanted.capabilities,"keyName":name,
            "bucketId":bucket.id,
        });
        if let Some(prefix) = wanted.prefix {
            body["namePrefix"] = json!(prefix);
        }
        if let Some(seconds) = wanted.seconds {
            body["validDurationInSeconds"] = json!(seconds);
        }
        let reply = self.post(s, "v3", "b2_create_key", body);
        if let Err(fault @ Fault::Refused(_)) = reply {
            return Err(fault.say("create a limited key"));
        }
        // Without a clear refusal the key may exist, so it is one to undo.
        made.push(NewKey {
            id: None,
            name: name.clone(),
        });
        let mut reply = reply.map_err(|fault| fault.say("create a limited key"))?;
        let id = reply["applicationKeyId"].as_str().map(str::to_owned);
        if let Some(new) = made.last_mut() {
            new.id.clone_from(&id);
        }
        match (id, reply["applicationKey"].take()) {
            (Some(key_id), Value::String(key)) if !key.is_empty() => Ok(Key {
                key_id,
                key_name: Some(name),
                application_key: Zeroizing::new(key),
            }),
            _ => Err("Backblaze sent an unexpected answer. Try again later.".into()),
        }
    }

    /// The same checks the archive makes before a copy, and that the key can do nothing else.
    fn check(&self, key_id: &str, key: &str, bucket: &str, prefix: &str) -> Res<usize> {
        let endpoint = s3::b2_s3_endpoint_at(&self.api, key_id, key)?;
        let archive = Archive::connect(&endpoint, (key_id, key), bucket, prefix, true, true)?;
        match archive.client.lock_state() {
            Lock::Enabled => {}
            Lock::Disabled => return Err(NO_LOCK.into()),
            Lock::Unreadable(why) => return Err(why),
        }
        archive.audit()?;
        Ok(archive.markers(None)?.len())
    }

    fn explain_check(&self, bucket: &str, error: &str, key: &str) -> String {
        if error == NO_LOCK {
            return no_lock(bucket);
        }
        util::log(&format!(
            "B2 setup test: {}",
            error.replace(key, "<app key>")
        ));
        format!(
            "Airgap could not read and check the bucket {bucket} with its limited key. Try again in a few minutes."
        )
    }

    /// Removes what this attempt made and returns the reason, naming anything left behind.
    fn undo(&self, s: &Session, keys: &[NewKey], bucket: Option<&Bucket>, why: String) -> String {
        let mut left = Vec::new();
        for key in keys {
            if self.remove_key(s, key).is_err() {
                left.push(format!("the application key {}", key.name));
            }
        }
        if let Some(bucket) = bucket.filter(|b| b.created) {
            let body = json!({"accountId":s.account,"bucketId":bucket.id});
            match self.post(s, "v4", "b2_delete_bucket", body) {
                Ok(_) => {}
                Err(Fault::Refused(code)) if code == "bad_bucket_id" => {}
                Err(_) => left.push(format!("the empty bucket {}", bucket.name)),
            }
        }
        if left.is_empty() {
            why
        } else {
            format!(
                "{why} Airgap could not remove {}. Delete what is left at backblaze.com.",
                left.join(", ")
            )
        }
    }

    fn remove_key(&self, s: &Session, key: &NewKey) -> Result<(), Fault> {
        let ids = match &key.id {
            Some(id) => vec![id.clone()],
            None => self.find_keys(s, &key.name)?,
        };
        for id in ids {
            self.post(s, "v4", "b2_delete_key", json!({"applicationKeyId":id}))?;
        }
        Ok(())
    }

    fn find_keys(&self, s: &Session, name: &str) -> Result<Vec<String>, Fault> {
        let mut found = Vec::new();
        let mut start = Value::Null;
        for _ in 0..100 {
            let reply = self.post(
                s,
                "v4",
                "b2_list_keys",
                json!({"accountId":s.account,"maxKeyCount":1000,"startApplicationKeyId":start}),
            )?;
            let keys = reply["keys"].as_array().ok_or(Fault::Lost)?;
            found.extend(
                keys.iter()
                    .filter(|key| key["keyName"] == name)
                    .filter_map(|key| key["applicationKeyId"].as_str().map(str::to_owned)),
            );
            start = reply["nextApplicationKeyId"].clone();
            if start.is_null() {
                return Ok(found);
            }
        }
        Err(Fault::Lost)
    }
}

/// Whether a pasted key makes others. One that could not take them back again is refused.
fn may_make(session: &Session) -> Res<bool> {
    let makes = session.may("writeKeys");
    if makes && !MAKER.iter().all(|cap| session.may(cap)) {
        return Err(WHICH_KEY.into());
    }
    Ok(makes)
}

fn whole_key(key_id: &str, key: &str) -> Res<()> {
    let printable = |s: &str, max| {
        (1..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic() && b != b':')
    };
    if printable(key_id, 64) && printable(key, 128) {
        return Ok(());
    }
    Err("Paste both parts of the key exactly as Backblaze shows them: the keyID and the applicationKey.".into())
}

/// The buckets of `targets` that a pasted key may list and delete in as a whole.
fn reaches(session: &Session, targets: &[Target]) -> Res<Vec<String>> {
    if !session.may("deleteFiles") || !session.may("listFiles") {
        return Err(WHICH_CLEANER.into());
    }
    let allowed = session.allowed();
    let whole = allowed["namePrefix"].as_str().is_none_or(str::is_empty);
    let names = |t: &&Target| match &allowed["buckets"] {
        Value::Null => true,
        buckets => buckets
            .as_array()
            .is_some_and(|all| all.iter().any(|b| b["name"] == t.name.as_str())),
    };
    let found: Vec<_> = targets
        .iter()
        .filter(names)
        .map(|t| t.name.clone())
        .collect();
    if !whole || found.is_empty() {
        let missing: Vec<_> = targets.iter().map(|t| t.name.as_str()).collect();
        return Err(format!(
            "This key does not reach the whole bucket {}. Paste the account's Master Application Key, or a key made for that bucket without a file name prefix.",
            missing.join(" or ")
        ));
    }
    Ok(found)
}

const NO_LOCK: &str = "no object lock";

fn no_lock(bucket: &str) -> String {
    format!(
        "The bucket {bucket} does not have Object Lock, so copies there could be deleted or changed. Enter another name and Airgap makes a new bucket."
    )
}

fn bad_name() -> String {
    "A bucket name has 6 to 63 lowercase letters, digits and hyphens, starts and ends with a letter or digit, and does not start with b2-. Choose another name.".into()
}

fn valid_bucket(name: &str) -> bool {
    let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    (6..=63).contains(&name.len())
        && !name.starts_with("b2-")
        && name.bytes().all(|b| plain(b) || b == b'-')
        && name.bytes().next().is_some_and(plain)
        && name.bytes().last().is_some_and(plain)
}

fn usable_prefix(prefix: &str) -> bool {
    prefix.len() <= 180
        && offsite::valid_prefix(prefix)
        && !prefix.starts_with(offsite::DEFAULT_PREFIX)
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().into()
}

/// None when the key may not see the setting. Backblaze's own example shows it as a string.
fn lock_enabled(bucket: &Value) -> Option<bool> {
    match &bucket["fileLockConfiguration"]["value"]["isFileLockEnabled"] {
        Value::Bool(enabled) => Some(*enabled),
        Value::String(enabled) => Some(enabled == "true"),
        _ => None,
    }
}

/// An existing bucket is used only when nothing in its settings can expose or remove a copy.
fn reuse(found: &Value, name: &str, prefix: &str) -> Res<Bucket> {
    if found["bucketType"] != "allPrivate" {
        return Err(format!(
            "The bucket {name} is not private. Enter another name and Airgap makes a new bucket."
        ));
    }
    if lock_enabled(found) == Some(false) {
        return Err(no_lock(name));
    }
    let hides = found["lifecycleRules"].as_array().is_some_and(|rules| {
        rules.iter().any(|rule| {
            let folder = rule["fileNamePrefix"].as_str().unwrap_or_default();
            !rule["daysFromUploadingToHiding"].is_null()
                && (prefix.starts_with(folder) || folder.starts_with(prefix))
        })
    });
    if hides {
        return Err(format!(
            "The bucket {name} has a lifecycle rule that hides files after some days, which would hide the copies. Enter another name and Airgap makes a new bucket."
        ));
    }
    Ok(Bucket {
        id: text(&found["bucketId"]),
        name: text(&found["bucketName"]),
        created: false,
    })
}

#[cfg(test)]
mod tests;
