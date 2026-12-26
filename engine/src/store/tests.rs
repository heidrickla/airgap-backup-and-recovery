//! Format tests: the properties a backup format must hold.

use super::*;
use crate::hash::{Cpu, pseudo_random};

#[test]
fn workstation_codec_reads_a_vm_pack_written_by_the_main_path() {
    let t = TempDir::new("main-pack-codec");
    let mut repo = small_repo(&t);
    let data = pseudo_random(8, 1024 * 1024);
    let snapshot = backup(&mut repo, "vm", "20261116-070000", &[("disk0.raw", &data)]);
    let id = snapshot.files[0].chunks[0].0;
    let loc = repo.index.get(&id).unwrap();
    let p = &repo.packs[loc.pack];
    let mut file = fs::File::open(&p.path).unwrap();
    let (entries, size) =
        pack::read_index_from(&mut file, &p.name, &crypto::Keys::new(&KEY)).unwrap();
    assert_eq!(size, p.bytes);
    assert_eq!(entries, p.entries);
    let sealed = pack::read_at(&p.path, loc.offset, loc.sealed_len as usize).unwrap();
    assert_eq!(
        authenticate_chunk(&crypto::Keys::new(&KEY), &id, loc.plain_len, &sealed).unwrap(),
        repo.read_chunk(&id).unwrap()
    );
    let forged = crypto::Keys::new(&KEY)
        .seal_compressed(b"wrong", &id, ZSTD_LEVEL)
        .unwrap();
    assert!(authenticate_chunk(&crypto::Keys::new(&KEY), &id, 5, &forged).is_err());
}

pub use crate::testdir::TempDir;

pub(crate) const KEY: [u8; 32] = [42; 32];

#[test]
fn pack_writer_stops_at_the_last_readable_index_entry() {
    let t = TempDir::new("bounded-pack-index");
    fs::create_dir(t.join("packs")).unwrap();
    fs::create_dir(t.join("tmp")).unwrap();
    let mut w = pack::PackWriter::create(&t.0, u64::MAX).unwrap();
    let max = ((16 << 20) - 24 - 16) / 48;
    let target = pack::default_pack_target();
    assert_eq!(target, 268_435_456);
    assert_eq!(pack::index_bytes(1), 88);
    assert_eq!(pack::index_bytes(max), 16_777_192);
    assert!(w.full(8));
    assert!(!w.full(9));
    assert!(w.has_room_for(max));
    assert!(!w.has_room_for(max + 1));
    for i in 0..max {
        assert!(!w.full(target));
        let mut id = [0u8; 32];
        id[..8].copy_from_slice(&(i as u64).to_le_bytes());
        w.append(id, 1, &[0u8; 41]).unwrap();
    }
    assert!(w.full(target));
    assert!(w.append([1; 32], 1, &[0; 41]).is_err());
    let keys = crypto::Keys::new(&KEY);
    let p = w.finish(&keys).unwrap();
    let (entries, bytes) = pack::read_index(&p.path, &p.name, &keys).unwrap();
    assert_eq!(entries.len(), max);
    assert_eq!(bytes, p.bytes);
}

#[test]
fn pack_seal_refuses_extra_bytes_after_a_chunk() {
    use std::io::Write;

    let t = TempDir::new("partial-pack-append");
    let file = fs::File::create(t.join("staged.pack")).unwrap();
    let mut interrupted_write = file.try_clone().unwrap();
    let mut writer = PackWriter::on_file("partial".into(), file).unwrap();
    let sealed = vec![0; (1 << 20) + 1];
    writer.append([0; 32], 1, &sealed).unwrap();
    interrupted_write.write_all(b"partial chunk").unwrap();

    let error = writer.seal(&Keys::new(&KEY)).unwrap_err();
    assert!(error.contains("bytes, expected"), "{error}");
}

/// A small-chunk repository so tests cross many chunk and pack boundaries.
pub fn small_repo(t: &TempDir) -> Repo {
    Repo::init(&t.0, &KEY, 16 * 1024, 256 * 1024).unwrap();
    Repo::open(&t.0, &KEY).unwrap()
}

/// The repository `small_repo` made, opened again.
pub fn reopen(t: &TempDir) -> Repo {
    Repo::open(&t.0, &KEY).unwrap()
}

pub fn backup(repo: &mut Repo, vm: &str, run: &str, files: &[(&str, &[u8])]) -> Snapshot {
    let mut st = IngestStats::default();
    let mut w = repo.writer();
    let mut out = Vec::new();
    for (name, data) in files {
        out.push(w.ingest(name, *data, &Cpu, &mut st).unwrap());
    }
    let s = Snapshot {
        vm: vm.into(),
        run: run.into(),
        time: "2026-11-16T07:00:00Z".into(),
        meta: serde_json::json!({}),
        files: out,
    };
    w.commit(&s).unwrap();
    s
}

fn restore(repo: &Repo, name: &str, file: &str) -> Res<Vec<u8>> {
    let s = repo.load_snapshot(name)?;
    let f = s.file(file).ok_or("no file")?;
    let mut out = Vec::new();
    repo.restore_file(f, &mut out)?;
    Ok(out)
}

/// A disk-like image: runs of zeros, repeated blocks and noise.
pub fn disk_like(seed: u64, len: usize) -> Vec<u8> {
    let mut v = vec![0u8; len];
    let noise = pseudo_random(seed, len / 2);
    v[len / 8..len / 8 + noise.len()].copy_from_slice(&noise);
    let block: Vec<u8> = pseudo_random(seed + 1, 4096);
    let mut i = 7 * len / 8;
    while i + 4096 <= len {
        v[i..i + 4096].copy_from_slice(&block);
        i += 4096 * 3;
    }
    v
}

#[test]
fn round_trip_random_and_disk_like_data_is_byte_identical() {
    let t = TempDir::new("rt");
    let mut repo = small_repo(&t);
    let random = pseudo_random(1, 3 * 1024 * 1024 + 17);
    let disk = disk_like(2, 4 * 1024 * 1024);
    backup(
        &mut repo,
        "CertStore",
        "20261116-070000",
        &[("disk0.raw", &random), ("disk1.raw", &disk), ("empty", &[])],
    );
    let repo = Repo::open(&t.0, &KEY).unwrap();
    assert!(repo.packs.len() > 1, "test should span packs");
    assert_eq!(
        restore(&repo, "20261116-070000_CertStore", "disk0.raw").unwrap(),
        random
    );
    assert_eq!(
        restore(&repo, "20261116-070000_CertStore", "disk1.raw").unwrap(),
        disk
    );
    assert!(
        restore(&repo, "20261116-070000_CertStore", "empty")
            .unwrap()
            .is_empty()
    );
    let v = repo.verify();
    assert!(v.errors.is_empty(), "{:?}", v.errors);
    assert_eq!(v.snapshots, 1);
}

/// Real disk data when the test machine offers some: the first 8 MiB of this machine's own
/// executable stands in when no image is given in AIRGAP_TEST_IMAGE.
#[test]
fn round_trip_real_bytes() {
    let data = match std::env::var("AIRGAP_TEST_IMAGE") {
        Ok(p) => fs::read(p).unwrap(),
        Err(_) => {
            let exe = std::env::current_exe().unwrap();
            let mut d = fs::read(exe).unwrap();
            d.truncate(8 << 20);
            d
        }
    };
    let t = TempDir::new("real");
    let mut repo = small_repo(&t);
    backup(&mut repo, "vm", "20261116-070000", &[("disk0.raw", &data)]);
    assert_eq!(
        restore(&repo, "20261116-070000_vm", "disk0.raw").unwrap(),
        data
    );
}

#[test]
fn second_snapshot_of_a_changed_image_dedups() {
    let t = TempDir::new("dedup");
    let mut repo = small_repo(&t);
    let a = disk_like(5, 8 * 1024 * 1024);
    let mut b = a.clone();
    // Change 64 KiB in the middle and insert 100 bytes near the start (shifts everything after).
    let mid = b.len() / 2;
    b[mid..mid + 65_536].copy_from_slice(&pseudo_random(9, 65_536));
    b.splice(4096..4096, pseudo_random(10, 100));
    backup(&mut repo, "vm", "20261116-070000", &[("disk0.raw", &a)]);
    let after_first = repo.bytes();
    backup(&mut repo, "vm", "20261117-070000", &[("disk0.raw", &b)]);
    let added = repo.bytes() - after_first;
    assert!(
        added * 10 < after_first,
        "second run added {added} bytes against {after_first} for the first"
    );
    assert_eq!(
        restore(&repo, "20261117-070000_vm", "disk0.raw").unwrap(),
        b
    );
    assert_eq!(
        restore(&repo, "20261116-070000_vm", "disk0.raw").unwrap(),
        a
    );
}

#[test]
fn verify_reports_a_truncated_chunk_and_checks_the_rest_of_the_repository() {
    let t = TempDir::new("verify-truncated-chunk");
    let mut repo = small_repo(&t);
    let data = pseudo_random(4, 1024 * 1024);
    backup(&mut repo, "vm", "20261116-070000", &[("disk0.raw", &data)]);
    let clean = repo.verify();
    assert!(clean.errors.is_empty(), "{clean:?}");
    assert_eq!(clean.plain_bytes, data.len() as u64);
    assert!(repo.packs.len() > 1);
    let pack = &repo.packs[0];
    assert!(pack.entries.len() > 1);
    let last = pack.entries.last().unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&pack.path)
        .unwrap()
        .set_len(last.offset + u64::from(last.sealed_len) - 1)
        .unwrap();

    let verified = repo.verify();
    assert_eq!(verified.packs, clean.packs);
    assert_eq!(verified.chunks, clean.chunks);
    assert_eq!(verified.snapshots, clean.snapshots);
    assert_eq!(
        verified.plain_bytes,
        clean.plain_bytes - u64::from(last.plain_len)
    );
    assert_eq!(
        verified.errors,
        [format!("pack {}: entry beyond end", pack.name)]
    );
}

#[test]
fn a_flipped_byte_in_a_pack_is_found_by_verify_and_refused_on_restore() {
    let t = TempDir::new("flip");
    let mut repo = small_repo(&t);
    let data = pseudo_random(3, 512 * 1024);
    backup(&mut repo, "vm", "20261116-070000", &[("disk0.raw", &data)]);
    let p = repo.packs[0].path.clone();
    let off = repo.packs[0].entries[0].offset as usize + 40;
    let mut bytes = fs::read(&p).unwrap();
    bytes[off] ^= 0x01;
    fs::write(&p, bytes).unwrap();
    let repo = Repo::open(&t.0, &KEY).unwrap();
    let v = repo.verify();
    assert_eq!(v.errors.len(), 1, "{:?}", v.errors);
    assert!(
        v.errors[0].contains("authentication failed"),
        "{:?}",
        v.errors
    );
    let e = restore(&repo, "20261116-070000_vm", "disk0.raw").unwrap_err();
    assert!(e.contains("authentication failed"), "{e}");
    assert!(e.contains("Choose another recovery point"), "{e}");
}

#[test]
fn a_flipped_byte_in_a_pack_index_or_manifest_is_refused() {
    let t = TempDir::new("flip2");
    let mut repo = small_repo(&t);
    backup(
        &mut repo,
        "vm",
        "20261116-070000",
        &[("disk0.raw", &pseudo_random(4, 100_000))],
    );
    let snap = t.0.join("snapshots/20261116-070000_vm.snap");
    let mut s = fs::read(&snap).unwrap();
    s[30] ^= 0x80;
    fs::write(&snap, s).unwrap();
    assert!(repo.load_snapshot("20261116-070000_vm").is_err());
    let p = repo.packs[0].path.clone();
    let mut b = fs::read(&p).unwrap();
    let n = b.len();
    b[n - 30] ^= 0x01;
    fs::write(&p, b).unwrap();
    // The pack is refused: the repository opens without it and names it as damaged.
    let r = Repo::open(&t.0, &KEY).unwrap();
    assert!(r.packs.is_empty());
    assert_eq!(r.bad_packs.len(), 1);
    assert!(r.bad_packs[0].damaged && r.bad_packs[0].error.contains("index"));
}

#[test]
fn a_wrong_or_missing_key_is_refused() {
    let t = TempDir::new("key");
    let mut repo = small_repo(&t);
    backup(
        &mut repo,
        "vm",
        "20261116-070000",
        &[("disk0.raw", b"data")],
    );
    let e = Repo::open(&t.0, &[43; 32]).err().unwrap();
    assert!(e.contains("wrong store key"), "{e}");
    let e = crypto::load_key(&t.0.join("no-such-key")).unwrap_err();
    assert!(e.contains("unreadable"), "{e}");
    fs::write(t.0.join("short.key"), "abcd").unwrap();
    assert!(crypto::load_key(&t.0.join("short.key")).is_err());
}

/// The GC guard: a chunk a kept snapshot references survives deletion of every other snapshot
/// that shared it, packs rewritten or not.
#[test]
fn gc_never_deletes_a_chunk_a_kept_snapshot_references() {
    let t = TempDir::new("gc");
    let mut repo = small_repo(&t);
    let shared = pseudo_random(20, 600 * 1024);
    let only_old = pseudo_random(21, 600 * 1024);
    let only_new = pseudo_random(22, 200 * 1024);
    let mut old = shared.clone();
    old.extend_from_slice(&only_old);
    let mut new = only_new.clone();
    new.extend_from_slice(&shared);
    backup(&mut repo, "vm", "20261101-070000", &[("disk0.raw", &old)]);
    backup(&mut repo, "vm", "20261116-070000", &[("disk0.raw", &new)]);
    // A second VM's snapshot made between them shares nothing.
    backup(
        &mut repo,
        "other",
        "20261110-070000",
        &[("disk0.raw", &pseudo_random(23, 300_000))],
    );
    let before = repo.bytes();
    repo.delete_snapshot("20261101-070000_vm").unwrap();
    repo.delete_snapshot("20261110-070000_other").unwrap();
    let r = repo.gc().unwrap();
    assert!(r.packs_deleted > 0, "{r:?}");
    assert!(repo.bytes() < before);
    let repo = Repo::open(&t.0, &KEY).unwrap();
    assert_eq!(
        restore(&repo, "20261116-070000_vm", "disk0.raw").unwrap(),
        new
    );
    let v = repo.verify();
    assert!(v.errors.is_empty(), "{:?}", v.errors);
    // Every needed chunk is indexed, and every pack left is at least half live (dead chunks
    // stay only inside packs not worth rewriting).
    let kept = repo.load_snapshot("20261116-070000_vm").unwrap();
    let needed: std::collections::HashSet<Id> =
        kept.files[0].chunks.iter().map(|(id, _)| *id).collect();
    assert!(needed.iter().all(|id| repo.index.contains_key(id)));
    for p in &repo.packs {
        let live: u64 = p
            .entries
            .iter()
            .filter(|e| needed.contains(&e.id))
            .map(|e| u64::from(e.sealed_len))
            .sum();
        assert!(
            live * 2 >= p.bytes,
            "pack {} is mostly dead after gc",
            p.name
        );
    }
}

#[test]
fn an_interrupted_write_leaves_no_snapshot_and_gc_reclaims_it() {
    let t = TempDir::new("abort");
    let mut repo = small_repo(&t);
    let mut st = IngestStats::default();
    let mut w = repo.writer();
    w.ingest("disk0.raw", &pseudo_random(30, 2 << 20)[..], &Cpu, &mut st)
        .unwrap();
    drop(w);
    // Packs sealed during the aborted ingest remain, but no snapshot names them.
    assert!(repo.list_snapshots().unwrap().is_empty());
    let r = repo.gc().unwrap();
    assert_eq!(repo.packs.len(), 0, "{r:?}");
}

/// Bytes under a directory, recursively: the "used" side of a test quota.
pub(super) fn du(p: &Path) -> u64 {
    let mut n = 0;
    if let Ok(rd) = fs::read_dir(p) {
        for e in rd.flatten() {
            let m = e.metadata().unwrap();
            n += if m.is_dir() { du(&e.path()) } else { m.len() };
        }
    }
    n
}

/// A disk of `cap` bytes holding only the repository.
fn quota(repo: &mut Repo, cap: u64) {
    let root = repo.root.clone();
    repo.space.free = std::sync::Arc::new(move |_| Ok(cap.saturating_sub(du(&root))));
    repo.space.label = "test disk".into();
}

pub fn pack_of(repo: &Repo, snap: &Snapshot) -> PathBuf {
    let id = snap.files[0].chunks[0].0;
    repo.packs[repo.index[&id].pack].path.clone()
}

/// A pack that fails to load does not stop the repository from opening: the snapshots needing
/// it are reported damaged, the others restore, verify names it, and GC quarantines it.
#[test]
fn a_damaged_pack_is_skipped_on_open_and_quarantined_by_gc() {
    let t = TempDir::new("quarantine");
    let mut repo = small_repo(&t);
    let a = backup(
        &mut repo,
        "vm",
        "20261115-070000",
        &[("disk0.raw", &pseudo_random(40, 600 * 1024))],
    );
    let b_data = pseudo_random(41, 600 * 1024);
    backup(
        &mut repo,
        "other",
        "20261115-070000",
        &[("disk0.raw", &b_data)],
    );
    let bad = pack_of(&repo, &a);
    let f = fs::OpenOptions::new().write(true).open(&bad).unwrap();
    f.set_len(f.metadata().unwrap().len() / 2).unwrap();
    drop(f);
    let mut repo = Repo::open(&t.0, &KEY).expect("the repository opens without the bad pack");
    assert_eq!(repo.bad_packs.len(), 1);
    assert!(repo.bad_packs[0].damaged, "{:?}", repo.bad_packs);
    let d = repo.damage();
    assert_eq!(d.damaged.len(), 1);
    assert_eq!(d.damaged[0].snapshot, "20261115-070000_vm");
    assert_eq!(
        restore(&repo, "20261115-070000_other", "disk0.raw").unwrap(),
        b_data
    );
    assert!(
        repo.verify()
            .errors
            .iter()
            .any(|e| e.contains("could not be loaded"))
    );
    let damaged = fs::read(&bad).unwrap();
    let blocked = repo.gc().unwrap();
    assert_eq!(blocked.blocked.unwrap().snapshot, a.name());
    assert!(blocked.quarantined.is_empty());
    assert_eq!(fs::read(&bad).unwrap(), damaged);

    repo.delete_snapshot(&a.name()).unwrap();
    let r = repo.gc().unwrap();
    let name = bad.file_stem().unwrap().to_str().unwrap().to_string();
    assert_eq!(r.quarantined, vec![name.clone()]);
    assert!(!bad.exists());
    assert!(t.0.join("quarantine").join(format!("{name}.pack")).exists());
    let q = repo.quarantined();
    assert_eq!(q.len(), 1);
    assert_eq!(q[0]["name"], name.as_str());
    assert!(Repo::open(&t.0, &KEY).unwrap().bad_packs.is_empty());
}

#[test]
fn gc_blocks_on_a_missing_chunk_and_keeps_unrelated_packs() {
    let t = TempDir::new("missing");
    let mut repo = small_repo(&t);
    let a = backup(
        &mut repo,
        "vm",
        "20261115-070000",
        &[("disk0.raw", &pseudo_random(50, 600 * 1024))],
    );
    backup(
        &mut repo,
        "other",
        "20261115-070000",
        &[("disk0.raw", &pseudo_random(51, 600 * 1024))],
    );
    fs::remove_file(pack_of(&repo, &a)).unwrap();
    let mut repo = Repo::open(&t.0, &KEY).unwrap();
    repo.delete_snapshot("20261115-070000_other").unwrap();
    let before: Vec<_> = repo.packs.iter().map(|p| p.path.clone()).collect();
    let r = repo.gc().unwrap();
    let blocked = r.blocked.unwrap();
    assert_eq!(blocked.snapshot, a.name());
    assert!(blocked.error.contains("missing from authenticated"));
    assert_eq!(r.packs_deleted, 0);
    assert!(before.iter().all(|path| path.exists()));
}

/// People read this figure, and a pack written anew takes some of the space again.
#[test]
fn gc_counts_only_the_space_that_is_free_afterwards() {
    let t = TempDir::new("freed");
    let mut repo = small_repo(&t);
    let shared = pseudo_random(63, 100 * 1024);
    let mut old = shared.clone();
    old.extend_from_slice(&pseudo_random(64, 1200 * 1024));
    backup(&mut repo, "vm", "20261101-070000", &[("disk0.raw", &old)]);
    backup(
        &mut repo,
        "vm",
        "20261116-070000",
        &[("disk0.raw", &shared)],
    );
    repo.delete_snapshot("20261101-070000_vm").unwrap();
    let used = du(&t.0);
    let r = repo.gc().unwrap();
    assert!(r.packs_written > 0, "{r:?}");
    assert_eq!(r.bytes_freed, used - du(&t.0), "{r:?}");
}

/// On a nearly full disk GC deletes the fully dead packs first, which needs no space, and only
/// then compacts, when two pack targets fit. Compacting first would need space it cannot get.
#[test]
fn gc_frees_space_on_a_nearly_full_disk_dead_packs_first() {
    let t = TempDir::new("full");
    let mut repo = small_repo(&t);
    let shared = pseudo_random(60, 600 * 1024);
    let mut old = shared.clone();
    old.extend_from_slice(&pseudo_random(61, 1200 * 1024));
    let mut new = pseudo_random(62, 200 * 1024);
    new.extend_from_slice(&shared);
    backup(&mut repo, "vm", "20261101-070000", &[("disk0.raw", &old)]);
    backup(&mut repo, "vm", "20261116-070000", &[("disk0.raw", &new)]);
    repo.delete_snapshot("20261101-070000_vm").unwrap();
    let used = du(&t.0);
    // 100 KiB free: less than the two pack targets (512 KiB) a compacted pack needs.
    quota(&mut repo, used + 100 * 1024);
    assert!((repo.space.free)(&t.0).unwrap() < 2 * repo.cfg.pack_target);
    // A new pack from a backup is refused on this disk, and says which disk.
    let e = repo
        .space
        .require(&t.0, repo.cfg.pack_target, 0)
        .unwrap_err();
    assert!(
        e.starts_with(crate::space::SPACE_MARK) && e.contains("test disk"),
        "{e}"
    );
    let r = repo.gc().expect("gc runs on a full disk");
    assert!(r.dead_packs_deleted > 0, "{r:?}");
    assert!(r.bytes_freed > 0);
    assert!(du(&t.0) < used, "nothing was freed: {r:?}");
    let repo = Repo::open(&t.0, &KEY).unwrap();
    assert_eq!(
        restore(&repo, "20261116-070000_vm", "disk0.raw").unwrap(),
        new
    );
    assert!(repo.verify().errors.is_empty());
}

/// A refused pack leaves nothing in packs/ and names the disk.
#[test]
fn a_backup_on_a_full_store_disk_is_refused_before_writing() {
    let t = TempDir::new("refuse");
    let mut repo = small_repo(&t);
    quota(&mut repo, du(&t.0) + 1024 * 1024);
    repo.space.ingest_floor = 900 * 1024;
    let mut st = IngestStats::default();
    let mut w = repo.writer();
    let e = w
        .ingest(
            "disk0.raw",
            &pseudo_random(70, 600 * 1024)[..],
            &Cpu,
            &mut st,
        )
        .unwrap_err();
    w.abandon();
    assert!(
        crate::space::is_space_error(&e) && e.contains("test disk"),
        "{e}"
    );
    assert_eq!(du(&t.0.join("packs")), 0);
}

/// Leftovers in tmp/ older than a day are removed by GC; a fresh file (a write in progress) stays.
#[test]
fn gc_sweeps_old_tmp_files_only() {
    let t = TempDir::new("sweep");
    let mut repo = small_repo(&t);
    let old = t.0.join("tmp").join("0123.pack");
    let fresh = t.0.join("tmp").join("4567.pack");
    fs::write(&old, b"half a pack").unwrap();
    fs::write(&fresh, b"a pack being written").unwrap();
    let two_days = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86_400);
    fs::File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(two_days)
        .unwrap();
    let r = repo.gc().unwrap();
    assert_eq!(r.tmp_swept, 1);
    assert!(!old.exists());
    assert!(fresh.exists());
}

#[test]
fn retention_authenticates_shared_payloads_in_unchanged_and_pinned_packs() {
    use std::os::unix::fs::FileExt;

    for pinned in [false, true] {
        let t = TempDir::new(if pinned {
            "retention-pinned"
        } else {
            "retention-unchanged"
        });
        let mut repo = small_repo(&t);
        let shared = pseudo_random(170, 24 * 1024);
        let expired_only = pseudo_random(171, 24 * 1024);
        // Store the kept data in its own, fully live pack.
        let kept = backup(
            &mut repo,
            "vm",
            "20261116-020000",
            &[("shared.raw", &shared)],
        );
        let old = backup(
            &mut repo,
            "vm",
            "20261116-010000",
            &[("shared.raw", &shared), ("old.raw", &expired_only)],
        );
        assert_eq!(old.files[0].chunks, kept.files[0].chunks);
        let id = kept.files[0].chunks[0].0;
        let loc = repo.index[&id];
        assert!(!repo.copies.contains_key(&id));
        let mut live = HashMap::<_, retention_guard::References>::new();
        for (id, _) in &kept.files[0].chunks {
            live.entry(*id).or_default().pinned = pinned;
        }
        let mounted = if pinned {
            vec![kept.name()]
        } else {
            Vec::new()
        };
        let candidate = repo.plan_gc(&live, &mut GcReport::default()).unwrap();
        assert!(!candidate.rewrite.iter().any(|(pack, _)| *pack == loc.pack));
        assert!(!candidate.dead.is_empty());

        let pack = &repo.packs[loc.pack];
        let path = pack.path.clone();
        let index = repo.read_pack_index(&path, &pack.name).unwrap();
        let file = fs::File::options()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let offset = loc.offset + crypto::NONCE as u64;
        let mut original = [0];
        file.read_exact_at(&mut original, offset).unwrap();
        file.write_all_at(&[original[0] ^ 1], offset).unwrap();
        assert_eq!(repo.read_pack_index(&path, &pack.name).unwrap(), index);
        assert!(restore(&repo, &kept.name(), "shared.raw").is_err());

        let snapshots = repo.list_snapshots().unwrap();
        let packs: Vec<_> = repo.packs.iter().map(|pack| pack.path.clone()).collect();
        let held = repo.retain_and_collect(&mounted, &[]).unwrap();
        let report = serde_json::to_value(&held).unwrap();
        assert_eq!(
            held.gc
                .blocked
                .as_ref()
                .map(|error| error.snapshot.as_str()),
            Some(kept.name().as_str()),
            "{report}"
        );
        assert!(
            held.gc
                .blocked
                .unwrap()
                .error
                .contains("cannot be preserved")
        );
        assert_eq!(report["deleted"], serde_json::json!([]));
        assert!(report["rollup"].is_null());
        assert_eq!(held.gc.packs_deleted, 0);
        assert_eq!(held.gc.packs_written, 0);
        assert_eq!(reopen(&t).list_snapshots().unwrap(), snapshots);
        assert!(packs.iter().all(|path| path.is_file()));

        file.write_all_at(&original, offset).unwrap();
        let repaired = reopen(&t);
        assert_eq!(
            restore(&repaired, &old.name(), "shared.raw").unwrap(),
            shared
        );
        assert_eq!(
            restore(&repaired, &old.name(), "old.raw").unwrap(),
            expired_only
        );
        let retry = repo.retain_and_collect(&mounted, &[]).unwrap();
        assert!(
            retry.gc.blocked.is_none() && retry.gc.deferred.is_none(),
            "{:?}",
            retry.gc
        );
        assert_eq!(
            serde_json::to_value(retry).unwrap()["deleted"],
            serde_json::json!([old.name()])
        );
        let fresh = reopen(&t);
        assert_eq!(fresh.list_snapshots().unwrap(), [kept.name()]);
        assert_eq!(restore(&fresh, &kept.name(), "shared.raw").unwrap(), shared);
        assert!(fresh.verify().errors.is_empty());
        assert!(path.is_file());
    }
}

#[test]
fn retention_checks_new_data_before_expiring_the_last_good_point() {
    use std::os::unix::fs::FileExt;

    let t = TempDir::new("retention-changed");
    let mut repo = small_repo(&t);
    let original = pseudo_random(114, 24 * 1024);
    let changed = pseudo_random(115, 24 * 1024);
    let old = backup(
        &mut repo,
        "vm",
        "20261116-010000",
        &[("disk.raw", &original)],
    );
    let new = backup(
        &mut repo,
        "vm",
        "20261116-020000",
        &[("disk.raw", &changed)],
    );
    let loc = repo.index[&new.files[0].chunks[0].0];
    let file = fs::File::options()
        .read(true)
        .write(true)
        .open(&repo.packs[loc.pack].path)
        .unwrap();
    let mut byte = [0];
    file.read_exact_at(&mut byte, loc.offset).unwrap();
    file.write_all_at(&[byte[0] ^ 1], loc.offset).unwrap();
    let held = repo.retain_and_collect(&[], &[]).unwrap();
    assert_eq!(held.gc.blocked.unwrap().snapshot, new.name());
    assert_eq!(
        restore(&reopen(&t), &old.name(), "disk.raw").unwrap(),
        original
    );

    file.write_all_at(&byte, loc.offset).unwrap();
    let report = serde_json::to_value(repo.retain_and_collect(&[], &[]).unwrap()).unwrap();
    assert_eq!(report["deleted"], serde_json::json!([old.name()]));
    assert_eq!(report["rollup"]["shared_chunks_kept"], 0);
    assert_eq!(
        restore(&reopen(&t), &new.name(), "disk.raw").unwrap(),
        changed
    );
}

#[test]
fn a_faulty_hash_must_not_alias_different_source_data_to_existing_bytes() {
    struct Aliasing;
    impl HashBackend for Aliasing {
        fn name(&self) -> String {
            "test-worker".to_owned()
        }
        fn hash_batch(&self, chunks: &[&[u8]]) -> Res<Vec<Id>> {
            Ok(vec![cpu_hash(b"aaaa"); chunks.len()])
        }
    }
    let t = TempDir::new("aliased-hash");
    let mut repo = small_repo(&t);
    let old = backup(&mut repo, "vm", "20261212-112300", &[("disk", b"aaaa")]);
    let mut st = IngestStats::default();
    let mut w = repo.writer();
    assert!(
        w.put_blocks(&[b"bbbb".to_vec()], &Aliasing, &mut st)
            .is_err()
    );
    w.abandon();
    assert_eq!(restore(&repo, &old.name(), "disk").unwrap(), b"aaaa");

    let other = TempDir::new("alias-in-one-batch");
    let mut fresh = small_repo(&other);
    let mut w = fresh.writer();
    assert!(
        w.put_blocks(&[b"aaaa".to_vec(), b"bbbb".to_vec()], &Aliasing, &mut st)
            .is_err()
    );
    w.abandon();
}

#[test]
fn snapshot_name_collision_preserves_the_first_committed_map() {
    let t = TempDir::new("commit-collision");
    let mut repo = small_repo(&t);
    let original = backup(
        &mut repo,
        "vm",
        "20261116-010000",
        &[("disk.raw", b"first")],
    );
    let mut conflicting = original.clone();
    let mut writer = repo.writer();
    conflicting.files[0] = writer
        .ingest(
            "disk.raw",
            &b"second"[..],
            &Cpu,
            &mut IngestStats::default(),
        )
        .unwrap();
    assert!(writer.commit(&conflicting).is_err());
    assert_eq!(
        restore(&reopen(&t), &original.name(), "disk.raw").unwrap(),
        b"first"
    );
    assert_eq!(fs::read_dir(repo.root.join("tmp")).unwrap().count(), 0);
}

#[test]
fn retention_payload_check_skips_unrelated_live_packs() {
    use std::os::unix::fs::FileExt;

    let t = TempDir::new("retention-unrelated");
    let mut repo = small_repo(&t);
    let shared = pseudo_random(173, 24 * 1024);
    let kept = backup(&mut repo, "vm", "20261116-020000", &[("disk.raw", &shared)]);
    let other = backup(
        &mut repo,
        "other",
        "20261116-010000",
        &[("disk.raw", &pseudo_random(172, 24 * 1024))],
    );
    let loc = repo.index[&other.files[0].chunks[0].0];
    let file = fs::File::options()
        .read(true)
        .write(true)
        .open(&repo.packs[loc.pack].path)
        .unwrap();
    let mut byte = [0];
    file.read_exact_at(&mut byte, loc.offset).unwrap();
    file.write_all_at(&[byte[0] ^ 1], loc.offset).unwrap();
    assert!(restore(&repo, &other.name(), "disk.raw").is_err());

    let no_expiry = repo.retain_and_collect(&[], &[]).unwrap();
    assert!(no_expiry.gc.blocked.is_none());
    assert_eq!(
        serde_json::to_value(no_expiry).unwrap()["rollup"]["obsolete_points"],
        0
    );
    let old = backup(&mut repo, "vm", "20261116-010000", &[("disk.raw", &shared)]);
    let expiry = repo.retain_and_collect(&[], &[]).unwrap();
    assert!(expiry.gc.blocked.is_none());
    assert_eq!(
        serde_json::to_value(expiry).unwrap()["deleted"],
        serde_json::json!([old.name()])
    );
    assert_eq!(repo.list_snapshots().unwrap(), [other.name(), kept.name()]);
    assert_eq!(restore(&repo, &kept.name(), "disk.raw").unwrap(), shared);
}

/// A mount keeps reading through the index it loaded while GC runs: every pack holding a chunk
/// of a mounted snapshot is pinned, neither deleted nor rewritten. Packs no mount needs still go.
#[test]
fn a_mount_reads_on_while_gc_runs_with_its_snapshot_pinned() {
    let t = TempDir::new("pins");
    let mut repo = small_repo(&t);
    let shared = pseudo_random(80, 600 * 1024);
    let mut gone = shared.clone();
    gone.extend_from_slice(&pseudo_random(81, 1200 * 1024));
    let mut mounted = pseudo_random(82, 200 * 1024);
    mounted.extend_from_slice(&shared);
    backup(&mut repo, "vm", "20261101-070000", &[("disk0.raw", &gone)]);
    backup(
        &mut repo,
        "vm",
        "20261116-070000",
        &[("disk0.raw", &mounted)],
    );
    // The mount's own view, loaded before GC as the mount unit loads it.
    let mount_view = Repo::open(&t.0, &KEY).unwrap();
    repo.delete_snapshot("20261101-070000_vm").unwrap();
    let r = repo.gc_pinned(&["20261116-070000_vm".to_string()]).unwrap();
    assert!(r.pinned_packs > 0, "{r:?}");
    assert!(r.dead_packs_deleted > 0, "{r:?}");
    assert_eq!(
        restore(&mount_view, "20261116-070000_vm", "disk0.raw").unwrap(),
        mounted
    );
    // A mounted snapshot whose manifest is gone defers GC: nothing is deleted.
    let packs = repo.packs.len();
    let r = repo.gc_pinned(&["20261001-070000_vm".to_string()]).unwrap();
    assert!(r.deferred.is_some() && r.packs_deleted == 0, "{r:?}");
    assert_eq!(Repo::open(&t.0, &KEY).unwrap().packs.len(), packs);
}

/// A manifest that cannot be read blocks GC before it deletes anything.
#[test]
fn an_unreadable_manifest_stops_gc_before_any_delete() {
    let t = TempDir::new("badsnap");
    let mut repo = small_repo(&t);
    backup(
        &mut repo,
        "vm",
        "20261101-070000",
        &[("disk0.raw", &pseudo_random(90, 600 * 1024))],
    );
    let s = backup(
        &mut repo,
        "vm",
        "20261116-070000",
        &[("disk0.raw", &pseudo_random(91, 600 * 1024))],
    );
    repo.delete_snapshot("20261101-070000_vm").unwrap();
    let p = t.0.join("snapshots").join(format!("{}.snap", s.name()));
    let mut b = fs::read(&p).unwrap();
    b[40] ^= 1;
    fs::write(&p, b).unwrap();
    let packs = repo.packs.len();
    let r = repo.gc().unwrap();
    let b = r.blocked.as_ref().expect("blocked");
    assert_eq!(b.snapshot, "20261116-070000_vm", "{r:?}");
    assert_eq!(r.packs_deleted, 0);
    assert_eq!(Repo::open(&t.0, &KEY).unwrap().packs.len(), packs);
}

/// Verify run beside a backup: a snapshot committed after verify opened the repository names
/// packs written since, which are read before any chunk is called missing.
#[test]
fn verify_reads_packs_written_after_it_opened() {
    let t = TempDir::new("later");
    let mut repo = small_repo(&t);
    backup(
        &mut repo,
        "vm",
        "20261115-070000",
        &[("disk0.raw", &pseudo_random(95, 300 * 1024))],
    );
    let verifier = Repo::open(&t.0, &KEY).unwrap();
    backup(
        &mut repo,
        "vm",
        "20261116-070000",
        &[("disk0.raw", &pseudo_random(96, 600 * 1024))],
    );
    let v = verifier.verify();
    assert!(v.errors.is_empty(), "{:?}", v.errors);
    assert_eq!(v.snapshots, 2);
}

/// Writes a pack holding a copy of each of `ids` and the plaintext chunks `extra`, named to sort
/// after `after`, so the index keeps resolving each copied chunk to `after`.
fn pack_after(repo: &Repo, after: &Path, ids: &[Id], extra: &[Vec<u8>]) -> PathBuf {
    loop {
        let mut w = PackWriter::create(&repo.root, u64::MAX).unwrap();
        for id in ids {
            let c = repo.read_chunk(id).unwrap();
            let s = repo.keys.seal_compressed(&c, id, ZSTD_LEVEL).unwrap();
            w.append(*id, c.len() as u32, &s).unwrap();
        }
        for c in extra {
            let id = cpu_hash(c);
            let s = repo.keys.seal_compressed(c, &id, ZSTD_LEVEL).unwrap();
            w.append(id, c.len() as u32, &s).unwrap();
        }
        let p = w.finish(&repo.keys).unwrap();
        if p.path.as_path() > after {
            return p.path;
        }
        fs::remove_file(&p.path).unwrap();
    }
}

/// GC never deletes the last copy of a live chunk that reads back whole. When the copy the index
/// resolves to is damaged, a duplicate (left by an interrupted rewrite) is the good copy: it is
/// kept whether its pack is otherwise dead or under half live, and the damaged copy goes instead.
/// A healthy duplicate is still reclaimed, and when no copy reads, every pack holding one is
/// kept. Each case is judged on a fresh open after GC.
#[test]
fn gc_keeps_the_copy_of_a_chunk_that_reads_when_the_indexed_copy_is_damaged() {
    let mut failed = Vec::new();
    for case in [
        "only-copy",
        "under-half-live",
        "healthy",
        "none-reads",
        "stale-index",
    ] {
        let t = TempDir::new(&format!("dup-{case}"));
        let mut repo = small_repo(&t);
        let data = pseudo_random(100, 100 * 1024);
        let s = backup(&mut repo, "vm", "20261116-070000", &[("disk0.raw", &data)]);
        let x = s.files[0].chunks[0].0;
        let p = pack_of(&repo, &s);
        // A chunk only the duplicate pack holds, named by a snapshot of its own, and dead filler.
        let z = pseudo_random(101, 4096);
        let (extra, filler) = if case == "under-half-live" {
            let mut e = vec![z.clone()];
            e.extend((0..3).map(|i| pseudo_random(102 + i, 64 * 1024)));
            (e, true)
        } else {
            (Vec::new(), false)
        };
        let d = pack_after(&repo, &p, &[x], &extra);
        if filler {
            repo.save_snapshot(&Snapshot {
                vm: "other".into(),
                run: "20261116-070000".into(),
                time: "2026-11-16T07:00:00Z".into(),
                meta: serde_json::json!({}),
                files: vec![FileEntry {
                    name: "disk0.raw".into(),
                    size: z.len() as u64,
                    chunks: vec![(cpu_hash(&z), z.len() as u32)],
                }],
            })
            .unwrap();
        }
        let mut repo = reopen(&t);
        assert_eq!(repo.packs[repo.index[&x].pack].path, p, "{case}");
        let flip = |path: &Path, off: u64| {
            let mut b = fs::read(path).unwrap();
            b[off as usize + 40] ^= 0x01;
            fs::write(path, b).unwrap();
        };
        if case != "healthy" {
            flip(&p, repo.index[&x].offset);
        }
        if case == "none-reads" {
            let dp = repo.packs.iter().find(|q| q.path == d).unwrap();
            flip(&d, dp.entries.iter().find(|e| e.id == x).unwrap().offset);
        }
        repo = reopen(&t);
        if case == "stale-index" {
            // The fallback payload still reads, but an open repository can no longer find it.
            let mut duplicate = fs::read(&d).unwrap();
            *duplicate.last_mut().unwrap() ^= 1;
            fs::write(&d, duplicate).unwrap();
            assert_eq!(restore(&repo, &s.name(), "disk0.raw").unwrap(), data);
        }
        if matches!(case, "none-reads" | "stale-index") {
            let original = fs::read(&p).unwrap();
            let duplicate = fs::read(&d).unwrap();
            let r = repo.gc().unwrap();
            assert_eq!(r.blocked.unwrap().snapshot, s.name());
            assert_eq!(r.packs_deleted, 0);
            assert_eq!(fs::read(&p).unwrap(), original);
            assert_eq!(fs::read(&d).unwrap(), duplicate);
            continue;
        }
        // Reads already fall back to the copy that passes.
        if restore(&repo, "20261116-070000_vm", "disk0.raw").as_deref() != Ok(&data[..]) {
            failed.push(format!("{case}: the read before gc found no good copy"));
        }
        let r = repo.gc().unwrap();
        let fresh = reopen(&t);
        let mut check = |what: &str, got: Res<Vec<u8>>, want: &[u8]| match got {
            Ok(g) if g == want => {}
            Ok(_) => failed.push(format!("{case}: {what} restored wrong bytes")),
            Err(e) => failed.push(format!("{case}: {what}: {e} (gc: {r:?})")),
        };
        check(
            "vm",
            restore(&fresh, "20261116-070000_vm", "disk0.raw"),
            &data,
        );
        if filler {
            check(
                "other",
                restore(&fresh, "20261116-070000_other", "disk0.raw"),
                &z,
            );
        }
        if case == "healthy" {
            if d.exists() {
                failed.push(format!("{case}: the duplicate was not reclaimed: {r:?}"));
            }
        } else {
            // The damaged copy left with its pack; what remains verifies clean.
            let v = fresh.verify();
            if !v.errors.is_empty() {
                failed.push(format!("{case}: verify: {:?}", v.errors));
            }
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}

/// Chunk lengths `ingest` cuts `data` into, with the repository's chunk size `avg`.
fn cut_lengths(avg: u32, data: &[u8]) -> Vec<u32> {
    let t = TempDir::new("cdc-pin");
    Repo::init(&t.0, &KEY, avg, 64 << 20).unwrap();
    let mut repo = Repo::open(&t.0, &KEY).unwrap();
    let mut w = repo.writer();
    let e = w
        .ingest("f", data, &Cpu, &mut IngestStats::default())
        .unwrap();
    e.chunks.iter().map(|c| c.1).collect()
}

/// A digest of a boundary list, so long lists are pinned too.
fn lengths_digest(lens: &[u32]) -> String {
    let bytes: Vec<u8> = lens.iter().flat_map(|n| n.to_le_bytes()).collect();
    blake3::hash(&bytes).to_hex().to_string()
}

/// Chunk boundaries are part of the format: a different cut for the same bytes would stop new
/// backups deduplicating against old ones. These were recorded under fastcdc 3.2.1.
#[test]
fn chunk_boundaries_are_pinned_for_fixed_input() {
    let random = pseudo_random(0xC0FFEE, 8 << 20);
    let disk = disk_like(7, 8 << 20);
    let prod = cut_lengths(1 << 20, &random);
    assert_eq!(prod, PINNED_PROD_RANDOM, "1 MiB average, random");
    for (what, avg, data, count, digest) in [
        (
            "16 KiB random",
            16 << 10,
            &random,
            PINNED_SMALL_RANDOM.0,
            PINNED_SMALL_RANDOM.1,
        ),
        (
            "16 KiB disk-like",
            16 << 10,
            &disk,
            PINNED_SMALL_DISK.0,
            PINNED_SMALL_DISK.1,
        ),
        (
            "1 MiB disk-like",
            1 << 20,
            &disk,
            PINNED_PROD_DISK.0,
            PINNED_PROD_DISK.1,
        ),
    ] {
        let lens = cut_lengths(avg, data);
        assert_eq!(lens.len(), count, "{what}: chunk count");
        assert_eq!(lengths_digest(&lens), digest, "{what}: boundaries");
    }
}

const PINNED_PROD_RANDOM: [u32; 5] = [1606096, 2796461, 1691715, 1191500, 1102836];
const PINNED_SMALL_RANDOM: (usize, &str) = (
    412,
    "ad7cba2eb8c62767a3d5248eb9185e29ac85d7b95280b959dd99c5fb08f7fbe1",
);
const PINNED_SMALL_DISK: (usize, &str) = (
    268,
    "27ba29c9d0b2f1004b6f74eb2d5731060bbfd83d49fd96e0e48d44a5471e481d",
);
const PINNED_PROD_DISK: (usize, &str) = (
    5,
    "806af06f42eb8ab45eb9fdecf7e2b9d8d7bfce8607be9831904474593b0283ab",
);

mod owed {
    use super::*;
    use crate::{copies, destinations::Owed};

    fn owing(repo: &mut Repo, dir: &Path) {
        repo.owed = Some(Owed {
            dir: dir.into(),
            to: copies::Owed {
                job: "airgap-job@0123456789abcdef".into(),
                destinations: vec!["dst-0000000a".into(), "dst-0000000b".into()],
            },
        });
    }

    fn waiting(dir: &Path) -> Vec<Vec<String>> {
        let records = copies::read_all(dir).unwrap();
        records.into_iter().map(|record| record.pending).collect()
    }

    /// Whatever stops the console afterwards, the next cleanup knows the point is not copied.
    #[test]
    fn a_point_is_listed_for_its_copies_before_it_exists() {
        let dir = TempDir::new("owed-commit");
        let mut repo = small_repo(&dir);
        let list = dir.join("copies");
        owing(&mut repo, &list);
        let early = backup(&mut repo, "vm", "20261201-100000", &[("d", b"one")]);
        assert_eq!(waiting(&list), [[early.name()], [early.name()]]);
        // The same day's later point makes the first one obsolete. Its copies hold it.
        repo.owed = None;
        backup(&mut repo, "vm", "20261201-110000", &[("d", b"two")]);
        let held: Vec<_> = waiting(&list).concat();
        let clean = |repo: &mut Repo, uncopied: &[String]| {
            let points = retention_guard::Points::Scheduled(Some(retention::POLICY));
            let pins = retention_guard::Pins {
                uncopied,
                ..Default::default()
            };
            repo.collect_after(pins, points, |_| Ok(())).unwrap();
            repo.list_snapshots().unwrap().contains(&early.name())
        };
        assert!(clean(&mut repo, &held));
        assert!(!clean(&mut repo, &[]), "without the list it is deleted");
    }

    #[test]
    fn no_point_is_made_whose_copies_cannot_be_listed() {
        let dir = TempDir::new("owed-refused");
        let mut repo = small_repo(&dir);
        let list = dir.join("copies");
        owing(&mut repo, &list);
        fs::create_dir(&list).unwrap();
        // The second destination's record cannot be read, so the first gets no entry either.
        let broken = list.join("airgap-job@0123456789abcdef--dst-0000000b.json");
        fs::write(&broken, b"{").unwrap();
        let mut writer = repo.writer();
        let entry = writer
            .ingest("d", &b"one"[..], &Cpu, &mut IngestStats::default())
            .unwrap();
        let snapshot = Snapshot {
            vm: "vm".into(),
            run: "20261201-100000".into(),
            time: "2026-12-01T10:00:00Z".into(),
            meta: serde_json::json!({}),
            files: vec![entry],
        };
        assert!(writer.commit(&snapshot).unwrap_err().contains("damaged"));
        assert!(repo.list_snapshots().unwrap().is_empty());
        fs::remove_file(&broken).unwrap();
        assert!(waiting(&list).concat().is_empty());

        // A point that could not be published is not waited for.
        let mode = |mode| {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir.join("tmp"), fs::Permissions::from_mode(mode)).unwrap();
        };
        // Root can write there all the same.
        if unsafe { libc::geteuid() } != 0 {
            mode(0o500);
            assert!(repo.save_snapshot(&snapshot).is_err());
            assert!(
                list.join("airgap-job@0123456789abcdef--dst-0000000a.json")
                    .exists()
            );
            assert!(waiting(&list).concat().is_empty());
            mode(0o700);
        }
        repo.save_snapshot(&snapshot).unwrap();
        // One that is there already keeps its place in the list when it is made again.
        assert!(repo.save_snapshot(&snapshot).is_err());
        assert_eq!(waiting(&list), [[snapshot.name()], [snapshot.name()]]);
        fs::write(&broken, b"{").unwrap();
        assert!(repo.save_snapshot(&snapshot).is_err());
        fs::remove_file(&broken).unwrap();
        assert_eq!(waiting(&list), [[snapshot.name()]]);
    }
}
