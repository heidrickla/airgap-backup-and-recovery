//! Keep every live manifest's recoverable pack set locked for its full retention term.

use std::collections::{BTreeMap, BTreeSet};

use super::{DAY, EXTEND_BELOW_DAYS, Kind, Local, files, pool, retain_until};
use crate::{store::Repo, util::Res};

pub(super) type Dependencies = BTreeMap<String, Map>;

pub(super) struct Map {
    packs: BTreeSet<String>,
    until: Option<u64>,
}

pub(super) fn dependencies(repo: &Repo) -> Res<Dependencies> {
    let mut paths = BTreeMap::new();
    let mut snapshots = BTreeMap::new();
    for name in repo.list_snapshots()? {
        let mut packs = BTreeSet::new();
        for index in files::snapshot_packs(repo, &name)? {
            let path = match paths.entry(index) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    let pack = repo
                        .packs
                        .get(index)
                        .ok_or("archive pack index is invalid")?;
                    let relative = repo.relative(&pack.path)?;
                    entry.insert(files::logical(&relative)?.to_owned())
                }
            };
            packs.insert(path.clone());
        }
        snapshots.insert(
            format!("snapshots/{name}.snap"),
            Map {
                packs,
                until: repo.rollup_until(&name)?,
            },
        );
    }
    Ok(snapshots)
}

pub(super) trait Storage: Sync {
    fn retained(&self, object: &Local) -> Res<Option<u64>>;
    fn extend(&self, object: &Local, until: u64) -> Res<()>;
}

#[derive(Default)]
pub(super) struct Protected {
    pub extended: usize,
    pub deadlines: BTreeMap<String, u64>,
    pub publish: BTreeMap<String, u64>,
}

impl Protected {
    fn record(&mut self, object: &Local, result: Res<(u64, bool)>) -> Res<()> {
        let (until, extended) = result.map_err(|why| format!("{}: {why}", object.rel))?;
        self.deadlines.insert(object.rel.clone(), until);
        self.extended += usize::from(extended);
        Ok(())
    }
}

fn extend_and_verify(storage: &impl Storage, object: &Local, until: u64) -> Res<(u64, bool)> {
    let put = storage.extend(object, until);
    match storage.retained(object) {
        Ok(Some(held)) if held >= until => Ok((held, put.is_ok())),
        Ok(_) => Err(put.err().unwrap_or_else(|| {
            "compliance retention readback is below the required deadline".into()
        })),
        Err(error) => Err(format!("compliance retention readback failed: {error}")),
    }
}

/// Finish this barrier before uploading new manifests with the supplied run deadline.
pub(super) fn protect(
    storage: &impl Storage,
    dependencies: &Dependencies,
    local: &[Local],
    pending: &[&Local],
    jobs: usize,
    now: u64,
) -> Res<Protected> {
    let objects: BTreeMap<_, _> = local
        .iter()
        .map(|object| (object.rel.as_str(), object))
        .collect();
    let manifests: Vec<_> = local
        .iter()
        .filter(|object| object.kind == Kind::Manifest)
        .collect();
    let pending: BTreeSet<_> = pending.iter().map(|object| object.rel.as_str()).collect();
    let mut protected = Protected::default();
    let mut required = BTreeMap::<&str, u64>::new();
    let mut renew = Vec::new();
    let threshold = now + EXTEND_BELOW_DAYS * DAY;

    pool(
        &manifests,
        jobs,
        |manifest| {
            if pending.contains(manifest.rel.as_str()) {
                Ok(None)
            } else {
                storage.retained(manifest)
            }
        },
        |manifest, found| {
            let map = dependencies.get(&manifest.rel).ok_or_else(|| {
                format!("{}: missing authenticated archive closure", manifest.rel)
            })?;
            let retained = found
                .map_err(|why| format!("{}: {why}", manifest.rel))?
                .filter(|held| *held >= threshold.max(map.until.unwrap_or(0)));
            let until = retained.unwrap_or_else(|| retain_until(now).max(map.until.unwrap_or(0)));
            for path in std::iter::once("config.json").chain(map.packs.iter().map(String::as_str)) {
                let deadline = required.entry(path).or_default();
                *deadline = (*deadline).max(until);
            }
            if let Some(held) = retained {
                protected.record(manifest, Ok((held, false)))?;
            } else if pending.contains(manifest.rel.as_str()) {
                protected.publish.insert(manifest.rel.clone(), until);
            } else {
                renew.push((*manifest, until));
            }
            Ok(())
        },
    )?;

    let required = required
        .into_iter()
        .map(|(path, until)| {
            let object = objects
                .get(path)
                .ok_or_else(|| format!("missing local dependency {path}"))?;
            Ok((*object, until))
        })
        .collect::<Res<Vec<_>>>()?;
    pool(
        &required,
        jobs,
        |(object, until)| match storage.retained(object)? {
            Some(held) if held >= *until => Ok((held, false)),
            _ => extend_and_verify(storage, object, *until),
        },
        |(object, _), result| protected.record(object, result),
    )?;
    pool(
        &renew,
        jobs,
        |(manifest, until)| {
            let result = extend_and_verify(storage, manifest, *until)?;
            if result.0 > *until {
                return Err("manifest lock exceeds the checked dependency window, retry to extend its packs".into());
            }
            Ok(result)
        },
        |(manifest, _), result| protected.record(manifest, result),
    )?;
    Ok(protected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Mutex;

    const NOW: u64 = 1_794_700_800;

    #[derive(Default)]
    struct Remote {
        held: Mutex<BTreeMap<String, u64>>,
        calls: Mutex<Vec<(String, Option<u64>)>>,
        unchanged: Option<String>,
        extra: bool,
    }

    impl Storage for Remote {
        fn retained(&self, object: &Local) -> Res<Option<u64>> {
            self.calls.lock().unwrap().push((object.rel.clone(), None));
            Ok(self.held.lock().unwrap().get(&object.rel).copied())
        }

        fn extend(&self, object: &Local, until: u64) -> Res<()> {
            self.calls
                .lock()
                .unwrap()
                .push((object.rel.clone(), Some(until)));
            if self.unchanged.as_deref() != Some(&object.rel) {
                let extra = if self.extra && object.kind == Kind::Manifest {
                    DAY
                } else {
                    0
                };
                self.held
                    .lock()
                    .unwrap()
                    .insert(object.rel.clone(), until + extra);
            }
            Ok(())
        }
    }

    fn object(rel: &str, kind: Kind) -> Local {
        Local {
            rel: rel.into(),
            kind,
            size: 1,
            root: PathBuf::new(),
        }
    }

    fn fixture() -> (Vec<Local>, Dependencies) {
        let files = vec![
            object("config.json", Kind::Config),
            object("packs/compacted.pack", Kind::Pack),
            object("packs/new.pack", Kind::Pack),
            object("snapshots/existing.snap", Kind::Manifest),
            object("snapshots/longer.snap", Kind::Manifest),
            object("snapshots/pending.snap", Kind::Manifest),
        ];
        let deps = |name: &str| Map {
            packs: [format!("packs/{name}.pack")].into(),
            until: None,
        };
        let dependencies = [
            ("snapshots/existing.snap".into(), deps("compacted")),
            ("snapshots/longer.snap".into(), deps("compacted")),
            ("snapshots/pending.snap".into(), deps("new")),
        ]
        .into();
        (files, dependencies)
    }

    #[test]
    fn verified_compacted_packs_and_config_precede_manifest_renewal() {
        let (files, deps) = fixture();
        let target = retain_until(NOW);
        let remote = Remote {
            held: Mutex::new(
                [
                    ("config.json".into(), NOW),
                    ("packs/compacted.pack".into(), NOW + 13 * DAY),
                    ("packs/new.pack".into(), target),
                    ("packs/remote-only.pack".into(), NOW + 9 * DAY),
                    ("snapshots/existing.snap".into(), NOW),
                    ("snapshots/longer.snap".into(), target + DAY),
                    ("snapshots/expired-local.snap".into(), NOW + 8 * DAY),
                ]
                .into(),
            ),
            ..Remote::default()
        };
        let report = protect(&remote, &deps, &files, &[&files[5]], 2, NOW).unwrap();
        assert_eq!(report.extended, 3);
        let calls = remote.calls.into_inner().unwrap();
        let renewal = calls
            .iter()
            .position(|call| call == &("snapshots/existing.snap".into(), Some(target)))
            .unwrap();
        for path in ["packs/compacted.pack", "config.json"] {
            let extension = calls
                .iter()
                .position(|call| call == &(path.into(), Some(target + DAY)))
                .unwrap();
            assert!(calls[extension + 1..renewal].contains(&(path.into(), None)));
            assert_eq!(report.deadlines[path], target + DAY);
        }
        assert_eq!(report.deadlines["packs/new.pack"], target);
        assert_eq!(
            calls
                .iter()
                .filter(|(key, _)| key == "packs/new.pack")
                .count(),
            1
        );
        for path in [
            "snapshots/pending.snap",
            "snapshots/expired-local.snap",
            "packs/remote-only.pack",
        ] {
            assert!(!calls.iter().any(|(key, _)| key == path));
        }
    }

    #[test]
    fn requested_local_deadlines_follow_only_their_dependency_sets() {
        let (files, mut deps) = fixture();
        let existing = "snapshots/existing.snap";
        let pending = "snapshots/pending.snap";
        let extended = NOW + 90 * DAY;
        let longest = NOW + 365 * DAY;
        deps.get_mut(existing).unwrap().until = Some(extended);
        deps.get_mut(pending).unwrap().until = Some(longest);
        let remote = Remote {
            held: Mutex::new([(existing.into(), retain_until(NOW))].into()),
            ..Remote::default()
        };
        let report = protect(&remote, &deps, &files, &[&files[5]], 2, NOW).unwrap();
        for path in ["config.json", "packs/new.pack"] {
            assert_eq!(report.deadlines[path], longest);
        }
        assert_eq!(report.publish[pending], longest);
        assert_eq!(report.deadlines[existing], extended);
        assert_eq!(report.deadlines["packs/compacted.pack"], extended);
        assert_eq!(report.deadlines["snapshots/longer.snap"], retain_until(NOW));
        assert_eq!(
            protect(&remote, &deps, &files, &[&files[5]], 2, NOW)
                .unwrap()
                .extended,
            0
        );
    }

    #[test]
    fn a_longer_manifest_than_requested_requires_a_retry_of_its_dependencies() {
        let (files, deps) = fixture();
        let remote = Remote {
            extra: true,
            ..Default::default()
        };
        let result = protect(&remote, &deps, &files, &[&files[5]], 2, NOW);
        assert!(
            result
                .err()
                .unwrap()
                .contains("exceeds the checked dependency window")
        );
        let report = protect(&remote, &deps, &files, &[&files[5]], 2, NOW).unwrap();
        for path in ["config.json", "packs/compacted.pack"] {
            assert_eq!(report.deadlines[path], retain_until(NOW) + DAY);
        }
    }

    #[test]
    fn a_successful_retention_put_with_a_short_readback_blocks_manifests() {
        let (files, deps) = fixture();
        let remote = Remote {
            held: Mutex::new([("packs/new.pack".into(), retain_until(NOW) - 1)].into()),
            unchanged: Some("packs/new.pack".into()),
            ..Remote::default()
        };
        let result = protect(&remote, &deps, &files, &[&files[5]], 2, NOW);
        let error = result.err().unwrap();
        assert!(error.contains("packs/new.pack: compliance retention readback is below"));
        let calls = remote.calls.into_inner().unwrap();
        assert!(
            !calls
                .iter()
                .any(|(key, until)| key.starts_with("snapshots/") && until.is_some())
        );
    }
}
