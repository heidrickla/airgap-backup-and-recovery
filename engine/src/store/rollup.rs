//! Extend the retention of an existing VMware recovery point in the local store.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::snapshot::{Snapshot, split_name};
use super::{Repo, crypto, pool, retention_guard::check_extent};
use crate::util::{Res, stamp};

const DAY: u64 = 86_400;
const ALLOWED_DAYS: [u64; 3] = [30, 90, 365];
const VERIFY_SCOPE: &str = "manifest and pack indexes";
pub(crate) const MAX_RECORD: u64 = 4096;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Hold {
    schema: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    captured_at: Option<u64>,
    manifest_digest: String,
    pub(super) until: u64,
    days: u64,
    verified_at: u64,
    authenticated_pack_indexes: usize,
    logical_bytes_shared_with_older_vm_points: Option<u64>,
    original_cbt_reused_bytes: Option<u64>,
}

pub(crate) fn request(name: &str, days: &str) -> Res<u64> {
    capture_time(name)?;
    match days {
        "30" => Ok(30),
        "90" => Ok(90),
        "365" => Ok(365),
        _ => Err("rollup days must be 30, 90, or 365".into()),
    }
}

fn capture_time(name: &str) -> Res<u64> {
    let (run, _) = split_name(name).ok_or("rollup needs a snapshot named <run>_<vm>")?;
    let time = format!(
        "{}-{}-{}T{}:{}:{}Z",
        &run[..4],
        &run[4..6],
        &run[6..8],
        &run[9..11],
        &run[11..13],
        &run[13..15]
    );
    crate::health::parse_rfc3339(&time)
        .filter(|time| stamp(*time) == run)
        .ok_or_else(|| "rollup needs a valid UTC capture stamp".into())
}

fn sidecar(name: &str) -> String {
    format!("{name}.rollup")
}

fn is_vmware(snapshot: &Snapshot) -> bool {
    snapshot.meta["source_kind"].is_null()
        && snapshot.meta["source_host"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
        && snapshot.meta["source_datastore"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
        && snapshot.meta["hardware"]["disks"]
            .as_array()
            .is_some_and(|disks| !disks.is_empty())
}

// A "*" base describes a sparse initial read. Unallocated zero blocks
// omitted from that transfer do not count as inherited storage.
fn inherited_bytes(meta: &Value) -> Option<u64> {
    let disks = meta["hardware"]["disks"].as_array()?;
    let changes = meta["vadp"]["disks"].as_object()?;
    if disks.is_empty() || disks.len() != changes.len() {
        return None;
    }
    disks.iter().try_fold(0u64, |total, disk| {
        let read = changes.get(disk["part"].as_str()?)?;
        let skipped = disk["capacity"]
            .as_u64()?
            .checked_sub(read["read_bytes"].as_u64()?)?;
        match read["base_change_id"].as_str()? {
            "" => None,
            "*" => Some(total),
            _ => total.checked_add(skipped),
        }
    })
}

pub(crate) fn status(point: &Snapshot, hold: Res<Option<Hold>>, now: u64) -> Value {
    match hold {
        Ok(Some(hold)) => {
            let active = hold.until > now;
            json!({
                "status": if active { "active" } else { "expired" },
                "until": active.then_some(hold.until),
                "requested_until": hold.until,
                "days": hold.days,
                "verified_at": hold.verified_at,
                "verification_scope": VERIFY_SCOPE,
                "authenticated_pack_indexes": hold.authenticated_pack_indexes,
                "logical_bytes_shared_with_older_vm_points": hold.logical_bytes_shared_with_older_vm_points,
                "original_cbt_reused_bytes": hold.original_cbt_reused_bytes,
                "inherited_bytes": inherited_bytes(&point.meta),
            })
        }
        Ok(None) if is_vmware(point) => json!({"status":"eligible", "until":null,
            "inherited_bytes":inherited_bytes(&point.meta)}),
        Ok(None) => Value::Null,
        Err(reason) => json!({"status":"unknown", "until":null, "reason":reason}),
    }
}

impl Repo {
    fn rollup_aad(&self, name: &str) -> String {
        format!("airgap-vm-rollup:v1:{}:{name}", self.cfg.repo_id)
    }

    fn read_hold_record(&self, dir: &File, name: &str) -> Res<Option<Hold>> {
        let file = sidecar(name);
        let path = Path::new(&file);
        let result = (|| {
            match fs::symlink_metadata(pool::fd_path(dir).join(path)) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e.to_string()),
            }
            let mut body = Vec::new();
            pool::regular(dir, path)?
                .take(MAX_RECORD + 1)
                .read_to_end(&mut body)
                .map_err(|e| e.to_string())?;
            if body.len() as u64 > MAX_RECORD {
                return Err("hold record is too large".into());
            }
            let body = self.keys.open(&body, self.rollup_aad(name).as_bytes())?;
            let hold: Hold = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
            let start = capture_time(name)?;
            let capture = match (hold.schema, hold.captured_at) {
                (1, None) => start,
                (2, Some(t)) if t >= start && t <= hold.verified_at => t,
                _ => return Err("invalid rollup capture time".into()),
            };
            if !ALLOWED_DAYS.contains(&hold.days)
                || capture.checked_add(hold.days * DAY) != Some(hold.until)
                || hold.verified_at >= hold.until
            {
                return Err("invalid retained deadline or proof".into());
            }
            Ok(Some(hold))
        })();
        result.map_err(|e| format!("rollup hold for {name}: {e}"))
    }

    fn read_hold(&self, dir: &File, name: &str, snapshot: Option<&[u8]>) -> Res<Option<Hold>> {
        let Some(hold) = self.read_hold_record(dir, name)? else {
            return Ok(None);
        };
        let read;
        let snapshot = match snapshot {
            Some(snapshot) => snapshot,
            None => {
                read = Self::read_snapshot(dir, name)?;
                &read
            }
        };
        if hold.manifest_digest != blake3::hash(snapshot).to_hex().as_str() {
            return Err(format!(
                "rollup hold for {name}: held manifest changed after verification"
            ));
        }
        Ok(Some(hold))
    }

    pub(super) fn check_orphan_rollup(&self, name: &str, now: u64) -> Res<()> {
        let hold = self
            .read_hold_record(&self.snapshot_dir()?, name)?
            .ok_or_else(|| format!("rollup hold for {name} disappeared during cleanup"))?;
        if hold.until > now {
            return Err(format!(
                "Rollup protects the recovery point until {}. Its manifest is missing.",
                crate::util::rfc3339(hold.until)
            ));
        }
        Ok(())
    }

    pub(crate) fn map_fingerprint(&self, name: &str) -> Res<String> {
        let sealed = Self::read_snapshot(&self.snapshot_dir()?, name)?;
        Ok(blake3::hash(&sealed).to_hex().to_string())
    }

    /// The authenticated extra retention deadline, including elapsed deadlines.
    pub fn rollup_until(&self, snapshot: &str) -> Res<Option<u64>> {
        split_name(snapshot).ok_or("invalid snapshot name for rollup hold")?;
        Ok(self
            .read_hold(&self.snapshot_dir()?, snapshot, None)?
            .map(|h| h.until))
    }

    pub(crate) fn load_snapshot_and_hold(
        &self,
        name: &str,
    ) -> Res<(Snapshot, Res<Option<Hold>>, String)> {
        let dir = self.snapshot_dir()?;
        let sealed = Self::read_snapshot(&dir, name)?;
        let snapshot = self.open_snapshot(name, &sealed)?;
        Ok((
            snapshot,
            self.read_hold(&dir, name, Some(&sealed)),
            blake3::hash(&sealed).to_hex().to_string(),
        ))
    }

    pub(super) fn check_rollup_deletion(&self, dir: &File, name: &str, now: u64) -> Res<()> {
        if let Some(hold) = self
            .read_hold(dir, name, None)?
            .filter(|hold| hold.until > now)
        {
            return Err(format!(
                "snapshot {name} is protected by rollup until {}",
                crate::util::rfc3339(hold.until)
            ));
        }
        Ok(())
    }

    /// Call with the engine and exclusive GC locks held.
    pub(crate) fn promote_rollup(&self, name: &str, days: u64, now: u64) -> Res<Value> {
        let start = capture_time(name)?;
        if !ALLOWED_DAYS.contains(&days) {
            return Err("rollup days must be 30, 90, or 365".into());
        }
        let dir = self.snapshot_dir()?;
        let sealed = Self::read_snapshot(&dir, name)?;
        let point = self.open_snapshot(name, &sealed)?;
        if point.name() != name || !is_vmware(&point) {
            return Err("rollup requires a stored VMware recovery point".into());
        }
        // A later VM can be frozen long after the batch acquired its run ID.
        let captured = match point.meta.get("captured_at") {
            None | Some(Value::Null) => start,
            Some(value) => value
                .as_u64()
                .filter(|&t| t >= start)
                .ok_or("invalid VM capture time")?,
        };
        if captured > now {
            return Err("snapshot capture is in the future".into());
        }
        let until = captured
            .checked_add(days * DAY)
            .ok_or("invalid retained deadline")?;
        let previous = self.read_hold(&dir, name, Some(&sealed))?;
        if until.max(previous.as_ref().map_or(0, |hold| hold.until)) <= now {
            return Err("the requested retention from capture has already elapsed".into());
        }
        self.check_pack_layout()?;
        let mut packs = HashSet::new();
        let mut target = HashMap::<_, u64>::new();
        for (id, len) in point.files.iter().flat_map(|file| &file.chunks) {
            check_extent(self, id, *len, &mut packs)?;
            *target.entry(*id).or_default() += u64::from(*len);
        }
        let hold = match previous {
            Some(hold) if hold.until >= until => hold,
            _ => {
                let hold = Hold {
                    schema: if captured == start { 1 } else { 2 },
                    captured_at: (captured != start).then_some(captured),
                    manifest_digest: blake3::hash(&sealed).to_hex().to_string(),
                    until,
                    days,
                    verified_at: now,
                    authenticated_pack_indexes: packs.len(),
                    logical_bytes_shared_with_older_vm_points: self
                        .shared_with_older(&point, target)
                        .ok(),
                    original_cbt_reused_bytes: inherited_bytes(&point.meta),
                };
                self.publish_hold(&dir, name, &hold)?;
                hold
            }
        };
        // A retry can finish the sync after a rename succeeded but its directory sync failed.
        dir.sync_all()
            .map_err(|e| format!("sync rollup directory: {e}"))?;
        let mut report = status(&point, Ok(Some(hold)), now);
        report["snapshot"] = json!(name);
        Ok(report)
    }

    fn shared_with_older(
        &self,
        point: &Snapshot,
        mut remaining: HashMap<crate::hash::Id, u64>,
    ) -> Res<u64> {
        let mut shared = 0;
        for name in self.list_snapshots()? {
            if remaining.is_empty() {
                break;
            }
            if let Some((run, vm)) = split_name(&name)
                && vm == point.vm
                && run < point.run.as_str()
            {
                let older = self.load_snapshot(&name)?;
                if older.name() != name {
                    return Err(format!("snapshot {name} has a different manifest identity"));
                }
                for (id, _) in older.files.iter().flat_map(|file| &file.chunks) {
                    shared += remaining.remove(id).unwrap_or(0);
                }
            }
        }
        Ok(shared)
    }

    /// Keeps the points here at least as long as `from` keeps the same ones.
    pub(crate) fn take_holds(&self, from: &Repo) -> Res<()> {
        let (here, _) = self.list_snapshot_entries()?;
        let (there, holds) = from.list_snapshot_entries()?;
        let (dir, source) = (self.snapshot_dir()?, from.snapshot_dir()?);
        for name in holds
            .iter()
            .filter(|name| here.contains(name) && there.contains(name))
        {
            let Some(hold) = from.read_hold(&source, name, None)? else {
                continue;
            };
            let known = self.read_hold(&dir, name, None)?;
            if known.is_none_or(|known| known.until < hold.until) {
                self.publish_hold(&dir, name, &hold)?;
            }
        }
        dir.sync_all()
            .map_err(|e| format!("sync rollup directory: {e}"))
    }

    fn publish_hold(&self, dir: &File, name: &str, hold: &Hold) -> Res<()> {
        let plain = serde_json::to_vec(hold).map_err(|e| e.to_string())?;
        let sealed = self.keys.seal(&plain, self.rollup_aad(name).as_bytes());
        let tmp = pool::child_directory(&pool::directory(&self.root)?, Path::new("tmp"))?;
        let stage = pool::fd_path(&tmp).join(format!(
            "rollup.{}",
            crypto::to_hex(&crypto::random::<16>())
        ));
        let path = pool::fd_path(dir).join(sidecar(name));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&stage)
            .map_err(|e| format!("create rollup stage file: {e}"))?;
        let published = file
            .write_all(&sealed)
            .and_then(|_| file.sync_all())
            .and_then(|_| fs::rename(&stage, path));
        if let Err(e) = published {
            let _ = fs::remove_file(stage);
            return Err(format!("publish rollup hold for {name}: {e}"));
        }
        tmp.sync_all()
            .map_err(|e| format!("sync rollup staging directory: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::{backup, pack_of, reopen, small_repo};
    use crate::testdir::TempDir;
    use crate::util::{rfc3339, unix_now};

    fn vm_point(repo: &mut Repo, capture: u64, data: &[u8]) -> Snapshot {
        let mut point = backup(repo, "sample", &stamp(capture), &[("disk0.raw", data)]);
        point.time = rfc3339(capture + 120);
        point.meta = json!({
            "source_host":"sample-host", "source_datastore":"sample-storage",
            "hardware":{"disks":[{"part":"disk0","capacity":data.len()}]}, "logical_bytes":data.len(),
            "vadp":{"disks":{"disk0":{"base_change_id":"prior","read_bytes":0}}}, "read_bytes":0,
        });
        repo.replace_fixture_snapshot(&point).unwrap();
        point
    }

    #[test]
    fn rollup_reports_only_skipped_blocks_with_an_actual_cbt_base() {
        let mut meta = json!({
            "hardware":{"disks":[{"part":"a","capacity":300},{"part":"b","capacity":900}]},
            "vadp":{"disks":{"a":{"base_change_id":"previous","read_bytes":64},
                              "b":{"base_change_id":"*","read_bytes":8}}}
        });
        assert_eq!(inherited_bytes(&meta), Some(236));
        meta["vadp"]["disks"]["b"]["base_change_id"] = json!("prior");
        assert_eq!(inherited_bytes(&meta), Some(1128));
        let mut extra = meta.clone();
        extra["vadp"]["disks"]["other"] = json!({});
        assert_eq!(inherited_bytes(&extra), None);
        assert_eq!(
            inherited_bytes(&json!({
                "hardware":{"disks":[]}, "vadp":{"disks":{}}
            })),
            None
        );
        meta["vadp"]["disks"]["a"]["base_change_id"] = json!("");
        assert_eq!(inherited_bytes(&meta), None);
        meta["vadp"]["disks"]["a"]["base_change_id"] = json!("old");
        meta["vadp"]["disks"]["a"]["read_bytes"] = json!(301);
        assert_eq!(inherited_bytes(&meta), None);
        meta["vadp"]["disks"].as_object_mut().unwrap().remove("a");
        assert_eq!(inherited_bytes(&meta), None);
        assert_eq!(inherited_bytes(&Value::Null), None);
    }

    #[test]
    fn rollup_accepts_only_exact_names_and_durations() {
        for days in [30, 90, 365] {
            assert_eq!(
                request("20240229-235959_Example.VM", &days.to_string()),
                Ok(days)
            );
        }
        for name in [
            "20260229-120000_vm",
            "20261017-240000_vm",
            "20261301-000000_vm",
            "20261200-000000_vm",
            "20261017-120000_../vm",
        ] {
            assert!(request(name, "90").is_err(), "{name}");
        }
        for days in ["+30", "030", "31", "90 ", "0"] {
            assert!(request("20261017-120000_vm", days).is_err(), "{days}");
        }
    }

    #[test]
    fn rollup_keeps_an_obsolete_map_and_reports_exact_earlier_sharing() {
        let temp = TempDir::new("vm-rollup-gfs");
        let mut repo = small_repo(&temp);
        let now = unix_now();
        let capture = now - 500;
        let bytes = b"shared across complete recovery maps";
        let earlier = vm_point(&mut repo, capture - 60, bytes);
        let held = vm_point(&mut repo, capture, bytes);
        let newer = vm_point(&mut repo, capture + 60, b"another map");
        let name = held.name();
        let manifest = temp.join("snapshots").join(format!("{name}.snap"));
        let original = fs::read(&manifest).unwrap();
        assert_eq!(repo.rollup_until(&name).unwrap(), None);
        let promoted = repo.promote_rollup(&name, 90, now).unwrap();
        assert_eq!(promoted["until"], capture + 90 * DAY);
        assert_eq!(promoted["verified_at"], now);
        assert_eq!(
            promoted["logical_bytes_shared_with_older_vm_points"],
            bytes.len()
        );
        assert_eq!(promoted["original_cbt_reused_bytes"], bytes.len());
        assert_eq!(promoted["verification_scope"], VERIFY_SCOPE);
        assert!(promoted["authenticated_pack_indexes"].as_u64().unwrap() > 0);
        assert_eq!(fs::read(&manifest).unwrap(), original);

        let mut repo = reopen(&temp);
        let policy = super::super::retention::Policy {
            daily: 1,
            weekly: 0,
            monthly: 0,
            annual: 0,
        };
        let result = json!(repo.collect_guarded(&[], &[], Some(policy)).unwrap());
        assert_eq!(result["deleted"], json!([earlier.name()]));
        assert_eq!(result["rollup_held"][&name], capture + 90 * DAY);
        assert_eq!(repo.list_snapshots().unwrap(), [name.clone(), newer.name()]);
        assert!(
            repo.delete_snapshot(&name)
                .unwrap_err()
                .contains("protected by rollup")
        );
        let mut restored = Vec::new();
        repo.restore_file(&held.files[0], &mut restored).unwrap();
        assert_eq!(restored, bytes);

        let expired = status(
            &held,
            repo.load_snapshot_and_hold(&name).unwrap().1,
            capture + 90 * DAY,
        );
        assert_eq!(expired["status"], "expired");
        assert!(expired["until"].is_null());
    }

    #[test]
    fn rollup_uses_the_vm_capture_even_when_the_job_started_earlier() {
        let dir = TempDir::new("delayed-vm");
        let mut repo = small_repo(&dir);
        let start = unix_now() - 3600;
        let captured = start + 3000;
        let mut point = vm_point(&mut repo, start, b"second guest");
        point.meta["captured_at"] = json!(captured);
        repo.replace_fixture_snapshot(&point).unwrap();
        let name = point.name();
        assert!(repo.promote_rollup(&name, 30, captured - 1).is_err());
        assert_eq!(
            repo.promote_rollup(&name, 30, captured).unwrap()["until"],
            captured + 30 * DAY
        );
        let reopened = crate::store::tests::reopen(&dir);
        assert_eq!(
            reopened.rollup_until(&name).unwrap(),
            Some(captured + 30 * DAY)
        );
        assert_eq!(reopened.load_snapshot(&name).unwrap(), point);
        assert_eq!(
            reopened.promote_rollup(&name, 90, captured + 1).unwrap()["until"],
            captured + 90 * DAY
        );
    }

    #[test]
    fn rollup_accepts_the_instant_of_capture_but_refuses_the_future() {
        let temp = TempDir::new("vm-rollup-future");
        let mut repo = small_repo(&temp);
        let first = 1_790_000_000;
        let name = vm_point(&mut repo, first, b"single block").name();
        assert!(
            repo.promote_rollup(&name, 30, first - 1)
                .unwrap_err()
                .contains("future")
        );
        assert_eq!(
            repo.promote_rollup(&name, 30, first).unwrap()["until"],
            first + 30 * DAY
        );
        assert!(
            repo.promote_rollup(&name, 30, first + 30 * DAY)
                .unwrap_err()
                .contains("elapsed")
        );
    }

    #[test]
    fn rollup_retries_preserve_the_previous_hold_and_can_extend_it() {
        let temp = TempDir::new("vm-rollup-retry");
        let mut repo = small_repo(&temp);
        let now = unix_now();
        let point = vm_point(&mut repo, now - 60, b"recoverable");
        let snapshot = point.name();
        let until = now - 60 + 90 * DAY;
        let first = repo.promote_rollup(&snapshot, 90, now).unwrap();
        let hold = temp.join("snapshots").join(sidecar(&snapshot));
        let backup_bytes = fs::read(&hold).unwrap();
        fs::write(
            temp.join("tmp").join("rollup.interrupted"),
            b"part of a record",
        )
        .unwrap();
        let retry = repo.promote_rollup(&snapshot, 30, now + 1).unwrap();
        assert_eq!(retry, first);
        assert_eq!(retry["until"], until);
        assert_eq!(fs::read(&hold).unwrap(), backup_bytes);

        fs::rename(temp.join("tmp"), temp.join("saved-tmp")).unwrap();
        std::os::unix::fs::symlink(temp.join("saved-tmp"), temp.join("tmp")).unwrap();
        assert!(repo.promote_rollup(&snapshot, 365, now + 2).is_err());
        assert_eq!(fs::read(&hold).unwrap(), backup_bytes);
        fs::remove_file(temp.join("tmp")).unwrap();
        fs::rename(temp.join("saved-tmp"), temp.join("tmp")).unwrap();
        let extended = repo.promote_rollup(&snapshot, 365, now + 3).unwrap();
        assert_eq!(extended["until"], now - 60 + 365 * DAY);
        assert_eq!(
            reopen(&temp).rollup_until(&snapshot).unwrap(),
            extended["until"].as_u64()
        );
    }

    #[test]
    fn rollup_stops_extending_gfs_once_the_authenticated_deadline_passes() {
        let temp = TempDir::new("vm-rollup-elapsed");
        let mut repo = small_repo(&temp);
        let now = unix_now();
        let captured = now - 31 * DAY;
        let point = vm_point(&mut repo, captured, b"held for one month");
        let newer = vm_point(&mut repo, now - 60, b"ordinary GFS winner");
        let name = point.name();
        assert!(
            repo.promote_rollup(&name, 30, now)
                .unwrap_err()
                .contains("already elapsed")
        );
        repo.promote_rollup(&name, 30, captured + 120).unwrap();
        let policy = super::super::retention::Policy {
            daily: 1,
            weekly: 0,
            monthly: 0,
            annual: 0,
        };
        let report = json!(repo.collect_guarded(&[], &[], Some(policy)).unwrap());
        assert_eq!(report["deleted"], json!([name]));
        assert_eq!(repo.list_snapshots().unwrap(), [newer.name()]);
        assert!(repo.verify().errors.is_empty());
        let report = json!(repo.collect_guarded(&[], &[], Some(policy)).unwrap());
        assert!(report["gc"]["blocked"].is_null());
    }

    #[test]
    fn missing_manifest_with_active_hold_blocks_collection() {
        let temp = TempDir::new("vm-rollup-orphan");
        let mut repo = small_repo(&temp);
        let now = unix_now();
        let point = vm_point(&mut repo, now - 60, b"kept despite a missing manifest");
        let name = point.name();
        let pack = pack_of(&repo, &point);
        repo.promote_rollup(&name, 30, now).unwrap();
        fs::remove_file(temp.join("snapshots").join(format!("{name}.snap"))).unwrap();
        let report = json!(repo.collect_guarded(&[], &[], None).unwrap());
        assert_eq!(report["gc"]["blocked"]["snapshot"], name);
        assert!(
            report["gc"]["blocked"]["error"]
                .as_str()
                .unwrap()
                .contains("manifest is missing")
        );
        assert!(pack.is_file());
        assert!(
            repo.verify()
                .errors
                .iter()
                .any(|e| e.contains("manifest is missing"))
        );
    }

    #[test]
    fn rollup_refuses_corrupt_stale_or_linked_holds_before_expiry() {
        for case in ["changed manifest", "corrupt hold", "symlink"] {
            let temp = TempDir::new("vm-rollup-bad-hold");
            let mut repo = small_repo(&temp);
            let now = unix_now();
            let mut point = vm_point(&mut repo, now - 500, b"held data");
            let policy_winner = vm_point(&mut repo, now - 20, b"other data");
            let name = point.name();
            repo.promote_rollup(&name, 30, now).unwrap();
            let path = temp.join("snapshots").join(sidecar(&name));
            match case {
                "changed manifest" => {
                    point.time = rfc3339(now);
                    repo.replace_fixture_snapshot(&point).unwrap();
                }
                "corrupt hold" => fs::write(path, b"corrupted record").unwrap(),
                _ => {
                    let other = temp.join("outside");
                    fs::rename(&path, &other).unwrap();
                    std::os::unix::fs::symlink(other, path).unwrap();
                }
            }
            assert!(repo.rollup_until(&name).is_err(), "{case}");
            assert!(
                repo.verify()
                    .errors
                    .iter()
                    .any(|e| e.contains("rollup hold")),
                "{case}"
            );
            assert!(repo.promote_rollup(&name, 90, now).is_err(), "{case}");
            assert!(repo.delete_snapshot(&name).is_err(), "{case}");
            let policy = super::super::retention::Policy {
                daily: 1,
                weekly: 0,
                monthly: 0,
                annual: 0,
            };
            let report = json!(repo.collect_guarded(&[], &[], Some(policy)).unwrap());
            assert_eq!(report["gc"]["blocked"]["snapshot"], name, "{case}");
            assert!(
                report["gc"]["blocked"]["error"]
                    .as_str()
                    .unwrap()
                    .contains("rollup hold")
            );
            assert_eq!(repo.list_snapshots().unwrap(), [name, policy_winner.name()]);
        }
    }

    #[test]
    fn rollup_refuses_a_missing_pack_and_an_ineligible_point() {
        let temp = TempDir::new("vm-rollup-missing-pack");
        let mut repo = small_repo(&temp);
        let now = unix_now();
        let other = backup(
            &mut repo,
            "native",
            &stamp(now - 1_000),
            &[("data", b"other")],
        );
        assert!(
            repo.promote_rollup(&other.name(), 30, now)
                .unwrap_err()
                .contains("stored VMware")
        );
        let point = vm_point(&mut repo, now - 60, b"one disk pack");
        let name = point.name();
        fs::remove_file(pack_of(&repo, &point)).unwrap();
        assert!(repo.promote_rollup(&name, 30, now).is_err());
        assert_eq!(repo.rollup_until(&name).unwrap(), None);
        assert!(
            reopen(&temp)
                .promote_rollup(&name, 30, now)
                .unwrap_err()
                .contains("missing from authenticated pack indexes")
        );
    }
}
