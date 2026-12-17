use super::{Job, Member, Res, batch::Batch, digest};
use crate::sources::{
    access::{Resolution, Route, Snapshot},
    membership::{Kind, Target, valid_target},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub(super) const MAX_MEMBERS: usize = 128;

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub source: String,
    pub kind: Kind,
    pub id: String,
    pub label: String,
    pub exclude: bool,
}

impl Rule {
    fn target(&self) -> Target {
        Target {
            kind: self.kind,
            id: self.id.clone(),
            label: self.label.clone(),
        }
    }
}

pub(super) fn validate_rules(members: &[Member], rules: &[Rule]) -> Res<()> {
    if rules.len() > 32 {
        return Err("Choose at most 32 membership rules per job".into());
    }
    if members.is_empty() && rules.iter().all(|r| r.exclude) {
        return Err("Choose a system or add an inclusion rule".into());
    }
    let mut keys = BTreeSet::new();
    for r in rules {
        if !crate::validate::id_ok(&r.source)
            || !valid_target(&r.target())
            || (!r.exclude && r.kind == Kind::Vm)
            || !keys.insert((&r.source, r.kind, &r.id, r.exclude))
        {
            return Err("Choose distinct membership rules from the inventory".into());
        }
    }
    Ok(())
}

pub(super) fn generation(job: &Job) -> String {
    digest(&json!([job.members, job.rules]))
}

pub(super) fn refresh(job: &Job) -> Res<Snapshot> {
    let ids = job
        .members
        .iter()
        .map(|m| m.source.as_str())
        .chain(job.rules.iter().map(|r| r.source.as_str()))
        .collect();
    Snapshot::refresh(&ids)
}

#[derive(Clone, Copy)]
pub(super) struct Scope<'a> {
    pub members: &'a [Member],
    pub snapshot: Option<&'a Snapshot>,
}

impl<'a> Scope<'a> {
    pub fn exact(members: &'a [Member]) -> Self {
        Self {
            members,
            snapshot: None,
        }
    }

    pub fn matches(self, frozen: &Member, current: &Member) -> bool {
        frozen == current
            || self
                .snapshot
                .is_some_and(|snapshot| snapshot.same_identity(frozen, current))
    }

    pub fn current(self, frozen: &Member) -> Option<&'a Member> {
        self.members
            .iter()
            .find(|member| !member.selection.is_empty() && self.matches(frozen, member))
    }
}

#[derive(Debug, Serialize)]
struct System {
    source: String,
    object: String,
    label: String,
    name: String,
}

#[derive(Debug, Serialize)]
struct Unavailable {
    system: System,
    reason: String,
}

impl System {
    fn new(snapshot: &Snapshot, member: &Member) -> Self {
        Self {
            source: member.source.clone(),
            object: member.object.clone(),
            label: snapshot.label(&member.source).into(),
            name: member.name.clone(),
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct Effective {
    pub members: Vec<Member>,
    excluded: Vec<System>,
}

impl Effective {
    pub(super) fn issue(&self) -> Option<String> {
        self.members
            .is_empty()
            .then(|| "Membership selected zero backup systems. No backup was started.".into())
    }

    fn identified(&self) -> impl Iterator<Item = &Member> {
        self.members.iter().filter(|m| !m.selection.is_empty())
    }

    pub fn run_members(&self, previous: Option<&Batch>) -> Vec<Member> {
        self.members
            .iter()
            .map(|member| {
                if member.selection.is_empty()
                    && let Some(prior) = previous.into_iter().flat_map(Batch::entries).find(|row| {
                        let old = &row.member;
                        old.source == member.source
                            && old.object == member.object
                            && !old.selection.is_empty()
                    })
                {
                    // Keep the old identity proof while the source cannot provide a UUID.
                    // Dispatch still requires a current identity match.
                    return prior.member.clone();
                }
                member.clone()
            })
            .collect()
    }
}

pub(super) fn expand(snapshot: &Snapshot, members: &[Member], rules: &[Rule]) -> Res<Effective> {
    validate_rules(members, rules)?;
    let mut added = BTreeMap::<&str, BTreeSet<String>>::new();
    let mut excluded = BTreeMap::<&str, BTreeSet<String>>::new();
    let mut effective = Effective::default();
    for r in rules {
        let set = if r.exclude { &mut excluded } else { &mut added };
        set.entry(&r.source).or_default().extend(snapshot.matches(
            &r.source,
            &r.target(),
            r.exclude,
        )?);
    }
    let denied = |m: &Member| {
        excluded
            .get(m.source.as_str())
            .is_some_and(|ids| ids.contains(&m.object))
    };
    let mut members: BTreeMap<_, _> = members
        .iter()
        .cloned()
        .map(|m| ((m.source.clone(), m.object.clone()), m))
        .collect();
    for (source, ids) in added {
        for (m, _) in snapshot.rule_members(source, &ids)? {
            members
                .entry((m.source.clone(), m.object.clone()))
                .or_insert(m);
        }
    }
    for (_, m) in members {
        if denied(&m) {
            effective.excluded.push(System::new(snapshot, &m));
        } else {
            effective.members.push(m);
        }
    }
    if effective.members.len() > MAX_MEMBERS {
        return Err(format!(
            "Membership matches more than {MAX_MEMBERS} systems. Narrow the rules before running this job."
        ));
    }
    let mut services = BTreeMap::<String, &str>::new();
    for m in effective.identified() {
        if let Ok(Route::Service(unit)) =
            snapshot.route(m, &Resolution::Save(std::slice::from_ref(m)))
            && let Some(other) = services.insert(unit, &m.name)
        {
            return Err(format!(
                "{other} and {} use the same backup service. Assign distinct services or exclude one system.",
                m.name
            ));
        }
    }
    Ok(effective)
}

pub(super) fn cached(snapshot: &Snapshot, job: &Job) -> Res<Vec<Member>> {
    if job.rules.is_empty() {
        return Ok(job.members.clone());
    }
    Ok(expand(snapshot, &job.members, &job.rules)?
        .identified()
        .cloned()
        .collect())
}

pub(super) fn with_cached_scope<T>(job: &Job, use_scope: impl FnOnce(Scope<'_>) -> T) -> Res<T> {
    if job.rules.is_empty() {
        return Ok(use_scope(Scope::exact(&job.members)));
    }
    let snapshot = Snapshot::read()?;
    let plan = expand(&snapshot, &job.members, &job.rules)?;
    Ok(use_scope(Scope {
        members: &plan.members,
        snapshot: Some(&snapshot),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PreviewRequest {
    id: String,
    revision: String,
    members: Vec<Member>,
    rules: Vec<Rule>,
}

pub(crate) fn preview(request: PreviewRequest) -> Res<Value> {
    let all = super::definitions(&super::read()?, &crate::sources::view());
    let previous = if request.id.is_empty() && request.revision.is_empty() {
        None
    } else {
        let job = all.get(&request.id).ok_or("Job is no longer available")?;
        if request.revision != super::revision(&request.id, job, &crate::timers::view(&request.id))
        {
            return Err("The job changed. Reopen the editor to preview membership.".into());
        }
        Some(job)
    };
    review(&request.id, previous, &request.members, &request.rules)
}

pub(super) fn review(
    id: &str,
    previous: Option<&Job>,
    pinned: &[Member],
    rules: &[Rule],
) -> Res<Value> {
    super::validate_members(pinned, !rules.is_empty())?;
    if super::kind(id) == "service"
        || (rules.is_empty() && previous.is_none_or(|job| job.rules.is_empty()))
    {
        return Err("This job has no membership rules to review.".into());
    }
    let snapshot = Snapshot::read()?;
    let (before, baseline) = if let Some(job) = previous {
        if let Some(batch) = super::runner::load(id)?.filter(|b| b.pending_membership.is_none()) {
            (
                batch.results.into_iter().map(|row| row.member).collect(),
                "Last run",
            )
        } else {
            (
                cached(&snapshot, job).unwrap_or_else(|_| job.members.clone()),
                "Saved job",
            )
        }
    } else {
        (vec![], "New job")
    };
    compare(
        &snapshot,
        previous,
        &PreviewRequest {
            id: id.into(),
            revision: String::new(),
            members: pinned.to_vec(),
            rules: rules.to_vec(),
        },
        &before,
        baseline,
    )
}

fn compare(
    snapshot: &Snapshot,
    previous: Option<&Job>,
    draft: &PreviewRequest,
    before: &[Member],
    baseline: &str,
) -> Res<Value> {
    let id = draft.id.as_str();
    let planned = expand(snapshot, &draft.members, &draft.rules)?;
    let added: Vec<_> = planned
        .identified()
        .filter(|m| !before.iter().any(|b| snapshot.same_identity(b, m)))
        .map(|m| System::new(snapshot, m))
        .collect();
    let removed: Vec<_> = before
        .iter()
        .filter(|m| !m.selection.is_empty())
        .filter(|m| !planned.identified().any(|a| snapshot.same_identity(m, a)))
        .map(|m| System::new(snapshot, m))
        .collect();
    let mut unavailable = Vec::new();
    for member in &planned.members {
        let reason = match snapshot.route(member, &Resolution::Run) {
            _ if member.selection.is_empty() => "VM identity is unavailable".into(),
            Ok(Route::Engine) => continue,
            Ok(_) if id == super::IMAGE => {
                "VM image exports require the primary VMware engine".into()
            }
            Ok(_) => continue,
            Err(error) => error,
        };
        unavailable.push(Unavailable {
            system: System::new(snapshot, member),
            reason,
        });
    }
    let mut review = json!({
        "baseline": baseline,
        "members": planned.identified().map(|m| System::new(snapshot, m)).collect::<Vec<_>>(),
        "added": added,
        "removed": removed,
        "excluded": planned.excluded,
        "unavailable": unavailable,
    });
    review["token"] = json!(digest(&json!([
        id,
        previous,
        draft.members,
        draft.rules,
        planned.members,
        before,
        review
    ])));
    Ok(review)
}
