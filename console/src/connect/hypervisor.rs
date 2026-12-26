//! vCenter, ESXi and Proxmox by login.
//!
//! The login a person enters is used to make a limited one of Airgap's own, and only that is
//! kept. Where the login may not make accounts, Airgap asks before it keeps anything that can
//! do what the login can: VMware's as entered, or a token on Proxmox's. It never keeps an
//! administrator's.
use super::{
    AddSystem, Ask, Context, Outcome, Remove, Res, SystemKind, govc, https,
    made::{self, Folder, Made},
    nodes, pve,
    registry::{self, Entry, System},
    secret::{Secrets, Unanswered},
    ssh, vsphere,
};
use crate::{credentials, sources::connected, sys, validate::Action};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use zeroize::Zeroizing;

fn tag(id: &str) -> &str {
    id.trim_start_matches("sys-")
}

/// The line that lets govc accept this certificate although it is made out to another name.
fn known_host(address: &str, der: &[u8]) -> Res<String> {
    let (host, port) = https::host_port(address, vsphere::PORT)?;
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    let print = https::fingerprint(der).to_ascii_uppercase();
    let pairs: Vec<_> = print
        .as_bytes()
        .chunks(2)
        .map(String::from_utf8_lossy)
        .collect();
    Ok(format!("{host}:{port} {}\n", pairs.join(":")))
}

fn default_port(kind: SystemKind) -> u16 {
    if kind == SystemKind::Proxmox {
        pve::PORT
    } else {
        vsphere::PORT
    }
}

/// Finds out whether a hypervisor answers at `address`, which one, and its certificate.
pub(super) fn look(_ctx: &mut Context, address: &str) -> Option<Value> {
    let vmware = || {
        let http = https::Client::new(address, vsphere::PORT, None).ok()?;
        let content = vsphere::content(&http).ok()?;
        let kind = vmware_kind(&content)?;
        Some(
            json!({"kind":kind,"name":content.name,"fingerprint":https::fingerprint(&http.certificate()?)}),
        )
    };
    let proxmox = || {
        let http = https::Client::new(address, pve::PORT, None).ok()?;
        pve::Api::answers(&http).ok().filter(|yes| *yes)?;
        Some(
            json!({"kind":SystemKind::Proxmox,"name":"Proxmox VE","fingerprint":https::fingerprint(&http.certificate()?)}),
        )
    };
    // Both at once: an address where only one answers would take the other's time as well.
    std::thread::scope(|s| {
        let proxmox = s.spawn(proxmox);
        vmware().or_else(|| proxmox.join().ok().flatten())
    })
}

fn vmware_kind(content: &vsphere::Content) -> Option<SystemKind> {
    match content.api.as_str() {
        "VirtualCenter" => Some(SystemKind::Vcenter),
        "HostAgent" => Some(SystemKind::Esxi),
        _ => None,
    }
}

const OTHER_KIND: &str =
    "Another kind of system answers at this address now. Enter the address again to look.";

/// What was made or saved, for the message and the page.
struct Access {
    /// `own-account`, `own-token` or `entered-login`.
    kind: &'static str,
    username: String,
    password: Zeroizing<String>,
    native: Value,
    /// Sentences the person should read.
    notes: Vec<String>,
}

pub fn add(ctx: &mut Context, task: &AddSystem) -> Res<Outcome> {
    let all = registry::read()?;
    if all.revision != task.revision {
        return Err(
            "The systems or destinations changed meanwhile. Refresh the page and try again.".into(),
        );
    }
    let http = client(task)?;
    let content = if task.kind == SystemKind::Proxmox {
        if !pve::Api::answers(&http)? {
            return Err(OTHER_KIND.into());
        }
        None
    } else {
        let content = vsphere::content(&http)?;
        if vmware_kind(&content) != Some(task.kind) {
            return Err(OTHER_KIND.into());
        }
        Some(content)
    };
    let platform = json!(task.kind);
    let instance = content.as_ref().and_then(|c| c.instance.as_deref());
    connected::check_new(
        platform.as_str().unwrap_or_default(),
        &task.address,
        instance,
    )?;
    let govc = govc::Source::published();
    add_new(ctx, task, &all, http, content.as_ref(), &govc)
}

/// Adds a system that Airgap does not have yet.
fn add_new(
    ctx: &mut Context,
    task: &AddSystem,
    all: &registry::Enrolled,
    http: https::Client,
    content: Option<&vsphere::Content>,
    govc: &govc::Source,
) -> Res<Outcome> {
    if content.is_some() {
        // Before the question: without it a login would be typed, and an account made, for nothing.
        govc.ready(ctx)?;
    }

    // The same id again gives everything the same names, so this try replaces what the last left.
    let id = made::earlier(all, task.kind, &task.address, &task.fingerprint)
        .unwrap_or_else(registry::new_system_id);
    let now = Made::new(task.kind, &task.address, &task.fingerprint);
    let mut folder = Folder::make(connected::folder(&id), now)?;
    let der = http
        .certificate()
        .ok_or("The system showed no certificate.")?;
    folder.write("certificate.pem", &https::pem(&der))?;
    folder.write("known_hosts", &known_host(&task.address, &der)?)?;

    let done = match content {
        Some(content) => add_vmware(ctx, task, &id, &mut folder, &http, content),
        None => add_proxmox(ctx, task, &id, &mut folder, http),
    };
    done.map_err(|why| {
        let left = still_there(&id, &folder.made);
        if left.is_empty() {
            why
        } else {
            format!(
                "{why} Still on {}: {}. Connect it again and Airgap takes that off first.",
                task.address,
                left.join(", ")
            )
        }
    })
}

/// What Airgap may have on the other side, in words.
fn still_there(id: &str, made: &Made) -> Vec<String> {
    let mut all = Vec::new();
    if made.account {
        all.extend(if made.kind == SystemKind::Proxmox {
            [
                format!("the user {}", pve::user_name(tag(id))),
                format!("the role {}", pve::role_name(tag(id))),
            ]
        } else {
            [
                format!("the user {}", vsphere::account_name(tag(id))),
                format!("the role \"{}\"", vsphere::role_name(tag(id))),
            ]
        });
    }
    all.extend(made.tokens.iter().map(|t| format!("the token {t}")));
    if !made.nodes.is_empty() {
        all.extend(
            made.nodes
                .keys()
                .map(|node| format!("Airgap's program on {node}, in /var/lib/airgap/{id}")),
        );
        all.push(key_line(id));
    }
    all
}

fn key_line(id: &str) -> String {
    format!("the line that ends in airgap:{id} in /root/.ssh/authorized_keys")
}

/// Airgap could not make an account of its own, for the reason `why`. Goes on only when the
/// person accepts that Airgap keeps access with everything `user` may do. `administrator` is what
/// the system says about that login. Airgap never keeps access that can do everything, and
/// without an answer it could be that.
fn may_keep(
    ctx: &mut Context,
    address: &str,
    user: &str,
    why: &str,
    keeps: &str,
    administrator: Res<bool>,
) -> Res<()> {
    let refused = match administrator {
        Ok(false) => None,
        Ok(true) => Some(format!(
            "{user} may change permissions there, so it is an administrator, and Airgap does not keep access like that."
        )),
        Err(e) => Some(format!(
            "Airgap could not find out whether {user} is an administrator there, so it does not keep access as {user}. {e}"
        )),
    };
    if let Some(refused) = refused {
        return Err(format!(
            "Airgap could not make an account of its own on {address}. {why} {refused} Solve that and try again, or make a login there with only the privileges in Airgap's manual, under Connect a hypervisor by login, and enter that one."
        ));
    }
    let ask = Ask::new(
        &format!(
            "Airgap could not make an account of its own on {address}. {why} If you go on, Airgap keeps {keeps} on this backup server, where only its administrator can read it. With it Airgap can do everything that {user} may do there. If that is more than Airgap needs, stop, make a login there with only the privileges in Airgap's manual, under Connect a hypervisor by login, and enter that one."
        ),
        &[],
    )
    .accepting("Login that Airgap would keep", user);
    ctx.ask(ask)?;
    Ok(())
}

fn client(task: &AddSystem) -> Res<https::Client> {
    https::Client::new(
        &task.address,
        default_port(task.kind),
        Some(&task.fingerprint),
    )
}

/// What the person reads before the password goes anywhere.
fn vmware_question(task: &AddSystem) -> String {
    let (user, address) = (&task.username, &task.address);
    let whole = if task.kind == SystemKind::Vcenter {
        "the whole vCenter, with every host, machine and storage in it"
    } else {
        "the whole host, with every machine and storage on it"
    };
    format!(
        "Enter the password of {user} on {address}. Airgap uses it to make an account of its own that can copy machines and add new ones from its copies. That account covers {whole}. It can also change settings of machines and files on their storage. It cannot start or stop a machine. If {user} may not make accounts, Airgap asks you again before it keeps anything."
    )
}

fn add_vmware(
    ctx: &mut Context,
    task: &AddSystem,
    id: &str,
    folder: &mut Folder,
    http: &https::Client,
    content: &vsphere::Content,
) -> Res<Outcome> {
    let user = &task.username;
    let answer = ctx.ask(Ask::new(
        &vmware_question(task),
        &[("password", "Password")],
    ))?;
    let password = answer.get("password")?.expose();
    ctx.say(&format!("Sign in to {} as {user}", task.address));
    let mut api = vsphere::Api::open(http, content, user, password).map_err(|e| e.sentence())?;
    let access = vmware_access(ctx, task, id, folder, &mut api, password)?;
    finish(ctx, task, id, folder, access).inspect_err(|_| {
        if folder.made.account {
            let left = api.remove_account(tag(id), user, password);
            settle_account(ctx, folder, &left);
        }
    })
}

/// Writes down that the account is gone, or says what of it is not.
fn settle_account(ctx: &mut Context, folder: &mut Folder, left: &[String]) {
    for left in left {
        ctx.say(&format!("Airgap could not take back {left}."));
    }
    if let Err(e) = folder.note(|made| made.account = !left.is_empty()) {
        ctx.say(&e);
    }
}

/// Makes Airgap's own account, or gets leave to keep the entered login. After an error the
/// account is gone or on record.
fn vmware_access(
    ctx: &mut Context,
    task: &AddSystem,
    id: &str,
    folder: &mut Folder,
    api: &mut vsphere::Api,
    password: &str,
) -> Res<Access> {
    let user = &task.username;
    let mut earlier = vec![];
    if folder.made.account {
        ctx.say("Take off what an earlier try left there");
        earlier = api.remove_account(tag(id), user, password);
        settle_account(ctx, folder, &earlier);
    }
    ctx.say("Make an account for Airgap");
    folder.note(|made| made.account = true)?;
    let mut access = Access {
        kind: "own-account",
        username: String::new(),
        password: Zeroizing::default(),
        native: json!({"vmware":{"quiesce":true}}),
        notes: vec![],
    };
    match api.make_account(ctx, tag(id), user, password) {
        Ok(made) => {
            if let Some(days) = made.expires {
                let date = crate::timefmt::iso(crate::timefmt::now() + i64::from(days) * 86_400);
                folder
                    .write(connected::EXPIRES, &date[..10])
                    .inspect_err(|_| {
                        let left = api.remove_account(tag(id), user, password);
                        settle_account(ctx, folder, &left);
                    })?;
            }
            access.username = made.username;
            access.password = made.password;
        }
        Err(mut e) => {
            e.left.append(&mut earlier);
            settle_account(ctx, folder, &e.left);
            let why = e.why.sentence();
            let keeps = format!("the login of {user} with its password");
            let administrator = api.is_administrator().map_err(|e| e.sentence());
            may_keep(ctx, &task.address, user, &why, &keeps, administrator)?;
            access.kind = "entered-login";
            access.username.clone_from(user);
            access.password = Zeroizing::new(password.to_owned());
            access.notes.push(format!(
                "Airgap could not make an account of its own, so it uses the login of {user}. {why}"
            ));
        }
    }
    Ok(access)
}

/// The key of the server's SSH, or why its machines can only be listed. An error is what this
/// backup server lacks itself: the person can add that first.
fn ssh_of<T>(user: &str, key: impl FnOnce() -> Res<T>) -> Res<Res<T>> {
    if user != "root@pam" {
        return Ok(Err("Only root@pam may put it there.".into()));
    }
    match key() {
        Err(e) if e == ssh::NO_CLIENT => Err(e),
        Err(e) => Ok(Err(format!(
            "{e} Turn SSH on there and add the system again."
        ))),
        found => Ok(found),
    }
}

fn add_proxmox(
    ctx: &mut Context,
    task: &AddSystem,
    id: &str,
    folder: &mut Folder,
    http: https::Client,
) -> Res<Outcome> {
    let user = pve::full_user(&task.username);
    let answer = ctx.ask(Ask::new(
        &format!(
            "Enter the password of {user} on {}. Airgap uses it now to set up its own limited access and does not save it.",
            task.address
        ),
        &[("password", "Password")],
    ))?;
    let password = answer.get("password")?;
    ctx.say(&format!("Sign in to {} as {user}", task.address));
    let admin = pve::Api::sign_in(http, &user, password.expose())?;
    // Before anything is made, so that a no leaves nothing behind. Without SSH the machines can
    // still be listed, so its absence is not an error here.
    let key = match ssh_of(&user, || nodes::host_key(&task.address))? {
        Ok(key) => Ok(key.accept(ctx, &task.address)?),
        Err(why) => Err(why),
    };
    let mut access = proxmox_access(ctx, task, id, folder, &admin, &user)?;
    let native = key.and_then(|key| set_up_nodes(ctx, task, id, folder, &admin, &key, &answer));
    match native {
        Ok((native, mut more)) => {
            access.notes.append(&mut more);
            access.native = native;
        }
        Err(why) => access.notes.push(format!(
            "Airgap can list the machines but not back them up, because its backup program is not on Proxmox. {why}"
        )),
    }
    finish(ctx, task, id, folder, access).inspect_err(|_| {
        let (_, left) = retire(ctx, id, folder);
        for left in left {
            ctx.say(&format!("Airgap could not take back {left}."));
        }
        if folder.made.account {
            settle_account(ctx, folder, &admin.remove_user(tag(id)));
        }
        take_tokens_off(ctx, folder, &admin);
    })
}

/// Makes Airgap's own user, or gets leave to make a token on the entered login. After an error
/// both are gone or on record.
fn proxmox_access(
    ctx: &mut Context,
    task: &AddSystem,
    id: &str,
    folder: &mut Folder,
    admin: &pve::Api,
    user: &str,
) -> Res<Access> {
    let mut earlier = vec![];
    if !folder.made.is_empty() {
        ctx.say("Take off what an earlier try left there");
        if folder.made.account {
            earlier = admin.remove_user(tag(id));
            settle_account(ctx, folder, &earlier);
        }
        take_tokens_off(ctx, folder, admin);
    }
    ctx.say("Make a user for Airgap that can only look");
    folder.note(|made| made.account = true)?;
    let mut notes = vec![];
    let (kind, made) = match admin.make_user(tag(id)) {
        Ok(made) => ("own-account", made),
        Err(mut e) => {
            e.left.append(&mut earlier);
            settle_account(ctx, folder, &e.left);
            let why = e.why.sentence();
            // Anything but a missing right may work the next time.
            if e.why.status != 403 {
                return Err(why);
            }
            let keeps = format!("a token of {user}, not the password,");
            let administrator = admin.is_administrator().map_err(|e| e.sentence());
            may_keep(ctx, &task.address, user, &why, &keeps, administrator)?;
            folder.note(|made| made.tokens.push(pve::token_id(tag(id), user)))?;
            let made = admin.make_token(tag(id), user).map_err(|e| {
                if e.left.is_empty() {
                    let _ = folder.note(|made| {
                        made.tokens.pop();
                    });
                }
                e.why.sentence()
            })?;
            notes.push(format!(
                "{user} may not make users, so Airgap made a token for it instead. The token can do what {user} can."
            ));
            ("own-token", made)
        }
    };
    ctx.remember(&made.secret);
    Ok(Access {
        kind,
        username: made.id,
        password: made.secret,
        native: Value::Null,
        notes,
    })
}

fn take_tokens_off(ctx: &mut Context, folder: &mut Folder, admin: &pve::Api) {
    if folder.made.tokens.is_empty() {
        return;
    }
    if let Err(e) = folder.note(|made| made.tokens.retain(|t| !admin.remove_token(t))) {
        ctx.say(&e);
    }
    for token in &folder.made.tokens {
        ctx.say(&format!("Airgap could not take back the token {token}."));
    }
}

/// Puts the backup program on the nodes and returns the connection's settings for them.
fn set_up_nodes(
    ctx: &mut Context,
    task: &AddSystem,
    id: &str,
    folder: &mut Folder,
    admin: &pve::Api,
    key: &nodes::Accepted,
    login: &Secrets,
) -> Res<(Value, Vec<String>)> {
    let status = admin.get("/cluster/status")?;
    let list: Vec<_> = status
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["type"] == "node")
        .filter_map(|r| {
            Some(nodes::Node {
                name: r["name"].as_str()?.into(),
                address: r["ip"].as_str().unwrap_or("127.0.0.1").into(),
            })
        })
        .collect();
    let names: Vec<_> = list.iter().map(|n| n.name.clone()).collect();
    let place = admin.restore_place(&names);
    let before = folder.made.nodes.clone();
    folder.note(|made| made.nodes.extend(names.iter().map(|n| (n.clone(), None))))?;
    let result = nodes::install(
        ctx,
        &nodes::Setup {
            id,
            folder: &folder.path,
            address: &task.address,
            accepted: key,
            password: login.get("password")?,
            nodes: &list,
            storage: place.as_ref().map(|(_, storage)| storage.as_str()),
        },
    );
    folder.note(|made| made.nodes = on_nodes(before, &names, &result))?;
    let installed = result.map_err(|e| e.why)?;
    ctx.say("Check the backup program");
    let mut working = BTreeMap::new();
    let mut missed = [installed.missed, installed.left].concat();
    let mut instances = Vec::new();
    for (node, alias) in installed.nodes {
        match connected::identify(&alias) {
            Ok((name, instance)) if name == node => {
                working.insert(node, alias);
                instances.push(instance);
            }
            _ => missed.push(node),
        }
    }
    instances.dedup();
    let [instance] = instances.as_slice() else {
        return Err("The program is there but does not answer over SSH. Check that root may sign in with a key, then remove this system and add it again.".into());
    };
    folder.write("instance", instance)?;
    let mut notes = Vec::new();
    if !missed.is_empty() {
        notes.push(format!(
            "Airgap's backup program is not on {}. Machines there cannot be backed up. Check that it is on, then remove this system and add it again.",
            missed.join(", ")
        ));
    }
    let mut native = json!({"nodes":working});
    match place {
        Some((node, storage)) if working.contains_key(&node) => {
            native["restore_node"] = json!(node);
            native["restore_storage"] = json!(storage);
        }
        _ => notes.push(
            "No storage in Proxmox takes the disks of a restored machine. Turn on Disk image for one under Datacenter, Storage, then remove this system and add it again.".into(),
        ),
    }
    Ok((native, notes))
}

/// The nodes that may have the program after a set-up: those it reached, whether or not they
/// work, and those that had it before and were not reached this time.
fn on_nodes(
    before: BTreeMap<String, Option<String>>,
    names: &[String],
    result: &Result<nodes::Installed, nodes::Failed>,
) -> BTreeMap<String, Option<String>> {
    let mut all = before;
    match result {
        Ok(installed) => {
            all.extend(installed.left.iter().map(|n| (n.clone(), None)));
            let working = installed.nodes.iter();
            all.extend(working.map(|(n, alias)| (n.clone(), Some(alias.clone()))));
        }
        Err(e) if e.left => all.extend(names.iter().map(|n| (n.clone(), None))),
        Err(_) => {}
    }
    all
}

/// Saves the connection, looks at what is there, and says what was found. After an error it is
/// not in the list, and the caller takes back what was made on the other side.
fn finish(
    ctx: &mut Context,
    task: &AddSystem,
    id: &str,
    folder: &mut Folder,
    access: Access,
) -> Res<Outcome> {
    let family = credentials::family(id);
    let mut profile = json!({
        "platform":task.kind,
        "address":task.address,
        "credential":family,
        "folder":folder.path,
    });
    if !access.native.is_null() {
        profile["native"] = access.native.clone();
    }
    let entry = Entry::System(System {
        name: task.name.clone(),
        fingerprint: task.fingerprint.clone(),
        profile,
    });
    let names = [format!("{family}_USERNAME"), format!("{family}_PASSWORD")];
    let login = [
        (names[0].as_str(), access.username.as_str()),
        (names[1].as_str(), access.password.as_str()),
    ];
    ctx.say("Look at what is there");
    let machines = registry::add(&task.revision, id, entry, &login).and_then(|()| {
        let action = Action::InventoryAdd {
            connection: id.into(),
            label: task.name.clone(),
        };
        crate::sources::execute(ctx.id, &action, ctx.log)
            .and_then(|_| connected::machines(id))
            .map_err(|e| match forget(ctx, id, &task.name) {
                Ok(()) => e,
                Err(left) => format!("{e} {left}"),
            })
    })?;
    folder.keep = true;
    Ok(report(task, id, &access, &machines))
}

/// Takes a connection that could not be finished out of the registry and the inventory.
fn forget(ctx: &mut Context, id: &str, name: &str) -> Res<()> {
    unlist(ctx, id)?;
    registry::remove(&registry::read()?.revision, id, name).map(|_| ())
}

fn unlist(ctx: &mut Context, id: &str) -> Res<()> {
    for (source, label) in connected::using(id)? {
        let action = Action::InventoryRemove {
            source,
            confirm: label,
        };
        crate::sources::execute(ctx.id, &action, ctx.log)?;
    }
    Ok(())
}

fn count(n: usize) -> String {
    match n {
        1 => "1 machine".into(),
        n => format!("{n} machines"),
    }
}

fn report(task: &AddSystem, id: &str, access: &Access, machines: &[connected::Machine]) -> Outcome {
    let mut groups: BTreeMap<(&str, &str), Vec<&str>> = BTreeMap::new();
    let mut ready = 0;
    for machine in machines {
        match machine.methods.iter().find(|m| m.available) {
            Some(_) => ready += 1,
            None => {
                if let Some(m) = machine.methods.first() {
                    let why = (m.reason.as_str(), m.fix.as_deref().unwrap_or_default());
                    groups.entry(why).or_default().push(&machine.name);
                }
            }
        }
    }
    let mut message = format!("Connected {}. {} found.", task.name, count(machines.len()));
    if machines.is_empty() {
        message.push_str(" If there should be some, check that the login may see them.");
    } else if ready < machines.len() {
        message.push_str(&format!(
            " {ready} can be backed up over this connection, {} not yet.",
            machines.len() - ready
        ));
    }
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_by_key(|(_, names)| std::cmp::Reverse(names.len()));
    if let Some(((reason, fix), names)) = groups.first() {
        let who = match names.as_slice() {
            [a] => (*a).to_owned(),
            [a, b] => format!("{a} and {b}"),
            [a, b, rest @ ..] => format!("{a}, {b} and {} more", rest.len()),
            [] => String::new(),
        };
        message.push_str(&format!(" About {who}: {reason} {fix}"));
    }
    let warning = connected::expiry(id);
    if let Some(warning) = &warning {
        message.push_str(&format!(" {}", warning.text));
    }
    let blocked: Vec<_> = groups
        .iter()
        .map(|((reason, fix), names)| json!({"machines":names,"reason":reason,"fix":fix}))
        .collect();
    Outcome::new(
        message,
        json!({
            "id":id,
            "kind":task.kind,
            "name":task.name,
            "access":access.kind,
            "machines":machines.len(),
            "ready":ready,
            "blocked":blocked,
            "notes":access.notes,
            "warning":warning,
        }),
    )
}

/// Has the nodes take Airgap off themselves, what they share last. Returns whether that shared
/// part, the user and the key, was dealt with, and what is still there.
fn retire(ctx: &mut Context, id: &str, folder: &mut Folder) -> (bool, Vec<String>) {
    let mut left = Vec::new();
    let mut reached = Vec::new();
    for (node, alias) in folder.made.nodes.clone() {
        match alias.filter(|alias| connected::identify(alias).is_ok()) {
            Some(alias) => reached.push((node, alias)),
            None => left.push(format!(
                "Airgap's program on {node}, in /var/lib/airgap/{id}, if {node} has it"
            )),
        }
    }
    let mut shared = false;
    let mut gone = Vec::new();
    while let Some((node, alias)) = reached.pop() {
        // The last node that answers also removes what the cluster shares.
        let account = reached.is_empty();
        match connected::retire(&alias, account) {
            Ok(more) => {
                shared |= account;
                if more.is_empty() {
                    gone.push(node);
                }
                left.extend(more);
            }
            Err(_) => left.push(format!(
                "Airgap's program on {node}, in /var/lib/airgap/{id}"
            )),
        }
    }
    let mut gone_account = shared;
    gone_account &= !left
        .iter()
        .any(|l| l.starts_with("the user") || l.starts_with("the role"));
    let noted = folder.note(|made| {
        made.nodes.retain(|node, _| !gone.contains(node));
        made.account &= !gone_account;
    });
    if let Err(e) = noted {
        ctx.say(&e);
    }
    (shared, left)
}

pub fn remove(ctx: &mut Context, task: &Remove, system: &System) -> Res<Outcome> {
    if registry::read()?.revision != task.revision {
        return Err(
            "The systems or destinations changed meanwhile. Refresh the page and try again.".into(),
        );
    }
    if task.confirm != system.name {
        return Err(format!("Type {} to confirm.", system.name));
    }
    // Before anything is taken off: a job that still needs the system stops this here.
    ctx.still_unused()?;
    let address = system.profile["address"].as_str().unwrap_or_default();
    let kind = serde_json::from_value(system.profile["platform"].clone())
        .map_err(|_| "This is not a connected hypervisor.")?;
    let none = Made::new(kind, address, &system.fingerprint);
    let mut folder = Folder::open(connected::folder(&task.id), none)?;
    let left = if kind == SystemKind::Proxmox {
        remove_proxmox(ctx, &task.id, system, address, &mut folder)
    } else {
        remove_vmware(ctx, &task.id, system, address, &mut folder)
    }?;
    let job = super::drop_job(task)?;
    unlist(ctx, &task.id)?;
    registry::remove(&task.revision, &task.id, &task.confirm)?;
    // The files go now, but not the record of what is still there.
    if let Err(e) = folder.clear() {
        ctx.say(&e);
    }
    folder.keep = false;
    let mut message = format!("{} is removed. Its backups are kept.{job}", system.name);
    if !left.is_empty() {
        message.push_str(&format!(
            " Still on {address}: {}. Nothing on this server can use it any more. Remove it there by hand, or connect the system again and remove it while it is on.",
            left.join(", ")
        ));
    }
    Ok(Outcome::new(message, json!({"id":task.id,"left":left})))
}

/// Asks for a login that may remove accounts. None when nobody answers: then the rest goes on.
/// A person who stops it stops the removal.
fn administrator(ctx: &mut Context, address: &str, what: &str) -> Res<Option<(String, Secrets)>> {
    let ask = Ask::new(
        &format!(
            "Enter an administrator's login for {address}. Airgap uses it once, to remove {what} there, and does not save it. Without an answer in 3 minutes the system is removed here and Airgap tells you what is left there."
        ),
        &[("username", "User name"), ("password", "Password")],
    );
    let typed = match ctx.ask(ask) {
        Ok(typed) => typed,
        Err(Unanswered::Late) => {
            ctx.still_unused()?;
            return Ok(None);
        }
        Err(e) => return Err(e.into()),
    };
    let user = typed.get("username")?.expose().to_owned();
    Ok(Some((user, typed)))
}

/// Removes what Airgap made there and returns what is still there. A system that is gone, or was
/// replaced, must not stay in the list for ever, so that is no error.
fn remove_vmware(
    ctx: &mut Context,
    id: &str,
    system: &System,
    address: &str,
    folder: &mut Folder,
) -> Res<Vec<String>> {
    if !folder.made.account {
        // Nothing was made there. The saved login goes with the entry.
        return Ok(vec![]);
    }
    let all = still_there(id, &folder.made);
    let reached = https::Client::new(address, vsphere::PORT, Some(&system.fingerprint))
        .and_then(|http| vsphere::content(&http).map(|content| (http, content)));
    let (http, content) = match reached {
        Ok(reached) => reached,
        Err(why) => {
            ctx.say(&why);
            return Ok(all);
        }
    };
    let Some((user, typed)) = administrator(ctx, address, "its own account")? else {
        return Ok(all);
    };
    let password = typed.get("password")?.expose();
    let mut api = vsphere::Api::open(&http, &content, &user, password).map_err(|e| e.sentence())?;
    ctx.say("Remove Airgap's account");
    let left = api.remove_account(tag(id), &user, password);
    settle_account(ctx, folder, &left);
    Ok(left)
}

fn remove_proxmox(
    ctx: &mut Context,
    id: &str,
    system: &System,
    address: &str,
    folder: &mut Folder,
) -> Res<Vec<String>> {
    let connect = || https::Client::new(address, pve::PORT, Some(&system.fingerprint));
    let mut left = vec![];
    if !folder.made.nodes.is_empty() {
        ctx.say("Take Airgap's program off Proxmox");
        let shared;
        (shared, left) = retire(ctx, id, folder);
        if !shared {
            left.push(key_line(id));
        }
    }
    // The nodes keep the program and the key apart from the accounts, which follow.
    let accounts = |folder: &Folder| {
        let mut made = folder.made.clone();
        made.nodes.clear();
        still_there(id, &made)
    };
    left.retain(|l| !accounts(folder).contains(l));
    if accounts(folder).is_empty() {
        return Ok(left);
    }
    let reached = connect().and_then(|http| pve::Api::answers(&http));
    if reached != Ok(true) {
        ctx.say(&reached.err().unwrap_or_else(|| OTHER_KIND.into()));
        left.extend(accounts(folder));
        return Ok(left);
    }
    let family = credentials::family(id);
    let own = sys::credential(&format!("{family}_USERNAME"))?.unwrap_or_default();
    if folder.made.tokens.contains(&own) {
        let secret = sys::credential(&format!("{family}_PASSWORD"))?;
        let secret = Zeroizing::new(secret.unwrap_or_default());
        // A token may remove itself.
        if pve::Api::with_token(connect()?, &own, &secret).remove_token(&own) {
            folder.note(|made| made.tokens.retain(|t| *t != own))?;
        }
    }
    if accounts(folder).is_empty() {
        return Ok(left);
    }
    let Some((user, typed)) = administrator(ctx, address, "its own access")? else {
        left.extend(accounts(folder));
        return Ok(left);
    };
    let password = typed.get("password")?.expose();
    let admin = pve::Api::sign_in(connect()?, &pve::full_user(&user), password)?;
    ctx.say("Remove Airgap's access");
    if folder.made.account {
        let account = admin.remove_user(tag(id));
        settle_account(ctx, folder, &account);
        left.extend(account);
    }
    take_tokens_off(ctx, folder, &admin);
    left.extend(folder.made.tokens.iter().map(|t| format!("the token {t}")));
    Ok(left)
}

#[cfg(test)]
#[path = "hypervisor_tests.rs"]
mod tests;
