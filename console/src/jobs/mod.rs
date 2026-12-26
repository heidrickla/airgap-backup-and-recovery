//! The console operates the host's timers. A definition captures the identities
//! selected in Inventory. A timer is never itself evidence that a backup ran.
mod batch;
mod copies;
pub(crate) mod coverage;
pub(crate) mod forest;
mod image_evidence;
mod media_evidence;
pub(crate) mod membership;
pub(crate) mod protect;
mod receipts;
mod runner;
use crate::operation_lock::OperationLock;
use crate::{
    paths::*,
    sources::{
        self,
        access::{self, Member, Route},
    },
    sys,
    timefmt::now,
    timers::{self, Schedule},
    validate::BackupOptions,
};
pub(crate) use copies::tell as owes_copies;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::Path,
    process::ExitCode,
};

type Res<T> = Result<T, String>;
pub(crate) const FILE: &str = "/var/lib/airgap-console/jobs.json";
const ENGINE: &str = "airgap-engine-backup";
const IMAGE: &str = "vm-image-backup";
pub(crate) const EXISTING: &[(&str, &str)] = &[
    (ENGINE, "VM backups"),
    (IMAGE, "VM image exports"),
    ("airgap-engine-offsite", "Offsite repository copy"),
    ("airgap-engine-bootcheck", "Isolated VM boot checks"),
    ("airgap-engine-worker-test", "Worker benchmarks"),
    ("airgap-engine-tree-backup", "Local workstation backup"),
    ("airgap-engine-tree-scrub", "Workstation integrity checks"),
    ("git-mirror-backup", "Git mirrors"),
    ("gitea-backup", "Forge backup"),
    ("gitea-backup-offsite", "Offsite Forge backup"),
    ("openbao-store-backup", "Vault store backup"),
    ("ha-config-sync", "Home Assistant configuration"),
    ("ucm-backup-pull", "Certificate manager backup"),
    ("ucm-backup-offsite", "Offsite certificate manager backup"),
    ("vcsa-offsite", "Offsite vCenter backup"),
];
pub fn existing_timer(id: &str) -> bool {
    EXISTING.iter().any(|(name, _)| *name == id)
}
fn kind(id: &str) -> &'static str {
    match id {
        ENGINE => "engine",
        IMAGE => "image",
        id if existing_timer(id) => "service",
        _ => "managed",
    }
}

pub(crate) fn workload_members(job: &Value) -> Option<&[Value]> {
    match job["kind"].as_str() {
        Some("service") => return Some(&[]),
        Some("engine" | "image" | "managed") => {}
        _ => return None,
    }
    if !job["membership_error"].is_null() {
        return None;
    }
    job["effective_members"]
        .as_array()
        .or_else(|| {
            let static_job =
                job["rules"].is_null() || job["rules"].as_array().is_some_and(Vec::is_empty);
            static_job.then(|| job["members"].as_array()).flatten()
        })
        .map(Vec::as_slice)
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Job {
    name: String,
    #[serde(default = "default_window")]
    window_minutes: u16,
    members: Vec<Member>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    rules: Vec<membership::Rule>,
    options: BackupOptions,
    #[serde(default)]
    coverage: coverage::Policy,
    /// Ids from `destinations::ids`, where this job's copies go. Empty, as in every job saved
    /// before there was a choice: the server's working store and the archives that copy all of it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    destinations: Vec<String>,
}
pub(crate) type Jobs = BTreeMap<String, Job>;

pub(crate) fn validate_portable(jobs: &Jobs) -> Res<()> {
    for (id, job) in jobs {
        if !matches!(id.as_str(), ENGINE | IMAGE) && !timers::is_job_id(id) {
            return Err("Invalid saved job identifier.".into());
        }
        if job.name.trim().is_empty()
            || job.name.len() > 96
            || job.name.chars().any(char::is_control)
        {
            return Err("Invalid saved job name.".into());
        }
        check_window(job.window_minutes)?;
        job.options.validate()?;
        job.coverage.validate()?;
        check_destinations(&job.destinations, None)?;
    }
    Ok(())
}

const MAX_DESTINATIONS: usize = 8;

/// `known` is absent for a job from another server, whose destinations are not here.
fn check_destinations(ids: &[String], known: Option<&BTreeSet<String>>) -> Res<()> {
    let distinct: BTreeSet<_> = ids.iter().collect();
    if ids.len() > MAX_DESTINATIONS || distinct.len() != ids.len() {
        return Err("Choose up to 8 different destinations.".into());
    }
    if ids.iter().any(|id| !crate::validate::name_ok(id, 64)) {
        return Err("Invalid destination.".into());
    }
    if known.is_some_and(|known| ids.iter().any(|id| !known.contains(id))) {
        return Err("A chosen destination is no longer available or takes no copies of single jobs. Choose another one.".into());
    }
    Ok(())
}

fn default_window() -> u16 {
    240
}
fn check_window(minutes: u16) -> Res<()> {
    if (1..=1440).contains(&minutes) {
        Ok(())
    } else {
        Err("Choose a backup window from 1 to 1,440 minutes".into())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Task {
    Save {
        id: String,
        revision: String,
        name: String,
        members: Vec<Member>,
        #[serde(default)]
        rules: Vec<membership::Rule>,
        #[serde(default)]
        membership_review: String,
        schedule: Option<Schedule>,
        #[serde(default = "default_window")]
        window_minutes: u16,
        enabled: bool,
        #[serde(default)]
        options: BackupOptions,
        /// Absent, the job keeps the destinations it has.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        destinations: Option<Vec<String>>,
    },
    Remove {
        id: String,
        revision: String,
        confirm: String,
    },
    Toggle {
        id: String,
        revision: String,
        enabled: bool,
    },
    Run {
        id: String,
        revision: String,
    },
    Retry {
        id: String,
        revision: String,
        run: String,
        members: Vec<usize>,
    },
    Coverage {
        id: String,
        revision: String,
        policy: coverage::Policy,
    },
    ServiceRecovery {
        service: sources::service_recovery::Service,
        revision: String,
        #[serde(deserialize_with = "sources::service_recovery::explicit_target")]
        target: Option<sources::service_recovery::Selection>,
    },
    Access {
        source: String,
        object: String,
        selection: String,
        revision: String,
        profile: String,
    },
    TestAccess {
        source: String,
        object: String,
        selection: String,
        revision: String,
    },
}

fn lock() -> Res<OperationLock> {
    let f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(format!("{STATE_DIR}/jobs.lock"))
        .map_err(|e| e.to_string())?;
    let f = OperationLock::of(f);
    f.lock().map_err(|e| e.to_string())?;
    Ok(f)
}
fn read() -> Res<Jobs> {
    Ok(read_saved()?.map_or_else(Jobs::new, |(jobs, _)| jobs))
}
fn read_saved() -> Res<Option<(Jobs, Option<i64>)>> {
    let mut file = match fs::File::open(FILE) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    let jobs: Jobs = serde_json::from_slice(&bytes)
        .map_err(|_| "Cannot read saved jobs. No change was made.")?;
    if jobs
        .keys()
        .any(|id| !matches!(id.as_str(), ENGINE | IMAGE) && !timers::is_job_id(id))
    {
        return Err("Invalid saved job identifier".into());
    }
    // Read the time from the same file descriptor as the atomic job definition.
    let saved_at = file
        .metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|t| i64::try_from(t.as_secs()).ok());
    Ok(Some((jobs, saved_at)))
}

pub(crate) struct EngineEnrollment {
    pub names: BTreeSet<String>,
    pub saved_at: Option<i64>,
    pub previous: Res<Option<(i64, BTreeSet<String>)>>,
}

pub(crate) fn engine_enrollment(known_vms: &BTreeSet<String>) -> Option<EngineEnrollment> {
    let (mut jobs, saved_at) = read_saved().ok()??;
    let job = jobs.remove(ENGINE)?;
    let batch = runner::load(ENGINE);
    let members = cached_members(&job).unwrap_or_else(|_| {
        batch
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .map_or(job.members.clone(), |b| {
                b.results.iter().map(|row| row.member.clone()).collect()
            })
    });
    let routes = access::resolve(&members, access::Resolution::Save(&members)).ok();
    let names = members
        .into_iter()
        .enumerate()
        .filter_map(
            |(index, member)| match routes.as_ref().and_then(|r| r.get(index)) {
                Some(Ok(Route::Engine)) => Some(member.name),
                Some(Ok(_)) => None,
                _ if known_vms.contains(&member.name) => Some(member.name),
                _ => None,
            },
        )
        .collect();
    let previous = batch.map(|batch| {
        batch.map(|b| {
            (
                b.started,
                b.results.into_iter().map(|r| r.member.name).collect(),
            )
        })
    });
    Some(EngineEnrollment {
        names,
        saved_at,
        previous,
    })
}

fn write(jobs: &Jobs) -> Res<()> {
    sys::write_atomic(
        FILE,
        &serde_json::to_vec(jobs).map_err(|e| e.to_string())?,
        0o640,
        sys::gid_of(GROUP),
    )
}
fn uses(job: &Job, source: &str) -> bool {
    job.members.iter().any(|m| m.source == source) || job.rules.iter().any(|r| r.source == source)
}

/// Whether a person may have the job `id` deleted together with the system it backs up: Back up
/// made it for that system alone. A job that runs has to finish first.
fn goes_along(id: &str, job: &Job, running: impl Fn(&str) -> bool) -> Res<bool> {
    let mine = protect::made_for_one(id, job, &[])
        || access::Snapshot::read().is_ok_and(|now| protect::made_for_one(id, job, &now.systems()));
    if mine && running(id) {
        return Err(format!(
            "{} is running. Wait until it finishes, then try again.",
            job.name
        ));
    }
    Ok(mine)
}

/// `own` is the job the person agreed to delete with the system.
pub fn can_remove_source(source: &str, own: Option<&str>) -> Res<()> {
    let _guard = lock()?;
    unused_source(&read()?, source, own, |id| runner::status(id).0)
}

fn unused_source(
    jobs: &Jobs,
    source: &str,
    own: Option<&str>,
    running: impl Fn(&str) -> bool,
) -> Res<()> {
    for (id, j) in jobs {
        if uses(j, source) {
            if own == Some(id) && goes_along(id, j, &running)? {
                continue;
            }
            return Err(format!(
                "The job {} still backs this up. Open Jobs and remove that job, or take the system out of it, then try again. Backups already made are kept.",
                j.name
            ));
        }
    }
    Ok(())
}

/// Deletes the job that `can_remove_source` let pass, and says so. A job
/// that backs up anything but what is `leaving` stays, whatever the request named.
pub fn drop_own(own: Option<&str>, leaving: impl Fn(&Member) -> bool) -> Res<String> {
    let Some(id) = own else {
        return Ok(String::new());
    };
    let _guard = lock()?;
    let mut jobs = read()?;
    if !may_drop(&jobs, id, leaving, |id| runner::status(id).0)? {
        return Ok(String::new());
    }
    delete(&mut jobs, id).map(|job| gone_too(&job))
}

fn may_drop(
    jobs: &Jobs,
    id: &str,
    leaving: impl Fn(&Member) -> bool,
    running: impl Fn(&str) -> bool,
) -> Res<bool> {
    match jobs.get(id) {
        Some(job) if job.members.iter().all(leaving) => goes_along(id, job, running),
        _ => Ok(false),
    }
}

/// Takes a job and its schedule away, or leaves both as they were.
fn delete(jobs: &mut Jobs, id: &str) -> Res<Job> {
    let original = jobs.clone();
    let job = jobs.remove(id).ok_or("Missing job")?;
    write(jobs)?;
    if let Err(e) = timers::remove(id) {
        write(&original)?;
        return Err(e);
    }
    Ok(job)
}

/// Whether a job names the destination `id`. The web process asks this first: it can read the
/// jobs and may not take their lock.
pub fn destination_free(id: &str) -> Res<()> {
    unused_destination(&read()?, id)
}

/// Takes one system off the list while no job can start to name it, and deletes the job that goes
/// with it. Both happen or neither.
pub(crate) fn without_system(
    member: (&str, &str),
    name: &str,
    own: Option<&str>,
    take_off: impl FnOnce() -> Res<()>,
    put_back: impl FnOnce() -> Res<()>,
) -> Res<String> {
    let _guard = lock()?;
    let mut jobs = read()?;
    let dropped = droppable_system(&jobs, member, name, own)?;
    let drop_job = || match dropped {
        Some(id) => delete(&mut jobs, id).map(|job| gone_too(&job)),
        None => Ok(String::new()),
    };
    list_first(take_off, drop_job, put_back)
}

/// Takes a whole server off the list while no job can start to use it.
pub(crate) fn without_source(source: &str, take_off: impl FnOnce() -> Res<()>) -> Res<()> {
    let _guard = lock()?;
    unused_source(&read()?, source, None, |id| runner::status(id).0)?;
    take_off()
}

/// A list that cannot be saved must not cost a job, so the job goes last.
fn list_first(
    take_off: impl FnOnce() -> Res<()>,
    drop_job: impl FnOnce() -> Res<String>,
    put_back: impl FnOnce() -> Res<()>,
) -> Res<String> {
    take_off()?;
    drop_job().map_err(|why| match put_back() {
        Ok(()) => why,
        Err(e) => format!(
            "{why} It is off the list already and could not be put back: {e} Show removed systems brings it back."
        ),
    })
}

fn gone_too(job: &Job) -> String {
    format!(" The job “{}” is stopped and deleted too.", job.name)
}

/// Runs `remove` while no job can start to use the destination `id`, unless one already does.
pub fn without_destination<T>(id: &str, remove: impl FnOnce() -> Res<T>) -> Res<T> {
    let _guard = lock()?;
    unused_destination(&read()?, id)?;
    remove()
}

/// After the place that jobs know as `from` was lost and `to` took over, they name `to`, and
/// nothing waits for a copy to it any more. Returns the backups that were not copied in time.
/// Doing it again changes nothing.
pub(crate) fn taken_over(from: &[String], to: &str) -> Res<Vec<String>> {
    let _guard = lock()?;
    let mut jobs = read()?;
    let mut changed = false;
    for from in from {
        changed |= renamed(&mut jobs, from, to);
    }
    if changed {
        write(&jobs)?;
    }
    let dir = std::path::Path::new(crate::copies::DIR);
    let lost: BTreeSet<_> = (crate::copies::read_all(dir)?.into_iter())
        .filter(|record| record.destination == to)
        .flat_map(|record| record.pending)
        .collect();
    copies::release(dir, &jobs)?;
    Ok(lost.into_iter().collect())
}

fn renamed(jobs: &mut Jobs, from: &str, to: &str) -> bool {
    let mut changed = false;
    for job in jobs.values_mut() {
        if let Some(at) = job.destinations.iter().position(|id| id == from) {
            changed = true;
            if job.destinations.iter().any(|id| id == to) {
                job.destinations.remove(at);
            } else {
                job.destinations[at] = to.into();
            }
        }
    }
    changed
}

fn unused_destination(jobs: &Jobs, id: &str) -> Res<()> {
    match jobs
        .values()
        .find(|j| j.destinations.iter().any(|d| d == id))
    {
        Some(job) => Err(format!(
            "{} sends its copies there. Choose another destination for it first.",
            job.name
        )),
        None => Ok(()),
    }
}

/// A job that names a system would keep trying to back it up after it left the list, and
/// nobody would see it fail. `name` is what a person calls the system, and `own` the job they
/// agreed to delete with it, which is returned when it may go.
fn droppable_system<'a>(
    saved: &Jobs,
    (source, object): (&str, &str),
    name: &str,
    own: Option<&'a str>,
) -> Res<Option<&'a str>> {
    let mut all = definitions(saved, &sources::view());
    let leaving = |m: &Member| m.source == source && m.object == object;
    let own = match own {
        Some(id) if may_drop(&all, id, leaving, |id| runner::status(id).0)? => Some(id),
        _ => None,
    };
    if let Some(id) = own {
        all.remove(id);
    }
    refuse_named(&all, source, object, name, cached_members)?;
    Ok(own)
}

fn refuse_named(
    jobs: &Jobs,
    source: &str,
    object: &str,
    name: &str,
    members: impl Fn(&Job) -> Res<Vec<Member>>,
) -> Res<()> {
    for job in jobs.values() {
        // Rules about other sources cannot choose this system.
        let members = if job.rules.iter().any(|r| r.source == source) {
            members(job).map_err(|e| {
                format!(
                    "Airgap cannot tell whether the job “{}” backs up {name}. {e}",
                    job.name
                )
            })?
        } else {
            job.members.clone()
        };
        if members.iter().any(|m| {
            m.source == source && m.object == object || m.source == "unresolved" && m.name == name
        }) {
            return Err(format!(
                "The job “{}” backs up {name}. Take {name} out of that job first, then remove it from this list.",
                job.name
            ));
        }
    }
    Ok(())
}

fn defaults(infra: &Value, vm_names: &[String]) -> Vec<Member> {
    let sources = infra["sources"].as_array().map_or(&[][..], Vec::as_slice);
    vm_names
        .iter()
        .map(|n| {
            for src in sources.iter().filter(|s| s["primary"] == true) {
                if let Some(o) = src["objects"]
                    .as_array()
                    .and_then(|objects| objects.iter().find(|o| o["engine_vm"].as_str() == Some(n)))
                {
                    return Member {
                        source: src["id"].as_str().unwrap_or_default().into(),
                        object: o["id"].as_str().unwrap_or_default().into(),
                        selection: o["selection"].as_str().unwrap_or_default().into(),
                        name: n.clone(),
                    };
                }
            }
            // Missing systems remain visible until an administrator explicitly removes them.
            Member {
                source: "unresolved".into(),
                object: n.clone(),
                selection: String::new(),
                name: n.clone(),
            }
        })
        .collect()
}

fn definitions(jobs: &Jobs, infra: &Value) -> Jobs {
    let mut defs = jobs.clone();
    let vms = crate::site::string_list("vms").unwrap_or_default();
    for &(id, name) in EXISTING {
        if defs.contains_key(id) {
            continue;
        }
        if !crate::maintenance::unit_file_exists(id) {
            continue;
        }
        let members = match id {
            ENGINE => defaults(infra, &vms),
            IMAGE => defaults(
                infra,
                &crate::site::string_list("console.image_vms").unwrap_or_else(|_| vms.clone()),
            ),
            _ => vec![],
        };
        defs.insert(
            id.into(),
            Job {
                name: name.into(),
                members,
                rules: vec![],
                options: BackupOptions::default(),
                window_minutes: default_window(),
                coverage: coverage::Policy::default(),
                destinations: vec![],
            },
        );
    }
    defs
}

fn cached_members(job: &Job) -> Res<Vec<Member>> {
    if job.rules.is_empty() {
        return Ok(job.members.clone());
    }
    membership::cached(&access::Snapshot::read()?, job)
}

fn digest(v: &Value) -> String {
    ring::digest::digest(&ring::digest::SHA256, v.to_string().as_bytes())
        .as_ref()
        .iter()
        .map(|v| format!("{v:02x}"))
        .collect()
}
fn revision(id: &str, j: &Job, t: &Value) -> String {
    digest(&json!([
        id,
        j,
        t["installed"],
        t["enabled"],
        t["active"],
        t["calendar"],
        t["monotonic"],
        t["jitter"]
    ]))
}
fn describe(id: &str, j: &Job, snapshot: Option<&Res<access::Snapshot>>) -> Value {
    let effective = snapshot.map(|s| {
        s.as_ref()
            .map_err(Clone::clone)
            .and_then(|s| membership::expand(s, &j.members, &j.rules))
    });
    let retry_scope = membership::Scope {
        members: match &effective {
            Some(Ok(plan)) => &plan.members,
            Some(Err(_)) => &[],
            None => &j.members,
        },
        snapshot: snapshot.and_then(|s| s.as_ref().ok()),
    };
    let mut timer = timers::view(id);
    let rev = revision(id, j, &timer);
    let (running, mut last) = runner::status(id);
    copies::describe(id, j, &mut last);
    let mut retry = None;
    if let Ok(batch) = serde_json::from_value::<batch::Batch>(last.clone()) {
        last["until"] = json!(batch.effective_until(j.window_minutes));
        if !running && kind(id) != "service" {
            let members = batch.retry_members(retry_scope);
            retry =
                (!members.is_empty()).then(|| json!({"run":batch.retry_token(),"members":members}));
        }
    }
    if timer["calendar"].as_array().is_some_and(Vec::is_empty) {
        timer["calendar"] = Value::Null;
    }
    let description = match kind(id) {
        "engine" => {
            "Engine VM snapshots and assigned systems. Backup options apply to VMware members."
        }
        "image" => "Encrypted full VM exports to the configured offsite bucket.",
        "service" => match id {
            "vcsa-offsite" => "Stores VAMI archives of the vCenter appliance in offsite storage.",
            "ha-config-sync" => "Stores Home Assistant configuration history in Git.",
            _ => {
                "The installed service defines its backup scope and destination. The schedule is editable."
            }
        },
        _ => {
            "Each system uses its assigned backup service. VMware members share a single engine run."
        }
    };
    json!({"id":id,"name":j.name,"only_this":protect::made_for_one(id, j, &[]),"window_minutes":j.window_minutes,"members":j.members,"rules":j.rules,
        "effective_members":effective.as_ref().and_then(|r|r.as_ref().ok()).map(|plan| &plan.members),
        "membership_error":effective.as_ref().and_then(|r|r.as_ref().err()),
        "kind":kind(id),"options":j.options,"coverage":j.coverage,"destinations":j.destinations,"revision":rev,"timer":timer,"description":description,"running":running,"last":last,"retry":retry})
}

pub fn view(infra: &Value) -> Value {
    let saved = match read() {
        Ok(j) => j,
        Err(e) => return json!({"admin":false,"jobs":[],"error":e}),
    };
    let snapshot = saved
        .values()
        .any(|job| !job.rules.is_empty())
        .then(access::Snapshot::read);
    let mut rows: Vec<_> = definitions(&saved, infra)
        .iter()
        .map(|(id, j)| {
            let mut row = describe(id, j, snapshot.as_ref().filter(|_| !j.rules.is_empty()));
            row["coverage_editable"] =
                json!(saved.contains_key(id) && matches!(kind(id), "managed" | "engine"));
            row
        })
        .filter(|row| row["timer"]["installed"] == true || row["kind"] != "service")
        .collect();
    rows.sort_by_key(|r| match r["kind"].as_str() {
        Some("engine") => 0,
        Some("image") => 1,
        Some("managed") => 2,
        _ => 3,
    });
    json!({"admin":true,"jobs":rows})
}
fn validate_members(members: &[Member], allow_empty: bool) -> Res<()> {
    if (!allow_empty && members.is_empty()) || members.len() > membership::MAX_MEMBERS {
        return Err("Choose between 1 and 128 systems per job".into());
    }
    let mut seen = BTreeSet::new();
    for m in members {
        if !crate::validate::id_ok(&m.source)
            || !seen.insert((&m.source, &m.object))
            || m.selection.len() != 64
            || m.name.is_empty()
        {
            return Err("Select distinct systems from the current inventory".into());
        }
    }
    Ok(())
}
const MAX_JOBS: usize = 256;

/// The one limit on new jobs. A job that exists can always be changed and run.
fn admit(jobs: &Jobs, id: &str) -> Res<()> {
    if jobs.contains_key(id) || jobs.len() < MAX_JOBS {
        return Ok(());
    }
    Err(format!(
        "This server already has {MAX_JOBS} jobs, and that is the limit."
    ))
}

fn check_save(task: &Task, all: &Jobs) -> Res<()> {
    let Task::Save {
        id,
        name,
        members,
        rules,
        membership_review,
        schedule,
        enabled,
        options,
        destinations,
        ..
    } = task
    else {
        return Err("Expected job settings".into());
    };
    let id = id.as_str();
    if name.is_empty()
        || name.len() > 96
        || name.trim() != name
        || name.chars().any(char::is_control)
        || all
            .iter()
            .any(|(k, j)| k != id && j.name.eq_ignore_ascii_case(name))
    {
        return Err("Choose a unique job name up to 96 bytes long".into());
    }
    if let Some(s) = schedule {
        timers::validate(s)?
    } else if *enabled {
        return Err("Enabled jobs need a schedule".into());
    }
    options.validate()?;
    if kind(id) == "service" {
        if !members.is_empty()
            || !rules.is_empty()
            || !membership_review.is_empty()
            || options != &BackupOptions::default()
            || destinations.as_ref().is_some_and(|d| !d.is_empty())
            || all.get(id).is_none_or(|j| &j.name != name)
        {
            return Err("Only this service's schedule can be changed".into());
        }
        return Ok(());
    }
    if let Some(chosen) = destinations.as_ref().filter(|d| !d.is_empty()) {
        check_destinations(chosen, Some(&crate::destinations::ids()?))?;
    }
    validate_members(members, !rules.is_empty())?;
    let previous = all.get(id);
    if !rules.is_empty() || previous.is_some_and(|job| !job.rules.is_empty()) {
        let review = membership::review(id, previous, members, rules)?;
        if review["token"].as_str() != Some(membership_review) {
            return Err("Membership changed. Preview the current systems before saving.".into());
        }
    }
    let mut services = BTreeSet::new();
    let previous_members = previous.map_or(&[][..], |job| job.members.as_slice());
    for route in access::resolve(members, access::Resolution::Save(previous_members))? {
        match route? {
            Route::Engine => {}
            _ if id == IMAGE => {
                return Err("VM image exports only accept primary VMware VMs".into());
            }
            Route::Service(unit) if !services.insert(unit.clone()) => {
                return Err("Two members use the same backup service".into());
            }
            _ => {}
        }
    }
    Ok(())
}

/// Looks every minute for missed systems, copies to be made and a takeover to finish. The package
/// brings it switched off.
const FOLLOW: &str = "airgap-job-retry.timer";

/// Save one job with its schedule, or leave both as they were.
fn install(
    jobs: &mut Jobs,
    id: &str,
    job: Job,
    schedule: Option<&Schedule>,
    enabled: bool,
) -> Res<()> {
    let original = jobs.clone();
    let service = kind(id) == "service";
    if !service {
        timers::switch(FOLLOW, true).map_err(|e| {
            format!("The job was not saved: the check that makes its copies and repeats what was missed could not be turned on. {e}")
        })?;
    }
    let overlay = runner::install(id)?;
    let result = (|| {
        if !service {
            jobs.insert(id.into(), job);
            write(jobs)?;
        }
        if schedule.is_none() && timers::is_job_id(id) {
            if original.contains_key(id) {
                timers::remove(id)?;
            }
            Ok(())
        } else {
            timers::apply(id, schedule, enabled)
        }
    })();
    let Err(e) = result else { return Ok(()) };
    if !service {
        write(&original)?;
    }
    if let Some(path) = overlay {
        runner::uninstall(&path)?;
    }
    Err(e)
}

impl Task {
    pub fn summary(&self) -> String {
        match self {
            Self::Save { name, .. } => format!("save backup job {name}"),
            Self::Toggle { id, enabled, .. } => format!(
                "{} schedule for {id}",
                if *enabled { "resume" } else { "pause" }
            ),
            Self::Remove { id, .. } => format!("remove backup job {id}"),
            Self::Run { id, .. } => format!("run backup job {id}"),
            Self::Retry { id, .. } => format!("retry selected systems in backup job {id}"),
            Self::Coverage { id, .. } => format!("set workload protection policy for {id}"),
            Self::ServiceRecovery {
                service, target, ..
            } => format!(
                "{} service recovery for {}",
                if target.is_some() { "link" } else { "unlink" },
                service.name()
            ),
            Self::Access { object, .. } => format!("assign and test backup access for {object}"),
            Self::TestAccess { object, .. } => format!("test backup access for {object}"),
        }
    }

    pub fn validate(&self) -> Res<()> {
        let (id, rev) = match self {
            Self::ServiceRecovery {
                service,
                revision,
                target,
            } => {
                return sources::service_recovery::validate_link(
                    *service,
                    revision,
                    target.as_ref(),
                );
            }
            Self::Access {
                source,
                object,
                selection,
                revision,
                profile,
            } => {
                return access::validate_binding(
                    source,
                    object,
                    selection,
                    revision,
                    Some(profile),
                );
            }
            Self::TestAccess {
                source,
                object,
                selection,
                revision,
            } => return access::validate_binding(source, object, selection, revision, None),
            Self::Save { id, revision, .. }
            | Self::Toggle { id, revision, .. }
            | Self::Remove { id, revision, .. }
            | Self::Run { id, revision }
            | Self::Coverage { id, revision, .. }
            | Self::Retry { id, revision, .. } => (id, revision),
        };
        if let Self::Save { window_minutes, .. } = self {
            check_window(*window_minutes)?;
        }
        let all = definitions(&read()?, &sources::view());
        if id.is_empty() && matches!(self, Self::Save { .. }) {
            if !rev.is_empty() {
                return Err("New job has an invalid revision".into());
            }
            admit(&all, id)?;
        } else {
            let job = all.get(id).ok_or("Job is no longer available")?;
            let timer = timers::view(id);
            if *rev != revision(id, job, &timer) {
                return Err("The job changed. Refresh before editing it.".into());
            }
            if matches!(
                self,
                Self::Remove { .. } | Self::Run { .. } | Self::Retry { .. }
            ) && runner::status(id).0
            {
                return Err("The job is already running.".into());
            }
            if matches!(self, Self::Toggle { .. }) && timer["installed"] != true {
                return Err("No schedule is installed".into());
            }
        }
        match self {
            Self::Save { .. } => check_save(self, &all),
            Self::Coverage { id, policy, .. } => {
                policy.validate()?;
                let saved = read()?;
                let job = saved
                    .get(id)
                    .filter(|_| matches!(kind(id), "managed" | "engine"))
                    .ok_or("Save the engine or managed job before setting a coverage policy.")?;
                if policy.automatic {
                    let timer = timers::view(id);
                    if timer["installed"] != true
                        || timer["enabled"] != true
                        || timer["active"] != true
                    {
                        return Err(
                            "Enable the job schedule before enabling automatic protection.".into(),
                        );
                    }
                    cached_members(job)?;
                }
                Ok(())
            }
            Self::Remove { confirm, .. } if !timers::is_job_id(id) || confirm != id => {
                Err("Confirm removal of a console-created job".into())
            }
            Self::Retry {
                id, run, members, ..
            } => {
                let job = all.get(id).ok_or("Job is no longer available")?;
                let batch = runner::load(id)?.ok_or("No recorded run to retry")?;
                membership::with_cached_scope(job, |scope| batch.reviewed(scope, run, members))?
            }
            _ => Ok(()),
        }
    }

    pub fn execute(&self, request: &str, log: &mut crate::act::Log) -> Res<String> {
        match self {
            Self::ServiceRecovery {
                service,
                revision,
                target,
            } => {
                return sources::service_recovery::set_link(*service, revision, target.as_ref());
            }
            Self::Access {
                source,
                object,
                selection,
                revision,
                profile,
            } => return access::test(request, source, object, selection, revision, Some(profile)),
            Self::TestAccess {
                source,
                object,
                selection,
                revision,
            } => return access::test(request, source, object, selection, revision, None),
            Self::Retry {
                id,
                revision,
                run,
                members,
            } => {
                return runner::manual(id, revision, run, members, request, log);
            }
            _ => {}
        }
        let _guard = lock()?;
        self.validate()?;
        let mut jobs = read()?;
        let original = jobs.clone();
        match self {
            Self::Coverage { id, policy, .. } => {
                let job = jobs
                    .get_mut(id)
                    .ok_or("The saved job is no longer available.")?;
                job.coverage = *policy;
                write(&jobs)?;
                Ok(if policy.automatic {
                    "Automatic protection enabled for the job’s current membership."
                } else {
                    "Workload protection set to audit."
                }
                .into())
            }
            Self::Toggle { id, enabled, .. } => {
                timers::apply(id, None, *enabled)?;
                Ok(if *enabled {
                    "Schedule resumed"
                } else {
                    "Schedule paused. Existing backups were kept."
                }
                .into())
            }
            Self::Run { id, .. } => crate::maintenance::submit(id, id),
            Self::Remove { id, .. } => {
                let job = delete(&mut jobs, id)?;
                Ok(format!(
                    "Removed {}. All recovery points were kept.",
                    job.name
                ))
            }
            Self::Save {
                id,
                name,
                window_minutes,
                members,
                rules,
                schedule,
                enabled,
                options,
                destinations,
                ..
            } => {
                let job_id = if id.is_empty() {
                    format!("airgap-job@{}", &digest(&json!([request, name]))[..16])
                } else {
                    id.clone()
                };
                if id.is_empty() && jobs.contains_key(&job_id) {
                    return Err("Job already exists".into());
                }
                let service = kind(&job_id) == "service";
                let job = Job {
                    name: name.clone(),
                    members: members.clone(),
                    rules: rules.clone(),
                    options: options.clone(),
                    window_minutes: *window_minutes,
                    coverage: original
                        .get(&job_id)
                        .map_or_else(coverage::Policy::default, |old| {
                            let mut policy = old.coverage;
                            if old.members != *members
                                || old.rules != *rules
                                || old.options != *options
                            {
                                policy.automatic = false;
                            }
                            policy
                        }),
                    destinations: destinations.clone().unwrap_or_else(|| {
                        original
                            .get(&job_id)
                            .map_or_else(Vec::new, |old| old.destinations.clone())
                    }),
                };
                install(&mut jobs, &job_id, job, schedule.as_ref(), *enabled)?;
                Ok(format!(
                    "Saved {name}. {} Existing recovery points were kept.",
                    if *enabled {
                        "Schedule enabled."
                    } else if !service && schedule.is_none() {
                        "Manual runs only."
                    } else {
                        "Schedule paused."
                    }
                ))
            }
            _ => Err("Not a schedule operation".into()),
        }
    }
}

pub fn run(id: &str) -> ExitCode {
    exit(runner::run(id, false))
}
pub fn retry(instance: &str) -> ExitCode {
    exit(runner::run(&instance_job(instance), true))
}
pub fn copy(instance: &str) -> ExitCode {
    exit(copies::run(
        Path::new(crate::copies::DIR),
        &instance_job(instance),
        crate::destinations::copy_points,
    ))
}
/// The job a `airgap-catchup@` or `airgap-job-copy@` unit instance stands for.
fn instance_job(instance: &str) -> String {
    if matches!(instance, ENGINE | IMAGE) {
        instance.into()
    } else {
        format!("airgap-job@{instance}")
    }
}
pub fn dispatch() -> ExitCode {
    exit(runner::dispatch())
}
/// Join the current weekly worker to the same VM and the same dated folder.
/// Never persist this observation or promote it to a complete recovery point.
pub(crate) fn annotate_exports(b2: &mut crate::model::B2, t: i64) {
    if let Ok(Some(batch)) = runner::load(IMAGE) {
        mark_exports(b2, &batch, t);
    }
}

fn mark_exports(b2: &mut crate::model::B2, batch: &batch::Batch, t: i64) {
    use crate::model::ExportStatus;
    use batch::{Point, State};
    let Some(listed) = b2.listed_at else { return };
    if !b2.listed || !(0..=crate::serve::api::INVENTORY_STALE_S).contains(&t.saturating_sub(listed))
    {
        return;
    }
    for vm in &mut b2.vms {
        let Some(p) = vm.points.iter_mut().max_by_key(|p| p.time) else {
            continue;
        };
        if p.complete != Some(false)
            || p.time <= 0
            || p.time > listed
            || p.stamp != crate::timefmt::stamp(p.time)
        {
            continue;
        }
        let Some(row) = batch
            .results
            .iter()
            .find(|r| r.member.name == vm.name && r.attempt == p.time)
        else {
            continue;
        };
        p.export_status = match (&row.state, &row.point) {
            (State::Running, _) if row.worker.is_some() => Some(ExportStatus::Uploading),
            // This listing predates completion. Any newer observation takes precedence.
            (State::Done, Some(Point::Vm { id, finished }))
                if id == &p.stamp && (listed..=t).contains(finished) =>
            {
                Some(ExportStatus::AwaitingListing)
            }
            _ => None,
        };
    }
}

pub fn alerts() -> Vec<crate::model::Alert> {
    runner::alerts()
}
fn exit(result: Res<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Backup job: {e}");
            ExitCode::FAILURE
        }
    }
}
#[cfg(test)]
mod tests;
