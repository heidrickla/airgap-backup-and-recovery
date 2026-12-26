//! Explicit scratch namespaces. The current listing records object names and
//! lock evidence. Pack-to-run membership requires a separate manifest read.

use super::{
    LockEvidence, Unlocks, hex, label, lock_evidence, millis, private_repository_name, stamp_time,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

const MAX_REPOSITORIES: usize = 128;
const MAX_RUNS_PER_REPOSITORY: usize = 32;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Kind {
    Benchmark,
    LockTest,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
struct Totals {
    files: u64,
    bytes: u64,
    active_retention: u64,
    unknown_retention: u64,
    legal_holds: u64,
    unknown_holds: u64,
    latest_retain_until: Option<i64>,
    #[serde(default)]
    unlocks: Unlocks,
}

impl Totals {
    fn record(&mut self, object: &Evidence, at: i64) {
        // Each aggregate is a subset of the bucket counts already checked for overflow.
        self.files += 1;
        self.bytes += object.bytes;
        self.active_retention += u64::from(object.lock.retain_until.is_some_and(|date| date > at));
        self.unknown_retention += u64::from(object.lock.retention_mode.is_none());
        self.legal_holds += u64::from(object.lock.legal_hold == Some(true));
        self.unknown_holds += u64::from(object.lock.legal_hold.is_none());
        self.latest_retain_until = self.latest_retain_until.max(object.lock.retain_until);
        self.unlocks.record(&object.lock, object.bytes, at);
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
struct Contents {
    packs: Totals,
    metadata: Totals,
}

impl Contents {
    fn record(&mut self, pack: bool, object: &Evidence, at: i64) {
        let totals = if pack {
            &mut self.packs
        } else {
            &mut self.metadata
        };
        totals.record(object, at);
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct Evidence {
    time: Option<i64>,
    bytes: u64,
    #[serde(flatten)]
    lock: LockEvidence,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
struct Run {
    id: String,
    time: i64,
    objects: Totals,
    start: bool,
    manifest: bool,
    commit: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct Repository {
    kind: Kind,
    name: String,
    contents: Contents,
    descriptor: Option<Evidence>,
    first: Option<i64>,
    latest: Option<i64>,
    runs_seen: u64,
    runs: Vec<Run>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct Scratch {
    at: i64,
    repositories_seen: u64,
    contents: Contents,
    repositories: Vec<Repository>,
}

struct RepositoryRollup {
    summary: Repository,
    last_run: String,
    runs: BTreeMap<String, Run>,
}

#[derive(Default)]
pub(super) struct Rollup {
    at: i64,
    last_root: String,
    repositories_seen: u64,
    contents: Contents,
    repositories: BTreeMap<String, RepositoryRollup>,
}

enum Object<'a> {
    Pack,
    Descriptor,
    Run {
        id: &'a str,
        time: i64,
        file: &'a str,
    },
    Other,
}

fn namespace(name: &str) -> Option<(Kind, &str, &str)> {
    let mut parts = name.splitn(5, '/');
    match parts.next()? {
        "airgap-lock-test" => {
            let key = "airgap-lock-test";
            Some((
                Kind::LockTest,
                key,
                name.get(key.len() + 1..).unwrap_or_default(),
            ))
        }
        "benchmarks" if parts.next() == Some("airgap") => {
            let source = parts.next()?;
            let trial = parts.next()?;
            if !label(source, 64) || !hex(trial, 16) {
                return None;
            }
            let end = "benchmarks/airgap/".len() + source.len() + 1 + trial.len();
            Some((
                Kind::Benchmark,
                &name[..end],
                parts.next().unwrap_or_default(),
            ))
        }
        _ => None,
    }
}

fn object(relative: &str) -> Object<'_> {
    if relative == "repository.json" {
        return Object::Descriptor;
    }
    if let Some(pack) = relative
        .strip_prefix("packs/")
        .and_then(|name| name.strip_suffix(".pack"))
    {
        let valid = if let Some((shard, pack)) = pack.split_once('/') {
            hex(shard, 2) && hex(pack, 32) && pack.starts_with(shard)
        } else {
            hex(pack, 32)
        };
        if valid {
            return Object::Pack;
        }
    }
    if let Some((id, file)) = relative
        .strip_prefix("runs/")
        .and_then(|rest| rest.split_once('/'))
        && matches!(file, "start.json" | "tree.manifest" | "success.json")
        && let Some((stamp, suffix)) = id.rsplit_once('-')
        && hex(suffix, 8)
        && let Some(time) = stamp_time(stamp)
    {
        return Object::Run { id, time, file };
    }
    Object::Other
}

impl Rollup {
    pub(super) fn new(at: i64) -> Self {
        Self {
            at,
            ..Self::default()
        }
    }

    pub(super) fn record(&mut self, name: &str, bytes: u64, row: &Value) -> bool {
        let Some((kind, root, relative)) = namespace(name) else {
            return false;
        };
        if self.last_root != root {
            self.last_root = root.into();
            self.repositories_seen += 1;
            if self.repositories.len() < MAX_REPOSITORIES {
                let name = private_repository_name(root);
                self.repositories
                    .entry(root.into())
                    .or_insert_with(|| RepositoryRollup {
                        summary: Repository {
                            kind,
                            name,
                            contents: Contents::default(),
                            descriptor: None,
                            first: None,
                            latest: None,
                            runs_seen: 0,
                            runs: Vec::new(),
                        },
                        last_run: String::new(),
                        runs: BTreeMap::new(),
                    });
            }
        }
        let kind = object(relative);
        let time = millis(&row["uploadTimestamp"]);
        let evidence = Evidence {
            time,
            bytes,
            lock: lock_evidence(row),
        };
        let pack = matches!(kind, Object::Pack);
        self.contents.record(pack, &evidence, self.at);
        if let Some(repo) = self.repositories.get_mut(root) {
            repo.summary.contents.record(pack, &evidence, self.at);
            if let Some(time) = time {
                repo.summary.first = Some(repo.summary.first.map_or(time, |first| first.min(time)));
                repo.summary.latest = repo.summary.latest.max(Some(time));
            }
            match kind {
                Object::Descriptor => repo.summary.descriptor = Some(evidence),
                Object::Run { id, time, file } => {
                    repo.record_run(id, time, file, &evidence, self.at)
                }
                _ => {}
            }
        }
        true
    }

    pub(super) fn finish(self) -> Scratch {
        let mut repositories: Vec<_> = self
            .repositories
            .into_values()
            .map(|mut repo| {
                repo.summary.runs = repo.runs.into_values().rev().collect();
                repo.summary
            })
            .collect();
        repositories.sort_by(|a, b| b.latest.cmp(&a.latest).then_with(|| a.name.cmp(&b.name)));
        Scratch {
            at: self.at,
            repositories_seen: self.repositories_seen,
            contents: self.contents,
            repositories,
        }
    }
}

impl RepositoryRollup {
    fn record_run(&mut self, id: &str, time: i64, file: &str, evidence: &Evidence, at: i64) {
        if self.last_run != id {
            self.last_run = id.into();
            self.summary.runs_seen += 1;
        }
        let run = self.runs.entry(id.into()).or_insert_with(|| Run {
            id: id.into(),
            time,
            ..Run::default()
        });
        run.objects.record(evidence, at);
        match file {
            "start.json" => run.start = true,
            "tree.manifest" => run.manifest = true,
            "success.json" => run.commit = true,
            _ => unreachable!("workstation run metadata has fixed names"),
        }
        if self.runs.len() > MAX_RUNS_PER_REPOSITORY {
            self.runs.pop_first();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn classifies_only_exact_scratch_namespaces_and_keeps_prefixes_private() {
        let mut rollup = super::super::Rollup::new(100);
        let trial = "benchmarks/airgap/private-source/0123456789abcdef";
        let pack = "packs/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.pack";
        for name in [
            format!("{trial}/{pack}"),
            format!("{trial}/repository.json"),
            format!("{trial}/nested/repository.json"),
            "airgap-lock-test/leaf".into(),
        ] {
            rollup.record(&name, 7, &Value::Null);
        }
        for near_miss in [
            format!("benchmarks/airgap/private-source/0123456789abcde/{pack}"),
            format!("benchmarks/airgap/private-source/0123456789abcdeF/{pack}"),
            format!("benchmarks/airgap/private-source/0123456789abcdef-extra/{pack}"),
            format!("benchmarks/another/private-source/0123456789abcdef/{pack}"),
            format!("other/benchmarks/airgap/private-source/0123456789abcdef/{pack}"),
            format!("other/airgap-lock-test/{pack}"),
            format!("airgap-lock-tests/{pack}"),
            format!("benchmarks/airgap/../0123456789abcdef/{pack}"),
        ] {
            rollup.record(&near_miss, 11, &Value::Null);
        }
        let archive = rollup.finish();
        assert_eq!(archive.groups.iter().map(|g| g.files).sum::<u64>(), 8);
        let serialized = serde_json::to_string(&archive).unwrap();
        for secret in ["private-source", "0123456789abcdef", "benchmarks/airgap"] {
            assert!(!serialized.contains(secret), "{secret} was exposed");
        }
        let scratch = archive.scratch.unwrap();
        assert_eq!(scratch.repositories_seen, 2);
        assert_eq!(scratch.contents.packs.files, 1);
        assert_eq!(scratch.contents.metadata.files, 3);
        let descriptor = scratch
            .repositories
            .iter()
            .find(|r| r.kind == Kind::Benchmark)
            .unwrap();
        assert_eq!(descriptor.descriptor.as_ref().unwrap().bytes, 7);
        assert_eq!(descriptor.contents.metadata.files, 2);
    }

    /// Bytes that all come free at 110.
    fn unlocks(bytes: u64) -> Unlocks {
        let mut u = Unlocks::default();
        let lock = LockEvidence {
            retention_mode: None,
            retain_until: Some(110),
            legal_hold: None,
        };
        u.record(&lock, bytes, 100);
        u
    }

    #[test]
    fn counts_active_expired_and_unknown_evidence_for_packs_descriptors_and_runs() {
        let mut scratch = Rollup::new(100);
        let root = "benchmarks/airgap/synthetic/abcdef0123456789";
        let active = json!({"uploadTimestamp":90_000,
            "fileRetention":{"isClientAuthorizedToRead":true,"value":{"mode":"compliance","retainUntilTimestamp":110_000}},
            "legalHold":{"isClientAuthorizedToRead":true,"value":"off"}});
        let expired = json!({"uploadTimestamp":91_000,
            "fileRetention":{"isClientAuthorizedToRead":true,"value":{"mode":"governance","retainUntilTimestamp":100_000}},
            "legalHold":{"isClientAuthorizedToRead":true,"value":"on"}});
        let inaccessible = json!({"uploadTimestamp":99_000,
            "fileRetention":{"isClientAuthorizedToRead":false,"value":{"mode":"compliance","retainUntilTimestamp":150_000}},
            "legalHold":{"isClientAuthorizedToRead":false,"value":"on"}});
        for (name, bytes, evidence) in [
            ("packs/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.pack", 2, &active),
            (
                "packs/ba/babababababababababababababababa.pack",
                4,
                &expired,
            ),
            (
                "packs/cccccccccccccccccccccccccccccccc.pack",
                5,
                &inaccessible,
            ),
            ("repository.json", 8, &active),
            ("runs/20261112-050000-00000000/start.json", 13, &expired),
            (
                "runs/20261112-050000-00000000/success.json",
                21,
                &inaccessible,
            ),
            ("runs/20261112-050000-00000000/tree.manifest", 34, &active),
            ("runs/20261113-050000-00000000/start.json", 55, &Value::Null),
        ] {
            assert!(scratch.record(&format!("{root}/{name}"), bytes, evidence));
        }
        let scratch = scratch.finish();
        let [repo] = scratch.repositories.as_slice() else {
            panic!("one repository expected");
        };
        assert_eq!(
            scratch.contents.packs,
            Totals {
                files: 3,
                bytes: 11,
                active_retention: 1,
                unknown_retention: 1,
                legal_holds: 1,
                unknown_holds: 1,
                latest_retain_until: Some(110),
                unlocks: unlocks(2),
            }
        );
        assert_eq!(
            repo.contents.metadata,
            Totals {
                files: 5,
                bytes: 131,
                active_retention: 2,
                unknown_retention: 2,
                legal_holds: 1,
                unknown_holds: 2,
                latest_retain_until: Some(110),
                unlocks: unlocks(42),
            }
        );
        assert_eq!((repo.first, repo.latest), (Some(90), Some(99)));
        assert_eq!(
            repo.descriptor
                .as_ref()
                .unwrap()
                .lock
                .retention_mode
                .as_deref(),
            Some("compliance")
        );
        assert_eq!(repo.runs_seen, 2);
        let [partial, complete] = repo.runs.as_slice() else {
            panic!("two runs expected");
        };
        assert!(partial.start && !partial.manifest && !partial.commit);
        assert!(complete.start && complete.manifest && complete.commit);
        assert_eq!(complete.objects.unknown_retention, 1);
        assert_eq!(complete.objects.legal_holds, 1);
    }

    #[test]
    fn scratch_overflow_keeps_exact_totals_and_never_spills_into_systems() {
        let mut rollup = super::super::Rollup::new(100);
        for index in 0..(MAX_REPOSITORIES + 3) {
            let root = format!("benchmarks/airgap/source/{index:016x}");
            rollup.record(&format!("{root}/repository.json"), 1, &Value::Null);
            if index == 0 {
                for i in 0..(MAX_RUNS_PER_REPOSITORY + 2) {
                    rollup.record(
                        &format!("{root}/runs/20261112-050000-{i:08x}/success.json"),
                        2,
                        &Value::Null,
                    );
                }
            }
        }
        let archive = rollup.finish();
        assert!(archive.groups.is_empty());
        assert!(!archive.truncated);
        let scratch = archive.scratch.unwrap();
        assert_eq!(scratch.repositories_seen, (MAX_REPOSITORIES + 3) as u64);
        assert_eq!(scratch.repositories.len(), MAX_REPOSITORIES);
        assert_eq!(
            scratch.contents.metadata.files,
            (MAX_REPOSITORIES + MAX_RUNS_PER_REPOSITORY + 5) as u64
        );
        let repo = scratch
            .repositories
            .iter()
            .find(|r| r.runs_seen > 0)
            .unwrap();
        assert_eq!(repo.runs_seen, (MAX_RUNS_PER_REPOSITORY + 2) as u64);
        assert_eq!(repo.runs.len(), MAX_RUNS_PER_REPOSITORY);
        assert!(repo.runs.last().unwrap().id.ends_with("-00000002"));
    }
}
