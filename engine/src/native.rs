//! A native provider bundle is an opaque file in the encrypted primary repository. A server's
//! bundle is the exception: it holds tar archives, and the engine keeps a list of their files.

mod members;
pub mod server;

use crate::{
    backup,
    hash::Cpu,
    native_point::{BUNDLE, INDEX, Point, Receipt, Workload},
    store::{
        self, IngestStats, Repo,
        snapshot::{Snapshot, split_name},
    },
    util::{self, Res},
};
use serde_json::json;
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

/// The most a [`Receipt`] may take.
const RECEIPT_LIMIT: u64 = 1 << 20;

fn regular(path: &Path) -> Res<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| e.to_string())?;
    let m = file.metadata().map_err(|e| e.to_string())?;
    if m.is_file() && m.len() != 0 {
        Ok(file)
    } else {
        Err("Expected a nonempty regular native workload file".into())
    }
}

fn read_descriptor(description: &Path) -> Res<Workload> {
    let mut descriptor = Vec::new();
    regular(description)?
        .take(8193)
        .read_to_end(&mut descriptor)
        .map_err(|e| e.to_string())?;
    if descriptor.len() > 8192 {
        return Err("Native workload descriptor is too large".into());
    }
    serde_json::from_slice(&descriptor).map_err(|_| "Invalid native workload descriptor".into())
}

pub fn capture(description: &Path, bundle: &Path) -> Res<Point> {
    let workload = read_descriptor(description)?;
    let file = regular(bundle)?;
    let bytes = file.metadata().map_err(|e| e.to_string())?.len();
    let _engine = util::engine_lock()?;
    let gc = util::gc_lock(true)?;
    let mut repo = store::open_default()?;
    let point = ingest(&mut repo, workload, file, bytes, util::unix_now())?;
    finished(&mut repo, gc)?;
    Ok(point)
}

/// Takes a server's bundle from standard input while the server is still sending it, so the
/// backup server never needs room for a second copy. `ready` goes out once the store is open
/// and free, and only then does the console start the server reading.
pub fn capture_stream() -> Res<Point> {
    let _engine = util::engine_lock()?;
    let gc = util::gc_lock(true)?;
    let mut repo = store::open_default()?;
    println!("ready");
    io::stdout().flush().map_err(|e| e.to_string())?;
    let point = ingest_stream(
        &mut repo,
        io::stdin().lock(),
        Path::new(crate::paths::STATE_DIR),
        util::unix_now(),
    )?;
    finished(&mut repo, gc)?;
    Ok(point)
}

/// Retention, then the list of points. A site that takes only native backups has no other run
/// that would ever clean up. The point is already safe, so a cleanup that cannot run is left to
/// `gc.json`, which the console watches.
fn finished(repo: &mut Repo, shared: crate::operation_lock::OperationLock) -> Res<()> {
    drop(shared);
    let last = util::read_json(&Path::new(crate::paths::STATE_DIR).join("gc.json"));
    if cleanup_due(last.ok().flatten().as_ref(), util::unix_now())
        && let Err(e) = backup::apply_retention(repo)
    {
        util::log(&format!("retention after a native backup: {e}"));
    }
    let _gc = util::gc_lock(true)?;
    backup::write_state(repo, None)
}

/// Once a day is enough, and a VMware run that cleaned up today has done it already. Slightly
/// under a day, so a daily job that ends a minute earlier than yesterday still counts.
fn cleanup_due(last: Option<&serde_json::Value>, now: u64) -> bool {
    last.and_then(|gc| gc["last_finished"].as_str())
        .is_none_or(|finished| finished <= util::rfc3339(now.saturating_sub(20 * 3600)).as_str())
}

/// The bundle as the console sends it: pieces with their length in front, then an empty one.
/// Input that ends without the empty piece was cut off, however whole it looks.
struct Pieces<R> {
    input: R,
    left: u32,
    ended: bool,
}

impl<R: Read> Read for Pieces<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let cut = |_| io::Error::other("the server's data stopped before it was complete");
        if self.ended || buf.is_empty() {
            return Ok(0);
        }
        if self.left == 0 {
            let mut length = [0; 4];
            self.input.read_exact(&mut length).map_err(cut)?;
            self.left = u32::from_le_bytes(length);
            if self.left == 0 {
                self.ended = true;
                return Ok(0);
            }
        }
        let want = buf.len().min(self.left as usize);
        let n = self.input.read(&mut buf[..want])?;
        if n == 0 {
            return Err(cut(io::Error::other("")));
        }
        self.left -= n as u32;
        Ok(n)
    }
}

fn ingest_stream(repo: &mut Repo, input: impl Read, scratch: &Path, now: u64) -> Res<Point> {
    let mut pieces = Pieces {
        input,
        left: 0,
        ended: false,
    };
    let mut stats = IngestStats::default();
    let mut writer = repo.writer();
    let mut indexed = server::Indexing::new(&mut pieces, scratch)?;
    let bundle = match writer.ingest(BUNDLE, &mut indexed, &Cpu, &mut stats) {
        Ok(entry) => entry,
        Err(e) => {
            writer.abandon();
            return Err(e);
        }
    };
    let indexed = indexed.finish();
    let result = (|| {
        let (bundle_hash, list, archives) = indexed?;
        let mut body = Vec::new();
        pieces
            .input
            .take(RECEIPT_LIMIT + 1)
            .read_to_end(&mut body)
            .map_err(|e| e.to_string())?;
        if body.len() as u64 > RECEIPT_LIMIT {
            return Err("The server's backup receipt is too large".into());
        }
        let receipt: Receipt =
            serde_json::from_slice(&body).map_err(|_| "Invalid server backup receipt")?;
        if !receipt.workload.valid_capture()
            || receipt
                .workload
                .server
                .as_ref()
                .is_none_or(|s| s.filesystems.len() != archives)
        {
            return Err("The server's data does not match its backup receipt".into());
        }
        let mut list = HashInput {
            input: list,
            hash: blake3::Hasher::new(),
        };
        let index = writer.ingest(INDEX, &mut list, &Cpu, &mut stats)?;
        Ok(Snapshot {
            vm: receipt.workload.lineage.slot()?,
            run: util::stamp(now),
            time: util::rfc3339(now),
            meta: json!({
                "source_kind": "native",
                "native_workload": receipt.workload,
                "native_verified": true,
                "server_layout": receipt.layout,
                "blake3": {
                    (BUNDLE): bundle_hash,
                    (INDEX): list.hash.finalize().to_hex().to_string(),
                },
            }),
            files: vec![bundle, index],
        })
    })();
    match result {
        Ok(snapshot) => {
            commit(writer, &snapshot)?;
            committed(repo, &snapshot)
        }
        Err(e) => {
            writer.abandon();
            Err(e)
        }
    }
}

/// Reads every byte back out of the store before the point exists.
fn commit(writer: store::Writer<'_>, snapshot: &Snapshot) -> Res<()> {
    if writer.repo.list_snapshots()?.contains(&snapshot.name()) {
        writer.abandon();
        return Err("A recovery point for this workload already exists at this second".into());
    }
    writer.commit_checked(snapshot, |repo, snapshot| {
        snapshot.files.iter().try_for_each(|file| {
            backup::restore_checked(repo, snapshot, file, &mut io::sink()).map(|_| ())
        })
    })
}

fn committed(repo: &Repo, snapshot: &Snapshot) -> Res<Point> {
    let sealed = repo.load_snapshot(&snapshot.name())?;
    if sealed != *snapshot {
        return Err("Native manifest readback did not match".into());
    }
    point(&sealed).ok_or_else(|| "Native point readback did not match".into())
}

struct HashInput<R> {
    input: R,
    hash: blake3::Hasher,
}

impl<R: Read> Read for HashInput<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.input.read(buf)?;
        self.hash.update(&buf[..n]);
        Ok(n)
    }
}

pub(crate) fn ingest(
    repo: &mut Repo,
    workload: Workload,
    input: impl Read,
    bytes: u64,
    now: u64,
) -> Res<Point> {
    if !workload.valid_capture()
        || workload
            .origin
            .as_ref()
            .is_some_and(|o| o.captured as u64 > now)
    {
        return Err("Invalid native capture metadata".into());
    }
    let mut snapshot = Snapshot {
        vm: workload.lineage.slot()?,
        run: util::stamp(now),
        time: util::rfc3339(now),
        meta: json!({"source_kind":"native","native_workload":workload,"native_verified":true}),
        files: vec![],
    };
    // Read at most the initial length plus one byte so a growing stage can never
    // reach the manifest. Compare the complete digest with authenticated readback.
    let mut input = HashInput {
        input: input.take(bytes.saturating_add(1)),
        hash: blake3::Hasher::new(),
    };
    let mut stats = IngestStats::default();
    let mut writer = repo.writer();
    let entry = writer.ingest(BUNDLE, &mut input, &Cpu, &mut stats)?;
    if bytes == 0 || entry.size != bytes {
        writer.abandon();
        return Err("Native bundle size changed while reading".into());
    }
    snapshot.files.push(entry);
    snapshot.meta["blake3"] = json!({(BUNDLE):input.hash.finalize().to_hex().to_string()});
    commit(writer, &snapshot)?;
    committed(repo, &snapshot)
}

pub fn point(snapshot: &Snapshot) -> Option<Point> {
    if snapshot.meta["source_kind"] != "native" || snapshot.meta["native_verified"] != true {
        return None;
    }
    let workload: Workload =
        serde_json::from_value(snapshot.meta["native_workload"].clone()).ok()?;
    let file = match snapshot.files.as_slice() {
        [file] if workload.server.is_none() => file,
        [file, index]
            if workload.server.is_some()
                && index.name == INDEX
                && snapshot.meta["blake3"][INDEX]
                    .as_str()
                    .is_some_and(|v| blake3::Hash::from_hex(v).is_ok()) =>
        {
            file
        }
        _ => return None,
    };
    if !workload.valid_capture()
        || workload.lineage.slot().ok()? != snapshot.vm
        || file.name != BUNDLE
        || file.size == 0
        || snapshot.meta["blake3"][BUNDLE]
            .as_str()
            .is_none_or(|v| blake3::Hash::from_hex(v).is_err())
    {
        return None;
    }
    Some(Point {
        snapshot: snapshot.name(),
        time: snapshot.time.clone(),
        bytes: file.size,
        workload,
    })
}

fn read(repo: &Repo, name: &str, out: &mut dyn Write) -> Res<Point> {
    if split_name(name).is_none() {
        return Err("Invalid recovery point".into());
    }
    let snapshot = repo.load_snapshot(name)?;
    let point = point(&snapshot)
        .filter(|p| p.snapshot == name)
        .ok_or("Expected a verified native workload point")?;
    backup::restore_checked(repo, &snapshot, &snapshot.files[0], out)?;
    for file in &snapshot.files[1..] {
        backup::restore_checked(repo, &snapshot, file, &mut io::sink())?;
    }
    Ok(point)
}

pub fn restore(name: &str, output: Option<&Path>) -> Res<Point> {
    let _gc = util::gc_lock(true)?;
    let repo = store::open_default()?;
    let Some(path) = output else {
        return read(&repo, name, &mut io::sink());
    };
    let mut file = OpenOptions::new()
        .write(true)
        .mode(0o600)
        .create_new(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    let result = read(&repo, name, &mut file).and_then(|p| {
        file.sync_all().map_err(|e| e.to_string())?;
        Ok(p)
    });
    if result.is_err() {
        let _ = std::fs::remove_file(path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{native_point::Lineage, testdir::TempDir};

    #[test]
    fn native_inputs_are_regular_bounded_and_read_to_eof() -> io::Result<()> {
        let tmp = TempDir::new("native-input");
        let desc = tmp.0.join("workload.json");
        let link = tmp.0.join("link");
        std::fs::write(&desc, [])?;
        assert!(regular(&desc).is_err());
        assert!(regular(&tmp.0).is_err());
        let w = workload("source", "guest", "Guest");
        let mut data = serde_json::to_vec(&w)?;
        data.resize(8192, b' ');
        std::fs::write(&desc, &data)?;
        assert_eq!(read_descriptor(&desc).unwrap(), w);
        std::os::unix::fs::symlink(&desc, &link)?;
        assert!(regular(&link).is_err());
        data.push(b' ');
        std::fs::write(&desc, data)?;
        assert_eq!(
            read_descriptor(&desc).unwrap_err(),
            "Native workload descriptor is too large"
        );
        let mut reader = HashInput {
            input: &b"hi"[..],
            hash: blake3::Hasher::new(),
        };
        let mut buf = [0; 4];
        assert_eq!(reader.read(&mut buf)?, 2);
        assert_eq!(reader.read(&mut buf)?, 0);
        assert_eq!(reader.hash.finalize(), blake3::hash(b"hi"));
        Ok(())
    }

    #[test]
    fn cleanup_runs_once_a_day_whoever_ran_it_last() {
        let now = 1_800_000_000;
        let at = |t| json!({"last_finished": util::rfc3339(t)});
        assert!(cleanup_due(None, now));
        assert!(cleanup_due(Some(&json!({"last_finished": null})), now));
        assert!(cleanup_due(Some(&at(now - 23 * 3600)), now));
        assert!(!cleanup_due(Some(&at(now - 3600)), now));
        assert!(!cleanup_due(Some(&at(now)), now));
    }

    fn workload(source: &str, identity: &str, name: &str) -> Workload {
        Workload {
            lineage: Lineage {
                platform: "proxmox".into(),
                source: source.into(),
                instance: Some("cluster-a".into()),
                object: "qemu:310".into(),
                identity: identity.into(),
            },
            name: name.into(),
            label: "PVE site".into(),
            consistency: None,
            coordinated_storage: None,
            origin: None,
            server: None,
        }
    }

    #[test]
    fn coordinated_storage_point_verifies_one_bundle_with_consistency_and_all_drivers() -> Res<()> {
        use crate::native_point::{Consistency, CoordinatedStorage, StorageDriver};
        let root = TempDir::new("coordinated-point");
        Repo::init(&root.0, &[42; 32], 1 << 20, 8 << 20)?;
        let mut repo = Repo::open(&root.0, &[42; 32])?;
        let mut vm = workload("site-a", "qemu-uid-1", "Mixed storage VM");
        let slot = vm.lineage.slot()?;
        vm.coordinated_storage = Some(CoordinatedStorage {
            disks: 3,
            drivers: [
                StorageDriver::CephRbd,
                StorageDriver::LvmThin,
                StorageDriver::Zfs,
            ]
            .into(),
        });
        let bytes = b"guest configuration and all three disk streams";
        assert!(ingest(&mut repo, vm.clone(), &bytes[..], bytes.len() as u64, 100).is_err());
        vm.consistency = Some(Consistency::Quiesced);
        let saved = ingest(&mut repo, vm.clone(), &bytes[..], bytes.len() as u64, 100)?;
        let mut output = Vec::new();
        assert_eq!(read(&repo, &saved.snapshot, &mut output)?, saved);
        assert_eq!(output, bytes);
        assert_eq!(saved.workload, vm);
        let mut manifest = repo.load_snapshot(&saved.snapshot)?;
        assert_eq!(manifest.vm, slot);
        assert_eq!(manifest.files.len(), 1);
        manifest.meta["native_workload"]["coordinated_storage"]["disks"] = json!(2);
        assert!(point(&manifest).is_none());
        Ok(())
    }

    #[test]
    fn native_point_reopens_and_checks_lineage_and_complete_bytes() -> Res<()> {
        let root = TempDir::new("native-point");
        Repo::init(&root.0, &[42; 32], 1 << 20, 8 << 20)?;
        let mut repo = Repo::open(&root.0, &[42; 32])?;
        let a = workload("site-a", "qemu-uid-1", "Fixture");
        let b = workload("site-b", "qemu-uid-1", "Fixture");
        let replaced = workload("site-a", "qemu-uid-2", "Fixture");
        let renamed = workload("site-a", "qemu-uid-1", "Renamed");
        assert_ne!(a.lineage.slot()?, b.lineage.slot()?);
        assert_ne!(a.lineage.slot()?, replaced.lineage.slot()?);
        assert_eq!(a.lineage.slot()?, renamed.lineage.slot()?);
        let bytes = b"this file contains provider configuration and data";
        assert!(ingest(&mut repo, a.clone(), &bytes[..], 8, 100).is_err());
        assert!(repo.list_snapshots()?.is_empty());
        let saved = ingest(&mut repo, a.clone(), &bytes[..], bytes.len() as u64, 100)?;
        let mut out = Vec::new();
        let repo = Repo::open(&root.0, &[42; 32])?;
        assert_eq!(read(&repo, &saved.snapshot, &mut out)?, saved);
        assert_eq!(out, bytes);
        let mut sealed = repo.load_snapshot(&saved.snapshot)?;
        assert_eq!(point(&sealed), Some(saved.clone()));
        for case in 0..7 {
            let mut bad = sealed.clone();
            match case {
                0 => bad.vm = b.lineage.slot()?,
                1 => bad.files[0].name = "other".into(),
                2 => bad.files[0].size = 0,
                3 => bad.meta["blake3"][BUNDLE] = json!("g".repeat(64)),
                4 => bad.meta["blake3"][BUNDLE] = json!("0".repeat(63)),
                5 => bad.meta["source_kind"] = json!("storage"),
                _ => bad.meta["native_verified"] = json!(false),
            }
            assert!(point(&bad).is_none(), "invalid point case {case}");
        }
        sealed.meta["blake3"][BUNDLE] = json!("0".repeat(64));
        repo.replace_fixture_snapshot(&sealed)?;
        assert!(read(&repo, &saved.snapshot, &mut io::sink()).is_err());
        sealed.meta["native_verified"] = json!(false);
        assert!(point(&sealed).is_none());
        Ok(())
    }
}
