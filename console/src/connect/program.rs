//! Airgap's own backup program on a computer that is often off or away.
//!
//! A server that is always on is read over SSH and needs none of this. Only a computer the
//! person marked as often off gets the program, over the login that connected it. It sends its
//! backups to Backblaze B2 by itself, into a folder of its own and with a key that can only add
//! to that folder. The key that opens the backups is also kept on this backup server, because
//! the computer it protects may be the one that is lost.
use super::{
    Context, Outcome, ProgramRemove, ProgramTask, Res, SystemMark,
    registry::{self, Enrolled, Entry, System},
    secret::Secret,
    server, source,
    ssh::{self, Session},
    worker::{self, Setup},
};
use crate::{cloud::Connection, paths::ENGINE_BIN, progress, sys};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs,
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
};
use zeroize::Zeroizing;

/// What opens the backups of each computer, one file per computer. Removing the program or the
/// computer keeps it: without it the backups in B2 are lost.
pub(super) const KEYS: &str = "/etc/airgap/computers";
const DISKS: &str = include_str!("program.sh");
const B2_FIELDS: [(&str, &str); 2] = [("key_id", "keyID"), ("application_key", "applicationKey")];
const MAX_REPLY: u64 = 64 * 1024;

/// A ZFS file system the program backs up, in the form of the program's own settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Root {
    name: String,
    dataset: String,
    path: String,
}

/// `/etc/airgap-engine/workstation.json` on the computer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Config {
    repository: String,
    bucket: String,
    prefix: String,
    roots: Vec<Root>,
    retention_days: u64,
}

/// One file in `KEYS`. Debug is not derived: it would print the key.
#[derive(Serialize, Deserialize)]
struct Kept {
    name: String,
    /// 64 hex digits.
    store_key: String,
    /// The keyID, not the secret, of the computer's own key at Backblaze.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    writer: Option<String>,
    config: Config,
}

#[derive(Serialize)]
struct Pasted<'a> {
    key_id: &'a str,
    application_key: &'a str,
}

/// A key the engine made at Backblaze.
#[derive(Deserialize)]
struct Made {
    key_id: String,
    application_key: Secret,
}

impl Made {
    fn login(&self) -> Pasted<'_> {
        Pasted {
            key_id: &self.key_id,
            application_key: self.application_key.expose(),
        }
    }
}

#[derive(Deserialize)]
struct Folder {
    /// `created`, or `as-is` when the pasted key could not make another.
    outcome: String,
    bucket: String,
    prefix: String,
    writer: Made,
    reader: Option<Made>,
}

fn linux<'a>(all: &'a Enrolled, id: &str) -> Res<&'a System> {
    let system = all.sources.get(id).ok_or("It is no longer in the list.")?;
    if system.profile["platform"] == "server" {
        Ok(system)
    } else {
        Err("Only a Linux computer can have Airgap's backup program.".into())
    }
}

fn often_off(system: &System) -> bool {
    system.profile["often_off"] == true
}

/// The B2 destination of the program on this computer, if it has the program.
pub(super) fn installed(system: &System) -> Option<&str> {
    system.profile["program"]["destination"].as_str()
}

fn set(system: &mut System, name: &str, value: Option<Value>) {
    if let Some(profile) = system.profile.as_object_mut() {
        match value {
            Some(value) => profile.insert(name.into(), value),
            None => profile.remove(name),
        };
    }
}

fn change(revision: &str, id: &str, name: &str, value: Option<Value>) -> Res<()> {
    registry::change(revision, |all| {
        let system = all.sources.get_mut(id);
        set(system.ok_or("It is no longer in the list.")?, name, value);
        Ok(())
    })
}

/// Notes whether this computer is often off.
pub fn mark(ctx: &mut Context, task: &SystemMark) -> Res<Outcome> {
    let all = registry::read()?;
    server::current(&all.revision, &task.revision)?;
    let system = linux(&all, &task.id)?;
    can_mark(system, task.often_off)?;
    let name = system.name.clone();
    change(
        &task.revision,
        &task.id,
        "often_off",
        task.often_off.then(|| true.into()),
    )?;
    let message = if task.often_off {
        format!(
            "{name} is marked as often off. Airgap can now put its backup program on it. If the plan still shows another way, open Change how."
        )
    } else {
        format!("{name} is marked as always on.")
    };
    ctx.say(&message);
    Ok(Outcome::new(
        message,
        json!({"id":task.id,"often_off":task.often_off}),
    ))
}

fn can_mark(system: &System, off: bool) -> Res<()> {
    if off || installed(system).is_none() {
        Ok(())
    } else {
        Err(format!(
            "{} has Airgap's backup program, which is for computers that are often off. Remove the program first.",
            system.name
        ))
    }
}

/// Refuses every computer that does not need the program or cannot use it yet.
fn may_install<'a>(all: &'a Enrolled, task: &ProgramTask) -> Res<(&'a System, String)> {
    let system = linux(all, &task.id)?;
    if !often_off(system) {
        return Err(format!(
            "{} is always on, so it needs no program: Airgap reads it over its login. Mark it as often off if that is wrong.",
            system.name
        ));
    }
    if installed(system).is_some() {
        return Err(format!("{} already has the program.", system.name));
    }
    match registry::find(all, &task.destination) {
        Some(Entry::Cloud(cloud)) => match cloud.binding {
            Connection::B2 { credential } => Ok((system, credential)),
            Connection::Azure { .. } => Err(ONLY_B2.into()),
        },
        _ => Err(ONLY_B2.into()),
    }
}

const ONLY_B2: &str = "The program sends its backups straight to Backblaze B2. Choose a Backblaze B2 destination, or add one first.";

/// Copies the program to a computer, starts it and waits for its first report.
pub fn install(ctx: &mut Context, task: &ProgramTask) -> Res<Outcome> {
    let all = registry::read()?;
    server::current(&all.revision, &task.revision)?;
    let (system, credential) = may_install(&all, task)?;
    let _hold = super::retire::hold(&task.destination)?;
    let bucket = sys::credential(&format!("{credential}_BUCKET"))?.ok_or(
        "The bucket of this destination is not known. Remove the destination and add it again.",
    )?;
    let address = system.profile["address"].as_str().unwrap_or_default();
    let host = ssh::accepted(address, &system.fingerprint)?;
    let (session, typed) = server::sign_in(
        ctx,
        address,
        None,
        &host,
        "to install its backup program. Also paste a Backblaze key that may create keys, such as the account's Master Application Key: Airgap uses it once, to make a key that can only add to this computer's own folder",
        &B2_FIELDS,
    )?;
    let pasted = || -> Res<Pasted> {
        Ok(Pasted {
            key_id: typed.get("key_id")?.expose(),
            application_key: typed.get("application_key")?.expose(),
        })
    };
    ctx.say("Look for the file systems the program can back up");
    let roots = disks(&session.as_root(DISKS, "2m")?)?;
    let outside: Vec<_> = server::facts_of(&source::folder(&task.id), &task.id)?
        .filesystems
        .into_iter()
        .filter(|f| f.kind != "zfs")
        .map(|f| f.mount)
        .collect();
    let file = PathBuf::from(KEYS).join(format!("{}.json", task.id));
    let mut kept = keep(&file, &system.name, &task.id, &bucket, roots)?;
    ctx.remember(&kept.store_key);
    ctx.say("Make a Backblaze key that can only add to this computer's folder");
    let folder = folder(ENGINE_BIN, ctx, &pasted()?, &kept.config, &task.id)?;
    let done = finish(ctx, &session, task, &mut kept, &file, &folder);
    let report = match done {
        Ok(report) => report,
        // The computer is as it was, so its new key must not live on either.
        Err(why) => {
            return Err(give_back(
                ENGINE_BIN,
                pasted()?,
                &folder.writer,
                &task.id,
                why,
            ));
        }
    };
    let saved = progress::accept(&task.id, report.as_bytes());
    if let Err(e) = saved {
        ctx.say(&format!("The first report could not be shown: {e}"));
    }
    let mut message = format!(
        "{} now makes its own backups every day, and catches up after it was off. The key that opens them is also kept on this backup server, in {}.",
        system.name,
        file.display()
    );
    if !outside.is_empty() {
        message.push_str(&format!(
            " Not included, because the program reads only ZFS: {}.",
            outside.join(", ")
        ));
    }
    Ok(Outcome::new(
        message,
        json!({"id":task.id,"program":true,"not_included":outside}),
    ))
}

fn finish(
    ctx: &mut Context,
    session: &Session,
    task: &ProgramTask,
    kept: &mut Kept,
    file: &Path,
    folder: &Folder,
) -> Res<String> {
    kept.config.prefix.clone_from(&folder.prefix);
    kept.writer = Some(folder.writer.key_id.clone());
    save(file, kept)?;
    let config = serde_json::to_vec_pretty(&kept.config).map_err(|e| e.to_string())?;
    let b2 = Zeroizing::new(
        serde_json::to_vec(
            &json!({"key_id":folder.writer.key_id,"secret":folder.writer.application_key.expose()}),
        )
        .map_err(|e| e.to_string())?,
    );
    let store_key = Zeroizing::new(kept.store_key.clone().into_bytes());
    let setup = Setup {
        config: &config,
        b2: &b2,
        store_key: &store_key,
    };
    let report = worker::push(session, &setup, &mut |line| ctx.say(line))?;
    let destination = json!({"destination":task.destination});
    change(&task.revision, &task.id, "program", Some(destination)).map_err(|why| {
        match worker::remove(session, &mut |line| ctx.say(line)) {
            Ok(_) => why,
            Err(e) => format!("{why} Airgap could not take the program off again: {e}"),
        }
    })?;
    Ok(report)
}

/// A destination that a computer sends its backups to must stay.
pub(super) fn destination_unused(all: &Enrolled, destination: &str) -> Res<()> {
    match all
        .sources
        .values()
        .find(|s| installed(s) == Some(destination))
    {
        Some(system) => Err(format!(
            "{} sends its backups there. Remove its backup program first.",
            system.name
        )),
        None => Ok(()),
    }
}

/// The computers with a program of their own, by id and name, for the page's list of backups.
pub(crate) fn computers() -> Res<Vec<(String, String)>> {
    let systems = registry::read()?.sources.into_iter();
    Ok(systems
        .filter(|(_, system)| installed(system).is_some())
        .map(|(id, system)| (id, system.name))
        .collect())
}

/// Puts this backup server's version of the program on a computer that has an earlier one.
pub fn update(ctx: &mut Context, task: &super::ProgramUpdate) -> Res<Outcome> {
    let all = registry::read()?;
    server::current(&all.revision, &task.revision)?;
    let system = linux(&all, &task.id)?;
    installed(system).ok_or_else(|| no_program(system))?;
    let session = session(ctx, system, "to update its backup program")?;
    let report = worker::update(&session, &mut |line| ctx.say(line))?;
    if let Err(e) = progress::accept(&task.id, report.as_bytes()) {
        ctx.say(&format!("Its report could not be shown: {e}"));
    }
    Ok(Outcome::new(
        format!(
            "The backup program on {} is up to date and running.",
            system.name
        ),
        json!({"id":task.id,"program":true}),
    ))
}

/// Takes the program off a computer. Its backups stay, and so does the key that opens them.
pub fn remove(ctx: &mut Context, task: &ProgramRemove) -> Res<Outcome> {
    let all = registry::read()?;
    server::current(&all.revision, &task.revision)?;
    let system = linux(&all, &task.id)?;
    installed(system).ok_or_else(|| no_program(system))?;
    if task.confirm != system.name {
        return Err(format!("Type {} to confirm.", system.name));
    }
    let session = session(ctx, system, "to take its backup program off")?;
    let left = take_off(ctx, &session, &task.id)?;
    change(&task.revision, &task.id, "program", None)?;
    Ok(Outcome::new(
        format!(
            "The backup program is off {}. Its backups in Backblaze B2 are kept.{left}",
            system.name
        ),
        json!({"id":task.id,"program":false}),
    ))
}

/// The part of a removal that concerns the program. Returns what the person has to know.
pub(super) fn take_off(ctx: &mut Context, session: &Session, id: &str) -> Res<String> {
    let snapshots = worker::remove(session, &mut |line| ctx.say(line))?;
    progress::forget(id);
    let mut left = keys_left(Path::new(KEYS), id);
    if snapshots > 0 {
        left.push_str(&format!(
            " ZFS snapshots with names that start with airgap- are still on the computer: {snapshots}."
        ));
    }
    Ok(left)
}

/// Which keys outlive the program. Airgap gave the secret of the Backblaze key to the computer
/// alone, and holds no key that may delete others, so a person has to delete this one.
pub(super) fn keys_left(folder: &Path, id: &str) -> String {
    let file = folder.join(format!("{id}.json"));
    let kept = fs::read(&file).map(Zeroizing::new).ok();
    let writer = kept
        .and_then(|bytes| serde_json::from_slice::<Kept>(&bytes).ok())
        .and_then(|kept| kept.writer)
        .map_or(String::new(), |id| format!(" (keyID {id})"));
    format!(
        " The key that opens them stays in {} on this backup server. One step is left for you: sign in at Backblaze, open Application Keys and delete airgap-backup-{id}{writer}. Until then, anyone who has a copy of that key can add files to this computer's folder there.",
        file.display()
    )
}

fn no_program(system: &System) -> String {
    format!("{} does not have Airgap's backup program.", system.name)
}

fn session(ctx: &mut Context, system: &System, purpose: &str) -> Res<Session> {
    let address = system.profile["address"].as_str().unwrap_or_default();
    let host = ssh::accepted(address, &system.fingerprint)?;
    server::sign_in(ctx, address, None, &host, purpose, &[]).map(|(session, _)| session)
}

/// Reads what `program.sh` found.
fn disks(lines: &[String]) -> Res<Vec<Root>> {
    let mut roots = Vec::new();
    let mut seen = BTreeSet::new();
    for line in lines {
        let fields: Vec<_> = line.split('\t').collect();
        let plain = |s: &str| !s.is_empty() && s.len() <= 1024 && !s.chars().any(char::is_control);
        match fields[..] {
            ["@zfs", dataset, path]
                if plain(dataset) && plain(path) && path.starts_with('/') && seen.insert(path) =>
            {
                roots.push(Root {
                    // No ZFS name holds a +, so two file systems never get the same name.
                    name: dataset.replace('/', "+"),
                    dataset: dataset.into(),
                    path: path.into(),
                });
            }
            _ => {}
        }
    }
    if roots.is_empty() {
        return Err(ssh::step_failed("no-zfs"));
    }
    Ok(roots)
}

/// The key and settings of a computer. A computer that had the program before keeps its key and
/// its folder, so its earlier backups stay readable.
fn keep(file: &Path, name: &str, id: &str, bucket: &str, roots: Vec<Root>) -> Res<Kept> {
    let earlier = match fs::read(file) {
        Ok(bytes) => {
            let bytes = Zeroizing::new(bytes);
            let kept: Kept = serde_json::from_slice(&bytes).map_err(|_| {
                format!(
                    "{} is damaged. It opens this computer's earlier backups, so restore it from a backup of this server.",
                    file.display()
                )
            })?;
            Some(kept)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(format!("Cannot read {}: {e}", file.display())),
    };
    let store_key = match earlier {
        Some(kept) if key_ok(&kept.store_key) => kept.store_key,
        Some(_) => return Err(format!("{} holds no usable key.", file.display())),
        None => crate::serve::random_hex(32),
    };
    let kept = Kept {
        name: name.into(),
        store_key,
        writer: None,
        config: Config {
            repository: id.into(),
            bucket: bucket.into(),
            prefix: format!("airgap-computers/{id}/"),
            roots,
            retention_days: 14,
        },
    };
    // Before the first backup can exist, so none is ever without its key.
    save(file, &kept)?;
    Ok(kept)
}

fn key_ok(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn save(file: &Path, kept: &Kept) -> Res<()> {
    let failed = |e: std::io::Error| format!("Cannot save {}: {e}", file.display());
    let folder = file.parent().ok_or("Invalid folder")?;
    if !folder.exists() {
        ssh::private_dir(folder)?;
    }
    let bytes = Zeroizing::new(serde_json::to_vec_pretty(kept).map_err(|e| e.to_string())?);
    let mut new = tempfile::Builder::new()
        .prefix("new-")
        .tempfile_in(folder)
        .map_err(failed)?;
    new.write_all(&bytes)
        .and_then(|()| new.as_file().sync_all())
        .map_err(failed)?;
    new.persist(file).map_err(|e| failed(e.error))?;
    fs::File::open(folder)
        .and_then(|d| d.sync_all())
        .map_err(failed)
}

/// Has the engine make the key for one computer's folder.
fn folder(
    engine: &str,
    ctx: &mut Context,
    pasted: &Pasted,
    config: &Config,
    id: &str,
) -> Res<Folder> {
    #[derive(Serialize)]
    struct Request<'a> {
        #[serde(flatten)]
        key: &'a Pasted<'a>,
        bucket: &'a str,
        prefix: &'a str,
        label: &'a str,
    }
    let folder: Folder = call(
        engine,
        "b2-setup",
        &Request {
            key: pasted,
            bucket: &config.bucket,
            prefix: &config.prefix,
            label: id,
        },
    )?;
    ctx.remember(folder.writer.application_key.expose());
    if folder.outcome != "created" {
        return Err("That Backblaze key cannot make another key. The computer needs one of its own, so paste a key that may create keys, such as the account's Master Application Key.".into());
    }
    if folder.bucket != config.bucket || folder.prefix != config.prefix {
        let why =
            "Backblaze made a key for another folder than Airgap asked for. Try again.".into();
        return Err(give_back(engine, copy(pasted), &folder.writer, id, why));
    }
    // Only the Console has use for the key that shows the whole bucket, and it has its own.
    if let Some(reader) = &folder.reader {
        ctx.remember(reader.application_key.expose());
        if let Err(why) = delete(engine, copy(pasted), reader, id) {
            ctx.say(&format!(
                "The key airgap-view-{id} at Backblaze was not deleted: {why}"
            ));
        }
    }
    Ok(folder)
}

fn copy<'a>(key: &Pasted<'a>) -> Pasted<'a> {
    Pasted { ..*key }
}

fn delete(engine: &str, with: Pasted, key: &Made, id: &str) -> Res<()> {
    #[derive(Serialize)]
    struct Request<'a> {
        keys: [Pasted<'a>; 1],
        with: Pasted<'a>,
        label: &'a str,
    }
    let request = Request {
        keys: [key.login()],
        with,
        label: id,
    };
    call::<Value>(engine, "b2-remove-keys", &request).map(|_| ())
}

fn give_back(engine: &str, with: Pasted, key: &Made, id: &str, why: String) -> String {
    match delete(engine, with, key, id) {
        Ok(()) => why,
        Err(e) => format!("{why} The key airgap-backup-{id} is still at Backblaze: {e}"),
    }
}

/// One request to the engine. The keys travel only through the pipes between the two.
fn call<T: DeserializeOwned>(engine: &str, command: &str, request: &impl Serialize) -> Res<T> {
    const FAILED: &str = "The backup engine on this server could not talk to Backblaze. Try again.";
    let body = Zeroizing::new(serde_json::to_vec(request).map_err(|e| e.to_string())?);
    let mut child = sys::cmd(engine)?
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| FAILED)?;
    let mut stdin = child.stdin.take().expect("piped");
    let _ = stdin.write_all(&body);
    drop(stdin);
    let mut reply = Zeroizing::new(Vec::new());
    let read = child
        .stdout
        .take()
        .expect("piped")
        .take(MAX_REPLY)
        .read_to_end(&mut reply);
    let status = child.wait().map_err(|_| FAILED)?;
    read.map_err(|_| FAILED)?;
    if status.success() {
        return serde_json::from_slice(&reply).map_err(|_| FAILED.into());
    }
    let why = serde_json::from_slice::<Value>(&reply).ok();
    Err(why
        .and_then(|v| v["error"].as_str().map(str::to_owned))
        .unwrap_or_else(|| FAILED.into()))
}

#[cfg(test)]
#[path = "program_tests.rs"]
mod tests;
