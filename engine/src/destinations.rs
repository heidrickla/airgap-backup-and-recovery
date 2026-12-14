use crate::{
    azure,
    cloud::{self, Profile, Registry},
    cloud_b2, site,
    util::{self, Res},
};
use serde_json::{Value, json};
use std::{fs::File, io::ErrorKind, path::Path};

fn execute(
    operation: &str,
    profile: &Profile,
    set: Option<&str>,
    dest: Option<&Path>,
) -> Res<Value> {
    let configured = cloud::connections(&site::get("console")?)?;
    if configured.get(&profile.connection) != Some(&profile.binding) {
        return Err("The archive binding changed. Check the server's connection settings.".into());
    }
    let mut doc = serde_json::to_value(&profile.binding).map_err(|e| e.to_string())?;
    doc.as_object_mut()
        .ok_or("Invalid service binding")?
        .remove("provider");
    doc["prefix"] = json!(profile.prefix);
    if profile.is_b2() {
        cloud_b2::run(operation, &doc, set, dest)
    } else {
        azure::run(operation, &doc, set, dest)
    }
}

pub fn command(op: &str, id: &str, set: Option<&str>, destination: Option<&Path>) -> Res<Value> {
    let registry = Registry::load()?;
    let profile = registry
        .profiles
        .get(id)
        .ok_or("Unknown archive destination")?;
    execute(op, profile, set, destination)
}

/// Correlate partial results with the initiating console run. This is a label,
/// never a path, credential, or authorization to perform a backup.
pub(crate) fn job_request() -> Option<String> {
    std::env::var("AIRGAP_JOB_REQUEST")
        .ok()
        .filter(|id| id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

fn requires_primary(cmd: &str) -> bool {
    matches!(
        cmd,
        "backup"
            | "image-backup"
            | "image-online"
            | "cephfs-backup"
            | "storage-backup"
            | "native-backup"
    )
}

fn finalize(local: Res<bool>, copy: impl FnOnce() -> Res<Value>) -> Res<bool> {
    // A partially successful VM batch still has committed points to protect.
    let completed = local?;
    let summary = copy()
        .map_err(|e| format!("Primary B2 commit failed. Local working data were kept. {e}"))?;
    if summary["status"] != "online" || summary["id"].as_str().is_none_or(str::is_empty) {
        return Err("B2 did not confirm the primary commit".into());
    }
    eprintln!("Primary B2 commit verified: {}", summary["id"]);
    Ok(completed)
}

pub fn run(args: &[String], dispatch: impl FnOnce(&[String]) -> Res<bool>) -> Res<bool> {
    if !args.first().is_some_and(|cmd| requires_primary(cmd)) {
        return dispatch(args);
    }
    let _guard = match File::open(cloud::DIR) {
        Ok(dir) => {
            dir.lock_shared().map_err(|e| e.to_string())?;
            Some(dir)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(e.to_string()),
    };
    let registry = Registry::load()?;
    let Some(id) = &registry.primary else {
        return dispatch(args);
    };
    let result = finalize(dispatch(args), || {
        execute("copy", &registry.profiles[id], None, None)
    });
    let receipt = json!({"profile":id,"time":util::unix_now(),"job_request":job_request(),"committed":result.is_ok(),"ok":result.as_ref().is_ok_and(|v|*v),
        "message":match &result{Ok(true)=>"Primary B2 commit verified",Ok(false)=>"B2 committed available data. One or more systems failed.",Err(_)=>"The backup or its B2 primary commit failed. Inspect the job log."}});
    util::write_json_atomic(
        &Path::new(cloud::DIR).join("primary-receipt.json"),
        &receipt,
    )?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_published_remote_commit_is_required_even_after_local_success() {
        for cmd in [
            "backup",
            "storage-backup",
            "cephfs-backup",
            "image-backup",
            "image-online",
        ] {
            assert!(requires_primary(cmd))
        }
        for cmd in ["tree-backup", "primary", "archive", "check-restore"] {
            assert!(!requires_primary(cmd))
        }
        assert!(finalize(Ok(true), || Err("offline".into())).is_err());
        assert!(finalize(Ok(true), || Ok(json!({"status":"online"}))).is_err());
        let ack = || Ok(json!({"status":"online","id":"committed"}));
        assert!(finalize(Ok(true), ack).unwrap());
        assert!(!finalize(Ok(false), ack).unwrap());
        assert!(finalize(Err("missing".into()), || panic!()).is_err());
    }
}
