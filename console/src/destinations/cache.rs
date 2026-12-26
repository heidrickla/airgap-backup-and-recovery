use super::{CACHE_DIR, GROUP, Res, cache_dir, profile_id, sys};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    io::ErrorKind,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_SETS: usize = 100;
const KNOWN_STATES: [&str; 5] = ["online", "offline", "rehydrating", "unavailable", "staged"];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Set {
    id: String,
    created: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    objects: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    destination: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Last {
    time: u64,
    ok: bool,
    message: String,
}

#[derive(Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Cache {
    pub(super) sets: Vec<Set>,
    pub(super) last: Option<Last>,
    #[serde(default)]
    pub(super) last_copy: Option<Last>,
    #[serde(default)]
    pub(super) truncated: bool,
    #[serde(default)]
    pub(super) lookup: Option<Set>,
}

fn path(id: &str) -> Res<String> {
    if !profile_id(id) {
        return Err("Invalid archive profile ID.".into());
    }
    Ok(format!("{CACHE_DIR}/{id}.json"))
}

pub(super) fn read(id: &str) -> Res<Cache> {
    let path = path(id)?;
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() && meta.len() <= 1024 * 1024 => {
            let bytes = fs::read(path).map_err(|_| "Cannot read archive state.")?;
            let cache: Cache =
                serde_json::from_slice(&bytes).map_err(|_| "Invalid cached archive state.")?;
            if cache.sets.len() > MAX_SETS {
                return Err("Cached archive state exceeds its size limit.".into());
            }
            Ok(cache)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Cache::default()),
        _ => Err("Invalid cached archive state file.".into()),
    }
}

fn set_ok(id: &str) -> bool {
    super::validate::name_ok(id, 96)
}

pub(super) fn check_set(id: &str, set: &str) -> Res<()> {
    let cache = read(id)?;
    if !set_ok(set)
        || !cache
            .sets
            .iter()
            .chain(&cache.lookup)
            .any(|point| point.id == set)
    {
        return Err("Refresh and select a known archive set first.".into());
    }
    Ok(())
}

pub(super) fn verify_copy(reply: &Value) -> Res<()> {
    parse_set(reply, None, None, 0).and_then(|set| {
        if matches!(set.status.as_deref(), Some("online" | "offline"))
            && set.objects.is_some_and(|count| count > 0)
        {
            Ok(())
        } else {
            Err("The provider did not confirm a verified archive set.".into())
        }
    })
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn parse_set(reply: &Value, expected: Option<&str>, previous: Option<&Set>, now: u64) -> Res<Set> {
    let id = reply["id"]
        .as_str()
        .filter(|id| set_ok(id))
        .ok_or("Archive result did not name a valid set.")?;
    if expected.is_some_and(|expected| expected != id) {
        return Err("The provider returned a different archive set.".into());
    }
    let status = if reply["status"].is_null() {
        previous.and_then(|old| old.status.clone())
    } else {
        Some(
            reply["status"]
                .as_str()
                .filter(|status| KNOWN_STATES.contains(status))
                .ok_or("The provider returned an unknown archive status.")?
                .into(),
        )
    };
    Ok(Set {
        id: id.into(),
        created: reply["created"]
            .as_u64()
            .filter(|&time| time > 0)
            .or_else(|| previous.map(|old| old.created))
            .unwrap_or(now),
        status,
        bytes: reply["bytes"]
            .as_u64()
            .or_else(|| previous.and_then(|old| old.bytes)),
        objects: reply["objects"]
            .as_u64()
            .or_else(|| previous.and_then(|old| old.objects)),
        destination: previous.and_then(|old| old.destination.clone()),
    })
}

fn apply(
    cache: &mut Cache,
    operation: &str,
    expected: Option<&str>,
    destination: Option<&Path>,
    reply: Value,
    time: u64,
) -> Res<String> {
    match operation {
        "test" => {
            if reply["status"] != "available" {
                return Err("The provider did not confirm archive connectivity.".into());
            }
            return Ok("Archive connection test passed.".into());
        }
        "list" => {
            let rows = reply["sets"]
                .as_array()
                .ok_or("The provider returned an invalid archive set listing.")?;
            let mut previous: std::collections::BTreeMap<_, _> = cache
                .sets
                .iter()
                .map(|set| (set.id.as_str(), set))
                .collect();
            let mut fresh = std::collections::BTreeMap::new();
            for row in rows {
                let old = row["id"].as_str().and_then(|id| previous.remove(id));
                let set = parse_set(row, None, old, time)?;
                if fresh.insert(set.id.clone(), set).is_some() {
                    return Err("The provider returned duplicate archive sets.".into());
                }
            }
            cache.truncated = reply["truncated"] == true;
            if cache
                .lookup
                .as_ref()
                .is_some_and(|item| fresh.contains_key(&item.id))
            {
                cache.lookup = None;
            }
            if cache.truncated {
                fresh.extend(
                    previous
                        .into_values()
                        .map(|set| (set.id.clone(), set.clone())),
                );
            }
            cache.sets = fresh.into_values().collect();
            order(cache);
            let more = if cache.truncated {
                " Use the set ID to find an older copy."
            } else {
                ""
            };
            return Ok(format!("Listed {} archive sets.{more}", cache.sets.len()));
        }
        _ => {}
    }
    let id = reply["id"]
        .as_str()
        .ok_or("The provider did not return an archive set ID.")?;
    let previous = cache
        .sets
        .iter()
        .chain(&cache.lookup)
        .find(|set| set.id == id);
    let mut set = parse_set(&reply, expected, previous, time)?;
    let message = match operation {
        // One job's points are not a copy of the whole store, so only "copy" dates the archive.
        "copy" | "copy-points" => {
            verify_copy(&reply)?;
            format!("Verified committed archive set {}.", set.id)
        }
        "status" | "rehydrate" => {
            let status = reply["status"]
                .as_str()
                .filter(|status| *status != "staged")
                .ok_or("The provider did not report the archive set status.")?;
            format!("Archive set {} is {status}.", set.id)
        }
        "stage" => {
            let path = destination.ok_or("Missing local archive stage path.")?;
            let closed = crate::workspace::Workspace::rules_at(path)?.0;
            if reply["status"] != "staged"
                || reply["destination"].as_str().map(Path::new) != Some(path)
                || !fs::symlink_metadata(path)
                    .is_ok_and(|meta| meta.is_dir() && meta.uid() == 0 && meta.mode() & closed == 0)
            {
                return Err(
                    "The provider did not confirm a verified stage at the requested path.".into(),
                );
            }
            set.destination = Some(path.into());
            format!(
                "Verified archive set {} staged under {}.",
                set.id,
                path.display()
            )
        }
        _ => return Err("Unknown archive operation result.".into()),
    };
    // Keep an explicitly located older copy selectable without evicting a recent entry.
    if !matches!(operation, "copy" | "copy-points")
        && !cache.sets.iter().any(|s| s.id == id)
        && (cache.sets.len() >= MAX_SETS || cache.lookup.as_ref().is_some_and(|s| s.id == id))
    {
        cache.lookup = Some(set);
    } else {
        if cache.lookup.as_ref().is_some_and(|s| s.id == id) {
            cache.lookup = None;
        }
        cache.sets.retain(|old| old.id != set.id);
        cache.sets.push(set);
        order(cache);
    }
    Ok(message)
}

fn order(cache: &mut Cache) {
    cache
        .sets
        .sort_by(|a, b| b.created.cmp(&a.created).then_with(|| b.id.cmp(&a.id)));
    cache.truncated |= cache.sets.len() > MAX_SETS;
    cache.sets.truncate(MAX_SETS);
}

pub(super) fn record(
    id: &str,
    operation: &str,
    set: Option<&str>,
    destination: Option<&Path>,
    result: Res<Value>,
) -> Res<String> {
    let mut cache = read(id)?;
    let time = now();
    let outcome =
        result.and_then(|reply| apply(&mut cache, operation, set, destination, reply, time));
    let message = match &outcome {
        Ok(message) | Err(message) => message.clone(),
    };
    cache.last = Some(Last {
        time,
        ok: outcome.is_ok(),
        message,
    });
    if operation == "copy" {
        cache.last_copy = cache.last.clone();
    }
    let saved = (|| {
        cache_dir()?;
        let data = serde_json::to_vec(&cache).map_err(|_| "Cannot encode archive state.")?;
        sys::write_atomic(&path(id)?, &data, 0o640, sys::gid_of(GROUP))
    })();
    match (outcome, saved) {
        (Ok(message), Err(error)) => Ok(format!(
            "{message} Archive history could not be recorded. {error}"
        )),
        (outcome, _) => outcome,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn exact_old_set_remains_available_without_evicting_a_recent_point() {
        let mut cache = Cache::default();
        let rows: Vec<_> = (0..MAX_SETS)
            .map(|i| json!({"id":format!("recent-{i}"),"created":i+10}))
            .collect();
        let listing = json!({"sets":rows,"truncated":true});
        apply(&mut cache, "list", None, None, listing.clone(), 1000).unwrap();
        let old = json!({"id":"selected","status":"online","created":2,"bytes":9});
        apply(&mut cache, "status", Some("selected"), None, old, 1001).unwrap();
        apply(&mut cache, "list", None, None, listing, 1002).unwrap();
        assert!(cache.truncated);
        assert_eq!(cache.sets.len(), 100);
        assert_eq!(cache.lookup.unwrap().id, "selected");
        assert!(serde_json::from_value::<Cache>(json!({"sets":[],"last":null})).is_ok());
    }

    #[test]
    fn failed_or_invalid_updates_leave_previous_sets_intact() {
        let mut cache = Cache::default();
        apply(
            &mut cache,
            "list",
            None,
            None,
            json!({"sets":[{"id":"kept","created":15}],"truncated":false}),
            100,
        )
        .unwrap();
        let previous = cache.sets.clone();
        assert!(
            apply(
                &mut cache,
                "list",
                None,
                None,
                json!({"sets":[{"id":"invalid/../../path","created":20}]}),
                100
            )
            .is_err()
        );
        assert_eq!(cache.sets, previous);
        assert!(
            apply(
                &mut cache,
                "status",
                Some("kept"),
                None,
                json!({"id":"other","status":"online"}),
                100
            )
            .is_err()
        );
        assert_eq!(cache.sets, previous);
    }

    #[test]
    fn refreshing_catalog_keeps_observed_states_for_matching_sets() {
        let mut cache = Cache::default();
        apply(
            &mut cache,
            "rehydrate",
            Some("cold"),
            None,
            json!({"id":"cold","status":"rehydrating","objects":3}),
            40,
        )
        .unwrap();
        apply(
            &mut cache,
            "list",
            None,
            None,
            json!({"sets":[{"id":"ready","created":20},{"id":"cold","created":10}]}),
            50,
        )
        .unwrap();
        assert_eq!(cache.sets[0].id, "ready");
        assert_eq!(cache.sets[1].status.as_deref(), Some("rehydrating"));
        assert_eq!(cache.sets[1].objects, Some(3));
        assert_eq!(cache.sets[1].created, 10);
    }

    #[test]
    fn a_jobs_copy_can_be_recovered_from_without_a_refresh() {
        let mut cache = Cache::default();
        let reply = json!({"id":"20261201-120000-aabbcc","status":"online","created":5,
            "bytes":9,"objects":3,"points":["20261201-100000_vm"],"missing":[]});
        apply(&mut cache, "copy-points", None, None, reply.clone(), 10).unwrap();
        assert_eq!(cache.sets[0].id, "20261201-120000-aabbcc");
        assert_eq!(cache.sets[0].status.as_deref(), Some("online"));
        assert!(cache.last_copy.is_none(), "one job is not the whole store");
        let mut unproven = reply;
        unproven["objects"] = json!(0);
        assert!(apply(&mut cache, "copy-points", None, None, unproven, 11).is_err());
    }
}
