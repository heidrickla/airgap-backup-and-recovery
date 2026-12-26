//! Connecting systems and destinations from the page, as root in `airgap-act@`.
//!
//! An operation gets a `Context`: `say` logs progress, `ask` takes a typed login, `stream` runs a
//! tool with its output in the log, and the returned `Outcome` is the message and the structured
//! result for the page. Everything an operation says, returns or fails with passes through the
//! context, which takes every login it handled out of all that a person reads.
//!
//! Nothing here is available where the site requires a second administrator for storage changes
//! (`approvals::refuse_connect`): an approved request runs later under another id, when nobody
//! is there to type a password.
pub(crate) mod askpass;
pub(crate) mod b2;
mod disk;
#[cfg(test)]
pub(crate) mod fake;
mod govc;
pub(crate) mod https;
mod hypervisor;
mod look;
mod made;
mod nodes;
pub(crate) mod program;
pub(crate) mod pve;
pub(crate) mod registry;
pub(crate) mod retire;
pub(crate) mod secret;
mod server;
mod share;
pub(crate) mod source;
mod ssh;
pub(crate) mod storage;
mod vsphere;
mod worker;

use crate::{
    act::{ActResult, Log},
    alertmail::scrub,
    credentials, sys,
};
use secret::{Ask, Place, Secrets, Unanswered};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::process::Command;
use zeroize::Zeroizing;

pub(crate) use vsphere::PRIVILEGES as VSPHERE_PRIVILEGES;

type Res<T> = Result<T, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SystemKind {
    Linux,
    Vcenter,
    Esxi,
    Proxmox,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Protocol {
    Smb,
    Nfs,
}

/// One request from the page, without the login: an operation that needs one asks for it while
/// it runs. `revision` is the registry's, as the page last read it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Task {
    /// Finds out what answers at an address, without signing in.
    Look(Look),
    AddSystem(AddSystem),
    RemoveSystem(Remove),
    /// The disks of this server.
    ListDisks {},
    UseDisk(UseDisk),
    ListShares(ListShares),
    UseShare(UseShare),
    AddB2(AddB2),
    RemoveDestination(Remove),
    /// Goes on with the copy on a disk or share after the first place is lost.
    UseCopy(Remove),
    /// Says whether a computer is often off, which decides if it needs a program of its own.
    MarkSystem(SystemMark),
    InstallProgram(ProgramTask),
    UpdateProgram(ProgramUpdate),
    RemoveProgram(ProgramRemove),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemMark {
    pub id: String,
    pub often_off: bool,
    pub revision: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgramTask {
    pub id: String,
    /// The Backblaze B2 destination that gets this computer's backups.
    pub destination: String,
    pub revision: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgramUpdate {
    pub id: String,
    pub revision: String,
}

/// The same fields as `Remove`, which the operation checks the same way.
pub type ProgramRemove = Remove;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Look {
    pub address: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddSystem {
    pub address: String,
    pub kind: SystemKind,
    pub username: String,
    /// The host key or certificate that `look` showed and the person accepted.
    pub fingerprint: String,
    pub name: String,
    pub revision: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Remove {
    pub id: String,
    pub revision: String,
    /// The name of what is removed, typed by the person.
    pub confirm: String,
    /// The job that Back up made for this system alone, which the person agreed to delete too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UseDisk {
    /// The kernel's name, `sdb` or `nvme0n1p1`.
    pub disk: String,
    /// What `list-disks` gave for it, so that a disk that took over the name is noticed.
    pub identity: String,
    pub format: bool,
    pub confirm: String,
    pub name: String,
    pub revision: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListShares {
    pub address: String,
    pub protocol: Protocol,
    /// Empty for NFS, which has no login.
    pub username: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UseShare {
    pub address: String,
    pub protocol: Protocol,
    /// A share name for SMB, an exported folder for NFS.
    pub share: String,
    /// Empty for NFS, which has no login.
    pub username: String,
    pub name: String,
    pub revision: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddB2 {
    pub name: String,
    pub bucket: String,
    pub revision: String,
}

fn printable(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && s.trim() == s && !s.chars().any(char::is_control)
}

/// A name a person gives a system or destination.
fn name_ok(name: &str) -> bool {
    printable(name, 64)
}

/// These values reach tools as arguments, so none may start like an option.
fn username_ok(name: &str) -> bool {
    printable(name, 128) && !name.starts_with('-')
}

/// `SHA256:` and 43 base64 characters for an SSH host key, 64 hex digits for a certificate.
fn fingerprint_ok(fingerprint: &str) -> bool {
    match fingerprint.strip_prefix("SHA256:") {
        Some(key) => {
            key.len() == 43
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
        }
        None => {
            fingerprint.len() == 64
                && fingerprint
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }
    }
}

fn share_ok(protocol: Protocol, share: &str) -> bool {
    match protocol {
        Protocol::Smb => {
            printable(share, 80)
                && !share.starts_with('-')
                && !share.contains(|c| "\\/:*?\"<>|,".contains(c))
        }
        Protocol::Nfs => {
            printable(share, 768)
                && share.starts_with('/')
                && !share.split('/').any(|part| part == ".." || part == ".")
        }
    }
}

impl Task {
    pub fn summary(&self) -> String {
        match self {
            Self::Look(t) => format!("look for a system at {}", t.address),
            Self::AddSystem(t) => format!("add system {}", t.name),
            Self::RemoveSystem(t) if t.job.is_some() => {
                format!("remove system {} and its backup job", t.confirm)
            }
            Self::RemoveSystem(t) => format!("remove system {}", t.confirm),
            Self::ListDisks {} => "list the disks of this server".into(),
            Self::UseDisk(t) => format!("use disk {} for backups as {}", t.disk, t.name),
            Self::ListShares(t) => format!("list the shares of {}", t.address),
            Self::UseShare(t) => format!("use share {} of {} for backups", t.share, t.address),
            Self::AddB2(t) => format!("add Backblaze B2 bucket {} as {}", t.bucket, t.name),
            Self::RemoveDestination(t) => format!("remove destination {}", t.confirm),
            Self::UseCopy(t) => format!("work from the copy on {}", t.confirm),
            Self::MarkSystem(t) if t.often_off => format!("mark {} as often off", t.id),
            Self::MarkSystem(t) => format!("mark {} as always on", t.id),
            Self::InstallProgram(t) => format!("install the backup program on {}", t.id),
            Self::UpdateProgram(t) => format!("update the backup program on {}", t.id),
            Self::RemoveProgram(t) => format!("remove the backup program from {}", t.confirm),
        }
    }

    /// The form of every value, checked by the web process and again by root. What depends on
    /// the other machine or the registry is checked by the operation itself.
    pub fn validate(&self) -> Res<()> {
        let address = |a: &str| {
            if crate::sources::address_ok(a) {
                Ok(())
            } else {
                Err("Enter a name or IP address, without https:// or a folder.".to_string())
            }
        };
        let name = |n: &str| {
            if name_ok(n) {
                Ok(())
            } else {
                Err("Choose a name of 1 to 64 characters.".to_string())
            }
        };
        let revision = |r: &str| {
            if registry::revision_ok(r) {
                Ok(())
            } else {
                Err("Refresh the page and try again.".to_string())
            }
        };
        let system = |id: &str| {
            if credentials::id_ok(id) && id.starts_with("sys-") {
                Ok(())
            } else {
                Err("Choose a system from the list.".to_string())
            }
        };
        let username = |protocol: Protocol, user: &str| match protocol {
            Protocol::Smb if !username_ok(user) => Err("Enter the user name.".to_string()),
            Protocol::Nfs if !user.is_empty() => Err("NFS takes no user name.".to_string()),
            _ => Ok(()),
        };
        match self {
            Self::Look(t) => address(&t.address),
            Self::ListDisks {} => Ok(()),
            Self::AddSystem(t) => {
                address(&t.address)?;
                name(&t.name)?;
                revision(&t.revision)?;
                if !username_ok(&t.username) {
                    return Err("Enter the user name.".into());
                }
                let ssh = t.fingerprint.starts_with("SHA256:");
                if !fingerprint_ok(&t.fingerprint) || ssh != (t.kind == SystemKind::Linux) {
                    return Err("Check the system's fingerprint and accept it first.".into());
                }
                Ok(())
            }
            Self::RemoveSystem(t) => {
                revision(&t.revision)?;
                system(&t.id)?;
                if t.job
                    .as_ref()
                    .is_some_and(|id| !crate::timers::is_job_id(id))
                {
                    return Err("Refresh the page and try again.".into());
                }
                name(&t.confirm)
            }
            Self::RemoveProgram(t) => {
                revision(&t.revision)?;
                system(&t.id)?;
                name(&t.confirm)
            }
            Self::MarkSystem(t) => {
                revision(&t.revision)?;
                system(&t.id)
            }
            Self::UpdateProgram(t) => {
                revision(&t.revision)?;
                system(&t.id)
            }
            Self::InstallProgram(t) => {
                revision(&t.revision)?;
                system(&t.id)?;
                if !credentials::id_ok(&t.destination) || !t.destination.starts_with("dst-") {
                    return Err("Choose a destination from the list.".into());
                }
                Ok(())
            }
            Self::RemoveDestination(t) | Self::UseCopy(t) => {
                revision(&t.revision)?;
                if !credentials::id_ok(&t.id) || !t.id.starts_with("dst-") || t.job.is_some() {
                    return Err("Choose a destination from the list.".into());
                }
                name(&t.confirm)
            }
            Self::UseDisk(t) => {
                name(&t.name)?;
                revision(&t.revision)?;
                let disk = (1..=32).contains(&t.disk.len())
                    && t.disk
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                    && !t.disk.starts_with('-');
                if !disk || !printable(&t.identity, 256) {
                    return Err("Choose a disk from the list.".into());
                }
                if t.format && !printable(&t.confirm, 256) {
                    return Err("Confirm that the disk may be formatted.".into());
                }
                if !t.format && !t.confirm.is_empty() {
                    return Err("Only formatting a disk needs a confirmation.".into());
                }
                Ok(())
            }
            Self::ListShares(t) => {
                address(&t.address)?;
                username(t.protocol, &t.username)
            }
            Self::UseShare(t) => {
                address(&t.address)?;
                name(&t.name)?;
                revision(&t.revision)?;
                username(t.protocol, &t.username)?;
                if !share_ok(t.protocol, &t.share) {
                    return Err("Choose a share from the list.".into());
                }
                Ok(())
            }
            Self::AddB2(t) => {
                name(&t.name)?;
                revision(&t.revision)?;
                let bucket = (6..=63).contains(&t.bucket.len())
                    && t.bucket
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    && !t.bucket.starts_with("b2-");
                if !bucket {
                    return Err("A bucket name has 6 to 63 letters, digits and hyphens and does not start with b2-.".into());
                }
                Ok(())
            }
        }
    }

    fn execute(&self, ctx: &mut Context) -> Res<Outcome> {
        match self {
            // `retire` does this for a destination.
            Self::RemoveSystem(t) => {
                let t = t.clone();
                ctx.unused = Some(Box::new(move || unused(&t)));
            }
            // Its system stays, and so may the jobs that name it.
            Self::RemoveProgram(t) => {
                let revision = t.revision.clone();
                ctx.unused = Some(Box::new(move || {
                    server::current(&registry::read()?.revision, &revision)
                }));
            }
            _ => {}
        }
        match self {
            Self::Look(t) => look::look(ctx, t),
            Self::AddSystem(t) if t.kind == SystemKind::Linux => server::add(ctx, t),
            Self::AddSystem(t) => hypervisor::add(ctx, t),
            Self::RemoveSystem(t) => {
                let all = registry::read()?;
                let system = all
                    .sources
                    .get(&t.id)
                    .ok_or("It is no longer in the list.")?;
                if system.profile["platform"] == "server" {
                    server::remove(ctx, t, system)
                } else {
                    hypervisor::remove(ctx, t, system)
                }
            }
            Self::MarkSystem(t) => program::mark(ctx, t),
            Self::InstallProgram(t) => program::install(ctx, t),
            Self::UpdateProgram(t) => program::update(ctx, t),
            Self::RemoveProgram(t) => program::remove(ctx, t),
            Self::ListDisks {} => disk::list(ctx),
            Self::UseDisk(t) => disk::connect(ctx, t),
            Self::ListShares(t) => share::list(ctx, t),
            Self::UseShare(t) => share::connect(ctx, t),
            Self::AddB2(t) => b2::add(ctx, t),
            Self::UseCopy(t) => match registry::find(&registry::read()?, &t.id) {
                Some(registry::Entry::Mount(mount)) => storage::spare::use_copy(ctx, t, &mount),
                _ => Err("Choose a disk or share from the list.".into()),
            },
            Self::RemoveDestination(t) => retire::retire(ctx, t, |ctx, t| {
                let entry = registry::find(&registry::read()?, &t.id);
                match entry.ok_or("It is no longer in the list.")? {
                    registry::Entry::Cloud(cloud) => b2::remove(ctx, t, &cloud),
                    registry::Entry::Mount(mount) => match mount.from {
                        registry::MountSource::Disk { .. } => disk::remove(ctx, t, &mount),
                        _ => share::remove(ctx, t, &mount),
                    },
                    registry::Entry::System(_) => Err("Choose a destination from the list.".into()),
                }
            }),
        }
    }
}

/// What an operation gives back: a sentence for the action log and the data for the page.
pub struct Outcome {
    message: String,
    result: Value,
}

impl Outcome {
    pub fn new(message: impl Into<String>, result: Value) -> Self {
        Self {
            message: message.into(),
            result,
        }
    }
}

/// The answer of an operation whose builder has not finished it.
fn not_available_yet(what: &str) -> Res<Outcome> {
    Err(format!("{what} is not available yet."))
}

/// What an operation works with. The only way it logs, asks and answers.
pub struct Context<'a> {
    id: &'a str,
    log: &'a mut Log,
    result: &'a mut ActResult,
    place: Place,
    save: &'a dyn Fn(&ActResult),
    /// The logins typed for this action, in every form a tool may print them.
    typed: Zeroizing<Vec<String>>,
    /// For a removal: whether nothing started to use what goes.
    unused: Option<Box<dyn Fn() -> Res<()>>>,
}

impl Context<'_> {
    /// The action's id, unique, for the names of temporary files and locks.
    pub fn id(&self) -> &str {
        self.id
    }

    /// Adds a line to the action's log, which the page shows as it grows.
    pub fn say(&mut self, line: &str) {
        let line = self.scrub(line);
        self.log.line(&line);
    }

    /// Shows the question on the page and waits up to 3 minutes for the answer. An operation that
    /// can do without one goes on only after `Unanswered::Late`.
    pub fn ask(&mut self, ask: Ask) -> Result<Secrets, Unanswered> {
        let (result, save) = (&mut *self.result, self.save);
        let answer = secret::receive(&self.place, self.id, ask, |ask| {
            result.awaiting_secret = Some(ask.clone());
            save(result);
        });
        self.result.awaiting_secret = None;
        (self.save)(self.result);
        let answer = answer?;
        for value in answer.hidden() {
            self.remember(value);
        }
        self.still_unused()?;
        Ok(answer)
    }

    /// Call right before a removal takes anything off. `ask` does it after each answer too: a
    /// question can wait for minutes, and someone may save a job with the system meanwhile.
    pub fn still_unused(&self) -> Res<()> {
        self.unused.as_ref().map_or(Ok(()), |unused| unused())
    }

    /// Keeps a login that did not come from `ask` out of the log and the result as well: one an
    /// operation made on the other machine.
    pub fn remember(&mut self, value: &str) {
        let json = Zeroizing::new(serde_json::to_string(value).unwrap_or_default());
        let escaped = json.trim_start_matches('"').trim_end_matches('"');
        let mut encoded = Zeroizing::new(String::with_capacity(value.len() * 3));
        for b in value.bytes() {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                encoded.push(b as char);
            } else {
                use std::fmt::Write as _;
                let _ = write!(encoded, "%{b:02X}");
            }
        }
        for form in [value, escaped, encoded.as_str()] {
            if !form.is_empty() && !self.typed.iter().any(|t| t == form) {
                self.typed.push(form.into());
            }
        }
    }

    /// Runs `command`, built with `sys::cmd`, with its output in the log.
    pub fn stream(&mut self, command: &mut Command) -> Res<()> {
        let mut secrets = Zeroizing::new(sys::cred_values()?);
        secrets.extend(self.typed.iter().cloned());
        crate::act::stream_redacted(command, self.log, &secrets)
    }

    fn scrub(&self, text: &str) -> String {
        scrub(text, &self.typed)
    }

    fn scrub_value(&self, value: &mut Value) {
        match value {
            Value::String(s) => *s = self.scrub(s),
            Value::Array(items) => items.iter_mut().for_each(|v| self.scrub_value(v)),
            Value::Object(fields) => {
                for (name, v) in fields {
                    // A share can be called what its password starts with.
                    if !(v.is_string() && EXACT.contains(&name.as_str())) {
                        self.scrub_value(v);
                    }
                }
            }
            _ => {}
        }
    }
}

/// The fields of a result that the page or a later step uses as they are: an id, the share to
/// connect, the folder it is at. Every other text is for a person to read, and may quote what
/// another machine said. So no operation puts such words in one of these.
const EXACT: [&str; 5] = ["id", "name", "kind", "path", "bucket"];

/// Carries out a `connect` action.
pub fn run(id: &str, task: &Task, log: &mut Log, result: &mut ActResult) -> Res<String> {
    finish(context(id, log, result), |ctx| task.execute(ctx))
}

/// Asks for a login for an action of another page. That action keeps the answer out of what it
/// logs and returns.
pub fn ask(id: &str, ask: Ask, log: &mut Log, result: &mut ActResult) -> Res<Secrets> {
    Ok(context(id, log, result).ask(ask)?)
}

fn context<'a>(id: &'a str, log: &'a mut Log, result: &'a mut ActResult) -> Context<'a> {
    Context {
        id,
        log,
        result,
        place: Place::system(),
        save: &crate::act::save,
        typed: Zeroizing::default(),
        unused: None,
    }
}

/// Whether the list is still the one the person saw, and no job but the one that goes along
/// uses the entry.
fn unused(task: &Remove) -> Res<()> {
    server::current(&registry::read()?.revision, &task.revision)?;
    for (source, _) in crate::sources::using(&task.id)? {
        crate::jobs::can_remove_source(&source, task.job.as_deref())?;
    }
    crate::jobs::without_destination(&task.id, || Ok(()))
}

/// Deletes the job that goes with a removed system, and says so.
fn drop_job(task: &Remove) -> Res<String> {
    let sources = crate::sources::using(&task.id)?;
    crate::jobs::drop_own(task.job.as_deref(), |m| {
        sources.iter().any(|(source, _)| *source == m.source)
    })
}

/// The one way out: neither the message, the error nor the result leaves with a login in it.
fn finish(mut ctx: Context, operation: impl FnOnce(&mut Context) -> Res<Outcome>) -> Res<String> {
    let outcome = operation(&mut ctx);
    match outcome {
        Ok(Outcome {
            message,
            mut result,
        }) => {
            ctx.scrub_value(&mut result);
            ctx.result.connect = Some(result);
            Ok(ctx.scrub(&message))
        }
        Err(e) => Err(ctx.scrub(&e)),
    }
}

#[cfg(test)]
mod tests;
