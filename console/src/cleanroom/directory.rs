use super::{DirectoryGate, Res};
use serde_json::{Value, json};
use std::{path::Path, process::Stdio};

const PLANS: &str = "/var/lib/airgap-directory-recovery/plans";
const KEY: &str = "/etc/airgap-directory/operator.pub";
const BIN: &str = "/usr/bin/airgap-directory";

pub(super) fn check(gate: &DirectoryGate, require_review: bool) -> Res<Value> {
    gate.validate()?;
    let base = Path::new(PLANS).join(&gate.plan);
    let plan = base.join("plan.json");
    let signature = base.join("plan.sig");
    let key = Path::new(KEY);
    let details = call("preview", &[&plan, &signature, key])?;
    if details["plan"]["id"] != gate.plan
        || details["plan_sha256"] != gate.sha256
        || details["plan"]["isolation"]["id"] != gate.isolation
        || !details["domains"]
            .as_array()
            .is_some_and(|domains| domains.iter().any(|name| name == &gate.domain))
    {
        return Err("The signed directory plan does not cover this cleanroom evidence gate".into());
    }
    let mut evidence = json!({"directory_plan":gate.plan,"plan_sha256":gate.sha256,"domain":gate.domain,"isolation":gate.isolation,"replication_reviewed":false});
    if require_review {
        let review = call(
            "verify-scope",
            &[
                &plan,
                &signature,
                key,
                &base.join("review.json"),
                &base.join("review.sig"),
            ],
        )?;
        if review["plan_sha256"] != gate.sha256
            || review["network"] != "isolated"
            || !review["verified_domains"]
                .as_array()
                .is_some_and(|domains| domains.iter().any(|name| name == &gate.domain))
        {
            return Err(
                "Signed Active Directory replication evidence is incomplete for this step".into(),
            );
        }
        evidence["replication_reviewed"] = json!(true);
    }
    Ok(evidence)
}

fn call(operation: &str, paths: &[&Path]) -> Res<Value> {
    let output = crate::sys::isolated_cmd("/usr/bin/timeout")
        .args(["10s", BIN, operation])
        .args(paths)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|_| "Directory recovery verifier is unavailable")?;
    if !output.status.success() || output.stdout.len() > 1024 * 1024 {
        return Err("Directory recovery verifier did not confirm the current signed plan or reviewed receipts".into());
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|_| "Directory recovery verifier returned invalid evidence".into())
}
