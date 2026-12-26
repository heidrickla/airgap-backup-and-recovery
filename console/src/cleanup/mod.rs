//! "Clean up old backups": says which systems the jobs still cover, shows what may go, and hands
//! an approved choice to the engine. The engine does the reading and the deleting.

mod keys;
mod survey;

use crate::act::{ActResult, Log};
use crate::alertmail::scrub;
use crate::cleanup_plan::{
    Ctx, DAY, Evidence, Facts, Known, Member, Native, Plan, Queue, Receipt, Record, Stage, Step,
    Task, plan, system_id,
};
use crate::native_point::Lineage;
use crate::paths::{ENGINE_BIN, ENGINE_STATE};
use crate::sources::access::Snapshot;
use crate::timefmt::now;
use crate::validate::Action;
use crate::vmware_identity::VmwareIdentity;
use keys::{DeleteKey, Keep};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::Path;
use std::process::ExitCode;
use zeroize::Zeroizing;

/// Shown for what people did, and as many again for what rules did.
const RECEIPTS: usize = 20;
/// A rule is not turned on with a key that ends sooner than this.
const RULE_KEY: i64 = 180 * DAY;

type Res<T> = Result<T, String>;

/// The tasks that may need a key that deletes, which a person then pastes while they run.
pub fn asks_for_key(task: &Task) -> bool {
    matches!(task, Task::Remove { .. } | Task::Due {} | Task::Rule { .. })
}

fn keeping(t: &Task) -> Keep {
    match t {
        Task::Rule { .. } => Keep::ForRule,
        Task::Remove { keep_key: true, .. } => Keep::UntilGone,
        _ => Keep::ThisRun,
    }
}

/// When the last file goes from each bucket.
fn last<'a>(steps: impl Iterator<Item = &'a Step>) -> BTreeMap<String, i64> {
    let mut out = BTreeMap::new();
    for s in steps {
        let at = out.entry(s.file.bucket.clone()).or_insert(s.at);
        *at = s.at.max(*at);
    }
    out
}

/// The buckets a task needs a pasted key for, where it deletes now and where a key is to be kept,
/// with the seconds a new key has to last. Fails like the engine will when the review no longer
/// holds, before a person types anything.
fn wanted(t: &Task, e: &Evidence, f: &Facts, q: &Queue, now: i64) -> Res<BTreeMap<String, i64>> {
    let keep = keeping(t);
    let mut ends = last(q.records.iter().flat_map(|r| &r.steps));
    let buckets: BTreeSet<String> = match t {
        Task::Remove {
            points,
            digest,
            confirm,
            keep_key,
        } => {
            let p = plan(e, f, now, &points.iter().cloned().collect())?;
            if p.digest != *digest || p.confirm != *confirm {
                return Err("Something changed since you reviewed this. Nothing was deleted. Look at the list again.".into());
            }
            for (bucket, at) in last(p.steps.iter()) {
                let end = ends.entry(bucket).or_insert(at);
                *end = at.max(*end);
            }
            let later = p.buckets(false).into_iter().filter(|_| *keep_key);
            let all = p.buckets(true).into_iter().chain(later);
            all.map(Into::into).collect()
        }
        Task::Due {} => {
            let steps = q.records.iter().flat_map(|r| &r.steps);
            let due = steps.filter(|s| s.at <= now).map(|s| s.file.bucket.clone());
            // A note is there when a rule could not run, which is for want of a key.
            let rules = q.rules.iter().filter(|_| q.rules_note.is_some());
            due.chain(rules.flat_map(|r| rule_buckets(&r.scope, e, f, now).unwrap_or_default()))
                .collect()
        }
        Task::Rule { scope, .. } => rule_buckets(scope, e, f, now)?,
        _ => BTreeSet::new(),
    };
    let keep = match keep {
        // One key does both, so it has to last as long as the rule.
        Keep::UntilGone if !q.rules.is_empty() => Keep::ForRule,
        keep => keep,
    };
    Ok(buckets
        .into_iter()
        .filter_map(|bucket| {
            let last = ends.get(&bucket).copied().unwrap_or(now);
            let until = match keep {
                Keep::ThisRun => now,
                Keep::UntilGone => last.max(now),
                Keep::ForRule => now + RULE_KEY,
            };
            (!serves(q, &bucket, until)).then(|| (bucket, keys::seconds(keep, last, now)))
        })
        .collect())
}

/// Whether the key kept for this bucket still works at `until`. A key a person made has no known
/// end.
fn serves(q: &Queue, bucket: &str, until: i64) -> bool {
    q.kept_keys.contains(bucket) && q.made_keys.get(bucket).is_none_or(|end| *end > until)
}

/// Where a rule deletes. An error for a system no rule may touch, such as one in a job again.
fn rule_buckets(scope: &str, e: &Evidence, f: &Facts, now: i64) -> Res<BTreeSet<String>> {
    let ctx = Ctx::new(e, f, now);
    ctx.rule_name(scope)?;
    let group = ctx.group(scope);
    Ok(ctx
        .all()
        .filter(|at| group.contains(at) || system_id(ctx.key(*at)) == scope)
        .filter_map(|at| e.repos[at.0].bucket.clone())
        .collect())
}

/// How the store names the backups of a system in the inventory. It holds for any way the system
/// is read, so a job that changed its way still covers what it made before.
fn native(source: &Value, object: &Value) -> Native {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let platform = text(&source["platform"]);
    let own = object["original"].as_str().or(object["name"].as_str());
    let own = own.unwrap_or_default().to_owned();
    // A connected server is one system, so its own name is the one it was connected by.
    let label = matches!(platform.as_str(), "server" | "storage").then(|| text(&source["label"]));
    let names = label.into_iter().chain([own]).filter(|n| !n.is_empty());
    let id = text(&object["id"]);
    let lineage = Lineage {
        source: text(&source["id"]),
        instance: source["instance"].as_str().map(Into::into),
        identity: match platform.as_str() {
            "docker" => id.clone(),
            _ => text(&object["identity"]),
        },
        object: id,
        platform,
    };
    let mut n = Native::of(&lineage, names.collect());
    if lineage.platform == "storage" {
        let now = &source["storage"];
        n.slots = [&now["driver"], &now["name"]]
            .map(Value::as_str)
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .map(|parts| parts.join("-"))
            .into_iter()
            .collect();
        n.unknown = n.slots.is_empty();
        let before = source["previous_slots"].as_array().into_iter().flatten();
        n.slots
            .extend(before.filter_map(|s| s.as_str().map(Into::into)));
    }
    // These write under a VM's name or somewhere else, never under a slot nobody can name.
    let elsewhere = matches!(
        object["job_type"].as_str(),
        Some("engine" | "job" | "workstation")
    );
    n.unknown &= !elsewhere && !matches!(lineage.platform.as_str(), "vcenter" | "esxi");
    n
}

/// Every system of a source, also the ones a person took off the list.
fn systems(source: &Value) -> impl Iterator<Item = &Value> {
    let rows = [&source["objects"], &source["removed"]];
    rows.into_iter().filter_map(Value::as_array).flatten()
}

/// What backs systems up without one of the jobs: each gets a name that stands in for a job's.
fn beside_jobs(
    f: &mut Facts,
    infra: &Value,
    programs: &BTreeSet<String>,
    site: Res<Vec<(String, String)>>,
    plans: Res<Vec<(String, BTreeSet<String>)>>,
) {
    let mut add = |job: &str, native: Native| {
        f.members.push(Member {
            name: native.names.first().cloned().unwrap_or_default(),
            job: job.into(),
            native,
            ..Member::default()
        });
    };
    for s in infra["sources"].as_array().into_iter().flatten() {
        let program = s["connection"]
            .as_str()
            .is_some_and(|c| programs.contains(c));
        let vmware = matches!(s["platform"].as_str(), Some("vcenter" | "esxi"));
        for o in systems(s).filter(|_| !vmware) {
            if program {
                add("its own backup program", native(s, o));
            } else if matches!(o["job_type"].as_str(), Some("job" | "workstation")) {
                add("its own backup service", native(s, o));
            }
        }
    }
    match site {
        Ok(rows) => {
            for (name, slot) in rows {
                let slots = BTreeSet::from([slot]);
                add(
                    "the site file",
                    Native {
                        names: vec![name],
                        slots,
                        ..Native::default()
                    },
                );
            }
        }
        Err(_) => add(
            "the site file",
            Native {
                unknown: true,
                ..Native::default()
            },
        ),
    }
    match plans {
        Ok(rows) => {
            for (name, slots) in rows {
                add(
                    &format!("the replica plan {name}"),
                    Native {
                        slots,
                        ..Native::default()
                    },
                );
            }
        }
        Err(why) => {
            f.problem.get_or_insert(why);
        }
    }
}

/// What the inventory and the jobs say about systems, from the documents the page is drawn from.
fn facts(infra: &Value, jobs: &Value) -> Facts {
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let mut f = Facts::default();
    let problem = |f: &mut Facts, why: &str| {
        f.problem.get_or_insert_with(|| why.to_owned());
    };
    for (doc, what) in [
        (infra, "Inventory cannot be read."),
        (jobs, "The jobs cannot be read."),
    ] {
        if !doc["error"].is_null() {
            problem(&mut f, what);
        }
    }
    let identity = |source: &Value, object: &Value| {
        VmwareIdentity::new(
            source["instance"].as_str()?,
            object["id"].as_str()?,
            object["identity"].as_str()?,
        )
    };
    let vmware = |s: &Value| matches!(s["platform"].as_str(), Some("vcenter" | "esxi"));
    let sources = list(&infra["sources"]);
    for s in &sources {
        let rows = systems(s).filter(|o| o["kind"].as_str().is_some_and(crate::sources::is_system));
        f.connected.extend(rows.map(|o| native(s, o)));
    }
    for s in sources.iter().filter(|s| vmware(s)) {
        if s["current"] != true || !s["error"].is_null() {
            f.stale
                .push(s["label"].as_str().unwrap_or("a server").into());
        }
        // Taken off the list is not gone: such a system still exists, perhaps under a new name.
        for o in list(&s["objects"])
            .iter()
            .chain(&list(&s["removed"]))
            .filter(|o| o["kind"] == "vm" || o["kind"] == "template")
        {
            f.known.push(Known {
                name: o["original"]
                    .as_str()
                    .or(o["name"].as_str())
                    .unwrap_or_default()
                    .into(),
                identity: identity(s, o),
            });
        }
    }
    let Some(rows) = jobs["jobs"].as_array() else {
        problem(&mut f, "The jobs cannot be read.");
        return f;
    };
    for row in rows {
        let job = row["name"].as_str().unwrap_or("a job");
        let Some(members) = crate::jobs::workload_members(row) else {
            problem(
                &mut f,
                &format!(
                    "The systems of {job} cannot be worked out. Open Protection jobs and repair it."
                ),
            );
            continue;
        };
        for m in members {
            let server = sources.iter().find(|s| s["id"] == m["source"]);
            let object =
                server.and_then(|s| Some((s, systems(s).find(|o| o["id"] == m["object"])?)));
            let today = object.and_then(|(_, o)| o["original"].as_str().or(o["name"].as_str()));
            let name = m["name"].as_str().or(today).unwrap_or_default();
            let native = match object {
                Some((s, o)) => native(s, o),
                None => Native {
                    source: m["source"].as_str().unwrap_or_default().into(),
                    object: m["object"].as_str().unwrap_or_default().into(),
                    names: vec![name.into()],
                    // The engine's own VM backup goes by the name, also for a VM that is gone.
                    unknown: m["source"] != "unresolved"
                        && server.is_none_or(|s| s["primary"] != true),
                    ..Native::default()
                },
            };
            f.members.push(Member {
                name: name.into(),
                today: today.filter(|t| *t != name).map(Into::into),
                identity: object.and_then(|(s, o)| identity(s, o)),
                job: job.into(),
                vmware: server.is_none_or(vmware),
                native,
            });
        }
    }
    f
}

fn saved_jobs() -> Res<Vec<u8>> {
    match std::fs::read(crate::jobs::FILE) {
        Ok(b) => Ok(b),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(format!("The saved backup jobs cannot be read: {e}")),
    }
}

fn current_facts() -> Res<Facts> {
    let bytes = saved_jobs()?;
    let infra = crate::sources::view();
    let jobs = crate::jobs::view(&infra);
    let mut f = facts(&infra, &jobs);
    match crate::connect::program::computers() {
        Ok(rows) => beside_jobs(
            &mut f,
            &infra,
            &rows.into_iter().map(|(id, _)| id).collect(),
            crate::media::registered(),
            crate::sources::replicas::slots(),
        ),
        Err(why) => {
            f.problem.get_or_insert(why);
        }
    }
    // Half of the answer from before a change and half from after it would be nobody's answer.
    if saved_jobs()? != bytes {
        return Err("A backup job is being changed right now. Try again.".into());
    }
    // An engine job nobody saved yet takes its systems from the site file. An unreadable list
    // there reads as empty, which must not make every system look forgotten.
    let saved = |id: &str| serde_json::from_slice::<Value>(&bytes).is_ok_and(|v| v[id].is_object());
    if !saved("airgap-engine-backup")
        && crate::maintenance::unit_file_exists("airgap-engine-backup")
        && let Err(why) = crate::site::string_list("vms")
    {
        f.problem.get_or_insert(why);
    }
    Ok(f)
}

fn state(name: &str) -> std::path::PathBuf {
    Path::new(ENGINE_STATE).join("cleanup").join(name)
}

fn load<T: serde::de::DeserializeOwned>(name: &str) -> Res<Option<T>> {
    let bytes = match std::fs::read(state(name)) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("The clean-up state cannot be read: {e}")),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| "The clean-up state cannot be read. Choose Check again.".into())
}

fn receipts() -> Vec<Receipt> {
    recent(&std::fs::read_to_string(state("receipts.jsonl")).unwrap_or_default())
}

/// The newest first. A rule that runs every day must not push out what people did, nor they it.
fn recent(text: &str) -> Vec<Receipt> {
    let mut left = [RECEIPTS; 2];
    let lines = text.lines().rev();
    lines
        .filter_map(|l| serde_json::from_str::<Receipt>(l).ok())
        .filter(|r| {
            let left = &mut left[usize::from(r.rule.is_some())];
            let shown = *left > 0;
            *left = left.saturating_sub(1);
            shown
        })
        .collect()
}

pub fn view(now: i64) -> Res<Value> {
    let evidence: Option<Evidence> = load("evidence.json")?;
    let queue: Queue = load("queue.json")?.unwrap_or_default();
    let survey = match &evidence {
        Some(e) => Some(survey::survey(e, &current_facts()?, now)),
        None => None,
    };
    Ok(page(survey, &queue, &receipts(), approved_first()?, now))
}

/// Whether another administrator has to approve a deletion. It then runs later, when nobody is
/// there to paste a key: copies in B2 wait until someone chooses Finish now.
fn approved_first() -> Res<bool> {
    crate::approvals::required(&Action::Cleanup {
        task: Task::Rule {
            scope: String::new(),
            days: 0,
        },
    })
}

/// Version ids and paths stay on the server; the page gets counts, names, sizes and dates.
fn page(
    survey: Option<survey::Survey>,
    q: &Queue,
    receipts: &[Receipt],
    approval: bool,
    now: i64,
) -> Value {
    json!({
        "now": now,
        "survey": survey,
        "approval": approval,
        "kept_keys": q.kept_keys,
        "made_keys": q.made_keys,
        "rules": q.rules,
        "rules_note": q.rules_note,
        "queue": q.records.iter().map(|r| json!({
            "id": r.id, "by": r.by, "at": r.at, "rule": r.rule, "systems": r.systems(),
            "points": r.choices.len(), "next": r.next(), "later": r.later(),
            "freed": r.done.freed(), "kept": r.done.kept, "note": r.note,
            "buckets": r.steps.iter().map(|s| &s.file.bucket).collect::<BTreeSet<_>>(),
        })).collect::<Vec<_>>(),
        "receipts": receipts.iter().map(|r| json!({
            "id": r.id, "by": r.by, "at": r.at, "rule": r.rule, "systems": r.systems,
            "backups": r.backups,
            "files": r.done.removed.len(), "local": r.done.local.len(), "freed": r.freed,
            "kept": r.done.kept, "left": r.left, "proven": r.proven, "note": r.note,
            "cancelled": r.cancelled,
        })).collect::<Vec<_>>(),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    points: BTreeSet<String>,
}

pub fn review(ask: &Review, now: i64) -> Res<Value> {
    let e: Evidence = load("evidence.json")?.ok_or("Choose Check again first.")?;
    let q: Queue = load("queue.json")?.unwrap_or_default();
    let p = plan(&e, &current_facts()?, now, &ask.points)?;
    Ok(reviewed(&p, &q))
}

fn reviewed(p: &Plan, q: &Queue) -> Value {
    let last = last(p.steps.iter());
    json!({
        "digest": p.digest,
        "confirm": p.confirm,
        "sums": p.sums,
        "files": p.steps.iter().filter(|s| s.stage != Stage::Pack).count(),
        "points": p.choices.iter().map(|c| json!({
            "id": c.id, "system": c.system, "kind": c.kind, "time": c.time, "cover": c.cover,
            "here": c.local.is_some(), "at": c.at,
        })).collect::<Vec<_>>(),
        "key_now": p.buckets(true),
        "key_later": p.buckets(false),
        // Kept keys that end before the last of these files may go.
        "key_short": p.buckets(false).into_iter()
            .filter(|b| q.kept_keys.contains(*b) && !serves(q, b, last[*b]))
            .collect::<Vec<_>>(),
    })
}

pub fn summary(t: &Task) -> String {
    match t {
        Task::Scan {} => "look for old backups".into(),
        Task::Remove {
            points, confirm, ..
        } if confirm == "DELETE" => {
            format!("delete {} old backups", points.len())
        }
        Task::Remove {
            points, confirm, ..
        } => {
            format!("delete {} old backups of {confirm}", points.len())
        }
        Task::Due {} => "delete old backups whose locks have ended".into(),
        Task::Cancel { id } => format!("cancel waiting removal {id}"),
        Task::Rule { days, .. } => format!(
            "delete B2 copies older than {days} days from now on, also ones made later, without showing a list first"
        ),
        Task::Unrule { .. } => "stop removing old B2 copies by rule".into(),
        Task::ForgetKey { bucket } => format!("forget the delete key for {bucket}"),
    }
}

pub fn execute(id: &str, by: &str, task: &Task, log: &mut Log, res: &mut ActResult) -> Res<String> {
    let facts = deciding_facts(task, log)?;
    let mut held = keys::Held::default();
    let mut wait = false;
    if asks_for_key(task) {
        let e: Evidence = load("evidence.json")?.ok_or("Choose Check again first.")?;
        let q: Queue = load("queue.json")?.unwrap_or_default();
        let needs = wanted(task, &e, &facts, &q, now())?;
        wait = !matches!(task, Task::Due {}) && approved_first()?;
        if !needs.is_empty() && !wait {
            held = keys::collect(ENGINE_BIN, id, needs, keeping(task), |ask| {
                crate::connect::ask(id, ask, log, res)
            })?;
        }
    }
    let done = carry_out(id, by, task, &held.keys, wait, log);
    // Whatever came of it, a key nobody keeps goes now. An unreadable queue keeps none.
    let kept = load::<Queue>("queue.json")
        .ok()
        .flatten()
        .unwrap_or_default()
        .made_keys;
    match (done, held.give_back(ENGINE_BIN, &kept)) {
        (done, None) => done,
        (Ok(said), Some(left)) => Ok(format!("{said} {left}")),
        (Err(why), Some(left)) => Err(format!("{why} {left}")),
    }
}

fn deciding_facts(task: &Task, log: &mut Log) -> Res<Facts> {
    if !asks_for_key(task) {
        return Ok(Facts::default());
    }
    // Ask the servers themselves who exists, right before anything is deleted.
    fresh_inventory(log);
    current_facts()
}

fn carry_out(
    id: &str,
    by: &str,
    task: &Task,
    keys: &[DeleteKey],
    wait: bool,
    log: &mut Log,
) -> Res<String> {
    let ask = json!({
        "id": id, "by": by, "task": task, "wait": wait,
        "keys": keys.iter().map(|k| json!({"id": *k.id, "key": *k.key, "expires": k.expires})).collect::<Vec<_>>(),
    });
    let secrets: Vec<String> = keys.iter().map(|k| k.key.to_string()).collect();
    let run = || match engine(&ask, &secrets, log) {
        Ok(said) => Ok(scrub(&said, &secrets)),
        Err(e) => Err(scrub(&e, &secrets)),
    };
    followed(asks_for_key(task), run, || {
        crate::timers::switch("airgap-cleanup.timer", true)
    })
}

/// Runs a task with the hourly check that finishes what it leaves. The package turns no timer on
/// by itself, and a run can fail or stop anywhere after it has queued something, so the check is
/// on before the run. It stays on: it leaves at once when nothing waits, and turning it off here
/// could strand what another request queues at that moment.
fn followed(
    queues: bool,
    run: impl FnOnce() -> Res<String>,
    turn_on: impl FnOnce() -> Res<()>,
) -> Res<String> {
    if queues {
        turn_on().map_err(|e| {
            format!("Nothing was deleted: the hourly check that finishes a clean-up could not be turned on. {e}")
        })?;
    }
    run()
}

fn fresh_inventory(log: &mut Log) {
    let infra = crate::sources::view();
    let ids: BTreeSet<&str> = infra["sources"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| matches!(s["platform"].as_str(), Some("vcenter" | "esxi")))
        .filter_map(|s| s["id"].as_str())
        .collect();
    // A server that does not answer keeps its old list, which then counts as out of date.
    if !ids.is_empty()
        && let Err(e) = Snapshot::refresh(&ids)
    {
        log.line(&format!("Inventory was not refreshed: {e}"));
    }
}

fn engine(ask: &Value, secrets: &[String], log: &mut Log) -> Res<String> {
    let input = Zeroizing::new(serde_json::to_vec(ask).map_err(|e| e.to_string())?);
    let mut said = None;
    let mut c = crate::sys::cmd(ENGINE_BIN)?;
    crate::act::stream_input(c.arg("old-backups"), Some(&input), log, secrets, |line| {
        if let Some(s) = line.strip_prefix("cleanup: ") {
            said = Some(s.to_owned());
        }
    })?;
    said.ok_or_else(|| "The engine did not say what it did. Look at the log.".into())
}

/// `cleanup-facts`: what the engine asks before it deletes anything, on stdout.
pub fn tell_facts() -> ExitCode {
    match current_facts().and_then(|f| serde_json::to_string(&f).map_err(|e| e.to_string())) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

/// `airgap-cleanup.timer`: files whose own lock ended, then the standing rules. Leaves at once
/// unless a person approved something and kept a key for it.
pub fn due() -> ExitCode {
    let run = || -> Res<()> {
        let Some(q) = load::<Queue>("queue.json")? else {
            return Ok(());
        };
        let here = q.records.iter().any(|r| {
            r.untold()
                || r.choices
                    .iter()
                    .any(|c| c.local.is_some_and(|t| t <= now()))
        });
        // A rule without a key still runs: the engine then notes that it needs one.
        if !q.due(now()) || q.kept_keys.is_empty() && !here && q.rules.is_empty() {
            return Ok(());
        }
        let id = format!("timer-{}", crate::timefmt::stamp(now()));
        let mut log = Log::journal();
        let task = Task::Due {};
        deciding_facts(&task, &mut log)?;
        // Nobody is there to paste a key, so only the kept ones are used.
        carry_out(&id, "schedule", &task, &[], false, &mut log).map(|_| ())
    };
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("cleanup: {e}");
            ExitCode::FAILURE
        }
    }
}

/// A reminder for removals a person has to finish, because no key was kept for them.
pub fn alerts(now: i64) -> Vec<crate::model::Alert> {
    load::<Queue>("queue.json")
        .ok()
        .flatten()
        .map_or_else(Vec::new, |q| reminders(&q, now))
}

fn reminders(q: &Queue, now: i64) -> Vec<crate::model::Alert> {
    let ready = |r: &Record, by: i64, kept: bool| {
        r.steps
            .iter()
            .any(|s| s.at <= by && q.kept_keys.contains(&s.file.bucket) == kept)
    };
    let names = |r: &Record| r.systems().into_iter().collect::<Vec<_>>().join(", ");
    let mut out: Vec<_> = q
        .records
        .iter()
        .filter_map(|r| {
            let (title, detail) = if ready(r, now, false) {
                (
                    "Old backups are ready to be removed",
                    format!("The locks on old backups of {} have ended. Open Clean up and choose Finish now. It asks for your Backblaze key.", names(r)),
                )
            } else if ready(r, now - 86_400, true) {
                (
                    "Old backups were not removed on time",
                    format!("Old backups of {} should have been removed by now. Open Clean up to see why they wait.", names(r)),
                )
            } else {
                return None;
            };
            Some(crate::model::Alert {
                level: "warn".into(),
                title: title.into(),
                detail,
                time: r.next(),
                key: format!("cleanup:{}", r.id),
            })
        })
        .collect();
    if let Some(note) = &q.rules_note {
        out.push(crate::model::Alert {
            level: "warn".into(),
            title: "A clean-up rule could not run".into(),
            detail: note.clone(),
            time: q.rules_checked,
            key: "cleanup:rules".into(),
        });
    }
    out
}

#[cfg(test)]
mod tests;
