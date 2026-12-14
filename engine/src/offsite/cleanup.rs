//! Interlock for the default Object Lock mirror. A pending copy keeps the local
//! generation intact. The successful copy retries that deferred cleanup itself.
use crate::paths::STATE_DIR;
use crate::store::Repo;
use crate::util::{Res, read_json, unix_now};
use serde_json::Value;
use std::path::Path;

use super::{DAY, DEFAULT_PREFIX, State, parse_rfc3339};

pub(crate) const WAIT_COPY: &str = "Waiting for verified offsite retention";

pub(crate) fn before_cleanup(repo: &Repo) -> Res<()> {
    let state = Path::new(STATE_DIR).join("offsite.json");
    let Some(value) = read_json(&state)? else {
        // The initial scheduled copy may not have run yet. A local-only
        // repository must still be able to run its normal GFS policy.
        if Path::new("/etc/systemd/system/timers.target.wants/airgap-engine-offsite.timer")
            .try_exists()
            .map_err(|e| e.to_string())?
        {
            return Err("the scheduled mirror has no receipt yet".into());
        }
        return Ok(());
    };
    let state: State =
        serde_json::from_value(value).map_err(|e| format!("unreadable mirror receipt: {e}"))?;
    if !state.lock_required && state.lock == "disabled" {
        return Ok(());
    }
    check_copy(repo, &state, unix_now())
}

fn check_copy(repo: &Repo, state: &State, now: u64) -> Res<()> {
    let last = &state.last_run;
    if state.prefix != DEFAULT_PREFIX
        || state.bucket.is_empty()
        || state.lock != "enabled"
        || state.pending != 0
        || last["production"] != true
        || last["ok"] != true
        || last["bucket"] != state.bucket
        || last["prefix"] != state.prefix
        || last["dependency_locks_verified"] != true
    {
        return Err("the last mirror did not verify all required versions".into());
    }
    // A single successful run must cover the actual current maps, including
    // new captures and any later user-requested retention extensions.
    for name in repo.list_snapshots()? {
        let key = format!("snapshots/{name}.snap");
        let date = last["verified_maps"][&key].as_str();
        let held = date
            .and_then(parse_rfc3339)
            .ok_or_else(|| format!("{name} is awaiting its copy"))?;
        let required = repo
            .rollup_until(&name)?
            .unwrap_or(0)
            .max(now.saturating_add(DAY));
        if held < required
            || state
                .objects
                .get(&key)
                .and_then(|o| o.retain_until.as_deref())
                != date
        {
            return Err(format!("{name} needs a longer confirmed offsite lock"));
        }
        if last["map_fingerprints"][&key].as_str() != Some(&repo.map_fingerprint(&name)?) {
            return Err(format!("{name} differs from the verified offsite map"));
        }
    }
    Ok(())
}

fn waiting(record: &Value) -> bool {
    record["deferred_reason"]
        .as_str()
        .is_some_and(|why| why.starts_with(WAIT_COPY))
        && record["last_error"].is_null()
}

pub(super) fn retry_cleanup() -> Res<()> {
    let gc = read_json(&Path::new(STATE_DIR).join("gc.json"))?;
    if !gc.as_ref().is_some_and(waiting) {
        return Ok(());
    }
    // The copy job already owns the engine lock. Re-evaluate mount pins,
    // manifests and every pack under the ordinary exclusive GC lock.
    let mut repo = crate::store::open_default()?;
    let cleanup = crate::backup::apply_retention(&mut repo);
    crate::backup::write_state(&repo, None)?;
    cleanup.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::{backup, small_repo};
    use crate::util::rfc3339;
    use serde_json::json;

    #[test]
    fn copy_interlock_requires_exact_maps_and_fresh_matching_locks() {
        let dir = crate::testdir::TempDir::new("mirror-handoff");
        let mut repo = small_repo(&dir);
        let now = 1_800_000_000;
        let vm = backup(&mut repo, "vm", "20261115-010000", &[("d", b"a")]);
        let path = format!("snapshots/{}.snap", vm.name());
        let date = rfc3339(now + DAY);
        let mut s = State {
            lock: "enabled".into(),
            bucket: "mirror".into(),
            prefix: DEFAULT_PREFIX.into(),
            last_run: json!({"production":true,"ok":true,"dependency_locks_verified":true,
                "bucket":"mirror","prefix":DEFAULT_PREFIX,"verified_maps":{&path:&date},
                "map_fingerprints":{&path:repo.map_fingerprint(&vm.name()).unwrap()}}),
            ..Default::default()
        };
        assert!(check_copy(&repo, &s, now).is_err());
        s.objects.insert(
            path.clone(),
            super::super::Obj {
                retain_until: Some(date.clone()),
                ..Default::default()
            },
        );
        check_copy(&repo, &s, now).unwrap();
        assert!(
            check_copy(&repo, &s, now + 1)
                .unwrap_err()
                .contains("longer")
        );
        for key in ["dependency_locks_verified", "production", "ok"] {
            s.last_run[key] = Value::Bool(false);
            assert!(check_copy(&repo, &s, now).is_err());
            s.last_run[key] = Value::Bool(true);
        }
        let original = serde_json::to_value(&s).unwrap();
        for (field, value) in [("bucket", ""), ("prefix", "test/")] {
            let mut changed = original.clone();
            changed[field] = json!(value);
            changed["last_run"][field] = json!(value);
            let altered: State = serde_json::from_value(changed).unwrap();
            assert!(check_copy(&repo, &altered, now).is_err(), "{field}");
        }
        for (field, value) in [
            ("/lock", "unreadable"),
            ("/bucket", ""),
            ("/bucket", "another"),
            ("/prefix", "test/"),
            ("/last_run/bucket", "another"),
            ("/last_run/prefix", "test/"),
        ] {
            let mut changed = original.clone();
            *changed.pointer_mut(field).unwrap() = json!(value);
            let altered: State = serde_json::from_value(changed).unwrap();
            assert!(check_copy(&repo, &altered, now).is_err(), "{field}");
        }
        s.pending = 1;
        assert!(check_copy(&repo, &s, now).is_err());
        s.pending = 0;
        s.last_run["map_fingerprints"][&path] = json!("earlier version");
        assert!(check_copy(&repo, &s, now).unwrap_err().contains("differs"));
        s.last_run["map_fingerprints"][&path] = json!(repo.map_fingerprint(&vm.name()).unwrap());
        backup(&mut repo, "vm", "20261115-020000", &[("d", b"a")]);
        assert!(check_copy(&repo, &s, now).unwrap_err().contains("awaiting"));
    }

    #[test]
    fn automatic_retry_is_only_for_a_pending_copy() {
        assert!(!waiting(&json!({})));
        assert!(!waiting(&json!({"deferred_reason":"mount is active"})));
        assert!(!waiting(
            &json!({"deferred_reason":WAIT_COPY,"last_error":"I/O error"})
        ));
        assert!(waiting(
            &json!({"deferred_reason":format!("{WAIT_COPY}. One map is missing.")})
        ));
    }
}
