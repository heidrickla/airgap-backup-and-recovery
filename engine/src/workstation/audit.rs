//! Read-only evidence for retirement review. No object is a deletion candidate
//! solely because its lock has ended. Recheck all references again at removal.
use super::{b2::Publisher, commit_point, rollup, txn};
use crate::{
    offsite::parse_rfc3339,
    store::crypto::Keys,
    util::{Res, rfc3339, unix_now},
};
use rayon::prelude::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

fn runs(publisher: &Publisher) -> Res<Vec<String>> {
    publisher
        .list_keys("runs/")?
        .iter()
        .filter_map(|key| {
            let id = key.strip_prefix("runs/")?.strip_suffix("/success.json")?;
            Some(if txn::valid_run(id) {
                Ok(id.to_string())
            } else {
                Err("unknown terminal key in workstation inventory".into())
            })
        })
        .collect()
}

fn lock(publisher: &Publisher, path: &str, version: &str, expected: u64) -> Res<u64> {
    let actual =
        parse_rfc3339(&publisher.retention(path, version)?).ok_or("invalid object retention")?;
    if actual < expected {
        return Err("referenced version has short retention".into());
    }
    Ok(actual)
}

fn verified_line(point: &commit_point::Record, until: u64, now: u64) -> Res<Option<String>> {
    if until <= now {
        return Ok(None);
    }
    rollup::Report::new(point, None, &rfc3339(until))?
        .verified_line()
        .map(Some)
}

pub(super) fn inspect(
    publisher: &Publisher,
    keys: &Keys,
    repository: &str,
    selected: &str,
) -> Res<Value> {
    let ids = runs(publisher)?;
    if !ids.iter().any(|id| id == selected) {
        return Err("selected run is absent from the workstation inventory".into());
    }
    let workers = rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .build()
        .map_err(|e| e.to_string())?;
    // One decrypted tree at a time. Keep only exact object identities and
    // observed lock dates between points. No filenames appear in the report.
    let mut refs = BTreeMap::new();
    let mut points = Vec::new();
    for id in &ids {
        let (point, version, until) = commit_point::read_with_lock(publisher, repository, id)?;
        let max_index = rollup::check_map(publisher, keys, &point, &workers)?;
        let descriptor = lock(
            publisher,
            "repository.json",
            &point.descriptor.version,
            until,
        )?;
        let manifest = lock(
            publisher,
            &format!("runs/{id}/tree.manifest"),
            &point.manifest.version,
            until,
        )?;
        let pack_until =
            parse_rfc3339(&txn::pack_deadline(&rfc3339(until))?).ok_or("invalid pack deadline")?;
        let observed: Vec<_> = workers.install(|| {
            point
                .packs
                .par_iter()
                .map(|p| {
                    let identity = (p.name.clone(), p.version.clone());
                    let expiry = match refs.get(&identity) {
                        Some((_, end)) if *end >= pack_until => *end,
                        _ => lock(
                            publisher,
                            &format!("packs/{}.pack", p.name),
                            &p.version,
                            pack_until,
                        )?,
                    };
                    Ok((identity, expiry))
                })
                .collect::<Res<_>>()
        })?;
        for (identity, expiry) in observed {
            let entry = refs
                .entry(identity)
                .or_insert_with(|| (BTreeSet::new(), expiry));
            entry.0.insert(id);
            entry.1 = expiry;
        }
        points.push((point, version, until, descriptor, manifest, max_index));
    }
    let confirm_terminal = |id: &str, version: &str, until: u64| {
        let (_, current, expiry) = commit_point::read_with_lock(publisher, repository, id)?;
        if current != version || expiry != until {
            return Err("terminal changed during review, repeat the audit".into());
        }
        Ok::<_, String>(())
    };
    let mut result = vec![];
    let mut audited_selected = None;
    for (point, version, until, descriptor, manifest, max_index) in points {
        let id = &point.run;
        if id != selected {
            confirm_terminal(id, &version, until)?;
        }
        let mut earlier = 0;
        let mut later = 0;
        let mut exclusive = 0;
        let mut last_exclusive_lock = None;
        let mut last_lock = None;
        for p in &point.packs {
            let (owners, end) = &refs[&(p.name.clone(), p.version.clone())];
            earlier += usize::from(owners.iter().any(|&r| r < id));
            later += usize::from(owners.iter().any(|&r| r > id));
            last_lock = last_lock.max(Some(*end));
            if owners.len() == 1 {
                exclusive += 1;
                last_exclusive_lock = last_exclusive_lock.max(Some(*end));
            }
        }
        result.push(json!({
            "run": id, "packs":point.packs.len(), "shared_with_earlier":earlier,
            "shared_with_later":later, "exclusive":exclusive,
            "max_pack_bytes":point.packs.iter().map(|p|p.size).max().unwrap_or(0),
            "max_index_bytes":max_index,
            "bytes":point.packs.iter().try_fold(0u64,|n,p| n.checked_add(p.size)).ok_or("pack byte count overflow")?,
            "terminal_until":rfc3339(until), "manifest_until":rfc3339(manifest),
            "descriptor_until":rfc3339(descriptor),
            "last_exclusive_pack_until":last_exclusive_lock.map(rfc3339),
            "last_pack_until":last_lock.map(rfc3339)
        }));
        if id == selected {
            audited_selected = Some((point, version, until));
        }
    }
    if ids != runs(publisher)? {
        return Err("committed point list changed during review, repeat the audit".into());
    }
    let (point, version, until) = audited_selected.ok_or("selected point was not audited")?;
    confirm_terminal(selected, &version, until)?;
    // Only the selected point's verified terminal lock earns a journal proof.
    if let Some(proof) = verified_line(&point, until, unix_now())? {
        eprintln!("{proof}");
    }
    Ok(json!({"selected":selected,"points":result,"distinct_pack_versions":refs.len()}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_rollup_reports_the_active_terminal_lock_without_capture_inheritance() -> Res<()> {
        let object = json!({"version":"object-v1","size":11,"sha256":"fixture"});
        let day = 86_400;
        let recorded = 1_790_000_000;
        let actual = recorded + 30 * day;
        let point = serde_json::from_value(json!({
            "schema":1, "repository":"fixture", "run":"20260921-000001-01234567",
            "deadline":rfc3339(recorded), "descriptor":object, "manifest":object,
            "packs":[{"name":"fixture","version":"pack-v1","size":521,"sha256":"fixture"}],
            "retained":[{"version":"pack-v1","until":rfc3339(recorded + 7 * day)}]
        }))
        .map_err(|e| e.to_string())?;
        let line = verified_line(&point, actual, actual - 1)?.unwrap();
        let proof: Value =
            serde_json::from_str(line.strip_prefix("tree rollup verified: ").unwrap())
                .map_err(|e| e.to_string())?;
        assert_eq!(
            proof,
            json!({
                "run":"20260921-000001-01234567","packs":1,"bytes":521,
                "until":actual,"pack_until":actual + 7 * day
            })
        );
        assert!(verified_line(&point, actual, actual)?.is_none());
        Ok(())
    }
}
