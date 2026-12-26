//! A bounded, read-only archive view of current objects in a complete B2 version listing.

mod scratch;

use crate::timefmt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

const MAX_GROUPS: usize = 512;
const MAX_POINTS: usize = 4096;
/// A group whose locks end on more days than this is told by its first and last day only.
const MAX_UNLOCK_DAYS: usize = 31;
const LAST_SECOND: i64 = 253_402_300_799; // 9999-12-31T23:59:59Z

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Archive {
    pub groups: Vec<Group>,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) scratch: Option<scratch::Scratch>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Group {
    pub kind: String,
    pub name: String,
    pub prefix: String,
    pub files: u64,
    pub bytes: u64,
    pub oldest: Option<i64>,
    pub newest: Option<i64>,
    #[serde(default)]
    pub unlocks: Unlocks,
    pub points: Vec<Point>,
}

/// When locked bytes come free. Every object counts on its own date, so a group whose locks
/// differ is never described by the earliest one.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Unlocks {
    pub first: Option<i64>,
    pub last: Option<i64>,
    pub bytes: u64,
    /// The end of a UTC day and the bytes whose locks end during it. Empty past the limit.
    pub days: BTreeMap<i64, u64>,
    #[serde(skip)]
    crowded: bool,
}

impl Unlocks {
    fn record(&mut self, lock: &LockEvidence, bytes: u64, at: i64) {
        let Some(until) = lock.retain_until.filter(|until| *until > at) else {
            return;
        };
        self.first = Some(self.first.map_or(until, |first| first.min(until)));
        self.last = self.last.max(Some(until));
        self.bytes += bytes;
        if self.crowded {
            return;
        }
        *self.days.entry((until / 86_400 + 1) * 86_400).or_default() += bytes;
        if self.days.len() > MAX_UNLOCK_DAYS {
            self.days.clear();
            self.crowded = true;
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Point {
    pub id: String,
    pub time: Option<i64>,
    pub bytes: u64,
    /// Only explicit, readable object-level evidence. The bucket default cannot fill this in.
    #[serde(default)]
    pub retention_mode: Option<String>,
    pub retain_until: Option<i64>,
    pub legal_hold: Option<bool>,
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct GroupKey {
    kind: &'static str,
    name: String,
    prefix: String,
}

impl GroupKey {
    fn new(kind: &'static str, name: &str, prefix: String) -> Self {
        Self {
            kind,
            name: name.into(),
            prefix,
        }
    }

    fn other(name: &str) -> Self {
        Self::new("other", name, String::new())
    }
}

#[derive(Default)]
pub(super) struct Rollup {
    indexes: BTreeMap<GroupKey, usize>,
    groups: Vec<Group>,
    named_groups: usize,
    // The oldest point is cheapest to discard. The sequence breaks same-time ties.
    points: BTreeMap<(i64, u64), (usize, Point)>,
    seen_points: u64,
    truncated: bool,
    at: i64,
    scratch: scratch::Rollup,
}

impl Rollup {
    pub(super) fn new(at: i64) -> Self {
        Self {
            at,
            scratch: scratch::Rollup::new(at),
            ..Self::default()
        }
    }

    pub(super) fn record(&mut self, name: &str, bytes: u64, row: &Value) {
        if self.scratch.record(name, bytes, row) {
            return;
        }
        let (key, point) =
            classify(name).unwrap_or_else(|| (GroupKey::other("Other objects"), None));
        let when = millis(&row["uploadTimestamp"]).or(point.map(|(_, time)| time));
        let index = if let Some(&index) = self.indexes.get(&key) {
            index
        } else {
            // Leave room for unclassified objects and the overflow summary.
            let key = if key.kind != "other" && self.named_groups == MAX_GROUPS - 2 {
                self.truncated = true;
                GroupKey::other("Additional archive groups")
            } else {
                key
            };
            *self.indexes.entry(key).or_insert_with_key(|key| {
                let index = self.groups.len();
                self.named_groups += usize::from(key.kind != "other");
                self.groups.push(Group {
                    kind: key.kind.into(),
                    name: key.name.clone(),
                    prefix: key.prefix.clone(),
                    files: 0,
                    bytes: 0,
                    oldest: None,
                    newest: None,
                    unlocks: Unlocks::default(),
                    points: Vec::new(),
                });
                index
            })
        };
        let group = &mut self.groups[index];
        // The listing has already checked the bucket-wide file and byte totals.
        group.files += 1;
        group.bytes += bytes;
        group.unlocks.record(&lock_evidence(row), bytes, self.at);
        if let Some(when) = when {
            group.oldest = Some(group.oldest.map_or(when, |oldest| oldest.min(when)));
            group.newest = Some(group.newest.map_or(when, |newest| newest.max(when)));
        }
        if let Some((id, time)) = point.filter(|_| group.kind != "other") {
            self.seen_points += 1;
            self.points.insert(
                (time, self.seen_points),
                (index, point_from_row(id, time, bytes, row)),
            );
            if self.points.len() > MAX_POINTS {
                self.points.pop_first();
                self.truncated = true;
            }
        }
    }

    pub(super) fn finish(mut self) -> Archive {
        for (_, (index, point)) in self.points.into_iter().rev() {
            self.groups[index].points.push(point);
        }
        self.groups
            .sort_by(|a, b| (&a.kind, &a.name, &a.prefix).cmp(&(&b.kind, &b.name, &b.prefix)));
        Archive {
            groups: self.groups,
            truncated: self.truncated,
            scratch: Some(self.scratch.finish()),
        }
    }
}

type Classified<'a> = (GroupKey, Option<(&'a str, i64)>);

fn classify(key: &str) -> Option<Classified<'_>> {
    if key.len() > 1024 {
        return None;
    }
    let parts: Vec<_> = key.split('/').collect();
    match parts.as_slice() {
        ["hosts", host, "runs", run, leaf] if label(host, 63) => {
            let (stamp, suffix) = run.rsplit_once('-')?;
            let time = stamp_time(stamp)?;
            if !hex(suffix, 8) || !matches!(*leaf, "start.json" | "tree.manifest" | "success.json")
            {
                return None;
            }
            Some((
                GroupKey::new("workstation", host, "Workstation".into()),
                (*leaf == "success.json").then_some((*run, time)),
            ))
        }
        ["hosts", host, "packs", leaf]
            if label(host, 63) && hex(leaf.strip_suffix(".pack")?, 32) =>
        {
            Some((GroupKey::new("packs", host, "Workstation".into()), None))
        }
        [root @ .., "runs", run, leaf] => {
            let (stamp, suffix) = run.rsplit_once('-')?;
            let time = stamp_time(stamp)?;
            if !hex(suffix, 8) || !matches!(*leaf, "start.json" | "tree.manifest" | "success.json")
            {
                return None;
            }
            Some((
                GroupKey::new("workstation", "Workstation backup", repository_label(root)?),
                (*leaf == "success.json").then_some((*run, time)),
            ))
        }
        [root @ .., "packs", leaf] if hex(leaf.strip_suffix(".pack")?, 32) => Some((
            GroupKey::new("packs", "Workstation packs", repository_label(root)?),
            None,
        )),
        [root @ .., "archive-v1", "commits", set, leaf] if label(set, 96) => {
            let (created, hash) = leaf.strip_suffix(".commit")?.split_once('-')?;
            if created.len() != 20 || !created.bytes().all(|b| b.is_ascii_digit()) || !hex(hash, 64)
            {
                return None;
            }
            let time = created
                .parse()
                .ok()
                .filter(|t| (0..=LAST_SECOND).contains(t))?;
            Some((
                GroupKey::new("archive", "Archive sets", repository_label(root)?),
                Some((set, time)),
            ))
        }
        [root @ .., "archive-v1", "objects", hash] if hex(hash, 64) => Some((
            GroupKey::new("packs", "Shared archive objects", repository_label(root)?),
            None,
        )),
        [root @ .., "snapshots", leaf] => {
            let (stamp, vm) = leaf.strip_suffix(".snap")?.split_once('_')?;
            let time = stamp_time(stamp)?;
            crate::validate::snapshot_slot_ok(vm).then_some(())?;
            Some((
                GroupKey::new(
                    if crate::engine::native::is_slot(vm) {
                        "system"
                    } else if crate::media::non_vm_snapshot(leaf.strip_suffix(".snap")?) {
                        "media"
                    } else {
                        "engine"
                    },
                    vm,
                    repository_label(root)?,
                ),
                Some((stamp, time)),
            ))
        }
        [root @ .., "packs", shard, leaf] => {
            let pack = leaf.strip_suffix(".pack")?;
            if !hex(shard, 2) || !hex(pack, 32) || !pack.starts_with(shard) {
                return None;
            }
            Some((
                GroupKey::new("packs", "Shared packs", repository_label(root)?),
                None,
            ))
        }
        _ => None,
    }
}

fn label(s: &str, max: usize) -> bool {
    s.len() <= max
        && s.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub(crate) fn repository_name(prefix: &str) -> Option<String> {
    match prefix.trim_end_matches('/') {
        "" if prefix.is_empty() => repository_label(&[]),
        root => repository_label(&root.split('/').collect::<Vec<_>>()),
    }
}

fn repository_label(parts: &[&str]) -> Option<String> {
    match parts {
        [] => Some("Bucket root".into()),
        ["airgap-store"] => Some("Airgap store".into()),
        _ => {
            let root = parts.join("/");
            if root.len() > 240
                || !parts.iter().all(|p| {
                    !matches!(*p, "" | "." | "..")
                        && p.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                })
            {
                return None;
            }
            Some(private_repository_name(&root))
        }
    }
}

fn private_repository_name(root: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, root.as_bytes());
    let fingerprint: String = digest.as_ref()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("Repository {fingerprint}")
}

fn hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn stamp_time(stamp: &str) -> Option<i64> {
    if !stamp.is_ascii() || stamp.starts_with("0000") {
        return None;
    }
    let time = timefmt::parse_stamp(stamp)?;
    (timefmt::stamp(time) == stamp).then_some(time)
}

fn millis(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .filter(|n| (0..=LAST_SECOND * 1000 + 999).contains(n))
        .map(|n| n / 1000)
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct LockEvidence {
    retention_mode: Option<String>,
    retain_until: Option<i64>,
    legal_hold: Option<bool>,
}

fn lock_evidence(row: &Value) -> LockEvidence {
    let retention = &row["fileRetention"];
    let retention_value = &retention["value"];
    let (retention_mode, retain_until) = match (
        retention["isClientAuthorizedToRead"].as_bool(),
        retention_value.get("mode"),
        retention_value.get("retainUntilTimestamp"),
    ) {
        (Some(true), Some(Value::String(mode)), Some(until))
            if matches!(mode.as_str(), "compliance" | "governance") && millis(until).is_some() =>
        {
            (Some(mode.clone()), millis(until))
        }
        (Some(true), Some(Value::Null), Some(Value::Null)) => (Some("none".into()), None),
        _ => (None, None),
    };
    let hold = &row["legalHold"];
    // B2 answers null for a file that never had a hold. Only a key without readFileLegalHolds
    // leaves it unknown.
    let legal_hold = match (
        hold["isClientAuthorizedToRead"].as_bool(),
        hold.get("value"),
    ) {
        (Some(true), Some(Value::String(value))) if value == "on" => Some(true),
        (Some(true), Some(Value::String(value))) if value == "off" => Some(false),
        (Some(true), Some(Value::Null)) => Some(false),
        _ => None,
    };
    LockEvidence {
        retention_mode,
        retain_until,
        legal_hold,
    }
}

fn point_from_row(id: &str, time: i64, bytes: u64, row: &Value) -> Point {
    let LockEvidence {
        retention_mode,
        retain_until,
        legal_hold,
    } = lock_evidence(row);
    Point {
        id: id.into(),
        time: Some(time),
        bytes,
        retention_mode,
        retain_until,
        legal_hold,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn distinguishes_readable_retention_from_missing_or_unreadable_fields() {
        let key = "airgap-store/snapshots/20261212-050000__vm.snap";
        let metadata = |authorized, value: Value| {
            let mut r = Rollup::default();
            r.record(
                key,
                1,
                &json!({"fileRetention":{
                    "isClientAuthorizedToRead":authorized,"value":value
                }}),
            );
            let p = r.finish().groups.remove(0).points.remove(0);
            (p.retention_mode, p.retain_until)
        };
        let clear = json!({"mode":null,"retainUntilTimestamp":null});
        assert_eq!(metadata(true, clear.clone()), (Some("none".into()), None));
        assert_eq!(metadata(false, clear), (None, None));
        assert_eq!(metadata(true, json!({})), (None, None));
        let policy = json!({"mode":"governance","retainUntilTimestamp":1900000000000_i64});
        assert_eq!(
            metadata(true, policy),
            (Some("governance".into()), Some(1900000000))
        );
        assert_eq!(
            metadata(true, json!({"mode":"governance","retainUntilTimestamp":-4})),
            (None, None)
        );
    }

    #[test]
    fn a_hold_is_unknown_only_when_the_key_may_not_read_it() {
        let hold = |hold: Value| lock_evidence(&json!({"legalHold": hold})).legal_hold;
        let seen = |value: Value| hold(json!({"isClientAuthorizedToRead": true, "value": value}));
        assert_eq!(seen(json!("on")), Some(true));
        assert_eq!(seen(json!("off")), Some(false));
        assert_eq!(seen(Value::Null), Some(false));
        assert_eq!(seen(json!("new state")), None);
        assert_eq!(
            hold(json!({"isClientAuthorizedToRead": false, "value": null})),
            None
        );
        assert_eq!(hold(json!({"isClientAuthorizedToRead": true})), None);
        assert_eq!(hold(Value::Null), None);
    }

    #[test]
    fn mixed_locks_keep_every_date_and_its_bytes() {
        let day = 86_400;
        let mut r = Rollup::new(100 * day);
        let pack = |n: usize| format!("airgap-store/packs/aa/aa{n:030x}.pack");
        let locked = |until: i64| {
            json!({"fileRetention": {"isClientAuthorizedToRead": true,
                "value": {"mode": "compliance", "retainUntilTimestamp": until * 1000}}})
        };
        for (n, bytes, until) in [
            (1, 10, 104 * day + 5),
            (2, 5, 109 * day),
            (3, 7, 104 * day + 90),
            (4, 90, 99 * day),
        ] {
            r.record(&pack(n), bytes, &locked(until));
        }
        let u = r.finish().groups.remove(0).unlocks;
        assert_eq!(
            (u.first, u.last, u.bytes),
            (Some(104 * day + 5), Some(109 * day), 22)
        );
        assert_eq!(u.days, BTreeMap::from([(105 * day, 17), (110 * day, 5)]));

        let mut r = Rollup::new(0);
        for n in 1..=40 {
            r.record(&pack(n), 1, &locked(n as i64 * day));
        }
        let u = r.finish().groups.remove(0).unlocks;
        assert_eq!(
            (u.first, u.last, u.bytes, u.days.len()),
            (Some(day), Some(40 * day), 40, 0)
        );
    }

    #[test]
    fn custom_repositories_remain_distinct_without_exposing_paths() {
        let mut r = Rollup::default();
        for root in ["site/first", "site/second"] {
            r.record(
                &format!("{root}/runs/20261211-000003-123456ab/success.json"),
                3,
                &Value::Null,
            );
            r.record(
                &format!("{root}/packs/{}.pack", "f".repeat(32)),
                5,
                &Value::Null,
            );
        }
        let a = r.finish();
        assert_eq!(a.groups.len(), 4);
        assert_eq!(a.groups.iter().flat_map(|g| &g.points).count(), 2);
        assert!(!serde_json::to_string(&a).unwrap().contains("site/"));
        assert_eq!(
            a.groups
                .iter()
                .filter(|g| Some(&g.prefix) == repository_name("site/first/").as_ref())
                .count(),
            2
        );
        assert_ne!(
            repository_name("site/first/"),
            repository_name("site/second/")
        );
    }

    #[test]
    fn mixed_layouts_expose_only_labels_and_point_evidence() {
        let mut rollup = Rollup::default();
        let known = json!({
            "uploadTimestamp": 1_800_000_000_555_i64,
            "fileId": "private-version-id",
            "fileRetention": {
                "isClientAuthorizedToRead": true,
                "value": {"mode": "compliance", "retainUntilTimestamp": 1_900_000_000_999_i64}
            },
            "legalHold": {"isClientAuthorizedToRead": true, "value": "off"}
        });
        let unreadable = json!({
            "fileRetention": {
                "isClientAuthorizedToRead": false,
                "value": {"mode": "compliance", "retainUntilTimestamp": 1_999_999_999_999_i64}
            },
            "legalHold": {"isClientAuthorizedToRead": false, "value": "on"}
        });
        let objects = [
            (
                "airgap-store/snapshots/20261212-050000_Old-VM.snap".into(),
                3,
                &known,
            ),
            (
                "airgap-store/packs/ab/abcdefabcdefabcdefabcdefabcdefab.pack".into(),
                30,
                &known,
            ),
            (
                "hosts/workstation/runs/20261213-002714-54ed2ce3/success.json".into(),
                4,
                &unreadable,
            ),
            (
                "hosts/workstation/runs/20261213-002714-54ed2ce3/tree.manifest".into(),
                8,
                &known,
            ),
            (
                "hosts/workstation/runs/20261213-012714-54ed2ce3/start.json".into(),
                2,
                &known,
            ),
            (
                "hosts/workstation/packs/abcdefabcdefabcdefabcdefabcdefab.pack".into(),
                40,
                &known,
            ),
            (
                format!(
                    "opaque/archive-v1/commits/set-a/00000000001790000000-{}.commit",
                    "f".repeat(64)
                ),
                5,
                &known,
            ),
            (
                format!("opaque/archive-v1/objects/{}", "d".repeat(64)),
                20,
                &known,
            ),
            ("opaque/encrypted-ovf-object.gpg".into(), 11, &known),
        ];
        let system = format!("native-{}", "a1".repeat(20));
        let (kind, _) = classify(&format!(
            "airgap-store/snapshots/20261212-050000_{system}.snap"
        ))
        .unwrap();
        assert_eq!((kind.kind, kind.name.as_str()), ("system", system.as_str()));
        for (name, bytes, row) in &objects {
            rollup.record(name, *bytes, row);
        }
        let archive = rollup.finish();
        assert!(!archive.truncated);
        assert_eq!(archive.groups.iter().map(|g| g.bytes).sum::<u64>(), 123);
        assert_eq!(
            archive.groups.iter().map(|g| g.files).sum::<u64>(),
            objects.len() as u64
        );
        let find = |kind, name| {
            archive
                .groups
                .iter()
                .find(|g| g.kind == kind && g.name == name)
                .unwrap()
        };

        let engine = find("engine", "Old-VM");
        assert_eq!(
            (&*engine.prefix, engine.bytes, engine.oldest, engine.newest),
            ("Airgap store", 3, Some(1_800_000_000), Some(1_800_000_000))
        );
        assert_eq!(
            engine.points,
            [Point {
                id: "20261212-050000".into(),
                time: stamp_time("20261212-050000"),
                bytes: 3,
                retention_mode: Some("compliance".into()),
                retain_until: Some(1_900_000_000),
                legal_hold: Some(false),
            }]
        );
        assert_eq!(find("packs", "Shared packs").bytes, 30);
        assert_eq!(find("packs", "workstation").bytes, 40);
        let workstation = find("workstation", "workstation");
        assert_eq!(
            (
                workstation.files,
                workstation.bytes,
                workstation.points.len()
            ),
            (3, 14, 1)
        );
        assert_eq!(
            workstation.points,
            [Point {
                id: "20261213-002714-54ed2ce3".into(),
                time: stamp_time("20261213-002714"),
                bytes: 4,
                retention_mode: None,
                retain_until: None,
                legal_hold: None,
            }]
        );
        let sets = find("archive", "Archive sets");
        let shared = find("packs", "Shared archive objects");
        assert_eq!(sets.prefix, shared.prefix);
        assert_eq!(
            (sets.points[0].id.as_str(), sets.points[0].time),
            ("set-a", Some(1_790_000_000))
        );
        assert_eq!(shared.bytes, 20);
        assert!(shared.points.is_empty());
        assert_eq!(find("other", "Other objects").bytes, 11);
        let serialized = serde_json::to_string(&archive).unwrap();
        for forbidden in [
            "opaque",
            "encrypted-ovf-object",
            "private-version-id",
            "abcdefabcdef",
            &"f".repeat(64),
        ] {
            assert!(!serialized.contains(forbidden));
        }
    }

    #[test]
    fn malformed_paths_and_oversized_labels_only_contribute_totals() {
        let mut rollup = Rollup::default();
        let paths = [
            "airgap-store/snapshots/20260230-051200_Impossible.snap".into(),
            "airgap-store/snapshots/20261213-050060_Second.snap".into(),
            "airgap-store/snapshots/2026121é-051200_Utf8.snap".into(),
            "airgap-store/snapshots/20261213-051200_<script>.snap".into(),
            "raw/../snapshots/20261213-051200_Traversal.snap".into(),
            "hosts/private/runs/20261213-012714-badsuffix/success.json".into(),
            "mystery/packs/ab/secret.pack".into(),
            "mystery/archive-v1/commits/set-b/18446744073709551615-ab.commit".into(),
            format!("snapshots/20261213-051200_{}.snap", "a".repeat(65)),
            format!("snapshots/20261213-051200_{}.snap", "b".repeat(1025)),
        ];
        for path in &paths {
            rollup.record(path, 1, &json!({"uploadTimestamp": -1000}));
        }
        let archive = rollup.finish();
        assert!(!archive.truncated);
        let [group] = archive.groups.as_slice() else {
            panic!("expected one aggregate")
        };
        assert_eq!(
            (group.kind.as_str(), group.files, group.bytes),
            ("other", paths.len() as u64, paths.len() as u64)
        );
        assert_eq!(
            (group.oldest, group.newest, group.points.len()),
            (None, None, 0)
        );
    }

    #[test]
    fn capped_groups_and_points_keep_exact_totals_and_the_newest_admitted_points() {
        let mut rollup = Rollup::default();
        let first = stamp_time("20261213-010000").unwrap();
        for i in (0..=MAX_POINTS).rev() {
            let stamp = timefmt::stamp(first + i as i64);
            rollup.record(&format!("snapshots/{stamp}_Many.snap"), 2, &Value::Null);
        }
        for i in 0..MAX_GROUPS {
            rollup.record(
                &format!("snapshots/20261212-010000_VM{i}.snap"),
                3,
                &Value::Null,
            );
        }
        rollup.record("unknown-file", 7, &Value::Null);
        let archive = rollup.finish();
        assert!(archive.truncated);
        assert_eq!(archive.groups.len(), MAX_GROUPS);
        assert_eq!(
            archive.groups.iter().map(|g| g.files).sum::<u64>(),
            (MAX_GROUPS + MAX_POINTS + 2) as u64
        );
        assert_eq!(
            archive.groups.iter().map(|g| g.bytes).sum::<u64>(),
            ((MAX_POINTS + 1) * 2 + MAX_GROUPS * 3 + 7) as u64
        );
        assert_eq!(
            archive.groups.iter().map(|g| g.points.len()).sum::<usize>(),
            MAX_POINTS
        );
        let many = archive.groups.iter().find(|g| g.name == "Many").unwrap();
        assert_eq!(many.oldest, Some(first));
        assert_eq!(many.points.last().and_then(|p| p.time), Some(first + 1));
        assert_eq!(
            many.points.first().and_then(|p| p.time),
            Some(first + MAX_POINTS as i64)
        );
        let overflow = archive
            .groups
            .iter()
            .find(|g| g.name == "Additional archive groups")
            .unwrap();
        assert_eq!(
            (overflow.files, overflow.bytes, overflow.points.len()),
            (3, 9, 0)
        );
    }
}
