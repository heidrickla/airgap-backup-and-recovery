use crate::operation_lock::OperationLock;
use crate::{
    azure,
    cloud::{self, Profile, Registry},
    cloud_b2, copies, site,
    util::{self, Res},
};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::ErrorKind,
    path::{Path, PathBuf},
};

/// The provider settings of a profile whose server connection has not changed since.
fn bound(profile: &Profile) -> Res<Value> {
    let configured = cloud::connections(&site::get("console")?)?;
    if configured.get(&profile.connection) != Some(&profile.binding) {
        return Err("The archive binding changed. Check the server's connection settings.".into());
    }
    let mut doc = serde_json::to_value(&profile.binding).map_err(|e| e.to_string())?;
    doc.as_object_mut()
        .ok_or("Invalid service binding")?
        .remove("provider");
    doc["prefix"] = json!(profile.prefix);
    Ok(doc)
}

fn execute(
    operation: &str,
    profile: &Profile,
    set: Option<&str>,
    dest: Option<&Path>,
) -> Res<Value> {
    let doc = bound(profile)?;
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

/// The answer for a point that cannot be copied. A person can do nothing with the chunk and pack
/// that the log names.
pub(crate) fn refused(point: &str, why: &str) -> Value {
    crate::util::log(&format!("{point} cannot be copied: {why}"));
    json!({"point":point,"reason":"Part of it is damaged or missing on this server."})
}

/// Copies the named points of one job to a B2 profile.
pub fn copy_points(id: &str, set: &str, points: &[&str]) -> Res<Value> {
    let registry = Registry::load()?;
    let profile = registry
        .profiles
        .get(id)
        .filter(|profile| profile.is_b2())
        .ok_or("Unknown B2 destination")?;
    cloud_b2::copy_points(&bound(profile)?, set, points)
}

/// The points a job still has to copy somewhere. Retention keeps them until that is done.
pub(crate) fn awaiting_copy() -> Res<Vec<String>> {
    awaiting_copy_in(Path::new(copies::DIR))
}

/// The copies that the points of this run need, and where they are listed.
pub(crate) struct Owed {
    pub dir: PathBuf,
    pub to: copies::Owed,
}

/// What the job that started this run asked for. A run by hand owes no copies.
pub(crate) fn owed() -> Res<Option<Owed>> {
    let Some(text) = std::env::var_os(copies::ENV) else {
        return Ok(None);
    };
    let to: copies::Owed = text
        .to_str()
        .and_then(|text| serde_json::from_str(text).ok())
        .ok_or("The job did not say in a valid way where its copies go. No backup was made.")?;
    Ok((!to.destinations.is_empty()).then(|| Owed {
        dir: copies::DIR.into(),
        to,
    }))
}

fn awaiting_copy_in(dir: &Path) -> Res<Vec<String>> {
    let records = copies::read_all(dir)?;
    Ok(records
        .into_iter()
        .flat_map(|record| record.pending)
        .collect())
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

pub fn run(cmd: &str, dispatch: impl FnOnce() -> Res<bool>) -> Res<bool> {
    if !requires_primary(cmd) {
        return dispatch();
    }
    let _guard = match File::open(cloud::DIR) {
        Ok(dir) => {
            let dir = OperationLock::of(dir);
            dir.lock_shared().map_err(|e| e.to_string())?;
            Some(dir)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(e.to_string()),
    };
    let registry = Registry::load()?;
    let Some(id) = &registry.primary else {
        return dispatch();
    };
    let result = finalize(dispatch(), || {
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

    #[test]
    fn waiting_points_are_read_from_every_record_and_damage_is_an_error() {
        let dir = crate::testdir::TempDir::new("awaiting-copy");
        let at = dir.join("copies");
        assert!(awaiting_copy_in(&at).unwrap().is_empty(), "no copies exist");
        std::fs::create_dir(&at).unwrap();
        for (name, point) in [("a", "20261201-100000_a"), ("b", "20261201-100000_b")] {
            let record = json!({"job":name,"destination":"d","pending":[point]});
            std::fs::write(at.join(format!("{name}.json")), record.to_string()).unwrap();
        }
        std::fs::write(at.join("a.tmp"), b"half written").unwrap();
        let mut waiting = awaiting_copy_in(&at).unwrap();
        waiting.sort();
        assert_eq!(waiting, ["20261201-100000_a", "20261201-100000_b"]);
        std::fs::write(at.join("b.json"), b"").unwrap();
        assert!(awaiting_copy_in(&at).unwrap_err().contains("b.json"));
    }
}
