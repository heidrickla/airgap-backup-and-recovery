//! One button: back up this system to that destination, now and on a schedule. The page
//! shows the plan this module makes, and the action carries out that same plan or refuses
//! when anything it was based on has changed.
use super::*;
use crate::{
    cloud,
    connect::storage::{flow, host::Server as HostServer, store},
    enrolled::{Enrolled, Mount, MountSource},
    plan::{self, Busy, Destination, Keeps, Kind, Local, Method, Progress, Role, Server, Step},
    repository,
    sources::systems::{Binding, Known},
};
use serde::Deserializer;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Protect {
    pub source: String,
    pub object: String,
    pub destination: String,
    /// `source|object|method`, since a machine reached in two ways has methods on both.
    pub method: String,
    /// `null` runs it only when a person asks. A request that leaves it out is refused, so
    /// a missing field can never switch the nightly backup off.
    #[serde(deserialize_with = "explicit")]
    pub schedule: Option<Schedule>,
    pub revision: String,
}

fn explicit<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Schedule>, D::Error> {
    Option::deserialize(d)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    source: String,
    object: String,
    #[serde(default)]
    destination: String,
    /// The way the person chose under Change how, as `source|object|method`.
    #[serde(default)]
    method: String,
}

fn own_id(source: &str, object: &str) -> String {
    format!(
        "airgap-job@{}",
        &digest(&json!(["protect", source, object]))[..16]
    )
}

/// Whether this page made `job` for one system and it still backs up nothing else. A job that
/// was moved to another way to read its system is known by `systems`.
pub(super) fn made_for_one(id: &str, job: &Job, systems: &[Known]) -> bool {
    let [m] = &job.members[..] else { return false };
    let reached = systems
        .iter()
        .filter(|k| k.is(&m.source, &m.object))
        .flat_map(|k| &k.reached);
    job.rules.is_empty()
        && (own_id(&m.source, &m.object) == id
            || reached.into_iter().any(|(s, o)| own_id(s, o) == id))
}

/// The job this page made for a system, wherever the system was reached from then.
enum Own<'a> {
    New(String),
    Made(String, &'a Job),
    /// Somebody gave it other systems too in Jobs, so it is no longer this system's job.
    Shared(&'a Job),
}

fn own<'a>(jobs: &'a Jobs, known: &Known) -> Own<'a> {
    let mut shared = None;
    for (source, object) in &known.reached {
        let id = own_id(source, object);
        if let Some(job) = jobs.get(&id) {
            match &job.members[..] {
                [m] if job.rules.is_empty() && known.is(&m.source, &m.object) => {
                    return Own::Made(id, job);
                }
                _ => shared = shared.or(Some(job)),
            }
        }
    }
    match shared {
        Some(job) => Own::Shared(job),
        None => {
            let (source, object) = &known.reached[0];
            Own::New(own_id(source, object))
        }
    }
}

/// Everything a plan is made from, read once.
struct Facts {
    systems: Vec<Known>,
    jobs: Jobs,
    /// The systems each job backs up now, by job id, or why that is not known.
    members: BTreeMap<String, Res<Vec<Member>>>,
    destinations: Vec<Destination>,
    disks: Vec<Local>,
    /// The destinations a job's backups can be copied to when it finishes.
    copies: BTreeSet<String>,
    keeps: Keeps,
    /// What a person connected in the Console.
    enrolled: Enrolled,
    /// The Inventory entries behind each connected system.
    sources: BTreeMap<String, Vec<String>>,
}

/// Whether each job runs, and its last result.
type Runs = BTreeMap<String, (bool, Value)>;

impl Facts {
    fn read() -> Res<Self> {
        let enrolled = crate::connect::registry::read()?;
        let mounted = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        let snapshot = access::Snapshot::read()?;
        let mut systems = snapshot.systems();
        for known in &mut systems {
            known.connected(&enrolled);
        }
        let jobs = definitions(&read()?, &snapshot.coverage_inventory());
        let members = jobs
            .iter()
            .map(|(id, job)| (id.clone(), cached_members(job)))
            .collect();
        let registry = cloud::Registry::load()?;
        let mut sources = BTreeMap::new();
        for id in enrolled.sources.keys() {
            let behind = sources::using(id)?.into_iter().map(|(source, _)| source);
            sources.insert(id.clone(), behind.collect());
        }
        Ok(Self {
            systems,
            members,
            jobs,
            copies: takes_copies(&registry, &enrolled, &copies::first()),
            destinations: destinations(&registry, &repository::choices()?, &enrolled, &mounted),
            disks: store::places()?,
            sources,
            enrolled,
            keeps: keeps(),
        })
    }

    fn system(&self, source: &str, object: &str) -> Res<&Known> {
        self.systems
            .iter()
            .find(|k| k.is(source, object))
            .ok_or_else(|| "That system is no longer in Inventory. Choose it again.".into())
    }

    /// The other jobs that already back this system up.
    fn others(&self, known: &Known) -> Vec<(&str, &Job)> {
        let own = match own(&self.jobs, known) {
            Own::Made(id, _) => id,
            _ => String::new(),
        };
        self.jobs
            .iter()
            .filter(|(id, _)| **id != own)
            .filter(|(id, _)| {
                (self.members[*id].iter().flatten()).any(|m| known.is(&m.source, &m.object))
            })
            .map(|(id, job)| (id.as_str(), job))
            .collect()
    }

    /// A job whose rules could choose this system while nobody can tell whether they do.
    fn unclear(&self, known: &Known) -> Option<(&Job, &str)> {
        self.jobs.iter().find_map(|(id, job)| {
            let why = self.members[id].as_ref().err()?;
            let reached = |source: &str| known.reached.iter().any(|(s, _)| s == source);
            (job.rules.iter().any(|r| reached(&r.source))
                || job.members.iter().any(|m| known.is(&m.source, &m.object)))
            .then_some((job, why.as_str()))
        })
    }

    /// The jobs that stop a connected system from being removed.
    fn using(&self, connection: &str) -> Vec<Value> {
        let sources = self.sources.get(connection).map_or(&[][..], Vec::as_slice);
        (self.jobs.iter())
            .filter(|(_, job)| sources.iter().any(|s| uses(job, s)))
            .map(|(id, job)| {
                json!({"id":id,"name":job.name,
                    "only_this":made_for_one(id, job, &self.systems)})
            })
            .collect()
    }

    fn working(&self) -> Option<&Destination> {
        self.destinations.iter().find(|d| d.role == Role::Working)
    }
}

/// What a person can choose to back up and where, and how the last backups went.
pub(crate) fn start() -> Res<Value> {
    let facts = Facts::read()?;
    let runs = (facts.jobs.keys())
        .map(|id| (id.clone(), runner::status(id)))
        .collect();
    Ok(start_view(&facts, &runs))
}

/// How a job's last or current run went for one system. A job that has not backed it up yet
/// has no answer.
fn state_in((running, last): &(bool, Value), known: &Known) -> Option<&'static str> {
    let row = last["results"].as_array()?.iter().find(|row| {
        let of = |key: &str| row["member"][key].as_str().unwrap_or_default();
        known.is(of("source"), of("object"))
    })?;
    let state = row["state"].as_str()?;
    run_state(*running && matches!(state, "waiting" | "running"), state)
}

fn start_view(facts: &Facts, runs: &Runs) -> Value {
    let systems: Vec<_> = facts
        .systems
        .iter()
        .map(|k| {
            let best = plan::rank(&k.plan).into_iter().next();
            let own = match own(&facts.jobs, k) {
                Own::Made(id, job) => {
                    let (running, last) = &runs[&id];
                    json!({"id":id,"name":job.name,"run":run_view(*running, last, None)})
                }
                _ => Value::Null,
            };
            let others = facts.others(k);
            let in_jobs = (others.iter())
                .map(|(id, j)| json!({"name":j.name,"state":state_in(&runs[*id], k)}));
            json!({
                "source":k.plan.source, "object":k.plan.object, "name":k.plan.name,
                "kind":k.kind, "from":k.label, "address":k.address, "running":k.plan.running,
                "bytes":k.plan.bytes, "note":k.note, "connections":k.connections,
                "ready":best.as_ref().is_some_and(|m| m.ready),
                "by_itself":best.as_ref().is_some_and(|m| m.by_itself),
                "missing":best.and_then(|m| m.missing),
                "job":own,
                "in_jobs":in_jobs.collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({"systems":systems,"destinations":facts.destinations,"keeps":facts.keeps.text(),
        "connected":connected(facts), "revision":facts.enrolled.revision})
}

/// What can be changed or removed again on the page.
fn connected(facts: &Facts) -> Value {
    let enrolled = &facts.enrolled;
    let systems = enrolled.sources.iter().map(|(id, s)| {
        let platform = s.profile["platform"].as_str().unwrap_or_default();
        json!({
            "id":id, "name":s.name, "address":s.profile["address"],
            "kind":if platform == "server" { "linux" } else { platform },
            "often_off":s.profile["often_off"] == true,
            "program":s.profile["program"]["destination"].as_str().is_some(),
            "jobs":facts.using(id),
        })
    });
    let mounts = enrolled.mounts.iter().map(|(id, m)| {
        let lost = instead_of(facts, id);
        let uncopied = lost.and_then(|_| copies::waiting(Path::new(crate::copies::DIR), id).ok());
        // Before anyone agrees to it: from then on restores are prepared on that share.
        let open = lost
            .and_then(|_| flow::known(id, m).ok())
            .and_then(|m| flow::disclosure(m.kind));
        json!({"id":id,"name":m.name,"kind":mount_kind(m),"instead_of":lost,"uncopied":uncopied,
            "open":open})
    });
    let clouds =
        (enrolled.clouds.iter()).map(|(id, c)| json!({"id":id,"name":c.name,"kind":Kind::Cloud}));
    json!({
        "systems":systems.collect::<Vec<_>>(),
        "places":mounts.chain(clouds).collect::<Vec<_>>(),
    })
}

/// The first place, when it cannot be used and the copies on this one could replace it.
fn instead_of<'a>(facts: &'a Facts, id: &str) -> Option<&'a str> {
    let place = facts.destinations.iter().find(|d| d.id == id)?;
    facts
        .working()
        .filter(|working| working.issue.is_some() && working.id != id)
        .filter(|_| place.kind != Kind::Cloud && place.issue.is_none() && facts.copies.contains(id))
        .map(|working| working.name.as_str())
}

/// The plan for one system and one destination, with the job it belongs to.
pub(crate) fn preview(q: &Query) -> Res<Value> {
    let facts = Facts::read()?;
    let timers = facts
        .jobs
        .keys()
        .map(|id| (id.clone(), timers::view(id)))
        .collect();
    let known = facts.system(&q.source, &q.object)?;
    let made = compose(&facts, known, &q.destination, &q.method, &timers)?;
    let mut view = made.view;
    if let Own::Made(id, job) = own(&facts.jobs, known) {
        let timer = &timers[&id];
        let (running, mut last) = runner::status(&id);
        copies::describe(&id, job, &mut last);
        view["job"] = json!({
            "id":id, "name":job.name, "schedule":timer["schedule"],
            "enabled":timer["enabled"], "next":timer["next"],
            "run":run_view(running, &last, running.then(|| runner::stored(&id)).flatten()),
        });
    }
    Ok(view)
}

/// Only `done` means that a verified backup was made.
fn run_state(running: bool, state: &str) -> Option<&'static str> {
    Some(match (running, state) {
        (true, "waiting" | "") => "starting",
        (true, _) => "running",
        (false, "done") => "done",
        // The system accepted the request and reports back by itself.
        (false, "queued" | "waiting") => "sent",
        (false, "") => return None,
        (false, _) => "failed",
    })
}

/// The last or current run of this system's job.
fn run_view(running: bool, last: &Value, stored: Option<u64>) -> Value {
    let row = &last["results"][0];
    let failed = (last["ok"] == false).then_some("failed");
    let Some(state) = run_state(running, row["state"].as_str().unwrap_or_default()).or(failed)
    else {
        return Value::Null;
    };
    let started = row["attempt"]
        .as_i64()
        .filter(|t| *t > 0)
        .or_else(|| last["started"].as_i64());
    json!({
        "state":state, "started":started, "batch":last["started"],
        "finished":(!running).then(|| &last["time"]),
        "message":row["message"].as_str().or_else(|| last["message"].as_str()),
        "stored_bytes":stored.filter(|b| *b > 0),
        "copies":(!running).then(|| &last["copies"]),
    })
}

struct Made<'a> {
    view: Value,
    ready: bool,
    revision: String,
    method: Option<Method>,
    binding: Option<&'a Binding>,
}

fn blocked(text: impl Into<String>, fix: &str) -> Step {
    plan::step(Progress::Needed, text, Some(fix))
}

fn compose<'a>(
    facts: &Facts,
    known: &'a Known,
    destination: &str,
    choice: &str,
    timers: &BTreeMap<String, Value>,
) -> Res<Made<'a>> {
    let own = own(&facts.jobs, known);
    let others = facts.others(known);
    let name = &known.plan.name;

    // Every job of a system uses the way that is chosen for it in Inventory. Choosing
    // another way here would silently change those jobs too.
    let mut system = known.plan.clone();
    let unclear = facts.unclear(known);
    let keep = match (others.first(), unclear) {
        (Some((_, other)), _) => Some((
            format!("The job “{}” backs up {name} another way.", other.name),
            "Take the system out of that job first, or keep the way it uses.".to_string(),
        )),
        (None, Some((job, why))) => Some((
            format!(
                "Airgap cannot tell whether the job “{}” also backs up {name}, and this would change how it does.",
                job.name
            ),
            format!("Keep the way that is used now, or open Jobs and repair that job. {why}"),
        )),
        _ => None,
    };
    if let Some((missing, fix)) = keep {
        for offer in &mut system.offers {
            let in_use = known.bindings.iter().find(|b| {
                b.member.source == offer.source && b.member.object == offer.object && b.assigned
            });
            if in_use.is_some_and(|b| b.method != offer.method) {
                offer.state = plan::State::Needs {
                    missing: missing.clone(),
                    fix: fix.clone(),
                };
            }
        }
    }
    let mut methods = plan::rank(&system);
    let key = |m: &Method| format!("{}|{}|{}", m.source, m.object, m.method);
    let wanted = if !choice.is_empty() {
        Some(
            methods
                .iter()
                .position(|m| key(m) == choice)
                .ok_or("That way to back it up is no longer available. Choose again.")?,
        )
    } else if let Own::Made(_, job) = &own {
        // A second visit starts from what the job does now, not from a new best guess.
        let member = &job.members[0];
        methods.iter().position(|m| {
            m.source == member.source
                && m.object == member.object
                && known.binding(m).is_some_and(|b| b.assigned)
        })
    } else {
        None
    };
    let method = (!methods.is_empty()).then(|| methods.remove(wanted.unwrap_or(0)));
    let binding = method.as_ref().and_then(|m| known.binding(m));

    let mut steps = vec![];
    match (&method, binding) {
        (None, _) => steps.push(blocked(
            format!("Airgap does not know how to read {name}."),
            "Choose Add a system and enter its address with a login.",
        )),
        (Some(m), _) if m.install => {
            // The program sends straight to a bucket, with a key of its own.
            steps.push(if facts.enrolled.clouds.contains_key(destination) {
                plan::install_step(name)
            } else {
                blocked(
                    "This computer is often off, so a program on it sends the backups straight to Backblaze B2.",
                    "Choose a Backblaze B2 place that you added on this page, or add one now.",
                )
            });
        }
        (Some(m), _) if m.by_itself => {
            let to = known
                .program
                .as_ref()
                .and_then(|id| facts.enrolled.clouds.get(id));
            let to = to.map_or("Backblaze B2", |c| &c.name);
            steps.push(plan::step(
                Progress::Done,
                format!("{name} backs itself up. Airgap's program on it sends its backups to {to} every day."),
                None,
            ));
        }
        (Some(m), _) if !m.ready => steps.push(blocked(
            m.missing.clone().unwrap_or_default(),
            m.fix.as_deref().unwrap_or_default(),
        )),
        (Some(_), None) => steps.push(blocked(
            format!("Airgap has no access to {name} yet."),
            "Choose Add a system and enter its address with a login.",
        )),
        (Some(_), Some(b)) if b.checked => steps.push(plan::step(
            Progress::Done,
            format!("Airgap can read {name}."),
            None,
        )),
        (Some(_), Some(_)) => steps.push(plan::step(
            Progress::Next,
            format!("Airgap checks that it can read {name} before it starts."),
            None,
        )),
    }

    let elsewhere = method.as_ref().and_then(|m| m.lands_elsewhere);
    let target = facts.destinations.iter().find(|d| d.id == destination);
    let mut copies = vec![];
    if let Some(text) = elsewhere {
        steps.push(plan::step(Progress::Note, text, None));
    } else if let Some(target) = target {
        let server = Server {
            working: facts.working(),
            disks: &facts.disks,
            copies: facts.copies.contains(destination),
        };
        let (places, more) = plan::storage(&server, target, &system);
        copies = places;
        steps.extend(more);
        if target.role == Role::Working
            && let Some(copy) =
                (facts.destinations.iter()).find(|d| instead_of(facts, &d.id).is_some())
        {
            steps.push(plan::step(
                Progress::Note,
                format!(
                    "If {} is gone for good, choose {}. It holds copies, and Airgap can go on with them.",
                    target.name, copy.name
                ),
                None,
            ));
        }
        if let Some(lost) = instead_of(facts, destination) {
            steps.push(Step {
                run: Some("use-copy"),
                ..plan::step(
                    Progress::Note,
                    format!(
                        "If {lost} is gone for good, Airgap can go on with the copy on {}.",
                        target.name
                    ),
                    None,
                )
            });
        }
    } else if !destination.is_empty() {
        return Err("That destination is no longer available. Choose another one.".into());
    }

    let own_timer = match &own {
        Own::Made(id, _) => timers.get(id),
        _ => None,
    };
    match &own {
        Own::Shared(job) => steps.push(blocked(
            format!(
                "The job “{}” started here and now backs up other systems too.",
                job.name
            ),
            "Open Jobs to run or change it.",
        )),
        _ if !others.is_empty() => {
            let names: Vec<_> = others
                .iter()
                .map(|(_, j)| format!("“{}”", j.name))
                .collect();
            steps.push(plan::step(
                Progress::Note,
                format!("{name} is also in {}.", names.join(" and ")),
                Some("Back up now makes an extra copy and leaves that as it is."),
            ));
        }
        _ => {}
    }
    if let Own::New(id) = &own
        && let Err(why) = admit(&facts.jobs, id)
    {
        steps.push(blocked(why, "Open Jobs and remove one you do not need."));
    }
    if let Some((job, _)) = unclear {
        steps.push(plan::step(
            Progress::Note,
            format!(
                "Airgap cannot tell right now whether the job “{}” also backs up {name}.",
                job.name
            ),
            None,
        ));
    }

    let estimate = plan::estimate(system.bytes);
    let schedule = match own_timer {
        Some(timer) if timer["enabled"] == true => timer["schedule"].clone(),
        Some(_) => Value::Null,
        None if !others.is_empty() => Value::Null,
        None => {
            let minutes = estimate
                .as_ref()
                .map_or(60, |e| (e.seconds / 60).clamp(30, 240) as u16);
            json!(plan::quiet(&busy(timers), minutes))
        }
    };

    let revision = digest(&json!([
        "protect",
        known
            .bindings
            .iter()
            .map(|b| json!([b.member, b.method, b.revision, b.assigned]))
            .collect::<Vec<_>>(),
        match &own {
            Own::Made(id, job) => json!(revision(id, job, &timers[id])),
            Own::New(id) => json!(id),
            Own::Shared(job) => json!(job),
        },
        others.iter().map(|(id, _)| id).collect::<Vec<_>>(),
        facts.working().map(|d| &d.id),
        // The plan names this disk, so another one needs another look.
        first_store(facts, target, elsewhere.is_some())
            .and_then(|()| plan::working_copy(&facts.disks, system.bytes))
            .map(|d| &d.mount),
    ]));

    let by_itself = method.as_ref().is_some_and(|m| m.by_itself);
    let ready = !by_itself
        && !steps.iter().any(|s| s.state == Progress::Needed)
        && (elsewhere.is_some() || target.is_some());
    let keeps = if elsewhere.is_some() {
        "The place it goes to decides how long copies are kept.".into()
    } else {
        facts.keeps.text()
    };
    let view = json!({
        "system":{"source":known.plan.source,"object":known.plan.object,"name":name,
            "kind":known.kind,"note":known.note},
        "destination":target,
        "ready":ready,
        "method":method,
        "why":method.as_ref().map(|m| m.why),
        "steps":steps,
        "alternatives":methods,
        "copies":copies,
        "schedule":schedule,
        "keeps":keeps,
        "estimate":estimate,
        "not_covered":method.as_ref().map_or(&[][..], |m| m.not_covered),
        "revision":revision,
        "job":null,
    });
    Ok(Made {
        view,
        ready,
        revision,
        method,
        binding,
    })
}

/// Set when Airgap has to make the working copy's store before this backup can start.
fn first_store(facts: &Facts, target: Option<&Destination>, elsewhere: bool) -> Option<()> {
    (!elsewhere
        && facts.working().is_none()
        && target.is_some_and(|d| d.kind == Kind::Cloud && facts.copies.contains(&d.id)))
    .then_some(())
}

fn takes_copies(
    registry: &cloud::Registry,
    enrolled: &Enrolled,
    first: &BTreeSet<String>,
) -> BTreeSet<String> {
    let archives = registry.profiles.iter().filter(|(_, p)| p.is_b2());
    archives
        .map(|(id, _)| id)
        .chain(enrolled.clouds.keys())
        .chain(enrolled.mounts.keys().filter(|id| !first.contains(*id)))
        .cloned()
        .collect()
}

/// When the other jobs start, from systemd's own answer, which it gives in local time.
fn busy(timers: &BTreeMap<String, Value>) -> Vec<Busy> {
    let mut busy = vec![];
    for timer in timers.values().filter(|t| t["enabled"] == true) {
        let Some(start) = timer["next"].as_str().and_then(minute_of_day) else {
            continue;
        };
        let every = timer["schedule"]["every_hours"].as_u64().unwrap_or(0) as u16;
        let starts = 24u16.checked_div(every).unwrap_or(1);
        for n in 0..starts {
            busy.push(Busy {
                start: (start + n * every * 60) % 1440,
                minutes: 60,
            });
        }
    }
    busy
}

/// `Sat 2026-12-26 02:00:00 CST` to minutes after midnight.
fn minute_of_day(next: &str) -> Option<u16> {
    let time = next.split_whitespace().find(|part| part.contains(':'))?;
    let mut parts = time.split(':');
    let hour: u16 = parts.next()?.parse().ok()?;
    let minute: u16 = parts.next()?.parse().ok()?;
    (hour < 24 && minute < 60).then_some(hour * 60 + minute)
}

const UNREACHABLE: &str = "Check that it is switched on and connected, then try again.";

/// `mounted` is the text of `/proc/self/mountinfo`.
fn destinations(
    registry: &cloud::Registry,
    network: &Value,
    enrolled: &Enrolled,
    mounted: &str,
) -> Vec<Destination> {
    let current = network["current"].as_str().unwrap_or_default();
    let primary = registry.primary.as_deref();
    let mut all = vec![];
    let mut first = None;
    let mut placed = BTreeSet::new();
    let mut machines: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for t in network["targets"].as_array().into_iter().flatten() {
        let id = t["id"].as_str().unwrap_or_default();
        let live = id == current;
        // The local place is always reported. Without a store there is nothing to choose, and
        // Add a destination is the way to get one. Once a store was made there, an empty folder
        // means that its disk is away.
        let made = live && network["selected"] == true;
        if id == repository::LOCAL_ID
            && t["available"] != true
            && !made
            && !matches!(
                repository::unused_store(Path::new(repository::DEFAULT_ROOT)),
                Ok(false)
            )
        {
            continue;
        }
        let path = t["path"].as_str().unwrap_or_default();
        // A disk or share a person connected goes by the name they know.
        let own = enrolled
            .mounts
            .iter()
            .find(|(_, m)| Path::new(path).starts_with(&m.path));
        placed.extend(own.map(|(id, _)| id));
        let local = t["kind"] == "local";
        let name = match own {
            Some((_, mount)) => mount.name.clone(),
            None if local => "The backup disk in this server".into(),
            None => t["label"].as_str().unwrap_or("Network share").into(),
        };
        let issue = if t["available"] != true {
            Some(UNREACHABLE.to_string())
        } else if live && local && matches!(repository::unused_store(Path::new(path)), Ok(true)) {
            Some("It is empty and not set up yet. Choose Add a destination and pick it.".into())
        } else {
            None
        };
        // Backups for a cloud place are written here first, and copied from here.
        if live && primary.is_some() {
            first = Some((name, issue));
            continue;
        }
        all.push(Destination {
            id: own.map_or(id, |(id, _)| id).into(),
            name,
            kind: match own {
                Some((_, mount)) => mount_kind(mount),
                None if local || t["kind"] == "disk" => Kind::Disk,
                None => Kind::Share,
            },
            role: if live { Role::Working } else { Role::Other },
            free_bytes: (live && issue.is_none() && network["capacity"]["error"].is_null())
                .then(|| network["capacity"]["usable_bytes"].as_u64())
                .flatten(),
            first: None,
            beside: None,
            issue,
        });
        let on = machine(own.map(|(_, m)| m), Path::new(path), mounted);
        machines.insert(own.map_or(id, |(id, _)| id).into(), on);
    }
    for (id, mount) in enrolled
        .mounts
        .iter()
        .filter(|(id, _)| !placed.contains(id))
    {
        let there = mount_points(mounted).any(|p| Path::new(p) == mount.path);
        all.push(Destination {
            id: id.clone(),
            name: mount.name.clone(),
            kind: mount_kind(mount),
            role: Role::Other,
            first: None,
            beside: None,
            issue: (!there).then(|| UNREACHABLE.into()),
            free_bytes: None,
        });
        machines.insert(id.clone(), machine(Some(mount), &mount.path, mounted));
    }
    let working = all.iter().find(|d| d.role == Role::Working);
    if let Some((id, name)) = working.map(|d| (d.id.clone(), d.name.clone())) {
        for d in all.iter_mut().filter(|d| d.id != id) {
            let shared = !machines[&d.id].is_disjoint(&machines[&id]);
            d.beside = shared.then(|| name.clone());
        }
    }
    let mut clouds = enrolled.clouds.clone();
    for (id, profile) in &registry.profiles {
        // A connected cloud and the archive that was made for it are one place to a person.
        let own = clouds.contains_key(&profile.connection)
            && crate::destinations::archive_of(&profile.connection).as_ref() == Some(id);
        if own {
            clouds.remove(&profile.connection);
        }
        let working = primary == Some(id);
        let (first, issue) = first.take_if(|_| working).unzip();
        all.push(Destination {
            id: if own { &profile.connection } else { id }.clone(),
            name: profile.name.clone(),
            kind: Kind::Cloud,
            role: if working { Role::Working } else { Role::Other },
            issue: issue.flatten().map(|why: String| {
                format!(
                    "Airgap writes each backup to {} first and cannot use that now. {why}",
                    first.as_deref().unwrap_or("this server")
                )
            }),
            first,
            beside: None,
            free_bytes: None,
        });
    }
    all.extend(clouds.into_iter().map(|(id, cloud)| Destination {
        id,
        name: cloud.name,
        kind: Kind::Cloud,
        role: Role::Other,
        first: None,
        beside: None,
        issue: None,
        free_bytes: None,
    }));
    all.sort_by_key(|d| d.role != Role::Working);
    all
}

/// What the machine that holds a place is known by: the address a person typed, and those it is
/// mounted from, since one NAS can be added by name and by number. A disk is in this server.
fn machine(own: Option<&Mount>, path: &Path, mounted: &str) -> BTreeSet<String> {
    let mut names: BTreeSet<String> = own
        .and_then(|m| match &m.from {
            MountSource::Disk { .. } => None,
            MountSource::Smb { address, .. } | MountSource::Nfs { address, .. } => {
                Some(address.clone())
            }
        })
        .into_iter()
        .collect();
    let on = mounted
        .lines()
        .filter_map(|line| {
            Some((
                Path::new(line.split(' ').nth(4)?),
                line.split_once(" - ")?.1,
            ))
        })
        .filter(|(at, _)| path.starts_with(at))
        .max_by_key(|(at, _)| at.as_os_str().len());
    if let Some((_, from)) = on {
        let mut from = from.split(' ').skip(1);
        let source = from.next().unwrap_or_default();
        names.extend(match source.strip_prefix("//") {
            Some(smb) => smb.split('/').next().map(Into::into),
            None => source.split_once(":/").map(|(host, _)| host.into()),
        });
        let options = from.next().unwrap_or_default().split(',');
        names.extend(
            options
                .filter_map(|o| o.strip_prefix("addr="))
                .map(Into::into),
        );
    }
    if names.is_empty() {
        names.insert("this server".into());
    }
    names.into_iter().map(|n| n.to_lowercase()).collect()
}

fn mount_kind(mount: &Mount) -> Kind {
    match mount.from {
        MountSource::Disk { .. } => Kind::Disk,
        MountSource::Smb { .. } | MountSource::Nfs { .. } => Kind::Share,
    }
}

fn mount_points(table: &str) -> impl Iterator<Item = &str> {
    table.lines().filter_map(|line| line.split(' ').nth(4))
}

/// The engine writes its policy beside its results.
fn keeps() -> Keeps {
    let state: Value = fs::read(Path::new(ENGINE_STATE).join("backups.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let policy = &state["store"]["policy"];
    let of = |key: &str| policy[key].as_u64();
    match (of("daily"), of("weekly"), of("monthly"), of("annual")) {
        (Some(daily), Some(weekly), Some(monthly), Some(annual)) => Keeps {
            daily,
            weekly,
            monthly,
            annual,
        },
        _ => plan::KEEPS,
    }
}

impl Protect {
    pub fn summary(&self) -> String {
        format!("back up {} and keep it backed up", self.object)
    }

    pub fn validate(&self) -> Res<()> {
        self.check(&Facts::read()?).map(|_| ())
    }

    /// The job and binding to use, or why this plan can no longer be carried out.
    fn check(&self, facts: &Facts) -> Res<(String, Binding, Method, String)> {
        if let Some(schedule) = &self.schedule {
            timers::validate(schedule)?;
        }
        if self.method.is_empty() || self.destination.is_empty() {
            return Err("Choose what to back up and where first.".into());
        }
        let known = facts.system(&self.source, &self.object)?;
        let own = own(&facts.jobs, known);
        let timers = match &own {
            Own::Made(id, _) => BTreeMap::from([(id.clone(), timers::view(id))]),
            _ => BTreeMap::new(),
        };
        let made = compose(facts, known, &self.destination, &self.method, &timers)?;
        self.accept(made).and_then(|(binding, method)| match own {
            Own::Made(id, _) | Own::New(id) => {
                if runner::status(&id).0 {
                    return Err(format!(
                        "{} is being backed up right now. Wait until it finishes.",
                        known.plan.name
                    ));
                }
                Ok((id, binding, method, known.plan.name.clone()))
            }
            Own::Shared(_) => Err("Open Jobs to run or change this job.".into()),
        })
    }

    fn accept(&self, made: Made<'_>) -> Res<(Binding, Method)> {
        if made.revision != self.revision {
            return Err(
                "Something about this system or its backups changed. Look at the plan again, then press Back up now."
                    .into(),
            );
        }
        if !made.ready && !made.method.as_ref().is_some_and(|m| m.by_itself) {
            let step = made.view["steps"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|s| s["state"] == "needed");
            return Err(match step {
                Some(step) => format!(
                    "{} {}",
                    step["text"].as_str().unwrap_or_default(),
                    step["fix"].as_str().unwrap_or_default()
                ),
                None => "Choose where the backups go first.".into(),
            });
        }
        match (made.binding, made.method) {
            (_, Some(m)) if m.by_itself => {
                Err("This computer starts its own backups. There is nothing to start here.".into())
            }
            (Some(binding), Some(method)) => Ok((binding.clone(), method)),
            _ => Err("Airgap has no way to read this system yet.".into()),
        }
    }

    pub fn execute(&self, request: &str, log: &mut crate::act::Log) -> Res<String> {
        let _guard = lock()?;
        let facts = Facts::read()?;
        let (id, binding, method, name) = self.check(&facts)?;
        let member = &binding.member;
        let tested = if binding.checked && binding.assigned {
            None
        } else {
            log.line(&format!("Check that Airgap can read {name}"));
            let tested = access::probe(
                request,
                &member.source,
                &member.object,
                &member.selection,
                &binding.revision,
                Some(&binding.method),
            );
            Some(tested.map_err(|e| format!("No backup was started. {e}"))?)
        };
        let target = facts.destinations.iter().find(|d| d.id == self.destination);
        if first_store(&facts, target, method.lands_elsewhere.is_some()).is_some()
            && !store::exists()?
        {
            log.line("Preparing the working copy on this server");
            let needs = facts.system(&self.source, &self.object)?.plan.bytes;
            store::create_working(&HostServer, needs.unwrap_or(0))
                .map_err(|e| format!("No backup was started. {e}"))?;
        }
        let mut jobs = read()?;
        let job = job_for(
            jobs.get(&id),
            &name,
            member.clone(),
            method
                .lands_elsewhere
                .is_none()
                .then(|| self.destination.clone()),
            &facts.jobs,
        );
        let set_up = || {
            let member = std::slice::from_ref(member);
            access::resolve(member, access::Resolution::Save(&[]))?.remove(0)?;
            let schedule = self.schedule.as_ref();
            install(&mut jobs, &id, job, schedule, schedule.is_some())
        };
        // The job of before must not run with the new way to read the system.
        let saved = match tested {
            Some(tested) => tested.save_with(set_up),
            None => set_up(),
        };
        saved?;
        log.line(&format!("Saved the job for {name}"));
        crate::maintenance::submit(&id, &name).map_err(|e| {
            format!("The backup of {name} is set up, but it did not start. {e} Press Back up now to try again.")
        })?;
        Ok(format!("The backup of {name} has started."))
    }
}

/// The job as it should be saved: what a person changed in Jobs stays, and this page
/// decides what is read and where it goes.
fn job_for(
    saved: Option<&Job>,
    name: &str,
    member: Member,
    destination: Option<String>,
    all: &Jobs,
) -> Job {
    let destinations = destination.into_iter().collect();
    if let Some(saved) = saved {
        let mut job = saved.clone();
        if job.members != [member.clone()] {
            job.coverage.automatic = false;
        }
        job.members = vec![member];
        job.destinations = destinations;
        return job;
    }
    let taken = |name: &str| all.values().any(|j| j.name.eq_ignore_ascii_case(name));
    // Job names have a length limit, and a VM name can be longer.
    let mut short = name.trim();
    while short.len() > 70 {
        let end = short.char_indices().next_back().map_or(0, |(i, _)| i);
        short = &short[..end];
    }
    let base = format!("Backup of {}", short.trim_end());
    let name = std::iter::once(base.clone())
        .chain((2..).map(|n| format!("{base} ({n})")))
        .find(|name| !taken(name))
        .expect("an unused number");
    Job {
        name,
        window_minutes: default_window(),
        members: vec![member],
        rules: vec![],
        options: BackupOptions::default(),
        coverage: coverage::Policy::default(),
        destinations,
    }
}

#[cfg(test)]
mod tests;
