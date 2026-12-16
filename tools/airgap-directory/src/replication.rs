//! Require local observations at both ends. A promotion can look healthy on
//! the new controller while its source cannot resolve the new replica yet.
use crate::model::{self, Method, Plan, Result, Target};
use crate::operations::{self, Outcome, Replication, Review};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceCheck {
    pub plan_sha256: String,
    pub target: String,
    pub observed_at: u64,
    pub proof: Replication,
}

pub(crate) fn dn(domain: &str) -> String {
    domain
        .split('.')
        .map(|label| format!("DC={label}"))
        .collect::<Vec<_>>()
        .join(",")
}

pub(crate) fn check_source(
    plan: &Plan,
    hash: &str,
    target: &Target,
    check: &SourceCheck,
    now: u64,
) -> Result<()> {
    plan.validate(now)?;
    let Method::Replica { source, .. } = &target.method else {
        return Err("A source check can only refer to a selected new replica".into());
    };
    let proof = &check.proof;
    let dc = plan.forest.domains[&target.domain]
        .controllers
        .get(source)
        .ok_or("The writable source is missing from the signed inventory")?;
    if check.plan_sha256 != hash
        || check.target != target.id
        || check.observed_at < plan.issued_at
        || !model::fresh_observation(now, check.observed_at)
        || proof.controller != *source
        || dc.guid != proof.controller_guid
        || dc.read_only
    {
        return Err("Source controller identity, plan or observation time differs".into());
    }
    operations::validate_health(plan, target, proof, check.observed_at)?;
    let domain = dn(&target.domain);
    if !proof.partners.iter().any(|p| {
        p.controller == target.controller_name() && p.naming_context.eq_ignore_ascii_case(&domain)
    }) {
        return Err("The source has not received the new replica's domain partition".into());
    }
    Ok(())
}

fn has_partition(local: &Replication, other: &Replication, partition: &str) -> bool {
    local.partners.iter().any(|p| {
        p.controller == other.controller
            && p.guid == other.controller_guid
            && p.naming_context.eq_ignore_ascii_case(partition)
    })
}

pub(crate) fn verify_pairs(plan: &Plan, hash: &str, review: &Review, now: u64) -> Result<()> {
    let mut checked = BTreeSet::new();
    let config = format!("CN=Configuration,{}", dn(&plan.forest.dns_name));
    let schema = format!("CN=Schema,{config}");
    for receipt in &review.receipts {
        if receipt.observed_at > review.reviewed_at {
            return Err("Review predates a recovery receipt".into());
        }
        if receipt.outcome != Outcome::Replicated {
            continue;
        }
        let target = plan.target(&receipt.target)?;
        let local = receipt.proof.as_ref().ok_or("No replica observation")?;
        let source = review
            .source_checks
            .iter()
            .find(|r| r.target == receipt.target)
            .ok_or("Collect the selected source controller's inbound replication evidence")?;
        if !checked.insert(&source.target) || source.observed_at > review.reviewed_at {
            return Err("Repeated source observation or review predates the observation".into());
        }
        check_source(plan, hash, target, source, now)?;
        let peer = &source.proof;
        if local.controller_guid == peer.controller_guid
            || plan
                .forest
                .domains
                .values()
                .flat_map(|d| d.controllers.values())
                .any(|dc| dc.guid == local.controller_guid)
        {
            return Err("The new replica reused a previous controller identity".into());
        }
        let domain = dn(&target.domain);
        let mut required = BTreeSet::from([domain, config.clone(), schema.clone()]);
        for name in &local.dns_partitions {
            if peer
                .dns_partitions
                .iter()
                .any(|other| name.eq_ignore_ascii_case(other))
            {
                required.insert(name.clone());
            }
        }
        for name in required {
            if !has_partition(local, peer, &name) || !has_partition(peer, local, &name) {
                return Err(format!(
                    "Missing reciprocal replication for {} on {name}",
                    target.id
                ));
            }
        }
    }
    if checked.len() != review.source_checks.len() {
        return Err("Unexpected or duplicate source replication evidence".into());
    }
    Ok(())
}

pub(crate) fn summary(plan: &Plan, hash: &str, review: &Review, now: u64) -> Result<Value> {
    let domains = operations::review_scope(plan, hash, review, now)?;
    let mut retired = Vec::new();
    for seed in &review.seed_checks {
        let target = plan.target(&seed.target)?;
        for dc in &seed.retired_controllers {
            retired.push(json!({
                "domain":target.domain, "controller":dc.controller, "controller_guid":dc.controller_guid,
                "reviewed_at":seed.reviewed_at
            }));
        }
    }
    let replicas = review
        .receipts
        .iter()
        .filter(|r| r.outcome == Outcome::Replicated)
        .map(|r| {
            let target = plan.target(&r.target)?;
            let proof = r
                .proof
                .as_ref()
                .ok_or("Missing verified replica identity")?;
            Ok(
                json!({"target":r.target,"domain":target.domain,"observed_at":r.observed_at,
                "controller":proof.controller,"controller_guid":proof.controller_guid}),
            )
        })
        .collect::<Result<Vec<Value>>>()?;
    Ok(
        json!({"schema":1,"plan_sha256":hash,"verified_domains":domains,
        "verified_replicas":replicas,"retired_controllers":retired,"network":"isolated"}),
    )
}
