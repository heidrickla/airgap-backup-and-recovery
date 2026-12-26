//! Windows, NAS and NFS shares.
use super::{
    Context, ListShares, Outcome, Protocol, Remove, Res, UseShare,
    registry::Mount,
    secret::{Ask, Secrets},
    storage::{
        flow::{self, Setup},
        host::Server,
        share::{self, Login, UseShare as Request},
    },
};
use serde_json::json;

fn password(
    ctx: &mut Context,
    protocol: Protocol,
    user: &str,
    address: &str,
) -> Res<Option<Secrets>> {
    match protocol {
        Protocol::Smb => {
            let answer = ctx.ask(Ask::password(&format!("{user} on {address}")))?;
            Ok(Some(answer))
        }
        Protocol::Nfs => Ok(None),
    }
}

fn login<'a>(user: &'a str, typed: Option<&'a Secrets>) -> Res<Option<Login<'a>>> {
    typed
        .map(|typed| {
            Ok(Login {
                username: user,
                password: typed.get("password")?.expose(),
            })
        })
        .transpose()
}

fn say_packages(ctx: &mut Context, protocol: Protocol) {
    let packages = share::needed(&Server, protocol);
    if !packages.is_empty() {
        ctx.say(&format!(
            "Installing what this server needs for it: {}.",
            packages.join(", ")
        ));
    }
}

pub fn list(ctx: &mut Context, task: &ListShares) -> Res<Outcome> {
    share::check_address(&task.address)?;
    let typed = password(ctx, task.protocol, &task.username, &task.address)?;
    say_packages(ctx, task.protocol);
    let found = share::list(
        &Server,
        &task.address,
        task.protocol,
        login(&task.username, typed.as_ref())?.as_ref(),
    )?;
    Ok(Outcome::new(
        match found.shares.len() {
            1 => format!("Found 1 share on {}.", task.address),
            n => format!("Found {n} shares on {}.", task.address),
        },
        json!(found),
    ))
}

pub fn connect(ctx: &mut Context, task: &UseShare) -> Res<Outcome> {
    share::check_address(&task.address)?;
    // The person is asked before the lock is taken, which other setups wait for.
    let typed = password(ctx, task.protocol, &task.username, &task.address)?;
    let setup = Setup::begin(&task.revision, &task.name)?;
    say_packages(ctx, task.protocol);
    ctx.say("Connecting to the share and testing it.");
    let (mount, warnings) = share::use_share(
        &setup.host,
        &setup.lock,
        &Request {
            id: &setup.id,
            name: &task.name,
            address: &task.address,
            protocol: task.protocol,
            share: &task.share,
            login: login(&task.username, typed.as_ref())?,
            registered: &setup.registered,
        },
    )?;
    setup.finish(ctx, &mount, &warnings)
}

pub fn remove(ctx: &mut Context, task: &Remove, mount: &Mount) -> Res<Outcome> {
    flow::remove(ctx, task, mount)
}
