//! Report only the scope authenticated by the existing isolated AD verifier.
use super::*;
use std::{process::Stdio, time::Instant};

pub(in crate::jobs) fn evidence(forest: &Forest, t: i64, deadline: Instant) -> Option<Value> {
    let id = forest.policy.recovery_plan.as_deref()?;
    let verified = (|| {
        let report = forest.report.as_ref().filter(|_| forest.complete(t))?;
        let base = Path::new("/var/lib/airgap-directory-recovery/plans").join(id);
        let plan = base.join("plan.json");
        let signature = base.join("plan.sig");
        let key = Path::new("/etc/airgap-directory/operator.pub");
        let preview = verify("preview", &[&plan, &signature, key], deadline)?;
        let reviewed = verify(
            "verify-scope",
            &[
                &plan,
                &signature,
                key,
                &base.join("review.json"),
                &base.join("review.sig"),
            ],
            deadline,
        )?;
        bind(report, id, &preview, &reviewed, t)
    })();
    Some(verified.unwrap_or_else(|| json!({"state":"unverified","plan":id})))
}

fn verify(operation: &str, paths: &[&Path], deadline: Instant) -> Option<Value> {
    let left = deadline.checked_duration_since(Instant::now())?;
    if left.as_millis() < 1 {
        return None;
    }
    let timeout = format!("{}.{:03}s", left.as_secs(), left.subsec_millis());
    let output = crate::sys::isolated_cmd("/usr/bin/timeout")
        .args([
            "--signal=KILL",
            &timeout,
            "/usr/bin/airgap-directory",
            operation,
        ])
        .args(paths)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() || output.stdout.len() > 2 * 1024 * 1024 {
        return None;
    }
    serde_json::from_slice(&output.stdout).ok()
}

fn names(value: &Value) -> Option<BTreeSet<&str>> {
    let rows = value.as_array()?;
    let keys: BTreeSet<_> = rows.iter().map(Value::as_str).collect::<Option<_>>()?;
    (keys.len() == rows.len() && !keys.is_empty()).then_some(keys)
}

fn bind(report: &Report, id: &str, preview: &Value, reviewed: &Value, t: i64) -> Option<Value> {
    let plan = &preview["plan"];
    let signed = &plan["forest"];
    let hash = preview["plan_sha256"].as_str()?;
    let until = plan["expires_at"].as_i64().filter(|until| *until > t)?;
    let signed_domains = signed["domains"].as_object()?;
    let observed_domains: BTreeSet<_> =
        report.domains.iter().map(|d| d.dns_name.as_str()).collect();
    if preview["schema"] != 1
        || reviewed["schema"] != 1
        || hash.len() != 64
        || !hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || plan["id"] != id
        || reviewed["plan_sha256"] != hash
        || reviewed["network"] != "isolated"
        || signed["dns_name"] != report.dns_name
        || signed["directory_guid"] != report.directory_guid
        || signed["complete"] != true
        || observed_domains.len() != report.domains.len()
        || observed_domains.len() != signed_domains.len()
        || observed_domains
            .iter()
            .any(|domain| !signed_domains.contains_key(*domain))
    {
        return None;
    }
    let selected = names(&preview["domains"])?;
    if selected != names(&reviewed["verified_domains"])?
        || selected
            .iter()
            .any(|name| !signed_domains.contains_key(*name))
    {
        return None;
    }
    bind_topology(report, plan, reviewed, &selected, t)?;
    let state = if plan["scope"]["kind"] == "forest" && selected.len() == report.domains.len() {
        "forest_reviewed"
    } else {
        "selected_scope_reviewed"
    };
    Some(json!({"state":state,"plan":id,"domains":selected,"checked_at":t,"plan_expires_at":until}))
}

fn bind_topology(
    report: &Report,
    plan: &Value,
    reviewed: &Value,
    selected: &BTreeSet<&str>,
    t: i64,
) -> Option<()> {
    let forest = &plan["forest"];
    let mut additions = BTreeMap::new();
    // Only a signed first-controller review can explain a removed original.
    // Match the entire post-recovery topology, or the exact unchanged original.
    let mut missing = BTreeSet::new();
    for domain in &report.domains {
        let signed = &forest["domains"][&domain.dns_name];
        if domain.directory_guid.as_deref() != Some(signed["directory_guid"].as_str()?)
            || signed["parent"].as_str() != domain.parent_dns_name.as_deref()
        {
            return None;
        }
        let controllers = signed["controllers"].as_object()?;
        let mut originals = BTreeSet::new();
        for dc in &domain.controllers {
            if let Some(controller) = controllers.get(&dc.dns_name) {
                if controller["guid"] != dc.guid
                    || controller["created_at"] != dc.created_at
                    || controller["read_only"] != dc.read_only
                    || !originals.insert(&dc.dns_name)
                {
                    return None;
                }
            } else if additions
                .insert((domain.dns_name.as_str(), dc.dns_name.as_str()), dc)
                .is_some()
            {
                return None;
            }
        }
        for (name, original) in controllers {
            if !originals.contains(name) {
                missing.insert((
                    domain.dns_name.as_str(),
                    name.as_str(),
                    original["guid"].as_str()?,
                ));
            }
        }
    }
    if additions.is_empty() {
        // An isolated exercise may leave the discovered forest unchanged.
        return missing.is_empty().then_some(());
    }
    let retired = match reviewed.get("retired_controllers") {
        Some(rows) => rows.as_array()?.as_slice(),
        None => &[],
    };
    for dc in retired {
        let domain = dc["domain"].as_str()?;
        let name = dc["controller"].as_str()?;
        let guid = dc["controller_guid"].as_str()?;
        let checked = dc["reviewed_at"].as_i64()?;
        if !selected.contains(domain)
            || !(plan["issued_at"].as_i64()?..=report.observed_at.min(t)).contains(&checked)
            || !missing.remove(&(domain, name, guid))
        {
            return None;
        }
    }
    if !missing.is_empty() {
        return None;
    }
    let replicas = reviewed["verified_replicas"].as_array()?;
    let planned = plan["targets"].as_array()?;
    if replicas.len() != additions.len()
        || replicas.len()
            != planned
                .iter()
                .filter(|target| target["method"]["kind"] == "replica")
                .count()
    {
        return None;
    }
    let earliest = plan["issued_at"]
        .as_i64()?
        .max(forest["observed_at"].as_i64()?);
    for replica in replicas {
        let id = replica["target"].as_str()?;
        let domain = replica["domain"].as_str()?;
        let name = replica["controller"].as_str()?;
        let observed = replica["observed_at"].as_i64()?;
        let target = planned.iter().find(|target| target["id"] == id)?;
        let computer = target["computer_name"].as_str()?.to_ascii_lowercase();
        let dc = additions.remove(&(domain, name))?;
        if !selected.contains(domain)
            || target["method"]["kind"] != "replica"
            || target["domain"] != domain
            || name != format!("{computer}.{domain}")
            || dc.read_only
            || replica["controller_guid"] != dc.guid
            || observed > t
            || !(earliest..=observed.min(report.observed_at)).contains(&dc.created_at)
        {
            return None;
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn original() -> (Report, Value, Value) {
        let t = NOW;
        let report: Report = serde_json::from_value(json!({
            "schema":1,"dns_name":"corp.example","directory_guid":"root-guid","observed_at":t-10,
            "complete":true,"domains":[{"dns_name":"corp.example","directory_guid":"root-guid",
                "parent_dns_name":null,"complete":true,"controllers":[{"guid":"dc-guid",
                    "dns_name":"dc.corp.example","read_only":false,"created_at":t-90,"vmware_bios_uuid":null}]}],
        })).unwrap();
        let hash = "a".repeat(64);
        let preview = json!({"schema":1,"plan_sha256":hash,"domains":["corp.example"],"plan":{
            "id":"exercise","issued_at":t-50,"expires_at":t+100,"scope":{"kind":"forest"},"forest":{
                "complete":true,"observed_at":t-60,"dns_name":"corp.example","directory_guid":"root-guid","domains":{
                    "corp.example":{"directory_guid":"root-guid","parent":null,"controllers":{
                        "dc.corp.example":{"guid":"dc-guid","read_only":false,"created_at":t-90}
                    }}
            }}, "targets":[
                {"id":"new", "domain":"corp.example", "computer_name":"New-DC", "method":{"kind":"replica"}},
                {"id":"seed", "domain":"corp.example", "computer_name":"dc", "method":{"kind":"seed"}}
            ]
        }});
        let proof = json!({"schema":1,"plan_sha256":hash,"verified_domains":["corp.example"],"network":"isolated"});
        (report, preview, proof)
    }

    const NEW_GUID: &str = "12345678-1234-1234-1234-123456789abc";

    fn promoted() -> (Report, Value, Value) {
        let (mut report, preview, mut proof) = original();
        report.domains[0].controllers.push(Controller {
            dns_name: "new-dc.corp.example".into(),
            guid: NEW_GUID.into(),
            read_only: false,
            created_at: NOW - 20,
            vmware_bios_uuid: None,
        });
        proof["verified_replicas"] = json!([{
            "target":"new","domain":"corp.example","controller":"new-dc.corp.example",
            "controller_guid":NEW_GUID,"observed_at":NOW-5
        }]);
        (report, preview, proof)
    }

    #[test]
    fn forest_review_requires_signed_scope_and_current_topology() {
        let t = NOW;
        let (report, preview, proof) = original();
        assert_eq!(
            bind(&report, "exercise", &preview, &proof, t).unwrap()["state"],
            "forest_reviewed"
        );
        let mut partial = preview.clone();
        partial["plan"]["scope"]["kind"] = json!("domain");
        assert_eq!(
            bind(&report, "exercise", &partial, &proof, t).unwrap()["state"],
            "selected_scope_reviewed"
        );
        let mut changed = report.clone();
        changed.domains[0].controllers[0].created_at += 1;
        assert!(bind(&changed, "exercise", &preview, &proof, t).is_none());
        assert!(bind(&report, "exercise", &preview, &proof, t + 100).is_none());
        let mut other_proof = proof;
        other_proof["plan_sha256"] = json!("b".repeat(64));
        assert!(bind(&report, "exercise", &preview, &other_proof, t).is_none());
    }

    #[test]
    fn forest_review_accepts_original_or_all_reviewed_new_replicas() {
        let (mut report, mut preview, mut proof) = promoted();
        let another = Controller {
            dns_name: "other.corp.example".into(),
            guid: "12345678-1234-1234-1234-123456789abd".into(),
            read_only: false,
            created_at: NOW - 20,
            vmware_bios_uuid: None,
        };
        preview["plan"]["targets"].as_array_mut().unwrap().push(json!({
            "id":"other","domain":"corp.example","computer_name":"OTHER","method":{"kind":"replica"}
        }));
        proof["verified_replicas"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "target":"other","domain":"corp.example","controller":"other.corp.example",
                "controller_guid":another.guid,"observed_at":NOW-15
            }));
        assert!(bind(&report, "exercise", &preview, &proof, NOW).is_none());
        report.domains[0].controllers.push(another);
        assert_eq!(
            bind(&report, "exercise", &preview, &proof, NOW).unwrap()["state"],
            "forest_reviewed"
        );
        let mut short_proof = proof.clone();
        short_proof["verified_replicas"]
            .as_array_mut()
            .unwrap()
            .pop();
        assert!(bind(&report, "exercise", &preview, &short_proof, NOW).is_none());
        report.domains[0].controllers.truncate(1);
        assert!(bind(&report, "exercise", &preview, &proof, NOW).is_some());
    }

    #[test]
    fn forest_review_rejects_unattested_identity_and_topology_drift() {
        let (report, preview, proof) = promoted();
        for (field, value) in [
            ("target", json!("seed")),
            ("domain", json!("elsewhere.example")),
            ("controller", json!("dc.corp.example")),
            (
                "controller_guid",
                json!("12345678-1234-1234-1234-123456789abd"),
            ),
            ("observed_at", Value::Null),
        ] {
            let mut edited = proof.clone();
            edited["verified_replicas"][0][field] = value;
            assert!(
                bind(&report, "exercise", &preview, &edited, NOW).is_none(),
                "{field}"
            );
        }
        let mut duplicate = report.clone();
        duplicate.domains[0]
            .controllers
            .push(report.domains[0].controllers[1].clone());
        assert!(bind(&duplicate, "exercise", &preview, &proof, NOW).is_none());
        let mut wrong_target = preview.clone();
        wrong_target["plan"]["targets"][0]["computer_name"] = json!("SOMEONE-ELSE");
        assert!(bind(&report, "exercise", &wrong_target, &proof, NOW).is_none());
        let mut wrong_method = preview.clone();
        wrong_method["plan"]["targets"][0]["method"]["kind"] = json!("seed");
        assert!(bind(&report, "exercise", &wrong_method, &proof, NOW).is_none());
        let mut no_verified_replicas = proof.clone();
        no_verified_replicas
            .as_object_mut()
            .unwrap()
            .remove("verified_replicas");
        assert!(bind(&report, "exercise", &preview, &no_verified_replicas, NOW).is_none());

        let mut read_only = report.clone();
        read_only.domains[0].controllers[1].read_only = true;
        assert!(bind(&read_only, "exercise", &preview, &proof, NOW).is_none());
        let mut missing_original = report.clone();
        missing_original.domains[0].controllers.remove(0);
        assert!(bind(&missing_original, "exercise", &preview, &proof, NOW).is_none());
        let mut changed_original = report;
        changed_original.domains[0].controllers[0].guid = NEW_GUID.into();
        assert!(bind(&changed_original, "exercise", &preview, &proof, NOW).is_none());
    }

    #[test]
    fn restored_domain_requires_exact_signed_retirements_and_all_new_replicas() {
        let (mut report, mut preview, mut proof) = promoted();
        preview["plan"]["scope"]["kind"] = json!("domain");
        preview["plan"]["forest"]["domains"]["corp.example"]["controllers"]["former.corp.example"] =
            json!({"guid":"former-guid","read_only":false,"created_at":NOW-95});
        assert!(bind(&report, "exercise", &preview, &proof, NOW).is_none());
        let entry = json!({"domain":"corp.example","controller":"former.corp.example","controller_guid":"former-guid","reviewed_at":NOW-31});
        proof["retired_controllers"] = json!([entry]);
        assert_eq!(
            bind(&report, "exercise", &preview, &proof, NOW).unwrap()["state"],
            "selected_scope_reviewed"
        );
        for (field, value) in [
            ("controller_guid", json!("wrong-guid")),
            ("controller", json!("other.corp.example")),
            ("domain", json!("other.example")),
            ("reviewed_at", json!(NOW - 9)),
            ("reviewed_at", json!(NOW - 51)),
        ] {
            let mut edited = proof.clone();
            edited["retired_controllers"][0][field] = value;
            assert!(bind(&report, "exercise", &preview, &edited, NOW).is_none());
        }
        let mut duplicate = proof.clone();
        duplicate["retired_controllers"] = json!([entry, entry]);
        assert!(bind(&report, "exercise", &preview, &duplicate, NOW).is_none());
        report.domains[0].controllers.pop();
        assert!(bind(&report, "exercise", &preview, &proof, NOW).is_none());
        report.domains[0].controllers.push(Controller {
            dns_name: "former.corp.example".into(),
            guid: "former-guid".into(),
            created_at: NOW - 95,
            read_only: false,
            vmware_bios_uuid: None,
        });
        assert!(bind(&report, "exercise", &preview, &proof, NOW).is_some());
    }

    #[test]
    fn forest_review_requires_creation_between_signed_plan_and_both_observations() {
        let (mut report, preview, mut proof) = promoted();
        // The inventory was taken before the replica receipt and both saw the new controller.
        assert!(bind(&report, "exercise", &preview, &proof, NOW).is_some());
        for time in [NOW - 51, NOW - 9] {
            report.domains[0].controllers[1].created_at = time;
            assert!(
                bind(&report, "exercise", &preview, &proof, NOW).is_none(),
                "{time}"
            );
        }
        report.domains[0].controllers[1].created_at = NOW - 20;
        proof["verified_replicas"][0]["observed_at"] = json!(NOW - 21);
        assert!(bind(&report, "exercise", &preview, &proof, NOW).is_none());
        proof["verified_replicas"][0]["observed_at"] = json!(NOW + 1);
        assert!(bind(&report, "exercise", &preview, &proof, NOW).is_none());
    }
}
