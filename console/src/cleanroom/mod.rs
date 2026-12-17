//! Root-owned orchestration of strictly isolated recovery-site copies.
mod directory;
mod store;
#[cfg(test)]
mod tests;

use crate::act::Log;
use crate::repository::checksum;
use crate::sources::replicas::cleanroom::{Access, OwnedCopy, Pin, Selection};
use crate::timefmt::now;
use crate::validate::{id_ok, name_ok};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use store::Store;

type Res<T> = Result<T, String>;
const DRY_RUN_SECONDS: i64 = 30 * 60;
const MAX_STEPS: usize = 24;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct DirectoryGate {
    plan: String,
    sha256: String,
    domain: String,
    isolation: String,
}

impl DirectoryGate {
    fn validate(&self) -> Res<()> {
        if !name_ok(&self.plan, 64)
            || !name_ok(&self.isolation, 64)
            || !hash_ok(&self.sha256)
            || !self.domain.contains('.')
            || !name_ok(&self.domain, 253)
        {
            return Err(
                "Select an exact signed directory plan, digest, domain and isolation review".into(),
            );
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum Step {
    Recover {
        id: String,
        after: Vec<String>,
        selection: Selection,
        boot: bool,
    },
    DirectoryEvidence {
        id: String,
        after: Vec<String>,
        directory: DirectoryGate,
    },
}

impl Step {
    fn id(&self) -> &str {
        match self {
            Self::Recover { id, .. } | Self::DirectoryEvidence { id, .. } => id,
        }
    }
    fn after(&self) -> &[String] {
        match self {
            Self::Recover { after, .. } | Self::DirectoryEvidence { after, .. } => after,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Task {
    Author {
        plan: Option<String>,
        revision: Option<String>,
        label: String,
        steps: Vec<Step>,
    },
    Validate {
        plan: String,
        revision: String,
    },
    DryRun {
        plan: String,
        revision: String,
    },
    Execute {
        plan: String,
        revision: String,
        proof: String,
    },
    Resume {
        plan: String,
        revision: String,
        proof: String,
    },
    Contain {
        plan: String,
        revision: String,
    },
}

impl Task {
    pub(crate) fn approval_required(&self) -> bool {
        matches!(
            self,
            Self::Execute { .. } | Self::Resume { .. } | Self::Contain { .. }
        )
    }

    pub(crate) fn confirmation(&self) -> Option<String> {
        match self {
            Self::Execute { plan, .. } => Some(format!("START {plan}")),
            Self::Resume { plan, .. } => Some(format!("RESUME {plan}")),
            Self::Contain { plan, .. } => Some(format!("CONTAIN {plan}")),
            _ => None,
        }
    }

    pub(crate) fn summary(&self) -> String {
        match self {
            Self::Author { label, .. } => format!("save cleanroom plan {label}"),
            Self::Validate { plan, .. } => format!("validate cleanroom plan {plan}"),
            Self::DryRun { plan, .. } => format!("dry-run cleanroom plan {plan}"),
            Self::Execute { plan, .. } => format!("execute isolated cleanroom {plan}"),
            Self::Resume { plan, .. } => format!("resume isolated cleanroom {plan}"),
            Self::Contain { plan, .. } => format!("stop owned copies in cleanroom {plan}"),
        }
    }

    pub(crate) fn validate(&self) -> Res<()> {
        match self {
            Self::Author {
                plan,
                revision,
                label,
                steps,
            } => {
                if plan.is_some() != revision.is_some()
                    || plan.as_deref().is_some_and(|v| !id_ok(v))
                    || revision.as_deref().is_some_and(|v| !id_ok(v))
                    || label.trim() != label
                    || label.is_empty()
                    || label.len() > 96
                    || label.chars().any(char::is_control)
                {
                    return Err("Choose a valid draft revision and a short cleanroom label".into());
                }
                validate_steps(steps)?;
            }
            Self::Execute {
                plan,
                revision,
                proof,
            }
            | Self::Resume {
                plan,
                revision,
                proof,
            } => {
                if !id_ok(plan) || !id_ok(revision) || !hash_ok(proof) {
                    return Err("Select the exact dry-run proof and cleanroom revision".into());
                }
            }
            Self::Validate { plan, revision }
            | Self::DryRun { plan, revision }
            | Self::Contain { plan, revision } => {
                if !id_ok(plan) || !id_ok(revision) {
                    return Err("Select the exact cleanroom revision".into());
                }
            }
        }
        Ok(())
    }

    fn ids(&self) -> Option<(&str, &str)> {
        match self {
            Self::Author { plan, revision, .. } => plan.as_deref().zip(revision.as_deref()),
            Self::Validate { plan, revision }
            | Self::DryRun { plan, revision }
            | Self::Execute { plan, revision, .. }
            | Self::Resume { plan, revision, .. }
            | Self::Contain { plan, revision } => Some((plan, revision)),
        }
    }

    pub(crate) fn execute(&self, action: &str, actor: &str, log: &mut Log) -> Res<String> {
        self.validate()?;
        let store = Store::system();
        let _guard = store.lock()?;
        let existing = self
            .ids()
            .map(|(id, revision)| -> Res<Record> {
                let record = store.read(id)?.ok_or("Cleanroom plan does not exist")?;
                if record.revision != revision {
                    return Err("Cleanroom changed since this action was prepared".into());
                }
                Ok(record)
            })
            .transpose()?;

        if let Self::Author { label, steps, .. } = self {
            if existing.is_none() && store.read(action)?.is_some() {
                return Err("A cleanroom plan already uses this creation request".into());
            }
            let mut record = existing.unwrap_or_else(|| Record::draft(action));
            if !record.editable() {
                return Err(
                    "This cleanroom already has an execution history; create a new plan".into(),
                );
            }
            record.label.clone_from(label);
            record.rows = steps.iter().cloned().map(Row::new).collect();
            record.phase = Phase::Draft;
            record.dry_run = None;
            record.note(action, actor, "Saved cleanroom draft");
            store.write(&record)?;
            return Ok(format!("Saved cleanroom plan {}", record.id));
        }

        let mut record = existing.ok_or("Cleanroom plan does not exist")?;
        self.execute_checkpoint(
            &mut record,
            action,
            actor,
            || {
                Ok(Provider {
                    recovery: Access::open(log)?,
                })
            },
            &mut |state| store.write(state),
        )
    }

    fn execute_checkpoint<B: Backend>(
        &self,
        record: &mut Record,
        action: &str,
        actor: &str,
        open: impl FnOnce() -> Res<B>,
        persist: &mut impl FnMut(&Record) -> Res<()>,
    ) -> Res<String> {
        match self {
            Self::Validate { .. } => {
                if !record.editable() {
                    return Err(
                        "A started cleanroom keeps its original recovery points and placement"
                            .into(),
                    );
                }
                record.begin_check(Phase::Draft, action, actor, "Started validation", persist)?;
                validate_record(record, &mut open()?)?;
                record.note(
                    action,
                    actor,
                    "Validated exact recovery points and destination identities",
                );
                persist(record)?;
                Ok("Cleanroom plan validated".into())
            }
            Self::DryRun { .. } => {
                if !matches!(record.phase, Phase::Validated | Phase::DryRun) {
                    return Err("Validate the cleanroom draft before a dry run".into());
                }
                record.begin_check(Phase::Validated, action, actor, "Started dry run", persist)?;
                let evidence = dry_run(record, &mut open()?, action)?;
                let checked_at = now();
                record.note(
                    action,
                    actor,
                    "Dry run verified import readiness and empty slots",
                );
                let digest = checksum(
                    &serde_json::to_vec(&(
                        &record.id,
                        &record.revision,
                        checked_at,
                        &record.rows,
                        &evidence,
                    ))
                    .map_err(|_| "Cannot encode dry-run evidence")?,
                );
                record.dry_run = Some(DryRun {
                    digest,
                    checked_at,
                    import_checked: true,
                    evidence,
                });
                record.phase = Phase::DryRun;
                persist(record)?;
                Ok("Dry run verified and ready for separate approval".into())
            }
            Self::Execute { proof, .. } | Self::Resume { proof, .. } => {
                let mut provider = open()?;
                let resume = matches!(self, Self::Resume { .. });
                authorize_run(record, proof, resume, now())?;
                record.note(
                    action,
                    actor,
                    if resume {
                        "Approved cleanroom resume"
                    } else {
                        "Approved cleanroom execution"
                    },
                );
                run(record, &mut provider, persist)
            }
            Self::Contain { .. } => {
                if record.rows.iter().all(|row| row.owner.is_none()) {
                    return Err("This cleanroom has no owned recovery copies".into());
                }
                record.note(action, actor, "Approved cleanroom containment");
                containment(record, &mut open()?, persist)
            }
            Self::Author { .. } => unreachable!(),
        }
    }
}

fn hash_ok(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn validate_steps(steps: &[Step]) -> Res<()> {
    if steps.is_empty()
        || steps.len() > MAX_STEPS
        || !steps.iter().any(|s| matches!(s, Step::Recover { .. }))
    {
        return Err(
            "A cleanroom plan needs one to 24 ordered steps and at least one real recovery".into(),
        );
    }
    let mut earlier = BTreeSet::new();
    for step in steps {
        if !name_ok(step.id(), 48)
            || earlier.contains(step.id())
            || step
                .after()
                .iter()
                .any(|dep| !earlier.contains(dep.as_str()))
            || step.after().iter().collect::<BTreeSet<_>>().len() != step.after().len()
        {
            return Err(
                "Step identifiers must be unique and dependencies must name earlier steps".into(),
            );
        }
        earlier.insert(step.id());
        match step {
            Step::Recover { selection, .. } => selection.validate()?,
            Step::DirectoryEvidence {
                directory, after, ..
            } => {
                if after.is_empty() {
                    return Err("Directory evidence requires an earlier recovery dependency".into());
                }
                directory.validate()?;
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum Phase {
    Draft,
    Validated,
    DryRun,
    Running,
    Blocked,
    Verified,
    Containing,
    ContainmentBlocked,
    Contained,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum StepState {
    Waiting,
    Intent,
    Materialized,
    Rechecking,
    Verified,
    Contained,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Row {
    step: Step,
    state: StepState,
    pin: Option<Pin>,
    owner: Option<String>,
    copy: Option<OwnedCopy>,
    evidence: Option<Value>,
    error: Option<String>,
}

impl Row {
    fn new(step: Step) -> Self {
        Self {
            step,
            state: StepState::Waiting,
            pin: None,
            owner: None,
            copy: None,
            evidence: None,
            error: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct DryRun {
    digest: String,
    checked_at: i64,
    #[serde(default)]
    import_checked: bool,
    evidence: Vec<Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Event {
    action: String,
    actor: String,
    at: i64,
    message: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Record {
    schema: u32,
    id: String,
    revision: String,
    label: String,
    phase: Phase,
    updated_at: i64,
    dry_run: Option<DryRun>,
    rows: Vec<Row>,
    history: Vec<Event>,
}

impl Record {
    fn draft(id: &str) -> Self {
        Self {
            schema: 1,
            id: id.into(),
            revision: id.into(),
            label: String::new(),
            phase: Phase::Draft,
            updated_at: now(),
            dry_run: None,
            rows: Vec::new(),
            history: Vec::new(),
        }
    }

    fn editable(&self) -> bool {
        matches!(self.phase, Phase::Draft | Phase::Validated | Phase::DryRun)
    }

    fn begin_check(
        &mut self,
        phase: Phase,
        action: &str,
        actor: &str,
        message: &str,
        save: &mut impl FnMut(&Record) -> Res<()>,
    ) -> Res<()> {
        self.phase = phase;
        self.dry_run = None;
        self.note(action, actor, message);
        save(self)
    }

    fn note(&mut self, action: &str, actor: &str, message: &str) {
        self.revision = action.into();
        self.updated_at = now();
        if self.history.len() == 96 {
            self.history.remove(0);
        }
        self.history.push(Event {
            action: action.into(),
            actor: actor.into(),
            at: self.updated_at,
            message: message.into(),
        });
    }
}

pub(crate) fn list() -> Res<Vec<Record>> {
    Store::system().list()
}

pub(crate) fn read(id: &str) -> Res<Option<Record>> {
    Store::system().read(id)
}

pub(crate) fn command(args: &[String]) -> Res<()> {
    let data = match args {
        [op] if op == "list" => json!(list()?),
        [op, id] if op == "show" => json!(read(id)?.ok_or("No such cleanroom plan")?),
        _ => return Err("Usage: airgap-console cleanroom list | show PLAN".into()),
    };
    println!("{data}");
    Ok(())
}

trait Backend {
    fn pin(&mut self, selection: &Selection) -> Res<Pin>;
    fn dry_run(&mut self, pin: &Pin, owner: &str) -> Res<()>;
    fn materialize(&mut self, pin: &Pin, owner: &str, boot: bool) -> Res<OwnedCopy>;
    fn find_owned(&mut self, pin: &Pin, owner: &str, boot: bool) -> Res<Option<OwnedCopy>>;
    fn observe(&mut self, pin: &Pin, copy: &OwnedCopy, boot: bool) -> Res<bool>;
    fn boot(&mut self, pin: &Pin, copy: &OwnedCopy) -> Res<()>;
    fn stop(&mut self, pin: &Pin, copy: &OwnedCopy) -> Res<()>;
    fn directory(&mut self, gate: &DirectoryGate, require_review: bool) -> Res<Value>;
}

struct Provider<'a> {
    recovery: Access<'a>,
}

impl Backend for Provider<'_> {
    fn pin(&mut self, selection: &Selection) -> Res<Pin> {
        self.recovery.pin(selection)
    }
    fn dry_run(&mut self, pin: &Pin, owner: &str) -> Res<()> {
        self.recovery.dry_run(pin, owner)
    }
    fn materialize(&mut self, pin: &Pin, owner: &str, boot: bool) -> Res<OwnedCopy> {
        self.recovery.materialize(pin, owner, boot)
    }
    fn find_owned(&mut self, pin: &Pin, owner: &str, boot: bool) -> Res<Option<OwnedCopy>> {
        self.recovery.find_owned(pin, owner, boot)
    }
    fn observe(&mut self, pin: &Pin, copy: &OwnedCopy, boot: bool) -> Res<bool> {
        self.recovery.observe(pin, copy, boot)
    }
    fn boot(&mut self, pin: &Pin, copy: &OwnedCopy) -> Res<()> {
        self.recovery.boot(pin, copy)
    }
    fn stop(&mut self, pin: &Pin, copy: &OwnedCopy) -> Res<()> {
        self.recovery.stop(pin, copy)
    }
    fn directory(&mut self, gate: &DirectoryGate, require_review: bool) -> Res<Value> {
        directory::check(gate, require_review)
    }
}

fn validate_record(record: &mut Record, backend: &mut impl Backend) -> Res<()> {
    let mut pins: Vec<Pin> = Vec::new();
    for row in &mut record.rows {
        match &row.step {
            Step::Recover { selection, .. } => {
                let pin = backend.pin(selection)?;
                if pins.iter().any(|prior| prior.conflicts(&pin)) {
                    return Err("Two recovery steps select the same recovery slot".into());
                }
                row.pin = Some(pin.clone());
                pins.push(pin);
            }
            Step::DirectoryEvidence { directory, .. } => {
                backend.directory(directory, false)?;
            }
        }
    }
    record.phase = Phase::Validated;
    Ok(())
}

fn dry_run(record: &Record, backend: &mut impl Backend, action: &str) -> Res<Vec<Value>> {
    record.rows.iter().map(|row| match &row.step {
        Step::Recover { .. } => {
            let pin = row.pin.as_ref().ok_or("Cleanroom step is missing its pinned point or recovery site")?;
            backend.dry_run(pin, action)?;
            Ok(json!({"step":row.step.id(),"selection":pin.receipt(),"point_verified":true,"import_checked":true,"slot_available":true}))
        }
        Step::DirectoryEvidence { directory, .. } => Ok(json!({"step":row.step.id(),"directory":backend.directory(directory, false)?})),
    }).collect()
}

fn authorize_run(record: &Record, proof: &str, resume: bool, timestamp: i64) -> Res<()> {
    let check = record
        .dry_run
        .as_ref()
        .ok_or("A verified dry run is required")?;
    if check.digest != proof {
        return Err("The approved dry-run proof no longer identifies this plan".into());
    }
    if resume {
        if !matches!(record.phase, Phase::Running | Phase::Blocked) {
            return Err("Only an interrupted execution can resume".into());
        }
    } else if !check.import_checked {
        return Err("Run a new dry run to check recovery point import compatibility".into());
    } else if record.phase != Phase::DryRun
        || timestamp < check.checked_at
        || timestamp - check.checked_at >= DRY_RUN_SECONDS
    {
        return Err("The dry run is stale or already used; verify the current draft again".into());
    }
    Ok(())
}

fn run(
    record: &mut Record,
    backend: &mut impl Backend,
    save: &mut impl FnMut(&Record) -> Res<()>,
) -> Res<String> {
    for row in &mut record.rows {
        if row.state == StepState::Verified {
            row.state = StepState::Rechecking;
        }
        row.evidence = None;
        row.error = None;
    }
    record.phase = Phase::Running;
    save(record)?;
    let mut verified = BTreeSet::new();
    for index in 0..record.rows.len() {
        let spec = record.rows[index].step.clone();
        let run_step = (|| {
            if spec
                .after()
                .iter()
                .any(|dependency| !verified.contains(dependency))
            {
                return Err("An earlier step has no current verified evidence".to_owned());
            }
            match &spec {
                Step::Recover { boot, .. } => recover_step(record, index, backend, save, *boot),
                Step::DirectoryEvidence { directory, .. } => backend.directory(directory, true),
            }
        })();
        match run_step {
            Ok(proof) => {
                let row = &mut record.rows[index];
                row.evidence = Some(json!({"observed_at":now(),"proof":proof}));
                row.state = StepState::Verified;
                verified.insert(spec.id().to_owned());
                save(record)?;
            }
            Err(error) => {
                record.rows[index].error = Some(error.clone());
                record.phase = Phase::Blocked;
                save(record)?;
                return Err(format!("Cleanroom step {} is blocked: {error}", spec.id()));
            }
        }
    }
    record.phase = Phase::Verified;
    save(record)?;
    Ok("All selected recovery steps are verified at the isolated site".into())
}

fn recover_step(
    record: &mut Record,
    index: usize,
    backend: &mut impl Backend,
    save: &mut impl FnMut(&Record) -> Res<()>,
    boot: bool,
) -> Res<Value> {
    let pin = record.rows[index]
        .pin
        .clone()
        .ok_or("Recovery step has no pinned point or placement")?;
    if record.rows[index].owner.is_none() {
        let row = &mut record.rows[index];
        row.owner = Some(crate::serve::api::new_id(now()));
        row.state = StepState::Intent;
        save(record)?;
    }
    if record.rows[index].copy.is_none() {
        let owner = record.rows[index]
            .owner
            .as_deref()
            .ok_or("Missing persisted recovery owner")?;
        let copy = backend.materialize(&pin, owner, boot)?;
        let row = &mut record.rows[index];
        row.copy = Some(copy);
        row.state = StepState::Materialized;
        save(record)?;
    }
    let row = &record.rows[index];
    let copy = row.copy.as_ref().ok_or("Missing owned recovery copy")?;
    if row.state == StepState::Materialized && boot {
        backend.boot(&pin, copy)?;
    }
    let running = backend.observe(&pin, copy, boot)?;
    if running != boot {
        return Err("The owned copy's power state no longer matches the authorized check".into());
    }
    Ok(
        json!({"selection":pin.receipt(),"guest_identity":copy.identity(),"running":running,"isolated":true}),
    )
}

fn containment(
    record: &mut Record,
    backend: &mut impl Backend,
    save: &mut impl FnMut(&Record) -> Res<()>,
) -> Res<String> {
    record.phase = Phase::Containing;
    save(record)?;
    let mut blocked = Vec::new();
    for index in (0..record.rows.len()).rev() {
        let row = &mut record.rows[index];
        let (Some(owner), Some(pin), Step::Recover { boot, .. }) =
            (&row.owner, &row.pin, &row.step)
        else {
            continue;
        };
        let result = (|| {
            let copy = match row.copy.as_ref() {
                Some(copy) => Some(copy.clone()),
                None => backend.find_owned(pin, owner, *boot)?,
            };
            if let Some(ref copy) = copy
                && let Err(error) = backend.stop(pin, copy)
            {
                return match backend.find_owned(pin, owner, *boot) {
                    Ok(None) => Ok(None),
                    _ => Err(error),
                };
            }
            Ok::<_, String>(copy)
        })();
        match result {
            Ok(copy) => {
                let copy_present = copy.is_some();
                if copy_present {
                    row.copy = copy;
                }
                row.evidence = Some(
                    json!({"observed_at":now(),"proof":{"contained":true,"copy_present":copy_present}}),
                );
                row.state = StepState::Contained;
                row.error = None;
            }
            Err(error) => {
                row.error = Some(error);
                blocked.push(row.step.id().to_owned());
            }
        }
        save(record)?;
    }
    record.phase = if blocked.is_empty() {
        Phase::Contained
    } else {
        Phase::ContainmentBlocked
    };
    save(record)?;
    if blocked.is_empty() {
        Ok("All owned cleanroom copies are stopped or absent".into())
    } else {
        Err(format!(
            "Containment is unresolved for {}",
            blocked.join(", ")
        ))
    }
}
