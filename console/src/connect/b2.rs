//! Backblaze B2. The person pastes a key once. The engine turns it into limited keys, since it
//! holds the B2 client and the checks a copy makes, and only those are kept. A pasted key travels
//! only through the pipes between the two.
use super::{
    AddB2, Context, Outcome, Remove, Res,
    registry::{self, Cloud, Entry},
    secret::Ask,
    storage::{host::Server, store},
};
use crate::{cloud::Connection, credentials, destinations, paths::ENGINE_BIN, sys};
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use serde_json::json;
use std::{
    io::{Read, Write},
    process::Stdio,
};
use zeroize::Zeroizing;

#[path = "b2_unfinished.rs"]
mod unfinished;
use unfinished::{Made, Unfinished};

const MAX_REPLY: u64 = 64 * 1024;

/// Shown before the person chooses B2.
pub(crate) const NOTICE: &str = "Copies in Backblaze B2 are locked: nobody, not even Airgap, can delete or change them for at least 30 days. Backblaze bills your account for the space they use.";

/// In the names of the login that shows the Console the bucket, `DST_1A2B3C4D_VIEW_KEY_ID`.
pub(crate) const VIEW: &str = "_VIEW";

/// One key on its way to the engine.
#[derive(Serialize)]
pub(crate) struct Login<'a> {
    pub key_id: &'a str,
    pub application_key: &'a str,
}

#[derive(Serialize)]
struct Request<'a> {
    #[serde(flatten)]
    key: Login<'a>,
    bucket: &'a str,
    /// Ends the names of the new keys at Backblaze.
    label: &'a str,
}

#[derive(Serialize)]
pub(crate) struct Removal<'a> {
    pub keys: Vec<Login<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub with: Option<Login<'a>>,
    pub label: &'a str,
    /// Also what a setup with this label made and nobody wrote down.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub everything: bool,
}

/// Whose key was pasted, and whether a setup with it makes keys.
#[derive(Deserialize)]
struct Owner {
    account: String,
    makes: bool,
}

#[derive(Deserialize)]
pub(crate) struct Removed {
    /// How many of the keys still work.
    working: usize,
}

/// A key to store. Debug is not derived: it would print it.
#[derive(Deserialize)]
pub(crate) struct Key {
    pub key_id: String,
    #[serde(deserialize_with = "secret")]
    pub application_key: Zeroizing<String>,
}

impl Key {
    pub fn login(&self) -> Login<'_> {
        Login {
            key_id: &self.key_id,
            application_key: &self.application_key,
        }
    }
}

#[derive(Deserialize)]
struct Ready {
    /// `created`, or `as-is` when the pasted key was already limited.
    outcome: String,
    bucket: String,
    bucket_created: bool,
    /// The folder for the archive profile.
    prefix: String,
    /// When a pasted key stops working by itself, in Unix seconds.
    expires: Option<i64>,
    /// Copies an earlier installation left in this folder.
    sets: usize,
    /// Adds and reads copies. It cannot delete.
    writer: Key,
    /// Shows this Console the bucket's files, lock dates and legal holds. None for a pasted key.
    reader: Option<Key>,
}

fn secret<'de, D: Deserializer<'de>>(d: D) -> Result<Zeroizing<String>, D::Error> {
    String::deserialize(d).map(Zeroizing::new)
}

/// A bucket name nobody else at Backblaze is likely to have.
pub(crate) fn suggested_bucket() -> String {
    format!("airgap-{}", crate::serve::random_hex(8))
}

fn ask(prompt: &str) -> Ask {
    Ask::new(
        prompt,
        &[("key_id", "keyID"), ("application_key", "applicationKey")],
    )
}

pub fn add(ctx: &mut Context, task: &AddB2) -> Res<Outcome> {
    let unfinished = Unfinished::system();
    {
        let _alone = unfinished.lock()?;
        unfinished.unlist_all()?;
    }
    registry::check(&task.revision, &entry(&task.name, ""))?;
    // B2 holds copies. Without a disk or share, the backups themselves go beside this server's
    // own data, and a server without room for that is told before anyone makes a key.
    let working = if store::exists()? {
        None
    } else {
        Some(store::working(0)?.path)
    };
    add_with(
        ENGINE_BIN,
        ctx,
        task,
        working.as_deref(),
        &unfinished,
        |ctx, id, ready| {
            if working.is_some() {
                ctx.say("Preparing the working copy on this server.");
                store::create_working(&Server, 0)?;
            }
            save(task, id, ready)
        },
    )
}

fn add_with(
    engine: &str,
    ctx: &mut Context,
    task: &AddB2,
    working: Option<&str>,
    unfinished: &Unfinished,
    save: impl FnOnce(&mut Context, &str, &Ready) -> Res<()>,
) -> Res<Outcome> {
    let id = registry::new_destination_id();
    let kept = working.map_or_else(String::new, |path| {
        format!(" Airgap also keeps a working copy of the backups on this server, in {path}.")
    });
    let typed = ctx.ask(ask(&format!(
        "Paste a Backblaze key that may create buckets and keys, such as the account's Master Application Key. Airgap uses it once to make its own limited keys and does not keep it. {NOTICE}{kept}"
    )))?;
    let pasted = || -> Res<Login> {
        Ok(Login {
            key_id: typed.get("key_id")?.expose(),
            application_key: typed.get("application_key")?.expose(),
        })
    };
    ctx.say("Checking the key and preparing the bucket at Backblaze.");
    let _alone = unfinished.lock()?;
    let owner: Owner = call(engine, "b2-account", &pasted()?)?;
    for (old, made) in unfinished.all()? {
        if made.account != owner.account || (made.keys && !owner.makes) {
            continue;
        }
        match give_back(engine, unfinished, pasted()?, &old, &made) {
            Ok(()) => ctx.say("Removed what an earlier try had left."),
            Err(why) => ctx.say(&format!("What an earlier try left is still there. {why}")),
        }
    }
    let made = Made {
        account: owner.account,
        bucket: task.bucket.clone(),
        keys: owner.makes,
    };
    // Written first, so that a try that is cut off at any point can be cleared by the next one.
    unfinished.note(&id, &made)?;
    let request = Request {
        key: pasted()?,
        bucket: &task.bucket,
        label: &id,
    };
    let done = call(engine, "b2-setup", &request).and_then(|ready: Ready| {
        for key in [Some(&ready.writer), ready.reader.as_ref()]
            .into_iter()
            .flatten()
        {
            ctx.remember(&key.application_key);
        }
        if ready.bucket != task.bucket {
            return Err("Backblaze prepared another bucket than you chose. Try again.".into());
        }
        ctx.say("Saving the destination.");
        save(ctx, &id, &ready).map(|()| ready)
    });
    let ready = match done {
        Ok(ready) => ready,
        Err(why) => {
            let left = give_back(engine, unfinished, pasted()?, &id, &made);
            return Err(match left {
                Ok(()) => why,
                Err(left) => format!("{why} {left}"),
            });
        }
    };
    // It is finished now. If this fails, the next setup sees that and only drops the note.
    if let Err(why) = unfinished.forget(&id) {
        ctx.say(&why);
    }
    let mut message = format!(
        "{} is ready. Copies go to the {} bucket {}.",
        task.name,
        if ready.bucket_created {
            "new"
        } else {
            "existing"
        },
        ready.bucket
    );
    if ready.reader.is_none() {
        message.push_str(
            " Airgap uses the key you pasted, because it is already limited. It cannot show legal holds.",
        );
    }
    if let Some(at) = ready.expires {
        message.push_str(&format!(
            " Backblaze ends this key on {}. Add the destination again with a new key before then.",
            crate::timefmt::iso(at)
        ));
    }
    Ok(Outcome::new(
        message,
        json!({"id":id,"name":task.name,"bucket":ready.bucket,"bucket_created":ready.bucket_created,
            "key":ready.outcome,"expires":ready.expires,"sets":ready.sets,"working":working}),
    ))
}

/// Takes back all that the setup `id` made, here and at Backblaze, and then the note of it.
fn give_back(engine: &str, unfinished: &Unfinished, with: Login, id: &str, made: &Made) -> Res<()> {
    if (unfinished.finished)(id)? {
        return unfinished.forget(id);
    }
    // First, since this refuses while a job names it.
    (unfinished.unlist)(id)?;
    if made.keys {
        let request = Removal {
            keys: vec![],
            with: Some(with),
            label: id,
            everything: true,
        };
        call::<Removed>(engine, "b2-remove-keys", &request).map_err(|why| {
            format!(
                "{why} Airgap tries again to remove what it made there when you next connect Backblaze. Or delete {} at backblaze.com yourself, and the bucket {} if it is new and empty.",
                key_names(id),
                made.bucket
            )
        })?;
    }
    unfinished.store.remove(id)?;
    unfinished.forget(id)
}

fn entry(name: &str, credential: &str) -> Entry {
    Entry::Cloud(Cloud {
        name: name.into(),
        binding: Connection::B2 {
            credential: credential.into(),
        },
    })
}

/// The names under which the engine finds the limited keys.
fn logins<'a>(id: &str, ready: &'a Ready) -> Vec<(String, &'a str)> {
    let family = credentials::family(id);
    let mut all = vec![
        (format!("{family}_KEY_ID"), ready.writer.key_id.as_str()),
        (format!("{family}_APP_KEY"), &ready.writer.application_key),
        (format!("{family}_BUCKET"), &ready.bucket),
    ];
    if let Some(reader) = &ready.reader {
        all.push((format!("{family}{VIEW}_KEY_ID"), &reader.key_id));
        all.push((format!("{family}{VIEW}_APP_KEY"), &reader.application_key));
    }
    all
}

/// Both the connection and its archive, or neither.
fn save(task: &AddB2, id: &str, ready: &Ready) -> Res<()> {
    let logins = logins(id, ready);
    let logins: Vec<_> = logins
        .iter()
        .map(|(name, value)| (name.as_str(), *value))
        .collect();
    let entry = entry(&task.name, &credentials::family(id));
    registry::add(&task.revision, id, entry, &logins)?;
    destinations::add_archive(id, &task.name, &ready.prefix).map_err(|why| {
        let undone =
            registry::read().and_then(|now| registry::remove(&now.revision, id, &task.name));
        match undone {
            Ok(_) => why,
            Err(left) => format!("{why} {left} Remove {} from the list.", task.name),
        }
    })
}

/// What Backblaze calls the two keys of a destination.
fn key_names(id: &str) -> String {
    format!("the application keys airgap-backup-{id} and airgap-view-{id}")
}

pub fn remove(ctx: &mut Context, task: &Remove, cloud: &Cloud) -> Res<Outcome> {
    if registry::read()?.revision != task.revision {
        return Err(
            "The systems or destinations changed meanwhile. Refresh the page and try again.".into(),
        );
    }
    if task.confirm != cloud.name {
        return Err(format!("Type {} to confirm.", cloud.name));
    }
    // Everything that can refuse comes before the keys go.
    crate::jobs::without_destination(&task.id, || Ok(()))?;
    destinations::can_remove_archive(&task.id)?;
    let stored = stored(&task.id)?;
    let keys = take_back(ENGINE_BIN, ctx, &task.id, &cloud.name, &stored)?;
    destinations::remove_archive(&task.id)?;
    registry::remove(&task.revision, &task.id, &task.confirm)?;
    Unfinished::system().forget(&task.id)?;
    Ok(Outcome::new(
        format!(
            "Removed {}. The copies already in Backblaze B2 stay there, and Backblaze bills them until you delete them.{keys}",
            cloud.name
        ),
        json!({"id":task.id,"name":cloud.name}),
    ))
}

/// The limited keys of a destination: the one that copies, and the one that shows the bucket if
/// Airgap made them. A login that is already gone leaves nothing to take back.
fn stored(id: &str) -> Res<Vec<Key>> {
    let family = credentials::family(id);
    let mut keys = Vec::new();
    for part in ["", VIEW] {
        let get = |suffix| sys::credential(&format!("{family}{part}_{suffix}"));
        if let (Some(key_id), Some(application_key)) = (get("KEY_ID")?, get("APP_KEY")?) {
            keys.push(Key {
                key_id,
                application_key: Zeroizing::new(application_key),
            });
        }
    }
    Ok(keys)
}

/// Deletes the keys Airgap made at Backblaze, and says what became of the keys. The limited keys
/// cannot do that themselves, so it takes the pasted key again, unless they are gone already.
fn take_back(
    engine: &str,
    ctx: &mut Context,
    id: &str,
    name: &str,
    keys: &[Key],
) -> Res<&'static str> {
    const GONE: &str = " The keys Airgap made no longer work.";
    match keys.len() {
        0 => return Ok(""),
        1 => {
            return Ok(
                " The key you pasted still works. Delete it at backblaze.com if nothing else uses it.",
            );
        }
        _ => {}
    }
    let request = |with| Removal {
        keys: keys.iter().map(Key::login).collect(),
        with,
        label: id,
        everything: false,
    };
    let found: Removed = call(engine, "b2-remove-keys", &request(None))?;
    if found.working == 0 {
        return Ok(GONE);
    }
    let by_hand = format!(
        "Or delete {} at backblaze.com yourself, then remove {name} again.",
        key_names(id)
    );
    let typed = ctx
        .ask(ask(&format!(
            "Paste the account's Master Application Key once more, so that Airgap can delete the limited keys it made for {name}. {by_hand}"
        )))
        .map_err(|why| format!("{} {by_hand}", String::from(why)))?;
    ctx.say("Deleting the limited keys at Backblaze.");
    let with = Login {
        key_id: typed.get("key_id")?.expose(),
        application_key: typed.get("application_key")?.expose(),
    };
    call::<Removed>(engine, "b2-remove-keys", &request(Some(with)))
        .map_err(|why| format!("{why} {by_hand}"))?;
    Ok(GONE)
}

/// Sends one request to the engine. An error is a sentence that says what to do next and holds
/// no key.
pub(crate) fn call<T: DeserializeOwned>(
    engine: &str,
    command: &str,
    request: &impl Serialize,
) -> Res<T> {
    const BROKEN: &str = "Airgap could not finish at Backblaze. Try again. If it fails again, look at the log of the airgap-act service.";
    // Reserved up front so growing the buffer leaves no copy of the key behind.
    let mut bytes = Zeroizing::new(Vec::with_capacity(16 * 1024));
    serde_json::to_writer(&mut *bytes, request).map_err(|_| BROKEN)?;
    // The engine's reasons go to this process's log and never hold a key.
    let mut child = sys::cmd("/usr/bin/timeout")?
        .args(["--kill-after=10s", "15m", engine, command])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| BROKEN)?;
    let sent = child
        .stdin
        .take()
        .is_some_and(|mut pipe| pipe.write_all(&bytes).is_ok());
    let mut reply = Zeroizing::new(Vec::with_capacity(MAX_REPLY as usize + 1));
    let read = child
        .stdout
        .take()
        .is_some_and(|pipe| pipe.take(MAX_REPLY + 1).read_to_end(&mut reply).is_ok());
    let finished = child.wait().is_ok_and(|status| status.success());
    if !sent || !read || reply.len() as u64 > MAX_REPLY {
        return Err(BROKEN.into());
    }
    if finished {
        return serde_json::from_slice(&reply).map_err(|_| BROKEN.into());
    }
    #[derive(Deserialize)]
    struct Refusal {
        error: String,
    }
    Err(serde_json::from_slice::<Refusal>(&reply).map_or_else(|_| BROKEN.into(), |r| r.error))
}

#[cfg(test)]
#[path = "b2_tests.rs"]
mod tests;
