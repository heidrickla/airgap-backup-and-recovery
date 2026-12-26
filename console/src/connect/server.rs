//! Linux servers over SSH.
//!
//! The login is used for one SSH session that installs a limited access of Airgap's own: an
//! account that can start one program and nothing else. Then the login is forgotten. Nothing
//! else is installed and nothing keeps running on the server.
use super::{
    AddSystem, Context, Outcome, Remove, Res, SystemKind,
    askpass::private_folder,
    made::{self, Folder, Made},
    program,
    registry::{self, Entry, System},
    secret::{Ask, Secrets},
    source::{self, Facts},
    ssh::{
        self, ACCOUNT, Accepted, Auth, Login, Session, Takes, config, known_host, private_dir,
        private_file,
    },
};
use crate::{sources::collect, sys, validate::Action};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

const INSTALL: &str = include_str!("install.sh");
const REMOVE: &str = include_str!("remove.sh");
const TAR: &str = include_str!("tar.sh");

/// What the page needs to offer this address as a Linux server, if SSH answers there.
pub fn look(ctx: &mut Context, address: &str) -> Option<Value> {
    match ssh::host_key(address) {
        Ok(key) if key.banner.contains("Windows") => {
            ctx.say(
                "SSH answers there from a Windows computer, which Airgap cannot back up this way.",
            );
            None
        }
        Ok(key) => {
            ctx.say("SSH answers there.");
            Some(json!({"kind":"linux","fingerprint":key.fingerprint}))
        }
        Err(e) => {
            ctx.say(&e);
            None
        }
    }
}

/// Connects a server, or renews the access to one that is connected at that address.
pub fn add(ctx: &mut Context, task: &AddSystem) -> Res<Outcome> {
    let all = registry::read()?;
    current(&all.revision, &task.revision)?;
    let known = all.sources.iter().find(|(_, s)| {
        s.profile["platform"] == "server"
            && s.profile["address"]
                .as_str()
                .is_some_and(|a| a.eq_ignore_ascii_case(&task.address))
    });
    if known.is_none()
        && all
            .sources
            .values()
            .any(|s| s.name.eq_ignore_ascii_case(&task.name))
    {
        return Err(format!(
            "{} is already in use. Choose another name.",
            task.name
        ));
    }
    let host = ssh::accepted(&task.address, &task.fingerprint)?;
    let (session, _) = sign_in(ctx, &task.address, Some(&task.username), &host, "", &[])?;
    let Some((id, before)) = known else {
        return add_new(ctx, task, &all, &session, &host);
    };
    let access = set_up(&session, id, &task.address, &host, &mut |line| {
        ctx.say(line)
    })
    .map_err(|e| e.why)?;
    // The earlier access works until the new one is in its place, and the list agrees.
    let accept = |revision: &str, fingerprint: &str| {
        registry::change(revision, |all| {
            let system = all
                .sources
                .get_mut(id)
                .ok_or("It is no longer in the list.")?;
            system.fingerprint = fingerprint.into();
            Ok(())
        })
    };
    accept(&task.revision, &task.fingerprint).map_err(|why| access.take_back(&session, why).why)?;
    if let Err(why) = access.new.put_in_place(&source::folder(id)) {
        let why = access.take_back(&session, why).why;
        let back = registry::read().and_then(|all| accept(&all.revision, &before.fingerprint));
        return Err(match back {
            Ok(()) => why,
            Err(e) => format!("{why} {e}"),
        });
    }
    access.retire_earlier(&session, id, &mut |line| ctx.say(line));
    enlist(ctx, id, &before.name)?;
    Ok(connected(id, &before.name, &access))
}

/// Connects a server that is not in the list. What a try that failed left there goes with it.
fn add_new(
    ctx: &mut Context,
    task: &AddSystem,
    all: &registry::Enrolled,
    session: &Session,
    host: &Accepted,
) -> Res<Outcome> {
    let (address, fingerprint) = (&task.address, &task.fingerprint);
    let id = made::earlier(all, SystemKind::Linux, address, fingerprint)
        .unwrap_or_else(registry::new_system_id);
    let path = source::folder(&id);
    let mut folder = Folder::make(
        path.clone(),
        Made::new(SystemKind::Linux, address, fingerprint),
    )?;
    let again = folder.made.account;
    folder.note(|made| made.account = true)?;
    let access = match set_up(session, &id, address, host, &mut |line| ctx.say(line)) {
        Ok(access) => access,
        Err(e) => {
            if !e.left && !again {
                folder.note(|made| made.account = false)?;
            }
            return Err(e.why);
        }
    };
    // The page sends the address, cut to a name's length, when nobody typed a name.
    let name = &if task.name.chars().eq(address.chars().take(64)) {
        let taken = |name: &str| (all.sources.values()).any(|s| s.name.eq_ignore_ascii_case(name));
        own_name(&access.facts.name, address, taken)
    } else {
        task.name.clone()
    };
    let listed = folder
        .made
        .save(&access.new.0)
        .and_then(|()| access.new.put_in_place(&path))
        .and_then(|()| {
            access.retire_earlier(session, &id, &mut |line| ctx.say(line));
            let profile =
                json!({"platform":"server","address":address,"ssh":id,"native":{"ssh":id}});
            let entry = Entry::System(System {
                name: name.clone(),
                fingerprint: fingerprint.clone(),
                profile,
            });
            registry::add(&task.revision, &id, entry, &[])
        })
        .and_then(|()| enlist(ctx, &id, name));
    if let Err(why) = listed {
        return Err(undo(ctx, session, &id, &mut folder, why));
    }
    folder.keep = true;
    Ok(connected(&id, name, &access))
}

fn connected(id: &str, name: &str, access: &Access) -> Outcome {
    let facts = &access.facts;
    Outcome::new(
        format!("{name} is connected. Your login was used once and is forgotten."),
        json!({"id":id,"name":name,"os":facts.os,"databases":facts.databases,"containers":facts.containers,"installed":access.installed}),
    )
}

/// The name a server gives itself, with its address when another system has that name already.
fn own_name(own: &str, address: &str, taken: impl Fn(&str) -> bool) -> String {
    let with_address = format!("{own} ({address})");
    [own, &with_address]
        .into_iter()
        // Every new machine calls itself localhost until somebody names it.
        .filter(|name| super::name_ok(name) && !own.to_ascii_lowercase().starts_with("localhost"))
        .find(|name| !taken(name))
        .map_or_else(|| address.chars().take(64).collect(), str::to_owned)
}

/// Removes a connected server: its access there, its entry here, and never its backups.
pub fn remove(ctx: &mut Context, task: &Remove, system: &System) -> Res<Outcome> {
    let all = registry::read()?;
    current(&all.revision, &task.revision)?;
    if task.confirm != system.name {
        return Err(format!("Type {} to confirm.", system.name));
    }
    // Nobody types a login for a removal that cannot happen.
    ctx.still_unused()?;
    let address = system.profile["address"].as_str().unwrap_or_default();
    // A server that is gone, or was replaced, must not stay in the list for ever.
    let (access_removed, left) = match ssh::accepted(address, &system.fingerprint) {
        Ok(host) => {
            let purpose = "to take its access off";
            let (session, _) = sign_in(ctx, address, None, &host, purpose, &[])?;
            let kept = match program::installed(system) {
                Some(_) => program::take_off(ctx, &session, &task.id)?,
                None => String::new(),
            };
            take_off(&session, &task.id, &mut |line| ctx.say(line))?;
            (true, kept)
        }
        Err(why) => {
            ctx.say(&why);
            ctx.still_unused()?;
            let (program, keys) = match program::installed(system) {
                Some(_) => (
                    " and Airgap's backup program",
                    program::keys_left(Path::new(program::KEYS), &task.id),
                ),
                None => ("", String::new()),
            };
            let left = format!(
                " It could not be reached as the server you connected, so its user {ACCOUNT}{program} may still be there. The key for that user is destroyed. To take the user off as well, add the server again and remove it while it is on.{keys}"
            );
            (false, left)
        }
    };
    let job = super::drop_job(task)?;
    for (source, label) in crate::sources::using(&task.id)? {
        let action = Action::InventoryRemove {
            source,
            confirm: label,
        };
        crate::sources::execute(ctx.id, &action, ctx.log)?;
    }
    registry::remove(&task.revision, &task.id, &task.confirm)?;
    crate::progress::forget(&task.id);
    forget(&source::folder(&task.id), system, !access_removed)?;
    Ok(Outcome::new(
        format!(
            "{} is removed. Its backups are kept.{job}{left}",
            system.name
        ),
        json!({"id":task.id,"access_removed":access_removed}),
    ))
}

pub(super) fn current(now: &str, seen: &str) -> Res<()> {
    if now == seen {
        Ok(())
    } else {
        Err("The systems or destinations changed meanwhile. Refresh the page and try again.".into())
    }
}

/// Puts the server in the inventory, where its backups are planned from.
fn enlist(ctx: &mut Context, id: &str, name: &str) -> Res<()> {
    if !crate::sources::using(id)?.is_empty() {
        return Ok(());
    }
    let action = Action::InventoryAdd {
        connection: id.into(),
        label: name.into(),
    };
    crate::sources::execute(ctx.id, &action, ctx.log).map(|_| ())
}

/// Takes back a new connection that could not be finished, and says so if that fails too. Then
/// the record of it stays, and the next try cleans up.
fn undo(
    ctx: &mut Context,
    session: &Session,
    id: &str,
    folder: &mut Folder,
    why: String,
) -> String {
    let listed = registry::read().and_then(|all| {
        if !all.sources.contains_key(id) {
            return Ok(());
        }
        registry::change(&all.revision, |all| {
            all.sources.remove(id);
            Ok(())
        })
    });
    let off = take_off(session, id, &mut |line| ctx.say(line));
    let off = off.and_then(|()| folder.note(|made| made.account = false));
    match listed.and(off) {
        Ok(()) => why,
        Err(e) => format!(
            "{why} Airgap could not take back everything it had set up: {e} Connect this server again to clean that up."
        ),
    }
}

/// Asks for the login this server takes and signs in with it. `user` is None if the person has
/// not said yet which one. `purpose` says what the login is for, and `extra` fields are asked
/// with it.
pub(super) fn sign_in(
    ctx: &mut Context,
    address: &str,
    user: Option<&str>,
    host: &Accepted,
    purpose: &str,
    extra: &[(&str, &str)],
) -> Res<(Session, Secrets)> {
    let (user, takes, typed) = ask_login(ctx, address, user, purpose, extra, |user| {
        ssh::takes(address, user, host)
    })?;
    let user = user.as_str();
    ctx.say(&format!("Sign in to {address} as {user}"));
    let by_key = match takes {
        Takes::Password => false,
        Takes::Key => true,
        Takes::Unknown => typed.get("private_key")?.expose().contains("PRIVATE KEY"),
    };
    if !by_key {
        let auth = Auth::Password(typed.get("password")?);
        let login = Login {
            address,
            user,
            auth,
        };
        let session = Session::open(&login, host)?;
        return Ok((session, typed));
    }
    // In memory only, and gone as soon as the connection is open.
    let mut file = tempfile::Builder::new()
        .prefix("key-")
        .tempfile_in(private_folder()?)
        .map_err(|e| format!("Cannot hand the key to ssh: {e}"))?;
    write_key(&mut file, typed.get("private_key")?.expose())?;
    let auth = Auth::Key {
        file: file.path(),
        sudo: typed.get("password").ok(),
    };
    let login = Login {
        address,
        user,
        auth,
    };
    let session = Session::open(&login, host)?;
    Ok((session, typed))
}

/// The user name comes first: a server can want a key from one user and a password from another.
fn ask_login(
    ctx: &mut Context,
    address: &str,
    user: Option<&str>,
    purpose: &str,
    extra: &[(&str, &str)],
    takes: impl FnOnce(&str) -> Res<Takes>,
) -> Res<(String, Takes, Secrets)> {
    let user = match user {
        Some(user) => user.to_owned(),
        None => {
            let prompt = format!(
                "Enter the user name of an administrator on {address}. Airgap then asks for what the server wants from that user."
            );
            let typed = ctx.ask(Ask::new(&prompt, &[("username", "User name")]))?;
            typed.get("username")?.expose().trim().to_owned()
        }
    };
    if !super::username_ok(&user) {
        return Err("Enter the user name.".into());
    }
    let takes = takes(&user)?;
    let typed = ctx.ask(question(address, &user, takes, purpose, extra))?;
    Ok((user, takes, typed))
}

fn question(address: &str, user: &str, takes: Takes, purpose: &str, extra: &[(&str, &str)]) -> Ask {
    let mut fields = Vec::new();
    if takes != Takes::Password {
        fields.push(("private_key", "Private key"));
    }
    // root signs in with the key alone. Anyone else needs a password for sudo.
    if takes != Takes::Key || user != "root" {
        fields.push(("password", "Password"));
    }
    fields.extend(extra);
    let purpose = if purpose.is_empty() {
        String::new()
    } else {
        format!(" Airgap uses it once, {purpose}.")
    };
    let who = format!("{user} on {address}");
    // Cloud images give their user a key and no password at all.
    let sudo = match user {
        "root" => "",
        _ => " Also enter the password that sudo asks for. If it asks for none, enter anything.",
    };
    let prompt = match takes {
        Takes::Password => format!("Enter the password for {who}."),
        Takes::Key => {
            format!(
                "{address} lets {user} in only with a key. Paste the private key for {who}.{sudo}"
            )
        }
        Takes::Unknown => format!(
            "{address} did not say how {user} signs in. Paste the private key for {who} and enter the password. If {user} has only one of them, enter anything for the other."
        ),
    };
    Ask::new(&format!("{prompt}{purpose}"), &fields).with_lines("private_key")
}

/// Browsers send a pasted key with their own line ends, and often without the last one.
fn write_key(file: &mut impl Write, key: &str) -> Res<()> {
    for line in key.trim().lines() {
        file.write_all(line.trim_end().as_bytes())
            .and_then(|()| file.write_all(b"\n"))
            .map_err(|e| format!("Cannot hand the key to ssh: {e}"))?;
    }
    Ok(())
}

/// Where the server's SSH settings keep the new account out, said plainly.
fn kept_out(lines: &[String], user: &str) -> Option<String> {
    let setting = |name: &str| -> Vec<&str> {
        lines
            .iter()
            .filter_map(|l| {
                l.strip_prefix("@sshd\t")?
                    .strip_prefix(name)?
                    .strip_prefix(' ')
            })
            .flat_map(str::split_whitespace)
            .collect()
    };
    let allow = setting("allowusers");
    let fix = if !allow.is_empty() && !allow.iter().any(|u| u.split('@').next() == Some(user)) {
        format!("only lets named users in. Add {user} to AllowUsers")
    } else if !setting("allowgroups").is_empty() {
        format!(
            "only lets named groups in. Add {user} to AllowGroups, or to one of the groups named there,"
        )
    } else if setting("pubkeyauthentication") == ["no"] {
        "does not accept keys. Set PubkeyAuthentication to yes".into()
    } else if user == "root" && setting("permitrootlogin") == ["no"] {
        "does not let root in. Set PermitRootLogin to prohibit-password".into()
    } else if !setting("authorizedkeysfile")
        .iter()
        .any(|f| f.ends_with(".ssh/authorized_keys"))
        && !setting("authorizedkeysfile").is_empty()
    {
        "keeps its keys in an unusual place. Add %h/.ssh/authorized_keys to AuthorizedKeysFile"
            .into()
    } else {
        return None;
    };
    Some(format!(
        "This server's SSH {fix} in /etc/ssh/sshd_config, reload its SSH service, then try again."
    ))
}

fn install_script(tag: &str, key: &str) -> String {
    INSTALL
        .replace("@TAG@", tag)
        .replace("@KEY@", key)
        .replace("@PIN@", &source::digest(source::PROGRAM))
        .replace("@SIZE@", &source::PROGRAM.len().to_string())
        // Last, so nothing in the gate itself is taken for one of the marks above.
        .replace("@GATE@\n", source::GATE)
}

fn remove_script(drop: &str, keep: &str) -> String {
    REMOVE.replace("@DROP@", drop).replace("@KEEP@", keep)
}

fn id_ok(id: &str) -> bool {
    (1..=48).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !id.starts_with('-')
}

/// Why an access could not be set up, and whether a part of it is still on the server.
#[derive(Debug)]
struct NotSetUp {
    why: String,
    left: bool,
}

impl From<String> for NotSetUp {
    fn from(why: String) -> Self {
        Self { why, left: false }
    }
}

impl From<&str> for NotSetUp {
    fn from(why: &str) -> Self {
        why.to_owned().into()
    }
}

/// A new access that works on the server. Its files are beside those of an earlier one, which
/// works as well until this one is put in its place.
struct Access {
    new: Unfinished,
    tag: String,
    facts: Facts,
    installed: &'static [&'static str],
}

impl Access {
    /// Takes this access off the server again. An earlier one stays.
    fn take_back(&self, session: &Session, why: String) -> NotSetUp {
        take_back(session, &self.tag, why)
    }

    /// Takes every earlier access of this system off the server.
    fn retire_earlier(&self, session: &Session, id: &str, say: &mut dyn FnMut(&str)) {
        let script = remove_script(&format!("airgap:{id}:"), &self.tag);
        if let Err(e) = session.as_root(&script, "2m") {
            say(&format!(
                "An earlier access could not be taken off the server: {e}"
            ));
        }
    }
}

fn take_back(session: &Session, tag: &str, why: String) -> NotSetUp {
    // The server is back as it was, or this says that it is not.
    match session.as_root(&remove_script(tag, ""), "2m") {
        Ok(_) => why.into(),
        Err(_) => NotSetUp {
            why: format!(
                "{why} Airgap could not take its unfinished access off the server again; try again to clean it up."
            ),
            left: true,
        },
    }
}

/// Sets up Airgap's own access to a server and checks it.
///
/// A step that fails takes back what this call set up. An access that worked before is not
/// touched: `Access` replaces it.
fn set_up(
    session: &Session,
    id: &str,
    address: &str,
    host: &Accepted,
    say: &mut dyn FnMut(&str),
) -> Result<Access, NotSetUp> {
    if !id_ok(id) {
        return Err("Invalid system id".into());
    }
    let folder = source::folder(id);
    let parent = folder.parent().ok_or("Invalid system folder")?;
    fs::create_dir_all(parent)
        .and_then(|()| fs::set_permissions(parent, fs::Permissions::from_mode(0o700)))
        .map_err(|e| format!("Cannot make {}: {e}", parent.display()))?;
    let new = Unfinished::make(parent.join(format!("{id}.new")))?;
    let tag = format!("airgap:{id}:{}", crate::serve::random_hex(4));
    let key = new.0.join("key");
    sys::output(
        sys::cmd("ssh-keygen")?
            .args(["-q", "-t", "ed25519", "-N", "", "-C", "airgap", "-f"])
            .arg(&key),
    )
    .map_err(|_| "Cannot make an SSH key on this backup server")?;
    let public = fs::read_to_string(new.0.join("key.pub")).map_err(|e| e.to_string())?;
    let public: Vec<_> = public.split_whitespace().take(2).collect();
    private_file(&new.0.join("known_hosts"), &known_host(id, host))?;
    private_file(&new.0.join("source.sh"), source::PROGRAM)?;
    say("Set up an account that can only read this server for backups");
    let undo = |why: String| take_back(session, &tag, why);
    let lines = session
        .as_root(&install_script(&tag, &public.join(" ")), "5m")
        .map_err(undo)?;
    let user = lines
        .iter()
        .find_map(|l| l.strip_prefix("@user\t"))
        .filter(|u| [ACCOUNT, "root"].contains(u))
        .ok_or_else(|| undo("The server did not confirm the new account. Try again.".into()))?;
    let extra = format!(
        "  IdentityFile {}/key\n  IdentitiesOnly yes\n  PreferredAuthentications publickey\n",
        new.0.display()
    );
    config(&new.0, id, address, user, host, &extra)
        .and_then(|text| private_file(&new.0.join("ssh_config"), &text))
        .map_err(undo)?;
    say("Check the new access");
    let mut facts = check(&new.0, id)
        .map_err(|e| {
            // Only a sign-in that was refused points at the server's SSH settings.
            let refused = source::ssh_sentence("Permission denied").as_ref() == Some(&e);
            kept_out(&lines, user).filter(|_| refused).unwrap_or(e)
        })
        .map_err(undo)?;
    let mut installed: &[&str] = &[];
    if facts.lacks_tar() {
        say(
            "Airgap installs the full version of tar with the server's own package manager, and removes it again when you remove this server.",
        );
        session.as_root(TAR, "10m").map_err(undo)?;
        facts = facts_of(&new.0, id).map_err(undo)?;
        installed = &["tar"];
    }
    facts.ready().map_err(undo)?;
    Ok(Access {
        new,
        tag,
        facts,
        installed,
    })
}

pub(super) fn facts_of(folder: &Path, id: &str) -> Res<Facts> {
    let ssh = collect::ssh_with(&folder.join("ssh_config"), id, "2m", source::COMMAND)?;
    source::facts(&source::ask(ssh, "facts", source::PROGRAM)?)
}

/// The new access must work, and must not work for anything else.
fn check(folder: &Path, id: &str) -> Res<Facts> {
    let ssh = |command: &str, timeout: &str| {
        collect::ssh_with(&folder.join("ssh_config"), id, timeout, command)
    };
    let facts = facts_of(folder, id)?;
    if !source::digest_ok(&facts.identity) {
        return Err("The server did not say which machine it is. Try again.".into());
    }
    const PROOF: &str = "airgap-can-run-anything";
    let other = format!("echo {PROOF}");
    // Another command, another request, and another program: each must be turned down.
    for (command, word, program) in [
        (other.as_str(), other.as_str(), source::PROGRAM),
        (source::COMMAND, other.as_str(), source::PROGRAM),
        (source::COMMAND, "facts", other.as_str()),
    ] {
        let answer = source::ask(ssh(command, "60s")?, word, program);
        if answer.is_ok_and(|a| !a.is_empty()) {
            return Err("The new access could do more than read for a backup, so it was taken off again. Check the server's SSH settings for a rule that overrides authorized_keys.".into());
        }
    }
    Ok(facts)
}

/// Takes Airgap's access off a server. Backups are not touched.
fn take_off(session: &Session, id: &str, say: &mut dyn FnMut(&str)) -> Res<()> {
    if !id_ok(id) {
        return Err("Invalid system id".into());
    }
    // While its own program is still there, let it remove a snapshot that a cut-off backup left.
    if source::folder(id).exists()
        && let Ok(program) = source::program(id)
        && let Ok(ssh) = collect::ssh_command(id, "3m", source::COMMAND)
    {
        match source::ask(ssh, "cleanup", &program) {
            Ok(_) => {}
            Err(e) => say(&format!(
                "Leftovers of earlier backups were not checked: {e}"
            )),
        }
    }
    say("Take Airgap's access off the server");
    session
        .as_root(&remove_script(&format!("airgap:{id}:"), ""), "2m")
        .map(|_| ())
}

/// Destroys the key of a server. Whatever is still on the server then lets nobody in, and
/// connecting the server again takes that off.
fn forget(folder: &Path, system: &System, left: bool) -> Res<()> {
    let address = system.profile["address"].as_str().unwrap_or_default();
    let made = Made::new(SystemKind::Linux, address, &system.fingerprint);
    let mut folder = Folder::open(folder.into(), made)?;
    folder.note(|made| made.account = left)?;
    folder.clear()?;
    folder.keep = false;
    Ok(())
}

/// A folder that goes away unless it was moved to its final name.
struct Unfinished(PathBuf);

impl Unfinished {
    fn make(path: PathBuf) -> Res<Self> {
        if path.exists() {
            fs::remove_dir_all(&path)
                .map_err(|e| format!("Cannot clear {}: {e}", path.display()))?;
        }
        private_dir(&path)?;
        Ok(Self(path))
    }

    /// Puts these files in the place of the ones in `folder`, or leaves that as it was.
    fn put_in_place(&self, folder: &Path) -> Res<()> {
        let failed =
            |e: std::io::Error| format!("Cannot save the new access on this backup server: {e}.");
        let settings = self.0.join("ssh_config");
        let text = fs::read_to_string(&settings).map_err(failed)?;
        let text = text.replace(
            &format!("{}/", self.0.display()),
            &format!("{}/", folder.display()),
        );
        fs::remove_file(&settings).map_err(failed)?;
        private_file(&settings, &text)?;
        let old = Unfinished(folder.with_extension("old"));
        if old.0.exists() {
            fs::remove_dir_all(&old.0).map_err(failed)?;
        }
        if folder.exists() {
            fs::rename(folder, &old.0).map_err(failed)?;
        }
        fs::rename(&self.0, folder).map_err(|e| {
            let _ = fs::rename(&old.0, folder);
            failed(e)
        })?;
        let parent = folder.parent().ok_or("Invalid system folder")?;
        fs::File::open(parent)
            .and_then(|d| d.sync_all())
            .map_err(failed)
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
