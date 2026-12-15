use super::{Shared, auth};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use std::path::{Path as FsPath, PathBuf};
use std::process::Stdio;
use std::time::Duration;

const PLANS: &str = "/var/lib/airgap-directory-recovery/plans";
const PUBLIC_KEY: &str = "/etc/airgap-directory/operator.pub";
const VERIFIER: &str = "/usr/bin/airgap-directory";

pub(super) async fn preview(
    State(state): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if auth::user(&state, &headers).is_none() {
        return error(StatusCode::UNAUTHORIZED, "Sign in to view recovery plans");
    }
    let Some(plan) = plan_directory(&id) else {
        return error(StatusCode::BAD_REQUEST, "Invalid recovery plan identifier");
    };
    let plan_file = plan.join("plan.json");
    let signature = plan.join("plan.sig");
    let key = FsPath::new(PUBLIC_KEY);
    let Some(preview) = verify("preview", [plan_file.as_path(), signature.as_path(), key]).await
    else {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "No current signed plan verified for this identifier",
        );
    };
    if preview["plan"]["id"] != id {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "The signed recovery plan identifier does not match",
        );
    }
    let review = plan.join("review.json");
    let review_signature = plan.join("review.sig");
    let reviewed = verify(
        "verify-scope",
        [
            plan_file.as_path(),
            signature.as_path(),
            key,
            review.as_path(),
            review_signature.as_path(),
        ],
    )
    .await
    .filter(|r| r["plan_sha256"] == preview["plan_sha256"]);
    Json(json!({"preview":preview,"review":reviewed})).into_response()
}

fn plan_directory(id: &str) -> Option<PathBuf> {
    (!id.is_empty()
        && id.len() <= 64
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)))
    .then(|| FsPath::new(PLANS).join(id))
}

async fn verify<'a>(operation: &str, files: impl IntoIterator<Item = &'a FsPath>) -> Option<Value> {
    let mut command = tokio::process::Command::from(crate::sys::isolated_cmd(VERIFIER));
    command
        .arg(operation)
        .args(files)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    let output = tokio::time::timeout(Duration::from_secs(5), command.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() || output.stdout.len() > 1024 * 1024 {
        return None;
    }
    serde_json::from_slice(&output.stdout).ok()
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error":message}))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_plan_ids_are_confined_to_the_configured_root() {
        assert_eq!(
            plan_directory("forest-preview_3"),
            Some(FsPath::new(PLANS).join("forest-preview_3"))
        );
        for value in [
            "",
            "..",
            "../other-plan",
            "/another-plan",
            "outer\\inner",
            "a%2fb",
        ] {
            assert!(plan_directory(value).is_none());
        }
    }
}
