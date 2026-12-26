//! Goes on with the copy on a connected disk or share when the first place is lost.

use super::{
    active_id, commit, instance, probe, quiescent, same_roots,
    second::{base_of, existing, hold, key, place, undamaged},
    topology_locks,
};
use crate::{
    hash::Id,
    repository::{self, Pinned, Selection},
    store::Repo,
    util::{Res, log},
};
use rayon::prelude::*;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

/// How long the copy is read before the switch. The Console waits six hours. What was not read
/// by then is named as not checked.
const LIMIT: Duration = Duration::from_secs(5 * 3600);

/// What a copy is good for.
#[derive(Debug, PartialEq)]
struct Health {
    good: Vec<String>,
    damaged: Vec<String>,
    unchecked: Vec<String>,
}

/// Reads the whole copy and takes damaged blocks out of use, on the disk too: the next backup
/// would rely on them otherwise.
fn examine(copy: &mut Repo, limit: Duration) -> Res<Health> {
    let started = Instant::now();
    let read: Vec<Option<Vec<Id>>> = (0..copy.packs.len())
        .into_par_iter()
        .map(|pack| {
            (started.elapsed() < limit).then(|| {
                copy.damaged(pack).unwrap_or_else(|error| {
                    log(&format!("copy: {error}"));
                    copy.packs[pack].entries.iter().map(|e| e.id).collect()
                })
            })
        })
        .collect();
    let bad: BTreeMap<usize, Vec<Id>> = (read.iter().enumerate())
        .filter_map(|(pack, damaged)| Some((pack, damaged.clone()?)))
        .filter(|(_, damaged)| !damaged.is_empty())
        .collect();
    for (pack, damaged) in &bad {
        copy.forget(*pack, damaged);
    }

    let mut health = Health {
        good: Vec::new(),
        damaged: Vec::new(),
        unchecked: Vec::new(),
    };
    for name in copy.list_snapshots()? {
        let Ok(point) = copy.load_snapshot(&name) else {
            health.damaged.push(name);
            continue;
        };
        let packs: Option<Vec<usize>> = (point.files.iter())
            .flat_map(|file| &file.chunks)
            .map(|(id, _)| copy.index.get(id).map(|loc| loc.pack))
            .collect();
        match packs {
            None => health.damaged.push(name),
            Some(packs) if packs.iter().any(|pack| read[*pack].is_none()) => {
                health.unchecked.push(name);
            }
            Some(_) => health.good.push(name),
        }
    }
    if !health.good.is_empty() {
        copy.retire_packs(&bad.into_keys().collect())?;
    }
    Ok(health)
}

pub(super) fn run(id: &str) -> Res<Value> {
    let _hold = hold(id)?;
    let _locks = topology_locks()?;
    quiescent()?;
    let (saved, target) = place(id)?;
    let key = key()?;
    let selection = repository::selection()?;
    if active_id(selection.as_ref()) == target.id {
        return Err(format!(
            "{} is already where backups are written first.",
            saved.name
        ));
    }
    if Repo::open_active(&key).is_ok_and(|store| undamaged(&store)) {
        return Err("The first copy of your backups still answers, so nothing was changed. To move it, open Storage. If it is broken, disconnect it, then try again.".into());
    }
    let none = || format!("{} holds no copy of your backups.", saved.name);
    let mount = target.pin_mount()?;
    probe(&mount)?;
    let open = |dir: &Pinned, name: &str| dir.directory(name);
    let (_, base) = base_of(&target, mount, open).map_err(|_| none())?;
    let digest = selection.as_ref().map(|s| s.config_digest.as_str());
    // Any will do here: what is damaged in it is found below.
    let root = existing(&base, digest, &key, None, |_| true)?.ok_or_else(none)?;
    let own = instance::ensure(&root.io_path())?;
    let lost = repository::pin_all().unwrap_or_default();
    if lost.iter().any(|lost| instance::is(lost, &own)) {
        return Err(format!(
            "{} is the same storage as the first place, so there is nothing to change to.",
            saved.name
        ));
    }
    let path = root.path.clone();
    let config_digest = repository::config_digest(&root.io_path())?;
    let generation = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("invalid copy folder")?
        .to_owned();
    // Stays open during the hours that reading the copy can take.
    let read = base.directory(&generation)?;
    let mut copy = Repo::open_pinned(vec![root], &key)?;
    let health = examine(&mut copy, LIMIT)?;
    drop(copy);
    refuse_useless(&saved.name, &health)?;
    still_there(&saved.name, &read, &config_digest, || {
        let (_, target) = place(id)?;
        let (_, base) = base_of(&target, target.pin_mount()?, open)?;
        base.directory(&generation)
    })?;
    commit(&Selection {
        version: 1,
        id: target.id,
        generation,
        config_digest,
        location: target.base,
        extents: Vec::new(),
    })?;
    Ok(json!({"ok":true,"path":path,"points":health.good.len(),
        "damaged":health.damaged,"unchecked":health.unchecked}))
}

/// Refuses the switch unless the place still leads to the copy that was read. The open folder
/// stays with a disk or share that was disconnected or replaced meanwhile.
fn still_there(
    name: &str,
    read: &Pinned,
    config_digest: &str,
    live: impl FnOnce() -> Res<Pinned>,
) -> Res<()> {
    live()
        .and_then(|live| {
            same_roots(std::slice::from_ref(read), std::slice::from_ref(&live))?;
            if repository::config_digest(&live.io_path())? != config_digest {
                return Err("its settings are not the same any more".into());
            }
            Ok(())
        })
        .map_err(|error| {
            format!(
                "{name} was disconnected or changed while its backups were read, so nothing was changed: {error}. Check its connection, then try again."
            )
        })
}

fn refuse_useless(name: &str, health: &Health) -> Res<()> {
    if !health.good.is_empty() {
        return Ok(());
    }
    let count = health.damaged.len() + health.unchecked.len();
    Err(match (count, health.unchecked.len()) {
        (0, _) => format!("{name} holds no finished backup yet."),
        (_, 0) => format!(
            "None of the backups on {name} can be restored, so nothing was changed. Damaged: {}. Try another copy, or repair the first place.",
            health.damaged.join(", ")
        ),
        (_, left) => format!(
            "{name} is so slow that no backup on it was checked to the end ({left} are left), so nothing was changed. Check its connection, then try again."
        ),
    })
}

#[cfg(test)]
#[path = "takeover_tests.rs"]
mod tests;
