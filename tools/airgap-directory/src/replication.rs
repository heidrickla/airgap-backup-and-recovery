//! Require local observations at both ends. A promotion can look healthy on
//! the new controller while its source cannot resolve the new replica yet.
use crate::model::{self, Method, Plan, Result, Target};
use crate::operations::{self, Outcome, Replication, Review};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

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
    operations::validate_health(plan, target, proof, check.observed_at, now)?;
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

// AD records inbound neighbors. Walking both ways from one controller proves
// every selected controller can send to and receive from the rest, including
// through intermediate controllers. Each partition has its own topology.
fn check_paths(partition: &str, observations: &[&Replication]) -> Result<()> {
    let mut nodes = BTreeMap::new();
    for proof in observations {
        let key = (&proof.controller, &proof.controller_guid);
        let index = nodes.len();
        nodes.entry(key).or_insert(index);
    }
    if nodes.len() < 2 {
        return Ok(());
    }
    let mut inbound = vec![BTreeSet::new(); nodes.len()];
    let mut outbound = vec![BTreeSet::new(); nodes.len()];
    for proof in observations {
        let local = nodes[&(&proof.controller, &proof.controller_guid)];
        for p in &proof.partners {
            if p.naming_context.eq_ignore_ascii_case(partition)
                && let Some(&remote) = nodes.get(&(&p.controller, &p.guid))
            {
                inbound[local].insert(remote);
                outbound[remote].insert(local);
            }
        }
    }
    for graph in [inbound, outbound] {
        let mut reached = BTreeSet::new();
        let mut pending = vec![0];
        while let Some(dc) = pending.pop() {
            if reached.insert(dc) {
                pending.extend(&graph[dc]);
            }
        }
        if reached.len() != nodes.len() {
            return Err(format!(
                "Selected controllers lack two-way replication paths for {partition}"
            ));
        }
    }
    Ok(())
}

pub(crate) fn verify_pairs(plan: &Plan, hash: &str, review: &Review, now: u64) -> Result<()> {
    let mut checked = BTreeSet::new();
    let mut observations = Vec::new();
    let mut identities: BTreeMap<_, _> = plan
        .forest
        .domains
        .values()
        .flat_map(|d| d.controllers.iter().map(|(name, dc)| (name, &dc.guid)))
        .collect();
    let mut ids: BTreeSet<_> = identities.values().copied().collect();
    let config = format!("CN=Configuration,{}", dn(&plan.forest.dns_name));
    let schema = format!("CN=Schema,{config}");
    for receipt in &review.receipts {
        let local = receipt.proof.as_ref().ok_or("No controller observation")?;
        observations.push(local);
        if receipt.outcome != Outcome::Replicated {
            continue;
        }
        let target = plan.target(&receipt.target)?;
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
        observations.push(peer);
        if !ids.insert(&local.controller_guid)
            || identities
                .insert(&local.controller, &local.controller_guid)
                .is_some()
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
    // A second valid path must not hide a neighbor from a different generation.
    for p in observations.iter().flat_map(|proof| &proof.partners) {
        if identities.get(&p.controller).copied() != Some(&p.guid) {
            return Err(
                "Replication partner differs from the inventory or verified targets".into(),
            );
        }
    }
    if plan.selected_domains()?.len() > 1 {
        check_paths(&config, &observations)?;
        check_paths(&schema, &observations)?;
        let dns = format!("DC=ForestDnsZones,{}", dn(&plan.forest.dns_name));
        let dns_hosts: Vec<_> = observations
            .into_iter()
            .filter(|p| {
                p.dns_partitions
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(&dns))
            })
            .collect();
        check_paths(&dns, &dns_hosts)?;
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
