//! Prove the surviving recovery points share a complete store before pruning any manifest.

use std::{
    collections::{BTreeMap, HashSet},
    os::unix::fs::FileExt,
};

use serde::Serialize;

use super::{
    Blocked, GcPacks, GcReport, Repo, authenticate_chunk, crypto::to_hex, retention,
    snapshot::split_name,
};
use crate::{
    hash::Id,
    util::{Res, log, rfc3339, unix_now},
};

#[derive(Default, Serialize)]
pub(crate) struct RetentionReport {
    deleted: Vec<String>,
    held: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    rollup_held: BTreeMap<String, u64>,
    rollup: Option<Rollup>,
    pub(crate) gc: GcReport,
}

#[derive(Serialize)]
struct Rollup {
    obsolete_points: usize,
    shared_chunks_kept: usize,
    authenticated_pack_indexes: usize,
}

impl RetentionReport {
    pub(crate) fn deferred(reason: String) -> Self {
        Self {
            gc: GcReport {
                deferred: Some(reason),
                ..GcReport::default()
            },
            ..Self::default()
        }
    }
}

enum Pause {
    Blocked(Blocked),
    Deferred(String),
}

impl Pause {
    fn blocked(name: &str, error: String) -> Self {
        Self::Blocked(Blocked {
            snapshot: name.to_owned(),
            error,
        })
    }

    fn report(self) -> RetentionReport {
        match self {
            Self::Blocked(blocked) => RetentionReport {
                gc: GcReport {
                    blocked: Some(blocked),
                    ..GcReport::default()
                },
                ..RetentionReport::default()
            },
            Self::Deferred(reason) => RetentionReport::deferred(reason),
        }
    }
}

struct Plan {
    obsolete: Vec<String>,
    held: Vec<String>,
    rollup_held: BTreeMap<String, u64>,
    survivors: Vec<String>,
    live: HashSet<Id>,
    pinned: HashSet<Id>,
    shared_with_expiring: Vec<Id>,
    rollup: Rollup,
}

impl Plan {
    fn build(
        repo: &Repo,
        mounted: &[String],
        pending: &[String],
        policy: Option<retention::Policy>,
        now: u64,
    ) -> Result<Self, Pause> {
        repo.check_pack_layout()
            .map_err(|e| Pause::Deferred(format!("check repository volumes: {e}")))?;
        let (names, holds) = repo
            .list_snapshot_entries()
            .map_err(|e| Pause::Deferred(format!("list recovery points: {e}")))?;
        if let Some(missing) = mounted.iter().find(|n| !names.contains(n)) {
            return Err(Pause::Deferred(format!(
                "{missing} is mounted but its manifest is gone, so its packs cannot be pinned"
            )));
        }

        let scheduled = policy.map_or_else(HashSet::new, |policy| obsolete_points(&names, policy));
        let mut obsolete = Vec::new();
        let mut held = Vec::new();
        let mut rollup_held = BTreeMap::new();
        let mut survivors = Vec::new();
        let mut verified_packs = HashSet::new();
        let mut expired_chunks = HashSet::new();
        let mut live = HashSet::new();
        let mut pinned = HashSet::new();
        for name in holds
            .iter()
            .filter(|name| names.binary_search(name).is_err())
        {
            repo.check_orphan_rollup(name, now)
                .map_err(|e| Pause::blocked(name, e))?;
        }

        for name in names {
            if pending.contains(&name) {
                return Err(Pause::blocked(
                    &name,
                    "snapshot is awaiting deletion by reconciliation".into(),
                ));
            }
            let (snapshot, hold, _) = repo
                .load_snapshot_and_hold(&name)
                .map_err(|e| Pause::blocked(&name, format!("read snapshot manifest: {e}")))?;
            if snapshot.name() != name {
                return Err(Pause::blocked(
                    &name,
                    "manifest identity does not match its recovery point".into(),
                ));
            }

            let mounted = mounted.contains(&name);
            let expires = scheduled.contains(&name);
            let rollup_until = hold
                .map_err(|e| Pause::blocked(&name, e))?
                .map(|hold| hold.until)
                .filter(|until| *until > now);
            let chunks = snapshot.files.iter().flat_map(|file| &file.chunks);
            if expires && !mounted && rollup_until.is_none() {
                expired_chunks.extend(chunks.map(|(id, _)| *id));
                obsolete.push(name);
                continue;
            }

            // Each GFS winner must be usable before older recovery points can expire.
            for (id, len) in chunks {
                check_extent(repo, id, *len, &mut verified_packs)
                    .map_err(|e| Pause::blocked(&name, e))?;
                live.insert(*id);
                if mounted {
                    pinned.insert(*id);
                }
            }
            if expires {
                if mounted {
                    held.push(name.clone());
                }
                if let Some(until) = rollup_until {
                    rollup_held.insert(name.clone(), until);
                }
            }
            survivors.push(name);
        }

        let shared_with_expiring: Vec<_> = expired_chunks
            .into_iter()
            .filter(|id| live.contains(id))
            .collect();
        let rollup = Rollup {
            obsolete_points: obsolete.len(),
            shared_chunks_kept: shared_with_expiring.len(),
            authenticated_pack_indexes: verified_packs.len(),
        };
        Ok(Self {
            obsolete,
            held,
            rollup_held,
            survivors,
            live,
            pinned,
            shared_with_expiring,
            rollup,
        })
    }

    fn unreadable_chunk(&self, repo: &Repo, id: &Id, error: &str) -> Pause {
        let snapshot = self.survivors.iter().find(|name| {
            repo.load_snapshot(name).is_ok_and(|s| {
                s.files
                    .iter()
                    .flat_map(|file| &file.chunks)
                    .any(|(chunk, _)| chunk == id)
            })
        });
        let reason = format!("chunk {} cannot be preserved: {error}", to_hex(id));
        match snapshot {
            Some(name) => Pause::blocked(name, reason),
            None => Pause::Deferred(reason),
        }
    }

    fn verify_rewrites(&self, repo: &Repo, packs: &GcPacks) -> Result<(), Pause> {
        for (_, ids) in &packs.rewrite {
            for id in ids {
                // GC already authenticated at least one good payload for duplicate chunks.
                if !repo.copies.contains_key(id) {
                    repo.read_chunk(id)
                        .map_err(|e| self.unreadable_chunk(repo, id, &e))?;
                }
            }
        }
        Ok(())
    }

    fn verify_shared(&mut self, repo: &Repo, packs: &GcPacks) -> Result<(), Pause> {
        // Duplicate settlement and the rewrite preflight already verified their payloads.
        self.shared_with_expiring.retain(|id| {
            !repo.copies.contains_key(id)
                && packs
                    .rewrite
                    .binary_search_by_key(&repo.index[id].pack, |(pack, _)| *pack)
                    .is_err()
        });
        self.shared_with_expiring.sort_unstable_by_key(|id| {
            let loc = repo.index[id];
            (loc.pack, loc.offset)
        });
        // One reusable scratch buffer, bounded by the largest authenticated extent.
        let capacity = self
            .shared_with_expiring
            .iter()
            .map(|id| repo.index[id].sealed_len as usize)
            .max()
            .unwrap_or(0);
        let mut sealed = Vec::new();
        sealed
            .try_reserve_exact(capacity)
            .map_err(|e| Pause::Deferred(format!("reserve shared block buffer: {e}")))?;
        sealed.resize(capacity, 0);
        for ids in self
            .shared_with_expiring
            .chunk_by(|a, b| repo.index[a].pack == repo.index[b].pack)
        {
            let pack = &repo.packs[repo.index[&ids[0]].pack];
            let file = repo
                .open_pack(&pack.path)
                .map_err(|e| self.unreadable_chunk(repo, &ids[0], &e))?;
            for id in ids {
                let loc = repo.index[id];
                let len = loc.sealed_len as usize;
                let mut verify = || -> Res<()> {
                    let bytes = &mut sealed[..len];
                    file.read_exact_at(bytes, loc.offset)
                        .map_err(|e| e.to_string())?;
                    authenticate_chunk(&repo.keys, id, loc.plain_len, bytes)?;
                    Ok(())
                };
                verify().map_err(|e| {
                    self.unreadable_chunk(repo, id, &format!("pack {}: {e}", pack.name))
                })?;
            }
        }
        Ok(())
    }
}

fn obsolete_points(names: &[String], policy: retention::Policy) -> HashSet<String> {
    let mut by_vm: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (run, vm) in names.iter().filter_map(|name| split_name(name)) {
        by_vm.entry(vm).or_default().push(run.to_owned());
    }
    by_vm
        .into_iter()
        .flat_map(|(vm, runs)| {
            let protected = retention::keep(&runs, policy);
            runs.into_iter()
                .filter(move |run| !protected.contains(run))
                .map(move |run| format!("{run}_{vm}"))
        })
        .collect()
}

pub(super) fn check_extent(
    repo: &Repo,
    id: &Id,
    len: u32,
    verified_packs: &mut HashSet<usize>,
) -> Res<()> {
    let loc = repo.index.get(id).ok_or_else(|| {
        format!(
            "chunk {} is missing from authenticated pack indexes",
            to_hex(id)
        )
    })?;
    for copy in std::iter::once(loc).chain(repo.copies.get(id).into_iter().flatten()) {
        let pack = &repo.packs[copy.pack];
        if copy.plain_len != len {
            return Err(format!(
                "chunk {} length differs from its manifest in pack {}",
                to_hex(id),
                pack.name
            ));
        }
        if verified_packs.insert(copy.pack) {
            let (entries, bytes) = repo
                .read_pack_index(&pack.path, &pack.name)
                .map_err(|e| e.text().to_owned())?;
            if entries != pack.entries || bytes != pack.bytes {
                return Err(format!("pack {} changed since it was indexed", pack.name));
            }
        }
    }
    Ok(())
}

impl Repo {
    #[cfg(test)]
    pub(super) fn retain_and_collect(
        &mut self,
        mounted: &[String],
        pending: &[String],
    ) -> Res<RetentionReport> {
        self.collect_guarded(mounted, pending, Some(retention::POLICY))
    }

    #[cfg(test)]
    pub(super) fn collect_guarded(
        &mut self,
        mounted: &[String],
        pending: &[String],
        policy: Option<retention::Policy>,
    ) -> Res<RetentionReport> {
        self.collect_after(mounted, pending, policy, |_| Ok(()))
    }

    pub(crate) fn collect_after(
        &mut self,
        mounted: &[String],
        pending: &[String],
        policy: Option<retention::Policy>,
        confirm: impl FnOnce(&Repo) -> Res<()>,
    ) -> Res<RetentionReport> {
        let mut plan = match Plan::build(self, mounted, pending, policy, unix_now()) {
            Ok(plan) => plan,
            Err(pause) => return Ok(pause.report()),
        };
        if let Err(reason) = confirm(self) {
            return Ok(RetentionReport::deferred(format!(
                "{}. {reason}",
                crate::offsite::cleanup::WAIT_COPY
            )));
        }
        let mut gc = GcReport::default();
        let packs = match self.plan_gc(&plan.live, &plan.pinned, &mut gc) {
            Ok(packs) => packs,
            Err((id, error)) => return Ok(plan.unreadable_chunk(self, &id, &error).report()),
        };
        if let Err(pause) = plan
            .verify_rewrites(self, &packs)
            .and_then(|()| plan.verify_shared(self, &packs))
        {
            return Ok(pause.report());
        }

        self.start_gc(mounted, &mut gc)?;
        for name in &plan.held {
            log(&format!(
                "retention: {name} is due for deletion; held while mounted"
            ));
        }
        for (name, until) in &plan.rollup_held {
            let until = rfc3339(*until);
            log(&format!(
                "retention: {name} is due for deletion; rollup keeps it until {until}"
            ));
        }
        for name in &plan.obsolete {
            self.delete_snapshot(name)?;
            log(&format!("retention: deleted snapshot {name}"));
        }
        self.finish_gc(packs, plan.live.len(), &mut gc)?;
        Ok(RetentionReport {
            deleted: plan.obsolete,
            held: plan.held,
            rollup_held: plan.rollup_held,
            rollup: Some(plan.rollup),
            gc,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::pseudo_random;
    use crate::store::tests::{backup, small_repo};
    use crate::testdir::TempDir;
    use crate::util::stamp;
    use serde_json::json;

    fn daily() -> Option<retention::Policy> {
        Some(retention::Policy {
            daily: 1,
            weekly: 0,
            monthly: 0,
            annual: 0,
        })
    }

    #[test]
    fn retention_releases_only_at_the_capture_based_deadline() {
        let t = TempDir::new("expiry-boundary");
        let mut repo = small_repo(&t);
        let first = 1_790_000_000;
        let until = first + 30 * 86_400;
        let files = [("a", b"aligned blocks".as_slice())];
        let mut old = backup(&mut repo, "vm", &stamp(first), &files);
        old.meta =
            json!({"source_host":"test","source_datastore":"test","hardware":{"disks":[{}]}});
        repo.save_snapshot(&old).unwrap();
        let _newer = backup(&mut repo, "vm", &stamp(first + 86_400), &files);
        repo.promote_rollup(&old.name(), 30, first + 600).unwrap();
        let plan = |at| Plan::build(&repo, &[], &[], daily(), at).ok().unwrap();
        assert_eq!(plan(until - 1).rollup_held[&old.name()], until);
        assert_eq!(plan(until).obsolete, [old.name()]);
        assert_eq!(plan(until + 1).obsolete, [old.name()]);
    }

    #[test]
    fn retention_checks_the_index_and_pack_size_separately() {
        let t = TempDir::new("pack-index-changed");
        let mut repo = small_repo(&t);
        let point = backup(&mut repo, "vm", "20261201-120000", &[("a", b"one")]);
        let (id, len) = point.files[0].chunks[0];
        let pack = repo.index[&id].pack;
        let check = |repo: &Repo| check_extent(repo, &id, len, &mut HashSet::new());
        check(&repo).unwrap();
        repo.packs[pack].bytes += 1;
        assert!(check(&repo).unwrap_err().contains("changed since"));
        repo.packs[pack].bytes -= 1;
        repo.packs[pack].entries.clear();
        assert!(check(&repo).unwrap_err().contains("changed since"));
    }

    #[test]
    fn retention_authenticates_multiple_packs_once_per_shared_chunk() {
        let t = TempDir::new("shared-rewrite");
        let mut repo = small_repo(&t);
        let data = pseudo_random(343, 700 * 1024);
        let files = [("a", data.as_slice())];
        backup(&mut repo, "vm", "20261201-120000", &files);
        let latest = backup(&mut repo, "vm", "20261202-120000", &files);
        let mut plan = Plan::build(&repo, &[], &[], daily(), unix_now())
            .ok()
            .unwrap();
        assert!(repo.packs.len() >= 3);
        let id = latest.files[0].chunks[0].0;
        let rewrite = repo.index[&id].pack;
        let ids = repo.packs[rewrite].entries.iter().map(|e| e.id).collect();
        let packs = GcPacks {
            dead: vec![],
            rewrite: vec![(rewrite, ids)],
        };
        let total = plan.shared_with_expiring.len();
        assert!(plan.verify_rewrites(&repo, &packs).is_ok());
        assert!(plan.verify_shared(&repo, &packs).is_ok());
        assert_eq!(
            plan.shared_with_expiring.len(),
            total - repo.packs[rewrite].entries.len()
        );
        assert!(
            plan.shared_with_expiring
                .iter()
                .all(|id| repo.index[id].pack != rewrite)
        );
    }
}
