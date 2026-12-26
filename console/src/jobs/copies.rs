//! A job's points on their way to the destinations the job names. The engine puts a point on the
//! list when it makes it and keeps it until it is copied. The retry timer starts the copy here.
use super::batch::{Entry, Point, State};
use super::{IMAGE, Job, Jobs, Res, read};
use crate::{
    cloud::Registry,
    connect::storage::spare::working,
    copies::{self, Attempt, Failed, Last, Owed, Record, Set, load, save},
    destinations,
    enrolled::Enrolled,
    model::Alert,
    serve::random_hex,
    timefmt::{iso, now, stamp},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    path::Path,
    process::Command,
    sync::{Mutex, PoisonError},
};

/// How many points one engine call takes. The next minute takes the rest.
const BATCH: usize = 100;
/// Older sets stay in the destination and in its own listing.
const KEEP_SETS: usize = 1000;
/// Failures in a row before the dashboard raises an alert, about half an hour.
const ALERT_AFTER: u32 = 3;
const NOT_THERE: &str = "This backup was not sent there. Copies begin with the next backup.";
const NO_SINGLE_JOBS: &str =
    "Airgap cannot copy single jobs to Azure. Choose another destination for this job.";

/// The destinations of a job that its points are copied to after a run. `not` has those that get
/// every backup anyway and those that take no copies of single jobs.
fn copied_to<'a>(job: &'a Job, not: &'a BTreeSet<String>) -> impl Iterator<Item = &'a String> {
    job.destinations.iter().filter(|id| {
        destinations::archive_of(id)
            .is_some_and(|archive| !not.contains(*id) && !not.contains(&archive))
    })
}

/// Everything but the destinations that a job's points are copied to. While the archives cannot
/// be read, each of them counts as one, as in `first`.
fn no_copies() -> BTreeSet<String> {
    let mut not = first();
    not.extend(destinations::whole_store_only(
        &Registry::load().unwrap_or_default(),
    ));
    not
}

/// What a backup is written to first: the connected disk or share with the working store, and
/// the archive chosen as primary, which the engine fills itself. While these cannot be read,
/// every destination counts as a copy: a wrong one shows as a failure and is let go later, a
/// missed one would be a copy nobody makes.
pub(super) fn first() -> BTreeSet<String> {
    let working = working(&Enrolled::load().unwrap_or_default());
    let primary = Registry::load().unwrap_or_default().primary;
    working.into_iter().chain(primary).collect()
}

/// How many finished points still wait for their copy to this destination.
pub(super) fn waiting(dir: &Path, destination: &str) -> Res<usize> {
    Ok(copies::read_all(dir)?
        .iter()
        .filter(|record| record.destination == destination)
        .map(|record| record.pending.len())
        .sum())
}

fn targets(job: &Job) -> Vec<String> {
    // Most jobs name nothing, and the retry timer asks every minute.
    if job.destinations.is_empty() {
        return Vec::new();
    }
    copied_to(job, &no_copies()).cloned().collect()
}

/// The point in this server's store that a finished member made. Other kinds of backup are kept
/// by their own service and cannot be copied from here.
pub(super) fn stored(row: &Entry) -> Option<&str> {
    match (&row.state, &row.point) {
        (State::Done, Some(Point::Engine { id } | Point::Native { id } | Point::Media { id })) => {
            Some(id)
        }
        _ => None,
    }
}

/// What the job that this process runs owes. A run handles one job at a time.
static OWED: Mutex<Option<Owed>> = Mutex::new(None);

/// Settles where the points of a run are copied to, before the first one is made. Image exports
/// are kept elsewhere and cannot be copied from here.
pub(super) fn owe(id: &str, job: &Job) {
    let destinations = if id == IMAGE {
        Vec::new()
    } else {
        targets(job)
    };
    *OWED.lock().unwrap_or_else(PoisonError::into_inner) =
        (!destinations.is_empty()).then(|| Owed {
            job: id.into(),
            destinations,
        });
}

/// Every engine command that makes a point gets this. The engine then lists the point for its
/// copies in the same step that makes it.
pub(crate) fn tell(engine: &mut Command) -> Res<()> {
    let owed = OWED.lock().unwrap_or_else(PoisonError::into_inner);
    match &*owed {
        None => engine.env_remove(copies::ENV),
        Some(owed) => engine.env(
            copies::ENV,
            serde_json::to_string(owed).map_err(|e| e.to_string())?,
        ),
    };
    Ok(())
}

pub(super) fn due(dir: &Path, id: &str, job: &Job, t: i64) -> Res<bool> {
    for destination in &targets(job) {
        let record = load(dir, id, destination)?;
        if record.next <= t && planned(&record, t).is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Stops holding points for a job that is gone or no longer names the destination. What was
/// copied stays listed.
pub(super) fn release(dir: &Path, jobs: &Jobs) -> Res<()> {
    let not = no_copies();
    copies::show_all(dir)?;
    let _lock = copies::lock(dir)?;
    for mut record in copies::read_all(dir)? {
        let wanted = jobs
            .get(&record.job)
            .is_some_and(|job| copied_to(job, &not).any(|id| *id == record.destination));
        if !wanted && !record.pending.is_empty() {
            record.pending.clear();
            record.failed.clear();
            record.attempt = None;
            save(dir, &record)?;
        }
    }
    Ok(())
}

/// The points to try now, those that failed before last, so that they never hold up the others.
fn ready(record: &Record, t: i64) -> Vec<String> {
    let (failed, mut ready): (Vec<_>, Vec<_>) =
        (record.pending.iter().cloned()).partition(|name| record.failed.contains_key(name));
    ready.extend(
        failed
            .into_iter()
            .filter(|name| record.failed[name].next <= t),
    );
    ready.truncate(BATCH);
    ready
}

/// The copy to make now: the one whose end is not known yet, or else a new one.
fn planned(record: &Record, t: i64) -> Option<Attempt> {
    let open = record.attempt.clone();
    open.filter(|attempt| attempt.points.iter().any(|p| record.pending.contains(p)))
        .or_else(|| {
            let points = ready(record, t);
            (!points.is_empty()).then(|| Attempt {
                id: format!("{}-{}", stamp(t), random_hex(6)),
                points,
            })
        })
}

/// Five minutes, doubling up to six hours.
fn backoff(attempts: u32) -> i64 {
    (300_i64 << attempts.saturating_sub(1).min(7)).min(6 * 3600)
}

fn names(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|name| name.as_str().map(str::to_owned))
        .collect()
}

#[derive(Deserialize)]
struct Refused {
    point: String,
    reason: String,
}

/// Books one engine answer. Only points this call asked for can leave the list.
fn settle(record: &mut Record, asked: &[String], reply: &Res<Value>, t: i64) -> Res<()> {
    let outcome = reply.clone().and_then(|reply| {
        let of_ours = |key: &str| -> Vec<String> {
            let mut found = names(&reply[key]);
            found.retain(|name| asked.contains(name));
            found
        };
        let (copied, gone) = (of_ours("points"), of_ours("missing"));
        let mut failed: Vec<Refused> = reply
            .get("failed")
            .map_or(Ok(Vec::new()), Vec::deserialize)
            .map_err(|_| "The copy was not confirmed.")?;
        failed.retain(|row| asked.contains(&row.point) && !copied.contains(&row.point));
        match reply["status"].as_str() {
            Some("continues") => {}
            Some("unavailable") => {
                record.attempt = None;
                return Err(
                    "Part of the earlier copy is gone there. Airgap makes a new one.".into(),
                );
            }
            Some("nothing") if !gone.is_empty() || !failed.is_empty() => {}
            Some("online") if !copied.is_empty() => {
                let id = reply["id"].as_str().unwrap_or_default();
                if !crate::validate::name_ok(id, 96) {
                    return Err("The copy did not name its archive set.".to_string());
                }
                if record.attempt.as_ref().is_some_and(|a| a.id != id) {
                    return Err("The copy answered for another archive set.".into());
                }
                record.sets.retain(|set| set.id != id);
                record.sets.push(Set {
                    id: id.into(),
                    created: reply["created"].as_u64().unwrap_or(t.unsigned_abs()),
                    bytes: reply["bytes"].as_u64().unwrap_or(0),
                    points: copied.clone(),
                    locked_until: reply["locked_until"].as_u64(),
                });
                let extra = record.sets.len().saturating_sub(KEEP_SETS);
                record.sets.drain(..extra);
            }
            _ => return Err("The copy was not confirmed.".into()),
        }
        if reply["status"] != "continues" {
            record.attempt = None;
        }
        record
            .pending
            .retain(|name| !copied.contains(name) && !gone.contains(name));
        for row in failed {
            let attempts = record.failed.get(&row.point).map_or(0, |f| f.attempts) + 1;
            let failed = Failed {
                reason: row.reason,
                attempts,
                next: t + backoff(attempts),
            };
            record.failed.insert(row.point, failed);
        }
        // Only what still waits can have failed.
        let pending = &record.pending;
        record.failed.retain(|name, _| pending.contains(name));
        Ok((copied.len(), gone.len()))
    });
    match outcome {
        Ok((copied, gone)) => {
            record.attempts = 0;
            record.next = 0;
            record.last = Some(Last {
                time: t,
                ok: gone == 0,
                message: if gone > 0 {
                    format!(
                        "{gone} recovery point{} not on this server when the copy started.",
                        if gone == 1 { " was" } else { "s were" }
                    )
                } else if copied == 0 {
                    "The copy is still running.".into()
                } else {
                    format!(
                        "Copied {copied} recovery point{}.",
                        if copied == 1 { "" } else { "s" }
                    )
                },
            });
            Ok(())
        }
        Err(message) => {
            record.attempts = record.attempts.saturating_add(1);
            record.next = t + backoff(record.attempts);
            record.last = Some(Last {
                time: t,
                ok: false,
                message: message.clone(),
            });
            Err(message)
        }
    }
}

/// One turn for each destination that is due.
pub(super) fn run(dir: &Path, id: &str, copy: impl Fn(&str, &Attempt) -> Res<Value>) -> Res<()> {
    let job = read()?.remove(id).ok_or("No job definition")?;
    let mut failed = Vec::new();
    for destination in &targets(&job) {
        if let Err(error) = turn(dir, id, destination, &copy) {
            failed.push(format!("{}: {error}", names_of_places()(destination)));
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("Copy failed. {}", failed.join(" / ")))
    }
}

/// Saves which copy is made before anything is sent.
fn begin(dir: &Path, id: &str, destination: &str, t: i64) -> Res<Option<Attempt>> {
    let _lock = copies::lock(dir)?;
    let mut record = load(dir, id, destination)?;
    let Some(attempt) = planned(&record, t).filter(|_| record.next <= t) else {
        return Ok(None);
    };
    if record.attempt.as_ref() != Some(&attempt) {
        record.attempt = Some(attempt.clone());
        save(dir, &record)?;
    }
    Ok(Some(attempt))
}

fn turn(
    dir: &Path,
    id: &str,
    destination: &str,
    copy: impl Fn(&str, &Attempt) -> Res<Value>,
) -> Res<()> {
    let Some(attempt) = begin(dir, id, destination, now())? else {
        return Ok(());
    };
    // No lock is held here: a copy can take an hour and backups go on meanwhile.
    let reply = copy(destination, &attempt);
    let _lock = copies::lock(dir)?;
    let mut latest = load(dir, id, destination)?;
    let outcome = settle(&mut latest, &attempt.points, &reply, now());
    save(dir, &latest)?;
    outcome?;
    match refusals(&latest) {
        Some(why) => Err(why),
        None => Ok(()),
    }
}

/// The points that cannot be copied as they are, with the reason, and what becomes of them.
fn refusals(record: &Record) -> Option<String> {
    const SHOWN: usize = 3;
    let next = record.failed.values().map(|failed| failed.next).min()?;
    let mut said: Vec<_> = (record.failed.iter())
        .take(SHOWN)
        .map(|(name, failed)| format!("{name}: {}", failed.reason))
        .collect();
    if record.failed.len() > SHOWN {
        said.push(format!("and {} more.", record.failed.len() - SHOWN));
    }
    Some(format!(
        "{} could not be copied and stay{} on this server. {} Airgap tries again after {}.",
        match record.failed.len() {
            1 => "One recovery point".into(),
            n => format!("{n} recovery points"),
        },
        if record.failed.len() == 1 { "s" } else { "" },
        said.join(" "),
        iso(next.max(now()))
    ))
}

/// What a person calls each place, by the id a job names.
fn names_of_places() -> impl Fn(&str) -> String {
    let mounts = Enrolled::load().unwrap_or_default().mounts;
    let profiles = Registry::load().unwrap_or_default().profiles;
    move |destination| {
        let archive = || profiles.get(&destinations::archive_of(destination)?);
        (mounts.get(destination).map(|m| m.name.clone()))
            .or_else(|| archive().map(|p| p.name.clone()))
            .unwrap_or_else(|| "a removed destination".into())
    }
}

/// The newest copy of a point at the destination of this record.
fn copy_of<'a>(record: &'a Record, point: &str) -> Option<&'a Set> {
    let mut sets = record.sets.iter().rev();
    sets.find(|set| set.points.iter().any(|name| name == point))
}

/// Adds the copies to a job's latest result. `ok` keeps meaning that the backup itself is good.
pub(super) fn annotate(
    dir: &Path,
    id: &str,
    job: &Job,
    last: &mut Value,
    first: &BTreeSet<String>,
    whole_only: &BTreeSet<String>,
    name: impl Fn(&str) -> String,
) {
    let mut copied_to = copied_to(job, first).peekable();
    if copied_to.peek().is_none() || !last["results"].is_array() {
        return;
    }
    let done: Vec<Entry> = (last["results"].as_array().into_iter().flatten())
        .filter_map(|row| serde_json::from_value(row.clone()).ok())
        .filter(|row: &Entry| row.state == State::Done)
        .collect();
    let points: Vec<_> = done.iter().filter_map(stored).collect();
    let mut message = last["message"].as_str().unwrap_or_default().to_owned();
    let mut rows = Vec::new();
    for destination in copied_to {
        let name = name(destination);
        let mut locked = None;
        let (state, detail, waiting) = match load(dir, id, destination) {
            _ if whole_only.contains(destination) => ("failed", NO_SINGLE_JOBS.into(), 0),
            Err(error) => ("failed", error, 0),
            Ok(record) => {
                let waiting = record.pending.len();
                let own = |name: &String| points.contains(&name.as_str());
                // Only what this run made counts here. The last outcome can be of other backups,
                // whose failures have an alert of their own.
                match points.iter().map(|p| copy_of(&record, p)).collect() {
                    _ if points.is_empty() => continue,
                    Some::<Vec<_>>(sets) => {
                        locked = sets.iter().filter_map(|set| set.locked_until).min();
                        ("copied", String::new(), waiting)
                    }
                    None if record.failed.keys().any(own) => {
                        ("failed", refusals(&record).unwrap_or_default(), waiting)
                    }
                    None if !record.pending.iter().any(own) => {
                        ("absent", NOT_THERE.into(), waiting)
                    }
                    None => match &record.last {
                        Some(last) if record.attempts > 0 => {
                            let again = iso(record.next.max(now()));
                            let why = format!("{} Airgap tries again after {again}.", last.message);
                            ("failed", why, waiting)
                        }
                        _ => ("copying", String::new(), waiting),
                    },
                }
            }
        };
        match state {
            "failed" => message.push_str(&format!(" Copy to {name} failed. {detail}")),
            "copying" => message.push_str(&format!(" Copying to {name}.")),
            "absent" => message.push_str(&format!(" Not copied to {name}. {detail}")),
            _ => {
                message.push_str(&format!(" Copied to {name}."));
                if let Some(until) = locked.and_then(|until| i64::try_from(until).ok()) {
                    let until = iso(until);
                    message.push_str(&format!(" Nobody can delete that copy before {until}."));
                }
            }
        }
        rows.push(json!({"destination":destination,"name":name,"state":state,
            "message":detail,"waiting":waiting,"locked_until":locked}));
    }
    let elsewhere: Vec<_> = (done.iter().filter(|row| stored(row).is_none()))
        .map(|row| row.member.name.clone())
        .collect();
    if !elsewhere.is_empty() {
        message.push_str(&format!(
            " Not copied, because the backup is not kept in this server's store: {}.",
            elsewhere.join(", ")
        ));
    }
    last["copies"] = json!(rows);
    last["not_copied"] = json!(elsewhere);
    last["message"] = json!(message);
}

pub(super) fn describe(id: &str, job: &Job, last: &mut Value) {
    if job.destinations.is_empty() {
        return;
    }
    annotate(
        Path::new(copies::DIR),
        id,
        job,
        last,
        &first(),
        &destinations::whole_store_only(&Registry::load().unwrap_or_default()),
        names_of_places(),
    );
}

pub(super) fn alerts(dir: &Path, id: &str, job: &Job) -> Vec<Alert> {
    let whole_only = destinations::whole_store_only(&Registry::load().unwrap_or_default());
    let mut alerts = never_copied(id, job, &whole_only, names_of_places());
    alerts.extend(late(dir, id, job));
    alerts
}

/// A job saved before its destination was refused goes on without that copy.
fn never_copied(
    id: &str,
    job: &Job,
    whole_only: &BTreeSet<String>,
    name: impl Fn(&str) -> String,
) -> Vec<Alert> {
    let chosen = job.destinations.iter().filter(|d| whole_only.contains(*d));
    chosen
        .map(|destination| Alert {
            level: "bad".into(),
            title: format!("No copy to {} · {}", name(destination), job.name),
            detail: format!("The backups themselves are made. {NO_SINGLE_JOBS}"),
            time: None,
            key: format!("job-copy:{id}:{destination}"),
        })
        .collect()
}

fn late(dir: &Path, id: &str, job: &Job) -> Vec<Alert> {
    targets(job)
        .iter()
        .filter_map(|destination| {
            let (detail, time) = match load(dir, id, destination) {
                Err(error) => (error, None),
                Ok(record) if record.attempts >= ALERT_AFTER && !record.pending.is_empty() => {
                    let last = record.last?;
                    let detail = format!(
                        "The backup itself finished. {} recovery points wait for their copy and stay on this server until then. {}",
                        record.pending.len(),
                        last.message
                    );
                    (detail, Some(last.time))
                }
                Ok(record) if record.failed.values().any(|f| f.attempts >= ALERT_AFTER) => {
                    let detail = format!("The backup itself finished. {}", refusals(&record)?);
                    (detail, Some(record.last?.time))
                }
                Ok(_) => return None,
            };
            Some(Alert {
                level: "bad".into(),
                title: format!(
                    "Copy to {} failed · {}",
                    names_of_places()(destination),
                    job.name
                ),
                detail,
                time,
                key: format!("job-copy:{id}:{destination}"),
            })
        })
        .collect()
}

#[cfg(test)]
#[path = "copies_tests.rs"]
mod tests;
