use crate::model::{self, Method, Plan, Result, Target};
#[cfg(any(windows, test))]
use crate::model::{Hardware, PointFormat};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
#[cfg(any(windows, test))]
use std::net::Ipv4Addr;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
#[cfg(any(windows, test))]
pub(crate) enum Step {
    Promote,
    BareMetal,
    Verify,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg(any(windows, test))]
pub(crate) struct Observation {
    pub observed_at: u64,
    pub machine_uuid: String,
    pub hardware: Hardware,
    pub computer_name: String,
    pub windows_server: bool,
    pub winre: bool,
    pub domain_member: bool,
    pub dc: bool,
    pub empty_disks: BTreeSet<String>,
    pub other_internal_disks: bool,
    pub backup_read_only: bool,
    pub network: Vec<Interface>,
    pub default_route: bool,
    pub unexpected_route: bool,
    pub source_answers: BTreeSet<Ipv4Addr>,
    pub proof: Option<Replication>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg(any(windows, test))]
pub(crate) struct Interface {
    pub mac: String,
    pub addresses: BTreeSet<Ipv4Addr>,
    pub dns: BTreeSet<Ipv4Addr>,
    pub routable_ipv6: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Replication {
    pub controller: String,
    pub controller_guid: String,
    pub domain_guid: String,
    pub forest_guid: String,
    pub dns_ok: bool,
    pub sysvol: bool,
    pub netlogon: bool,
    pub dcdiag_ok: bool,
    pub writable: bool,
    pub failures: usize,
    #[serde(default)]
    pub dns_partitions: BTreeSet<String>,
    pub partners: Vec<Partner>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Partner {
    pub controller: String,
    pub guid: String,
    pub naming_context: String,
    pub last_success: u64,
    pub failures: usize,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Review {
    pub schema: u32,
    pub plan_sha256: String,
    pub reviewed_at: u64,
    pub receipts: Vec<Receipt>,
    pub seed_checks: Vec<SeedReview>,
    #[serde(default)]
    pub source_checks: Vec<crate::replication::SourceCheck>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SeedReview {
    pub target: String,
    pub reviewed_at: u64,
    pub selected_point_restored: bool,
    pub clean_scan_passed: bool,
    pub sysvol_recovery_checked: bool,
    pub metadata_cleanup_checked: bool,
    pub cross_domain_review: bool,
    #[serde(default)]
    pub retired_controllers: Vec<RetiredController>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RetiredController {
    pub controller: String,
    pub controller_guid: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Outcome {
    RebootRequired,
    BareMetalApplied,
    SeedReady,
    Replicated,
    Contained,
    ContainmentRequired,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Receipt {
    pub schema: u32,
    pub plan_sha256: String,
    pub target: String,
    pub machine_uuid: String,
    pub isolation: String,
    pub observed_at: u64,
    pub outcome: Outcome,
    pub proof: Option<Replication>,
}

#[cfg(any(windows, test))]
pub(crate) trait Adapter {
    fn now(&self) -> u64;
    fn inspect(&mut self, plan: &Plan, target: &Target, step: Step) -> Result<Observation>;
    fn apply(&mut self, plan: &Plan, target: &Target, step: Step) -> Result<()>;
    fn contain(&mut self, plan: &Plan, target: &Target) -> Result<()>;
}

#[cfg(any(windows, test))]
pub(crate) struct Request<'a> {
    pub plan: &'a Plan,
    pub target: &'a Target,
    pub plan_sha256: &'a str,
    pub step: Step,
    pub review: Option<&'a Review>,
    pub now: u64,
}

#[cfg(any(windows, test))]
pub(crate) fn execute(
    request: &Request<'_>,
    adapter: &mut impl Adapter,
    before_apply: impl FnOnce() -> Result<()>,
) -> Result<Receipt> {
    let Request {
        plan,
        target,
        plan_sha256,
        step,
        review,
        now,
    } = *request;
    plan.validate(now)?;
    let target = plan.target(&target.id)?;
    validate_dependencies(plan, target, plan_sha256, review, now)?;
    if !matches!(
        (step, &target.method),
        (Step::Promote, Method::Replica { .. })
            | (
                Step::BareMetal,
                Method::Seed {
                    point: crate::model::Point {
                        format: PointFormat::BareMetal { .. },
                        ..
                    }
                }
            )
            | (Step::Verify, _)
    ) {
        return Err("Selected recovery step disagrees with the signed target method".into());
    }
    if step == Step::Verify && matches!(target.method, Method::Seed { .. }) {
        validate_seed_review(plan, target, plan_sha256, review, now)?;
    }
    let observed = adapter.inspect(plan, target, step)?;
    let now = adapter.now();
    plan.validate(now)?;
    validate_dependencies(plan, target, plan_sha256, review, now)?;
    if step == Step::Verify && matches!(target.method, Method::Seed { .. }) {
        validate_seed_review(plan, target, plan_sha256, review, now)?;
    }
    // A mismatch must never result in a command on the inspected machine.
    if observed.machine_uuid != target.machine_uuid
        || observed.hardware != target.hardware
        || !model::fresh_observation(now, observed.observed_at)
    {
        return Err("Local target identity or timing disagrees with the signed plan".into());
    }
    let base = Receipt {
        schema: 1,
        plan_sha256: plan_sha256.into(),
        target: target.id.clone(),
        machine_uuid: target.machine_uuid.clone(),
        isolation: plan.isolation.id.clone(),
        observed_at: observed.observed_at,
        outcome: Outcome::ContainmentRequired,
        proof: None,
    };
    if let Err(error) = validate_local(plan, target, step, &observed) {
        if step == Step::Verify && observed.dc {
            return Ok(contain(base, adapter.contain(plan, target)));
        }
        return Err(error);
    }
    match step {
        Step::Verify => {
            let Some(proof) = observed.proof else {
                return Ok(contain(base, adapter.contain(plan, target)));
            };
            if let Ok(outcome) = verify_replication(plan, target, &proof, now) {
                Ok(Receipt {
                    outcome,
                    proof: Some(proof),
                    ..base
                })
            } else {
                Ok(contain(base, adapter.contain(plan, target)))
            }
        }
        Step::Promote | Step::BareMetal => {
            before_apply()?;
            match adapter.apply(plan, target, step) {
                Ok(()) => Ok(Receipt {
                    // A whole-server restore can take hours after preflight.
                    observed_at: adapter.now(),
                    outcome: if step == Step::Promote {
                        Outcome::RebootRequired
                    } else {
                        Outcome::BareMetalApplied
                    },
                    ..base
                }),
                Err(_) => Ok(contain(base, adapter.contain(plan, target))),
            }
        }
    }
}

#[cfg(any(windows, test))]
fn contain(mut receipt: Receipt, result: Result<()>) -> Receipt {
    if result.is_ok() {
        receipt.outcome = Outcome::Contained;
    }
    receipt
}

#[cfg(any(windows, test))]
fn validate_local(plan: &Plan, target: &Target, step: Step, observed: &Observation) -> Result<()> {
    if observed.default_route || observed.unexpected_route {
        return Err("Destination has an unexpected network route".into());
    }
    if step == Step::BareMetal {
        if !observed.winre
            || observed.empty_disks != target.empty_disks
            || observed.other_internal_disks
            || !observed.backup_read_only
        {
            return Err(
                "WinRE did not find exactly the selected pristine destination disks".into(),
            );
        }
        if observed.network.is_empty() {
            return Ok(());
        }
    }
    let [interface] = observed.network.as_slice() else {
        return Err("Exactly one isolated recovery interface must be active".into());
    };
    if interface.mac != target.mac
        || interface.addresses != BTreeSet::from([target.ipv4])
        || interface.routable_ipv6
        || interface.dns.iter().any(|ip| {
            let local_dns = step == Step::Verify && observed.dc && *ip == Ipv4Addr::LOCALHOST;
            !local_dns
                && *ip != target.ipv4
                && !plan.isolation.peers.values().any(|expected| expected == ip)
        })
    {
        return Err(
            "Destination interface or DNS does not match the signed isolated network".into(),
        );
    }
    match step {
        Step::Promote => {
            if !observed.windows_server
                || observed.winre
                || observed.domain_member
                || observed.dc
                || !observed
                    .computer_name
                    .eq_ignore_ascii_case(&target.computer_name)
            {
                return Err(
                    "Promotion requires the selected freshly installed Windows Server".into(),
                );
            }
            let Method::Replica { source, .. } = &target.method else {
                return Err("Invalid promotion method".into());
            };
            if observed.source_answers != BTreeSet::from([plan.isolation.peers[source]]) {
                return Err(
                    "The selected writable replica does not resolve to its isolated address".into(),
                );
            }
        }
        Step::Verify if !observed.windows_server || observed.winre || !observed.dc => {
            return Err("Selected server has not started as a domain controller".into());
        }
        _ => (),
    }
    Ok(())
}

fn validate_dependencies(
    plan: &Plan,
    target: &Target,
    plan_hash: &str,
    review: Option<&Review>,
    now: u64,
) -> Result<()> {
    if target.dependencies.is_empty() {
        return Ok(());
    }
    let review = verified_review(review, plan_hash, now)?;
    for dependency in &target.dependencies {
        let dependency_target = plan.target(dependency)?;
        if matches!(dependency_target.method, Method::Seed { .. }) {
            validate_seed_review(plan, dependency_target, plan_hash, Some(review), now)?;
        }
        let receipt = review
            .receipts
            .iter()
            .find(|r| r.target == *dependency)
            .ok_or("A selected predecessor has no reviewed receipt")?;
        validate_receipt(plan, dependency_target, receipt, plan_hash, now)?;
    }
    Ok(())
}

fn validate_seed_review(
    plan: &Plan,
    target: &Target,
    plan_hash: &str,
    review: Option<&Review>,
    now: u64,
) -> Result<()> {
    let review = verified_review(review, plan_hash, now)?;
    let seed = review
        .seed_checks
        .iter()
        .find(|r| r.target == target.id)
        .ok_or("The restored first controller has no operator-reviewed evidence")?;
    if !model::fresh_observation(now, seed.reviewed_at)
        || seed.reviewed_at < plan.issued_at
        || seed.reviewed_at > review.reviewed_at
        || !seed.selected_point_restored
        || !seed.clean_scan_passed
        || !seed.sysvol_recovery_checked
        || !seed.metadata_cleanup_checked
        || plan.forest.domains.len() > 1 && !seed.cross_domain_review
    {
        return Err("First-controller restore, cleanliness, SYSVOL, metadata or cross-domain review is incomplete".into());
    }
    let original = &plan.forest.domains[&target.domain].controllers;
    let mut retired = BTreeSet::new();
    for dc in &seed.retired_controllers {
        let name = &dc.controller;
        if !retired.insert(name)
            || !original
                .get(name)
                .is_some_and(|prior| prior.guid == dc.controller_guid)
            || plan.isolation.peers.contains_key(name)
            || plan.targets.iter().any(|t| {
                t.controller_name() == *name
                    || matches!(&t.method, Method::Replica {source, ..} if source == name)
            })
        {
            return Err("Retired controller must identify a distinct, unused original in the restored domain".into());
        }
    }
    Ok(())
}

fn verified_review<'a>(
    review: Option<&'a Review>,
    plan_hash: &str,
    now: u64,
) -> Result<&'a Review> {
    review
        .filter(|r| {
            r.schema == 1
                && r.plan_sha256 == plan_hash
                && model::fresh_observation(now, r.reviewed_at)
        })
        .ok_or_else(|| "A current review signed for the exact recovery plan is required".into())
}

fn validate_receipt(
    plan: &Plan,
    target: &Target,
    receipt: &Receipt,
    plan_hash: &str,
    now: u64,
) -> Result<()> {
    if receipt.schema != 1
        || receipt.plan_sha256 != plan_hash
        || receipt.target != target.id
        || receipt.machine_uuid != target.machine_uuid
        || receipt.isolation != plan.isolation.id
        || receipt.observed_at < plan.issued_at
        || !model::fresh_observation(now, receipt.observed_at)
    {
        return Err("Receipt identity, isolation, or timing does not match the signed plan".into());
    }
    let proof = receipt
        .proof
        .as_ref()
        .ok_or("Recovery receipt contains no verified directory observation")?;
    if verify_replication(plan, target, proof, now)? != receipt.outcome {
        return Err("Recovery receipt overstates the directory evidence".into());
    }
    Ok(())
}

pub(crate) fn verify_replication(
    plan: &Plan,
    target: &Target,
    proof: &Replication,
    now: u64,
) -> Result<Outcome> {
    if proof.controller != target.controller_name() {
        return Err("Controller name differs from the recovery target".into());
    }
    validate_health(plan, target, proof, now)?;
    match &target.method {
        Method::Replica { source, .. } => {
            let source_guid = &plan.forest.domains[&target.domain].controllers[source].guid;
            let context = crate::replication::dn(&target.domain);
            if proof.partners.iter().any(|p| {
                &p.controller == source
                    && p.naming_context.eq_ignore_ascii_case(&context)
                    && source_guid == &p.guid
            }) {
                Ok(Outcome::Replicated)
            } else {
                Err(
                    "No fresh domain-partition replication from the selected writable source"
                        .into(),
                )
            }
        }
        Method::Seed { point } => {
            if proof.controller_guid != point.controller_guid {
                return Err("Restored seed has the wrong controller generation".into());
            }
            Ok(Outcome::SeedReady)
        }
    }
}

pub(crate) fn validate_health(
    plan: &Plan,
    target: &Target,
    proof: &Replication,
    now: u64,
) -> Result<()> {
    let domain = &plan.forest.domains[&target.domain];
    if !model::guid(&proof.controller_guid)
        || proof.domain_guid != domain.directory_guid
        || proof.forest_guid != plan.forest.directory_guid
        || !proof.dns_ok
        || !proof.sysvol
        || !proof.netlogon
        || !proof.dcdiag_ok
        || !proof.writable
        || proof.failures != 0
    {
        return Err("Controller identity, DNS, SYSVOL, NETLOGON or health checks failed".into());
    }
    if proof.partners.iter().any(|p| {
        p.failures != 0
            || !model::guid(&p.guid)
            || p.controller == proof.controller
            || !model::fresh_observation(now, p.last_success)
            || p.last_success < plan.issued_at
            || !(plan.isolation.peers.contains_key(&p.controller)
                || plan
                    .targets
                    .iter()
                    .any(|target| target.controller_name() == p.controller))
    }) {
        return Err(
            "Replication includes a failed, stale or unapproved partner observation".into(),
        );
    }
    Ok(())
}

pub(crate) fn review_scope(
    plan: &Plan,
    plan_hash: &str,
    review: &Review,
    now: u64,
) -> Result<BTreeSet<String>> {
    plan.validate(now)?;
    let review = verified_review(Some(review), plan_hash, now)?;
    let mut verified = BTreeSet::new();
    let mut target_receipts = BTreeSet::new();
    let mut seeds = BTreeSet::new();
    for check in &review.seed_checks {
        if !seeds.insert(&check.target)
            || !matches!(plan.target(&check.target)?.method, Method::Seed { .. })
        {
            return Err("Unexpected or duplicate first-controller review".into());
        }
    }
    for receipt in &review.receipts {
        if receipt.observed_at > review.reviewed_at {
            return Err("Review predates a destination observation".into());
        }
        let target = plan.target(&receipt.target)?;
        if !target_receipts.insert(&target.id) {
            return Err("Review contains duplicate target receipts".into());
        }
        validate_dependencies(plan, target, plan_hash, Some(review), now)?;
        if matches!(target.method, Method::Seed { .. }) {
            validate_seed_review(plan, target, plan_hash, Some(review), now)?;
        }
        validate_receipt(plan, target, receipt, plan_hash, now)?;
        if receipt.outcome == Outcome::Replicated {
            verified.insert(target.domain.clone());
        }
    }
    if target_receipts.len() != plan.targets.len() || verified != plan.selected_domains()? {
        return Err(
            "A selected target or domain lacks reviewed post-recovery replication evidence".into(),
        );
    }
    crate::replication::verify_pairs(plan, plan_hash, review, now)?;
    if verified.len() > 1 {
        let forest_context = crate::replication::dn(&plan.forest.dns_name);
        let config = format!("CN=Configuration,{forest_context}");
        let controllers: BTreeMap<_, _> = review
            .receipts
            .iter()
            .filter_map(|r| {
                let proof = r.proof.as_ref()?;
                let target = plan.target(&r.target).ok()?;
                Some((&proof.controller, (&proof.controller_guid, &target.domain)))
            })
            .collect();
        let mut edges = Vec::new();
        for receipt in &review.receipts {
            let target = plan.target(&receipt.target)?;
            let proof = receipt
                .proof
                .as_ref()
                .ok_or("Missing reviewed controller evidence")?;
            for partner in &proof.partners {
                if partner.naming_context.eq_ignore_ascii_case(&config)
                    && let Some((guid, domain)) = controllers.get(&partner.controller)
                    && *guid == &partner.guid
                    && *domain != &target.domain
                {
                    edges.push((&target.domain, *domain));
                }
            }
        }
        let mut linked = BTreeSet::from([verified.first().ok_or("Missing selected domains")?]);
        loop {
            let previous = linked.len();
            for (left, right) in &edges {
                if linked.contains(left) || linked.contains(right) {
                    linked.insert(left);
                    linked.insert(right);
                }
            }
            if linked.len() == previous {
                break;
            }
        }
        if linked.len() != verified.len() {
            return Err("Selected domains lack fresh configuration-partition replication connecting the recovery scope".into());
        }
    }
    Ok(verified)
}
