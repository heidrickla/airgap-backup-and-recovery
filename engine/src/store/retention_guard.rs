//! Prove the surviving recovery points share a complete store before pruning any manifest.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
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
    /// Due for deletion, kept because a job still has to copy them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    copy_held: Vec<String>,
    rollup: Option<Rollup>,
    pub(crate) gc: GcReport,
}

/// The points that something outside the store's own rules has a say in.
#[derive(Default, Clone, Copy)]
pub(crate) struct Pins<'a> {
    pub mounted: &'a [String],
    /// Awaiting deletion by reconciliation.
    pub pending: &'a [String],
    /// Not yet copied to a destination their job names.
    pub uncopied: &'a [String],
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

/// Track a chunk once, regardless of how many snapshots refer to it.
#[derive(Default)]
pub(super) struct References {
    pub(super) pinned: bool,
    live: bool,
    expiring: bool,
    verify: bool,
}

struct Plan {
    obsolete: Vec<String>,
    held: Vec<String>,
    rollup_held: BTreeMap<String, u64>,
    copy_held: Vec<String>,
    survivors: Vec<String>,
    live: HashMap<Id, References>,
    rollup: Rollup,
}

/// The points a run may delete: those the schedule no longer keeps, or those a person chose.
#[derive(Clone, Copy)]
pub(crate) enum Points<'a> {
    Scheduled(Option<retention::Policy>),
    Named(&'a [String]),
}

impl From<Option<retention::Policy>> for Points<'_> {
    fn from(policy: Option<retention::Policy>) -> Self {
        Self::Scheduled(policy)
    }
}

impl Plan {
    fn build<'a>(
        repo: &Repo,
        pins: Pins<'_>,
        points: impl Into<Points<'a>>,
        now: u64,
    ) -> Result<Self, Pause> {
        let Pins {
            mounted,
            pending,
            uncopied,
        } = pins;
        repo.check_pack_layout()
            .map_err(|e| Pause::Deferred(format!("check repository volumes: {e}")))?;
        let (mut names, holds) = repo
            .list_snapshot_entries()
            .map_err(|e| Pause::Deferred(format!("list recovery points: {e}")))?;
        if let Some(missing) = mounted.iter().find(|n| !names.contains(n)) {
            return Err(Pause::Deferred(format!(
                "{missing} is mounted but its manifest is gone, so its packs cannot be pinned"
            )));
        }

        let scheduled = match points.into() {
            Points::Scheduled(policy) => {
                policy.map_or_else(HashSet::new, |policy| obsolete_points(&names, policy))
            }
            Points::Named(chosen) => chosen.iter().cloned().collect(),
        };
        let mut expiring_vms = HashSet::new();
        let mut obsolete = Vec::new();
        let mut held = Vec::new();
        let mut rollup_held = BTreeMap::new();
        let mut copy_held = Vec::new();
        let mut survivors = Vec::new();
        let mut verified_packs = HashSet::new();
        let mut live = HashMap::<Id, References>::new();
        for name in holds
            .iter()
            .filter(|name| names.binary_search(name).is_err())
        {
            repo.check_orphan_rollup(name, now)
                .map_err(|e| Pause::blocked(name, e))?;
        }

        // Resolve deletion candidates before their replacements. A protected
        // point alone must never trigger a full read of an unrelated VM.
        if !scheduled.is_empty() {
            names.sort_by_key(|n| !scheduled.contains(n));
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
            let uncopied = uncopied.contains(&name);
            let rollup_until = hold
                .map_err(|e| Pause::blocked(&name, e))?
                .map(|hold| hold.until)
                .filter(|until| *until > now);
            let chunks = snapshot.files.iter().flat_map(|file| &file.chunks);
            if expires && !mounted && !uncopied && rollup_until.is_none() {
                expiring_vms.insert(snapshot.vm);
                for (id, _) in chunks {
                    live.entry(*id).or_default().expiring = true;
                }
                obsolete.push(name);
                continue;
            }

            // A replacement also depends on its *new* data, even when it shares
            // no blocks with the recovery point it is about to displace.
            let replacement = expires || expiring_vms.contains(&snapshot.vm);
            for (id, len) in chunks {
                check_extent(repo, id, *len, &mut verified_packs)
                    .map_err(|e| Pause::blocked(&name, e))?;
                let refs = live.entry(*id).or_default();
                refs.live = true;
                refs.pinned |= mounted;
                refs.verify |= replacement;
            }
            if expires {
                if mounted {
                    held.push(name.clone());
                }
                if let Some(until) = rollup_until {
                    rollup_held.insert(name.clone(), until);
                }
                if uncopied {
                    copy_held.push(name.clone());
                }
            }
            survivors.push(name);
        }

        live.retain(|_, refs| refs.live);
        let rollup = Rollup {
            obsolete_points: obsolete.len(),
            shared_chunks_kept: live.values().filter(|refs| refs.expiring).count(),
            authenticated_pack_indexes: verified_packs.len(),
        };
        Ok(Self {
            obsolete,
            held,
            rollup_held,
            copy_held,
            survivors,
            live,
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

    fn verify_payloads(&self, repo: &Repo, packs: &GcPacks) -> Result<usize, Pause> {
        if self.obsolete.is_empty() && packs.rewrite.is_empty() {
            return Ok(0);
        }
        let rewriting: HashSet<_> = packs.rewrite.iter().map(|(i, _)| *i).collect();
        let mut sealed = Vec::new();
        let mut checked = 0;
        // Pack indexes are already in write order. Read the selected payloads
        // in that order without sorting a second copy of every live chunk ID.
        for (i, pack) in repo.packs.iter().enumerate() {
            let rewrite = rewriting.contains(&i);
            let mut file = None;
            for entry in &pack.entries {
                let id = &entry.id;
                let Some(refs) = self.live.get(id) else {
                    continue;
                };
                // Duplicate settlement already authenticated one usable copy.
                if !(rewrite || refs.expiring || refs.verify && !self.obsolete.is_empty())
                    || repo.copies.contains_key(id)
                {
                    continue;
                }
                let reader = match &file {
                    Some(f) => f,
                    None => file.insert(
                        repo.open_pack(&pack.path)
                            .map_err(|e| self.unreadable_chunk(repo, id, &e))?,
                    ),
                };
                let len = entry.sealed_len as usize;
                if len > sealed.len() {
                    sealed.try_reserve(len - sealed.len()).map_err(|e| {
                        Pause::Deferred(format!("reserve verification buffer: {e}"))
                    })?;
                    sealed.resize(len, 0);
                }
                let bytes = &mut sealed[..len];
                reader
                    .read_exact_at(bytes, entry.offset)
                    .map_err(|e| e.to_string())
                    .and_then(|()| authenticate_chunk(&repo.keys, id, entry.plain_len, bytes))
                    .map_err(|e| {
                        self.unreadable_chunk(repo, id, &format!("pack {}: {e}", pack.name))
                    })?;
                checked += 1;
            }
        }
        Ok(checked)
    }
}

pub(crate) fn obsolete_points(names: &[String], policy: retention::Policy) -> HashSet<String> {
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
        let pins = Pins {
            mounted,
            pending,
            uncopied: &[],
        };
        self.collect_after(pins, policy, |_| Ok(()))
    }

    pub(crate) fn collect_after<'a>(
        &mut self,
        pins: Pins<'_>,
        points: impl Into<Points<'a>>,
        confirm: impl FnOnce(&Repo) -> Res<()>,
    ) -> Res<RetentionReport> {
        let plan = match Plan::build(self, pins, points, unix_now()) {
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
        let packs = match self.plan_gc(&plan.live, &mut gc) {
            Ok(packs) => packs,
            Err((id, error)) => return Ok(plan.unreadable_chunk(self, &id, &error).report()),
        };
        if let Err(pause) = plan.verify_payloads(self, &packs) {
            return Ok(pause.report());
        }

        self.start_gc(pins.mounted, &mut gc)?;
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
        for name in &plan.copy_held {
            log(&format!(
                "retention: {name} is due for deletion; held until its copy is made"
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
            copy_held: plan.copy_held,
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
        repo.replace_fixture_snapshot(&old).unwrap();
        let _newer = backup(&mut repo, "vm", &stamp(first + 86_400), &files);
        repo.promote_rollup(&old.name(), 30, first + 600).unwrap();
        let plan = |at| {
            Plan::build(&repo, Pins::default(), daily(), at)
                .ok()
                .unwrap()
        };
        assert_eq!(plan(until - 1).rollup_held[&old.name()], until);
        assert_eq!(plan(until).obsolete, [old.name()]);
        assert_eq!(plan(until + 1).obsolete, [old.name()]);
    }

    #[test]
    fn a_point_waiting_for_its_copy_outlives_its_schedule() {
        let t = TempDir::new("uncopied-point");
        let mut repo = small_repo(&t);
        let old = backup(&mut repo, "vm", "20261201-100000", &[("d", b"first")]);
        let other = backup(&mut repo, "vm", "20261201-110000", &[("d", b"second")]);
        let newest = backup(&mut repo, "vm", "20261201-120000", &[("d", b"third")]);
        // A point the record names but the store has lost must not stop the cleanup.
        let waiting = [old.name(), "20261130-100000_vm".to_string()];
        let pins = Pins {
            uncopied: &waiting,
            ..Pins::default()
        };
        // Nor does choosing it by hand delete it.
        let chosen = [old.name()];
        let report = repo
            .collect_after(pins, Points::Named(&chosen), |_| Ok(()))
            .unwrap();
        assert_eq!(report.copy_held, [old.name()]);
        assert!(report.deleted.is_empty());
        let report = repo.collect_after(pins, daily(), |_| Ok(())).unwrap();
        assert_eq!(report.copy_held, [old.name()]);
        assert_eq!(report.deleted, [other.name()]);
        let mut bytes = Vec::new();
        repo.restore_file(&old.files[0], &mut bytes).unwrap();
        assert_eq!(bytes, b"first");

        let report = repo
            .collect_after(Pins::default(), daily(), |_| Ok(()))
            .unwrap();
        assert_eq!(report.deleted, [old.name()]);
        assert_eq!(repo.list_snapshots().unwrap(), [newest.name()]);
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
    fn retention_checks_blocks_inherited_only_by_a_different_vm() {
        let t = TempDir::new("expiry-cross-vm");
        let mut repo = small_repo(&t);
        let files = [("disk", b"shared with the old point".as_slice())];
        let other = backup(&mut repo, "peer", "20261201-100000", &files);
        let old = backup(&mut repo, "vm", "20261201-110000", &files);
        backup(
            &mut repo,
            "vm",
            "20261201-120000",
            &[("disk", b"replacement")],
        );
        let pos = repo.index[&other.files[0].chunks[0].0];
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .open(&repo.packs[pos.pack].path)
            .unwrap();
        let mut byte = [0];
        file.read_exact_at(&mut byte, pos.offset).unwrap();
        file.write_all_at(&[byte[0] ^ 1], pos.offset).unwrap();
        let report = repo.retain_and_collect(&[], &[]).unwrap();
        assert_eq!(report.gc.blocked.unwrap().snapshot, other.name());
        assert!(report.deleted.is_empty());
        assert!(repo.load_snapshot(&old.name()).is_ok());
        file.write_all_at(&byte, pos.offset).unwrap();
        let retry = repo.retain_and_collect(&[], &[]).unwrap();
        assert_eq!(retry.deleted, [old.name()]);
        assert!(repo.verify().errors.is_empty());
    }

    #[test]
    fn retention_authenticates_multiple_packs_once_per_shared_chunk() {
        let t = TempDir::new("shared-rewrite");
        let mut repo = small_repo(&t);
        let data = pseudo_random(343, 700 * 1024);
        let files = [("a", data.as_slice())];
        backup(&mut repo, "vm", "20261201-120000", &files);
        let latest = backup(&mut repo, "vm", "20261202-120000", &files);
        let plan = Plan::build(&repo, Pins::default(), daily(), unix_now())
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
        let total = plan.rollup.shared_chunks_kept;
        assert_eq!(plan.verify_payloads(&repo, &packs).ok(), Some(total));
    }
}
