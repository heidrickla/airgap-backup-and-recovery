//! A native provider bundle is an opaque file in the encrypted primary repository.
use crate::{
    backup,
    hash::Cpu,
    native_point::{BUNDLE, Point, Workload},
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
    let _gc = util::gc_lock(true)?;
    let mut repo = store::open_default()?;
    let point = ingest(&mut repo, workload, file, bytes, util::unix_now())?;
    backup::write_state(&repo, None)?;
    Ok(point)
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

fn ingest(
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
    if repo.list_snapshots()?.contains(&snapshot.name()) {
        return Err("A recovery point for this workload already exists at this second".into());
    }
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
    writer.commit_checked(&snapshot, |repo, snapshot| {
        backup::restore_checked(repo, snapshot, &snapshot.files[0], &mut io::sink()).map(|_| ())
    })?;
    let sealed = repo.load_snapshot(&snapshot.name())?;
    if sealed != snapshot {
        return Err("Native manifest readback did not match".into());
    }
    point(&sealed).ok_or_else(|| "Native point readback did not match".into())
}

pub fn point(snapshot: &Snapshot) -> Option<Point> {
    if snapshot.meta["source_kind"] != "native" || snapshot.meta["native_verified"] != true {
        return None;
    }
    let workload: Workload =
        serde_json::from_value(snapshot.meta["native_workload"].clone()).ok()?;
    let [file] = snapshot.files.as_slice() else {
        return None;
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
