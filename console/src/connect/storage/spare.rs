//! Goes on with the copy on a second disk or share when the place that backups were written to
//! first is lost.

use super::{Res, flow, host::Host, store};
use crate::{
    connect::{Context, Outcome, Remove, registry},
    enrolled::{Enrolled, Mount},
    jobs,
    operation_lock::OperationLock,
    paths::ENGINE_BIN,
    reconnect, repository, sys,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::ErrorKind,
    path::Path,
};

const NOTE: &str = "/var/lib/airgap-console/takeover.json";
const LOCK: &str = "/run/airgap-takeover.lock";
/// Why the last try to finish a takeover failed, for the list of alerts.
const LATE: &str = "/run/airgap-takeover.late";

/// Written before the engine changes the working store, and gone once the jobs follow it.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Note {
    /// Every name under which a job may know the lost place.
    from: Vec<String>,
    to: String,
}

/// The disk or share that backups are written to first, if a person connected it here.
pub(crate) fn working(enrolled: &Enrolled) -> Option<String> {
    let selection = repository::selection().ok()?;
    reconnect::working(enrolled, selection.as_ref()).map(|(id, _)| id.clone())
}

fn alone() -> Res<Option<OperationLock>> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(LOCK)
        .map(OperationLock::of)
        .map_err(|e| format!("Cannot open {LOCK}: {e}"))?;
    Ok(file.try_lock().is_ok().then_some(file))
}

/// Finishes a takeover that stopped after the engine had switched. The job timer calls this
/// every minute, so a restart is enough.
pub(crate) fn finish() -> Res<()> {
    if !Path::new(NOTE).exists() {
        return Ok(());
    }
    match alone()? {
        Some(_alone) => settle_now().map(|_| ()),
        // The person's own request is still at it.
        None => Ok(()),
    }
}

/// Why the jobs still name the lost place although Airgap works from the copy.
pub(crate) fn late() -> Option<String> {
    late_in(Path::new(NOTE), Path::new(LATE))
}

fn late_in(note: &Path, late: &Path) -> Option<String> {
    // What an earlier takeover left behind says nothing once its note is gone.
    note.exists()
        .then(|| fs::read_to_string(late).ok())
        .flatten()
}

fn remember<T>(done: Res<T>, late: &Path) -> Res<T> {
    match &done {
        Ok(_) => {
            let _ = fs::remove_file(late);
        }
        Err(why) => {
            if let Err(e) = sys::write_atomic(&late.to_string_lossy(), why.as_bytes(), 0o644, None)
            {
                eprintln!("{e}");
            }
        }
    }
    done
}

/// The note has to outlast a power cut, and so does its name in the folder.
fn save(path: &Path, note: &Note) -> Res<()> {
    let name = path.to_string_lossy();
    sys::write_atomic(&name, json!(note).to_string().as_bytes(), 0o600, None)?;
    let folder = path.parent().ok_or("The note has no folder.")?;
    for part in [path, folder] {
        File::open(part)
            .and_then(|file| file.sync_all())
            .map_err(|e| format!("Cannot save {name}: {e}"))?;
    }
    Ok(())
}

fn settle_now() -> Res<Option<(String, Vec<String>)>> {
    let in_use = |id: &str| {
        let selection = repository::selection()?;
        let enrolled = Enrolled::load()?;
        let now = reconnect::working(&enrolled, selection.as_ref());
        Ok(now.is_some_and(|(working, _)| working == id))
    };
    let done = settle(Path::new(NOTE), in_use, |note| {
        jobs::taken_over(&note.from, &note.to)
    });
    remember(done, Path::new(LATE))
}

/// Returns the place that took over and what was not copied to it in time. A note about a switch
/// that did not happen is dropped.
fn settle(
    path: &Path,
    in_use: impl FnOnce(&str) -> Res<bool>,
    follow: impl FnOnce(&Note) -> Res<Vec<String>>,
) -> Res<Option<(String, Vec<String>)>> {
    let text = match fs::read(path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("Cannot read {}: {e}", path.display())),
    };
    let note: Option<Note> = serde_json::from_slice(&text).ok();
    let mut done = None;
    if let Some(note) = note
        && in_use(&note.to)?
    {
        let lost = follow(&note).map_err(|e| {
            format!("The jobs do not name the new place yet. Airgap tries again by itself. {e}")
        })?;
        done = Some((note.to, lost));
    }
    fs::remove_file(path).map_err(|e| format!("Cannot remove {}: {e}", path.display()))?;
    Ok(done)
}

pub(crate) fn use_copy(ctx: &mut Context, task: &Remove, saved: &Mount) -> Res<Outcome> {
    let enrolled = registry::read()?;
    if enrolled.revision != task.revision {
        return Err(
            "The systems or destinations changed meanwhile. Refresh the page and try again.".into(),
        );
    }
    if task.confirm != saved.name {
        return Err(format!("Type {} to confirm.", saved.name));
    }
    let _alone = alone()?.ok_or("Airgap is already changing to a copy. Wait until it finishes.")?;
    let host = super::host::Server;
    if settle_now()?.is_some_and(|(to, _)| to == task.id) {
        return Ok(outcome(&host, task, saved, None, &[], None));
    }
    let selection = repository::selection()?;
    let mut from: Vec<_> = working(&enrolled).into_iter().collect();
    from.push(selection.map_or_else(|| repository::LOCAL_ID.into(), |s| s.id));
    let note = Note {
        from,
        to: task.id.clone(),
    };
    save(Path::new(NOTE), &note)?;
    if let Some(open) = flow::disclosure(flow::known(&task.id, saved)?.kind) {
        ctx.say(&open);
    }
    ctx.say(&format!(
        "Reading every backup on {}, to see what can be restored from it. This can take hours.",
        saved.name
    ));
    let made = take_over(&host, &task.id);
    // What the engine selected counts, also when its answer is lost.
    match (made, settle_now()) {
        (made, Ok(Some((_, lost)))) => {
            Ok(outcome(&host, task, saved, made.ok().as_ref(), &lost, None))
        }
        (Ok(made), Err(late)) => Ok(outcome(&host, task, saved, Some(&made), &[], Some(late))),
        (Err(error), _) => Err(error),
        (Ok(_), Ok(None)) => Err("The change to the copy was not confirmed. Check Storage.".into()),
    }
}

/// From here on new backups go to the copy. What is late is said and does not undo that.
fn outcome(
    host: &dyn Host,
    task: &Remove,
    saved: &Mount,
    made: Option<&Value>,
    lost: &[String],
    late: Option<String>,
) -> Outcome {
    let mut message = describe(&saved.name, made, lost);
    message.extend(late.map(|late| format!(" {late}")));
    if !host
        .run(ENGINE_BIN, &["list"], b"", 600)
        .is_ok_and(|output| output.ok())
    {
        message.push_str(" The list of backups is not read again yet. It is at the next backup.");
    }
    let result = json!({"id":task.id, "points":made.map(|m| &m["points"]),
        "damaged":made.map(|m| &m["damaged"]), "unchecked":made.map(|m| &m["unchecked"]),
        "lost":lost});
    Outcome::new(message, result)
}

fn backups(count: u64) -> String {
    match count {
        1 => "1 backup".into(),
        n => format!("{n} backups"),
    }
}

fn describe(name: &str, made: Option<&Value>, lost: &[String]) -> String {
    let mut message = format!("Airgap now works from {name}, and new backups go there.");
    let named = |key: &str| {
        let names = made.and_then(|made| made[key].as_array());
        let names: Vec<_> = names
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        (names.len() as u64, names.join(", "))
    };
    if let Some(points) = made.and_then(|made| made["points"].as_u64()) {
        message.push_str(&format!(" {} on it can be restored.", backups(points)));
    }
    if let (count @ 1.., names) = named("damaged") {
        message.push_str(&format!(" {} on it cannot: {names}.", backups(count)));
    }
    if let (count @ 1.., names) = named("unchecked") {
        message.push_str(&format!(
            " There was no time to check {}: {names}.",
            backups(count)
        ));
    }
    if !lost.is_empty() {
        message.push_str(&format!(
            " {} had not been copied yet and can only be on the first place: {}.",
            backups(lost.len() as u64),
            lost.join(", ")
        ));
    }
    message
}

fn take_over(host: &dyn Host, id: &str) -> Res<Value> {
    // The action's own time ends after six hours.
    let output = host.run(ENGINE_BIN, &["primary", "use-copy", id], b"", 21_000)?;
    if !output.ok() {
        return Err(store::reason(&output));
    }
    serde_json::from_str(output.stdout.lines().last().unwrap_or_default())
        .map_err(|_| "The engine gave no usable answer about the copy. Check Storage.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;
    use std::cell::Cell;

    #[test]
    fn the_jobs_follow_a_switch_that_a_stop_interrupted() {
        let temp = TempDir::new("takeover-note");
        let path = temp.join("takeover.json");
        let note = Note {
            from: vec!["dst-0a1b2c3d".into(), "local".into()],
            to: "dst-0000000b".into(),
        };
        let write = || fs::write(&path, json!(note).to_string()).unwrap();
        let followed = Cell::new(0);
        let follow = |seen: &Note| {
            assert_eq!(seen, &note);
            followed.set(followed.get() + 1);
            Ok(vec!["20261202-100000_db".to_string()])
        };
        assert_eq!(settle(&path, |_| Ok(true), follow).unwrap(), None);

        // The engine had not switched, so the jobs stay as they are.
        write();
        assert_eq!(settle(&path, |_| Ok(false), follow).unwrap(), None);
        assert!(!path.exists() && followed.get() == 0);

        // Nobody can tell now, or the jobs cannot be saved. Both are for the next try.
        write();
        settle(&path, |_| Err("unreadable".into()), follow).unwrap_err();
        let error = settle(&path, |_| Ok(true), |_| Err("disk full".into())).unwrap_err();
        assert!(
            error.contains("tries again") && error.contains("disk full"),
            "{error}"
        );
        assert!(path.exists() && followed.get() == 0);

        let done = settle(&path, |to| Ok(to == "dst-0000000b"), follow).unwrap();
        assert_eq!(
            done,
            Some(("dst-0000000b".into(), vec!["20261202-100000_db".into()]))
        );
        assert!(!path.exists() && followed.get() == 1);
    }

    #[test]
    fn the_result_says_what_can_be_restored_and_what_cannot() {
        let made = json!({"points":4,"damaged":["20261201-100000_db"],"unchecked":[]});
        assert_eq!(
            describe("Office", Some(&made), &["20261202-100000_db".into()]),
            "Airgap now works from Office, and new backups go there. 4 backups on it can be restored. 1 backup on it cannot: 20261201-100000_db. 1 backup had not been copied yet and can only be on the first place: 20261202-100000_db."
        );
        assert_eq!(
            describe("Office", None, &[]),
            "Airgap now works from Office, and new backups go there."
        );
    }

    #[test]
    fn a_takeover_that_cannot_be_finished_is_said_until_it_is() {
        let temp = TempDir::new("takeover-late");
        let (note, late) = (temp.join("takeover.json"), temp.join("late"));
        let saved = Note {
            from: vec!["local".into()],
            to: "dst-0000000b".into(),
        };
        save(&note, &saved).unwrap();
        let read: Note = serde_json::from_slice(&fs::read(&note).unwrap()).unwrap();
        assert_eq!(read, saved);
        assert_eq!(late_in(&note, &late), None);
        let failed = settle(&note, |_| Ok(true), |_| Err("disk full".into()));
        remember(failed, &late).unwrap_err();
        assert!(late_in(&note, &late).unwrap().contains("disk full"));
        remember(settle(&note, |_| Ok(true), |_| Ok(vec![])), &late).unwrap();
        assert_eq!(late_in(&note, &late), None);
        assert!(!late.exists());
        // One that is left over says nothing about a takeover that is done.
        fs::write(&late, "old").unwrap();
        assert_eq!(late_in(&note, &late), None);
    }
}
