//! Frozen disk sources share one store format. A missing delta means full read.
//! An empty, valid delta means no reads. Never confuse these cases.
pub(super) mod cephfs;
pub mod local;
mod lvm;
pub mod native;
pub(crate) mod native_nbd;
mod nbd;
pub(crate) use lvm::online;
mod qemu;
mod rbd;

use crate::{
    hash::Cpu,
    paths::valid_vm_name,
    store::{
        self, IngestStats, Repo,
        crypto::to_hex,
        snapshot::{self, FileEntry, Snapshot},
    },
    util::{self, Res},
    vadp::{BLOCK, block_len},
};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{Seek, SeekFrom},
    os::unix::fs::FileExt,
    path::Path,
};

trait Source {
    fn read(&mut self, offset: u64, bytes: &mut [u8]) -> Res<()>;
    fn finish(self) -> Res<()>;
}
impl Source for qemu::Image {
    fn read(&mut self, offset: u64, bytes: &mut [u8]) -> Res<()> {
        self.read(offset, bytes)
    }
    fn finish(self) -> Res<()> {
        self.finish()
    }
}
struct Device {
    file: File,
    identity: Value,
    inspect: fn(&File) -> Res<Value>,
}
impl Source for Device {
    fn read(&mut self, offset: u64, bytes: &mut [u8]) -> Res<()> {
        self.file
            .read_exact_at(bytes, offset)
            .map_err(|e| format!("read snapshot at {offset}: {e}"))
    }
    fn finish(self) -> Res<()> {
        if (self.inspect)(&self.file)? != self.identity {
            return Err("snapshot changed during backup".into());
        }
        Ok(())
    }
}
fn bitmap(s: &Snapshot) -> Res<String> {
    Ok(format!("airgap-{}", blake3::hash(&s.encode()?).to_hex()))
}
fn prior(repo: &Repo, name: &str, vm: &str, kind: &str) -> Res<Snapshot> {
    if snapshot::split_name(name).map(|(_, v)| v) != Some(vm) {
        return Err("wrong source name".into());
    }
    let s = repo.load_snapshot(name)?;
    if s.name() != name || s.meta["source_kind"] != kind || s.files.len() != 1 {
        return Err("wrong source type".into());
    }
    let f = &s.files[0];
    if f.name != "disk.raw"
        || f.size.div_ceil(BLOCK) != f.chunks.len() as u64
        || f.chunks.iter().enumerate().any(|(i, (id, n))| {
            u64::from(*n) != block_len(i as u64, f.size)
                || repo.index.get(id).is_none_or(|loc| loc.plain_len != *n)
        })
    {
        return Err("base geometry or pack index mismatch".into());
    }
    Ok(s)
}
fn optional<T>(result: Res<T>) -> Option<T> {
    result
        .map_err(|e| eprintln!("Full disk read required: {e}"))
        .ok()
}
pub fn backup(kind: &str, name: &str, path: &Path, previous: Option<&str>) -> Res<()> {
    let vm = format!("{kind}-{name}");
    if !matches!(kind, "qemu" | "lvm" | "rbd") || !valid_vm_name(name) || !valid_vm_name(&vm) {
        return Err("invalid image source or name".into());
    }
    let _engine = util::engine_lock()?;
    backup_locked(kind, name, path, previous, None)
}

fn backup_locked(
    kind: &str,
    name: &str,
    path: &Path,
    previous: Option<&str>,
    expected_lv: Option<&str>,
) -> Res<()> {
    let vm = format!("{kind}-{name}");
    let _gc = util::gc_lock(true)?;
    let mut repo = store::open_default()?;
    let base = previous.and_then(|n| optional(prior(&repo, n, &vm, kind)));
    let mut s = disk_manifest(&repo, vm, kind)?;
    if kind == "qemu" {
        let path = path.canonicalize().map_err(|e| e.to_string())?;
        s.meta["identity"] = json!(path.to_str().ok_or("invalid image path")?);
        let base = base.filter(|b| b.meta["identity"] == s.meta["identity"]);
        let delta = base
            .as_ref()
            .and_then(|b| optional(qemu::Image::open(&path, Some(&bitmap(b).ok()?))));
        let (mut image, base) = match delta {
            Some(img) => (img, base),
            None => (qemu::Image::open(&path, None)?, None),
        };
        let size = image.size;
        let ranges = std::mem::take(&mut image.ranges);
        ingest(&mut repo, s, image, size, base.map(|b| (b, ranges)))
    } else {
        let mut file = File::open(path).map_err(|e| e.to_string())?;
        let inspect = if kind == "rbd" {
            rbd::identity
        } else {
            lvm::identity
        };
        let identity = inspect(&file)?;
        if let Some(expected) = expected_lv {
            if identity["lv"] != expected {
                return Err("unexpected thin snapshot device".into());
            }
            s.meta["consistency"] = json!("crash-consistent");
        }
        let size = file.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
        let delta = base.and_then(|b| {
            let old = &b.meta["identity"];
            let ranges = optional(if kind == "rbd" {
                rbd::delta(&file, old, &identity)
            } else {
                lvm::delta(&file, old, &identity)
            })?;
            Some((b, ranges))
        });
        s.meta["identity"] = identity.clone();
        ingest(
            &mut repo,
            s,
            Device {
                file,
                identity,
                inspect,
            },
            size,
            delta,
        )
    }
}

fn disk_manifest(repo: &Repo, vm: String, kind: &str) -> Res<Snapshot> {
    let occupied = repo.list_snapshots()?;
    for retry in [false, true] {
        if retry {
            // Snapshot names have second precision and the engine lock serializes captures.
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        let now = util::unix_now();
        let s = Snapshot {
            vm: vm.clone(),
            run: util::stamp(now),
            time: util::rfc3339(now),
            meta: json!({"source_kind":kind,"read_via":kind,"transport":kind}),
            files: vec![],
        };
        if !occupied.contains(&s.name()) {
            return Ok(s);
        }
    }
    Err("snapshot already exists".into())
}

/// The provisioner pins a specific device. Never resolve /dev/rbdN a second time.
pub(super) fn backup_native_rbd(name: &str, mut file: File, expected: Value) -> Res<()> {
    let vm = format!("rbd-{name}");
    if !valid_vm_name(name) || !valid_vm_name(&vm) {
        return Err("invalid RBD backup name".into());
    }
    let _engine = util::engine_lock()?;
    let _gc = util::gc_lock(true)?;
    let mut repo = store::open_default()?;
    let mut s = disk_manifest(&repo, vm, "rbd")?;
    if rbd::identity(&file)? != expected {
        return Err("RBD snapshot mapping changed".into());
    }
    let size = file.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
    s.meta["consistency"] = json!("crash-consistent");
    s.meta["identity"] = expected.clone();
    ingest(
        &mut repo,
        s,
        Device {
            file,
            identity: expected,
            inspect: rbd::identity,
        },
        size,
        None,
    )
}

pub(super) fn backup_openstack_rbd(
    source: &crate::openstack_volume::Source,
    registration: &str,
    provider_snapshot: &str,
    expected_size: u64,
    mut file: File,
    expected: Value,
) -> Res<Value> {
    let _engine = util::engine_lock()?;
    let _gc = util::gc_lock(true)?;
    let mut repo = store::open_default()?;
    let mut s = disk_manifest(&repo, source.slot(registration), "openstack-rbd")?;
    let size = file.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
    if rbd::identity(&file)? != expected || size != expected_size {
        return Err("The mapped RBD snapshot differs from Cinder's attested volume.".into());
    }
    s.meta["consistency"] = json!("crash-consistent");
    s.meta["identity"] = expected.clone();
    s.meta["openstack"] = source.lineage(registration);
    s.meta["cinder_snapshot"] = json!(provider_snapshot);
    let delta = openstack_delta(&repo, &s, |prior| {
        rbd::delta_with(&file, prior, &expected, native::rbd_json)
    })?;
    let mut report = ingest_point(
        &mut repo,
        s,
        Device {
            file,
            identity: expected,
            inspect: rbd::identity,
        },
        size,
        delta,
    )?;
    crate::backup::write_state(&repo, None).map_err(|e| {
        format!(
            "Recovery point {} was verified. The Console index update failed: {e}",
            report["snapshot"]
        )
    })?;
    report["cinder_snapshot"] = json!(provider_snapshot);
    Ok(report)
}

type Delta = (Snapshot, Vec<(u64, u64)>);

fn openstack_delta(
    repo: &Repo,
    target: &Snapshot,
    prove_diff: impl FnOnce(&Value) -> Res<Vec<(u64, u64)>>,
) -> Res<Option<Delta>> {
    let mut names = repo.list_snapshots()?;
    names.sort_unstable();
    let prior_point = names.iter().rev().find_map(|name| {
        let (_, slot) = snapshot::split_name(name)?;
        if slot != target.vm {
            return None;
        }
        let point = optional(prior(repo, name, slot, "openstack-rbd"))?;
        (point.meta["openstack"] == target.meta["openstack"]).then_some(point)
    });
    Ok(prior_point.and_then(|point| {
        let ranges = optional(prove_diff(&point.meta["identity"]))?;
        Some((point, ranges))
    }))
}

fn ingest(
    repo: &mut Repo,
    s: Snapshot,
    src: impl Source,
    size: u64,
    delta: Option<Delta>,
) -> Res<()> {
    let report = ingest_point(repo, s, src, size, delta)?;
    println!("{report}");
    Ok(())
}

fn ingest_point(
    repo: &mut Repo,
    mut s: Snapshot,
    mut src: impl Source,
    size: u64,
    delta: Option<Delta>,
) -> Res<Value> {
    let count = size.div_ceil(BLOCK);
    // The sealed manifest decoder has a 1 GiB limit, with 36 bytes per block.
    if size == 0 || count > 28_000_000 {
        return Err("image size outside manifest bounds".into());
    }
    let mut dirty = vec![false; count as usize];
    let (mut disk, mut whole) = match delta {
        Some((mut base, ranges))
            if base.files[0].size == size
                && ranges
                    .iter()
                    .all(|&(o, n)| n > 0 && o < size && n <= size - o) =>
        {
            s.meta["base"] = json!(base.name());
            for (offset, n) in ranges {
                dirty[(offset / BLOCK) as usize..(offset + n).div_ceil(BLOCK) as usize].fill(true);
            }
            (base.files.remove(0), None)
        }
        _ => {
            dirty.fill(true);
            (
                FileEntry {
                    name: "disk.raw".into(),
                    size,
                    chunks: vec![([0; 32], 0); count as usize],
                },
                Some(blake3::Hasher::new()),
            )
        }
    };
    let mut writer = repo.writer();
    let mut stats = IngestStats::default();
    let mut bytes = 0;
    for (group, flags) in dirty.chunks(16).enumerate() {
        let mut blocks = Vec::new();
        let mut positions = Vec::new();
        for (j, read) in flags.iter().enumerate() {
            if !read {
                continue;
            }
            let i = (group * 16 + j) as u64;
            let mut data = vec![0; block_len(i, size) as usize];
            src.read(i * BLOCK, &mut data)?;
            if let Some(hash) = &mut whole {
                hash.update(&data);
            }
            bytes += data.len() as u64;
            positions.push(i as usize);
            blocks.push(data);
        }
        if blocks.is_empty() {
            continue;
        }
        let ids = writer.put_blocks(&blocks, &Cpu, &mut stats)?;
        if ids.len() != positions.len() {
            return Err("short block write".into());
        }
        for ((i, id), data) in positions.into_iter().zip(ids).zip(blocks) {
            disk.chunks[i] = (id, data.len() as u32);
        }
    }
    src.finish()?;
    let has_whole_hash = whole.is_some();
    if let Some(hash) = whole {
        s.meta["blake3"][&disk.name] = json!(to_hex(hash.finalize().as_bytes()));
    }
    s.meta["read_bytes"] = json!(bytes);
    s.meta["reused_bytes"] = json!(size - bytes);
    s.files.push(disk);
    writer.commit_checked(&s, |repo, s| {
        if s.meta["consistency"] != "crash-consistent" {
            return Ok(());
        }
        for file in &s.files {
            let mut sink = std::io::sink();
            let checked = if has_whole_hash {
                crate::backup::restore_checked(repo, s, file, &mut sink).and_then(|proof| {
                    proof
                        .compared
                        .then_some(())
                        .ok_or_else(|| "whole-image comparison was unavailable".into())
                })
            } else {
                repo.restore_file(file, &mut sink).map(|_| ())
            };
            checked.map_err(|e| {
                format!(
                    "Snapshot {} was not published because readback failed: {e}",
                    s.name()
                )
            })?;
        }
        Ok(())
    })?;
    if repo.load_snapshot(&s.name())? != s {
        return Err("manifest readback mismatch".into());
    }
    let mut report = json!({"snapshot":s.name(),"read_bytes":bytes,"reused_bytes":size-bytes});
    if s.meta["source_kind"] == "qemu" {
        report["next_bitmap"] = json!(bitmap(&s)?)
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;

    struct Memory(Vec<u8>, bool);
    impl Source for Memory {
        fn read(&mut self, offset: u64, out: &mut [u8]) -> Res<()> {
            let start = offset as usize;
            out.copy_from_slice(&self.0[start..start + out.len()]);
            Ok(())
        }
        fn finish(self) -> Res<()> {
            if self.1 {
                Ok(())
            } else {
                Err("snapshot replaced".into())
            }
        }
    }
    fn manifest(t: u64) -> Snapshot {
        Snapshot {
            vm: "rbd-test".into(),
            run: util::stamp(t),
            time: util::rfc3339(t),
            meta: json!({"source_kind":"rbd"}),
            files: vec![],
        }
    }
    #[test]
    fn independent_restore_after_discard_and_base_loss() -> Res<()> {
        let t = TempDir::new("changed-image");
        Repo::init(&t.0, &[42; 32], 1 << 20, 8 << 20)?;
        let mut repo = Repo::open(&t.0, &[42; 32])?;
        let size = 2 * BLOCK + 31;
        let mut data = vec![1; size as usize];
        ingest(
            &mut repo,
            manifest(1),
            Memory(data.clone(), true),
            size,
            None,
        )?;
        let first = prior(&repo, &manifest(1).name(), "rbd-test", "rbd")?;
        assert!(prior(&repo, &first.name(), "rbd-other", "rbd").is_err());
        assert!(crate::backup::check_restore(&repo, &first.name())?[0].compared);
        let mut legacy = Snapshot {
            run: util::stamp(0),
            time: util::rfc3339(0),
            ..first.clone()
        };
        legacy.meta.as_object_mut().unwrap().remove("blake3");
        repo.writer().commit(&legacy)?;
        assert!(!crate::backup::check_restore(&repo, &legacy.name())?[0].compared);
        data[BLOCK as usize..].fill(0);
        ingest(
            &mut repo,
            manifest(2),
            Memory(data.clone(), true),
            size,
            Some((legacy.clone(), vec![(BLOCK, BLOCK + 31)])),
        )?;
        repo.delete_snapshot(&first.name())?;
        repo.delete_snapshot(&legacy.name())?;
        let second = prior(&repo, &manifest(2).name(), "rbd-test", "rbd")?;
        assert_eq!(second.meta["reused_bytes"], BLOCK);
        assert!(!crate::backup::check_restore(&repo, &second.name())?[0].compared);
        let mut restored = vec![];
        repo.restore_file(&second.files[0], &mut restored)?;
        assert_eq!(restored, data);
        data[0] = 8;
        ingest(
            &mut repo,
            manifest(3),
            Memory(data.clone(), true),
            size,
            Some((second, vec![(1, u64::MAX)])),
        )?;
        let third = prior(&repo, &manifest(3).name(), "rbd-test", "rbd")?;
        assert_eq!(third.meta["read_bytes"], size);
        assert!(crate::backup::check_restore(&repo, &third.name())?[0].compared);
        assert!(
            ingest(
                &mut repo,
                manifest(4),
                Memory(data, false),
                size,
                Some((third, vec![]))
            )
            .is_err()
        );
        assert!(repo.load_snapshot(&manifest(4).name()).is_err());
        Ok(())
    }

    #[test]
    fn openstack_requires_proven_ceph_baseline_and_retains_complete_recovery_bytes() -> Res<()> {
        let dir = TempDir::new("rhoso-delta");
        Repo::init(&dir.0, &[38; 32], 1 << 20, 8 << 20)?;
        let mut repo = Repo::open(&dir.0, &[38; 32])?;
        let point = |time, volume: &str| Snapshot {
            vm: "openstack-fixture".into(),
            meta: json!({"source_kind":"openstack-rbd","identity":{"snap_id":time},
                "openstack":{"volume":volume},"consistency":"crash-consistent"}),
            ..manifest(time)
        };
        let base = point(1, "a");
        assert!(openstack_delta(&repo, &base, |_| panic!("No backup exists"))?.is_none());
        let size = BLOCK * 2;
        let mut bytes = vec![3; size as usize];
        ingest_point(
            &mut repo,
            base.clone(),
            Memory(bytes.clone(), true),
            size,
            None,
        )?;
        assert!(
            openstack_delta(&repo, &point(2, "b"), |_| panic!(
                "Wrong volume is not a base"
            ))?
            .is_none()
        );

        let next = point(2, "a");
        let delta = openstack_delta(&repo, &next, |id| {
            assert_eq!(id["snap_id"], 1);
            Ok(vec![(BLOCK, BLOCK)])
        })?;
        bytes[BLOCK as usize..].fill(0);
        let receipt = ingest_point(
            &mut repo,
            next.clone(),
            Memory(bytes.clone(), true),
            size,
            delta,
        )?;
        assert_eq!(receipt["read_bytes"], BLOCK);
        assert_eq!(receipt["reused_bytes"], BLOCK);
        repo.delete_snapshot(&base.name())?;
        let saved = repo.load_snapshot(&next.name())?;
        let mut restored = Vec::new();
        repo.restore_file(saved.file("disk.raw").unwrap(), &mut restored)?;
        assert_eq!(restored, bytes);

        let newest = point(3, "a");
        let delta = openstack_delta(&repo, &newest, |_| {
            Err("Ceph no longer has the prior snapshot".into())
        })?;
        assert!(delta.is_none());
        bytes[0] = 17;
        let receipt = ingest_point(&mut repo, newest, Memory(bytes, true), size, delta)?;
        assert_eq!(receipt["read_bytes"], size);
        assert_eq!(receipt["reused_bytes"], 0);
        Ok(())
    }

    #[test]
    fn failed_crash_consistent_delta_is_invisible_and_can_retry_the_same_point() -> Res<()> {
        let dir = TempDir::new("changed-readback");
        Repo::init(&dir.0, &[39; 32], 1 << 20, 8 << 20)?;
        let mut repo = Repo::open(&dir.0, &[39; 32])?;
        let point = |time| Snapshot {
            meta: json!({"source_kind":"rbd","consistency":"crash-consistent"}),
            ..manifest(time)
        };
        let size = 2 * BLOCK;
        let mut bytes = vec![3; size as usize];
        ingest_point(&mut repo, point(1), Memory(bytes.clone(), true), size, None)?;
        let base = repo.load_snapshot(&point(1).name())?;
        let loc = &repo.index[&base.files[0].chunks[0].0];
        let pack = repo.packs[loc.pack].path.clone();
        let original = std::fs::read(&pack).map_err(|e| e.to_string())?;
        let mut damaged = original.clone();
        damaged[loc.offset as usize + 40] ^= 1;
        std::fs::write(&pack, damaged).map_err(|e| e.to_string())?;

        bytes[BLOCK as usize..].fill(0);
        let delta = || Some((base.clone(), vec![(BLOCK, BLOCK)]));
        let next = point(2);
        let e = ingest_point(
            &mut repo,
            next.clone(),
            Memory(bytes.clone(), true),
            size,
            delta(),
        )
        .unwrap_err();
        assert!(e.contains("authentication failed"), "{e}");
        assert!(
            !repo.list_snapshots()?.contains(&next.name()),
            "A damaged point became visible before readback passed"
        );

        std::fs::write(pack, original).map_err(|e| e.to_string())?;
        let receipt = ingest_point(
            &mut repo,
            next.clone(),
            Memory(bytes.clone(), true),
            size,
            delta(),
        )?;
        assert_eq!(receipt["read_bytes"], BLOCK);
        let mut recovered = Vec::new();
        repo.restore_file(&repo.load_snapshot(&next.name())?.files[0], &mut recovered)?;
        assert_eq!(recovered, bytes);
        Ok(())
    }
}
