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
        || signed_domains.len() != report.domains.len()
        || !report.domains.iter().all(|domain| {
            let signed = &signed["domains"][&domain.dns_name];
            signed["directory_guid"].as_str() == domain.directory_guid.as_deref()
                && domain.directory_guid.is_some()
                && signed["parent"].as_str() == domain.parent_dns_name.as_deref()
                && signed["controllers"]
                    .as_object()
                    .is_some_and(|controllers| {
                        controllers.len() == domain.controllers.len()
                            && domain.controllers.iter().all(|dc| {
                                let controller = &signed["controllers"][&dc.dns_name];
                                controller["guid"] == dc.guid
                                    && controller["created_at"] == dc.created_at
                                    && controller["read_only"] == dc.read_only
                            })
                    })
        })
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
    let state = if plan["scope"]["kind"] == "forest" && selected.len() == report.domains.len() {
        "forest_reviewed"
    } else {
        "selected_scope_reviewed"
    };
    Some(json!({"state":state,"plan":id,"domains":selected,"checked_at":t,"plan_expires_at":until}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forest_review_requires_signed_scope_and_current_topology() {
        let t = 1_800_000_000;
        let report: Report = serde_json::from_value(json!({
            "schema":1,"dns_name":"corp.example","directory_guid":"root-guid","observed_at":t-10,
            "complete":true,"domains":[{"dns_name":"corp.example","directory_guid":"root-guid",
                "parent_dns_name":null,"complete":true,"controllers":[{"guid":"dc-guid",
                    "dns_name":"dc.corp.example","read_only":false,"created_at":t-90,"vmware_bios_uuid":null}]}],
        })).unwrap();
        let hash = "a".repeat(64);
        let preview = json!({"schema":1,"plan_sha256":hash,"domains":["corp.example"],"plan":{
            "id":"exercise","expires_at":t+100,"scope":{"kind":"forest"},"forest":{
                "complete":true,"dns_name":"corp.example","directory_guid":"root-guid","domains":{
                    "corp.example":{"directory_guid":"root-guid","parent":null,"controllers":{
                        "dc.corp.example":{"guid":"dc-guid","read_only":false,"created_at":t-90}
                    }}
            }}
        }});
        let proof = json!({"schema":1,"plan_sha256":hash,"verified_domains":["corp.example"],"network":"isolated"});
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
}
