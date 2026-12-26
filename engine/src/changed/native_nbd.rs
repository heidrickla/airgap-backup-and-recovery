//! Store a Virtuozzo export as a complete encrypted recovery point.

use super::{Delta, Repo, Snapshot, Source, disk_manifest, ingest_point, nbd, prior};
use crate::{
    openstack_volume,
    util::{self, Res},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::SocketAddr,
};

pub(crate) const KIND: &str = "virtuozzo-nbd";

pub(crate) fn image_digest(file: &std::path::Path, size: u64) -> Res<String> {
    let mut image = super::qemu::Image::open(file, None)?;
    if image.size != size {
        return Err("Virtuozzo's exported recovery image has an unexpected disk size.".into());
    }
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    let mut data = vec![0; 1 << 20];
    let mut offset = 0;
    while offset < size {
        let length = (size - offset).min(data.len() as u64) as usize;
        image.read(offset, &mut data[..length])?;
        digest.update(&data[..length]);
        offset += length as u64;
    }
    image.finish()?;
    Ok(crate::store::crypto::to_hex(digest.finish().as_ref()))
}

pub(crate) struct VolumeCapture {
    repo: Repo,
    target: Snapshot,
    known: BTreeMap<String, String>,
    _engine: crate::operation_lock::OperationLock,
    _gc: crate::operation_lock::OperationLock,
}

pub(crate) struct Export<'a> {
    pub address: SocketAddr,
    pub name: &'a str,
    pub size: u64,
    pub checkpoint: Option<&'a str>,
    pub baseline: Option<&'a str>,
}

impl VolumeCapture {
    pub(crate) fn open(profile: &openstack_volume::Source, registration: &str) -> Res<Self> {
        let engine = util::engine_lock()?;
        let gc = util::gc_lock(true)?;
        let repo = crate::store::open_default()?;
        let mut target = disk_manifest(&repo, profile.slot(registration), KIND)?;
        target.meta["openstack"] = profile.lineage(registration);
        let known = checkpoints(&repo, &target)?;
        Ok(Self {
            repo,
            target,
            known,
            _engine: engine,
            _gc: gc,
        })
    }

    pub(crate) fn owns(&self, checkpoint: &str) -> bool {
        self.known.contains_key(checkpoint)
    }

    pub(crate) fn capture(
        mut self,
        ssh_alias: &str,
        point: &Export<'_>,
        recheck: impl FnOnce() -> Res<()>,
    ) -> Res<Value> {
        let connect = |context: Option<&str>| -> Res<_> {
            let mut tunnel = nbd::Tunnel::connect(ssh_alias, point.address).map_err(
                |_| "Cannot reach the Virtuozzo export through the registered SSH alias.",
            )?;
            nbd::hello(&mut tunnel.stream).map_err(|_| "Virtuozzo NBD handshake failed.")?;
            let id = nbd::export(&mut tunnel.stream, point.size, point.name, context).map_err(
                |_| "The frozen NBD export did not confirm size, access or requested context.",
            )?;
            Ok((tunnel, id))
        };
        let delta = point.baseline.and_then(|baseline| {
            let prior_name = self.known.remove(baseline)?;
            let prior = super::optional(prior(&self.repo, &prior_name, &self.target.vm, KIND))?;
            let context = format!("qemu:dirty-bitmap:{baseline}");
            super::optional(connect(Some(&context)).and_then(|(mut tunnel, id)| {
                let id = id.ok_or("Virtuozzo did not offer the checkpoint's bitmap context.")?;
                let ranges = nbd::dirty_ranges(&mut tunnel.stream, id, point.size)
                    .map_err(|_| "Virtuozzo returned an incomplete checkpoint bitmap.")?;
                Ok((tunnel, (prior, ranges)))
            }))
        });
        let (mut tunnel, delta) = match delta {
            Some((tunnel, delta)) => (tunnel, Some(delta)),
            None => (connect(None)?.0, None),
        };
        let result = save(
            &mut self.repo,
            self.target,
            &mut tunnel.stream,
            point,
            delta,
            recheck,
        )?;
        crate::backup::write_state(&self.repo, None).map_err(|e| {
            format!(
                "Recovery point {} was verified. The Console index update failed: {e}",
                result["snapshot"]
            )
        })?;
        Ok(result)
    }
}

fn checkpoints(repo: &Repo, target: &Snapshot) -> Res<BTreeMap<String, String>> {
    let mut known = BTreeMap::new();
    for name in repo.list_snapshots()? {
        if !crate::store::snapshot::split_name(&name).is_some_and(|(_, slot)| slot == target.vm) {
            continue;
        }
        let Some(point) = super::optional(prior(repo, &name, &target.vm, KIND)) else {
            continue;
        };
        if point.meta["openstack"] != target.meta["openstack"] {
            continue;
        }
        if let Some(id) = point.meta["checkpoint"]
            .as_str()
            .filter(|id| openstack_volume::uuid(id))
        {
            known.insert(id.to_owned(), name);
        }
    }
    Ok(known)
}

fn save(
    repo: &mut Repo,
    mut manifest: Snapshot,
    stream: &mut (impl Read + Write),
    export: &Export<'_>,
    delta: Option<Delta>,
    recheck: impl FnOnce() -> Res<()>,
) -> Res<Value> {
    manifest.meta["consistency"] = json!("crash-consistent");
    manifest.meta["checkpoint"] = json!(export.checkpoint);
    let mut result = ingest_point(repo, manifest, Disk { stream, recheck }, export.size, delta)?;
    result["checkpoint"] = json!(export.checkpoint);
    Ok(result)
}

struct Disk<'a, T, F> {
    stream: &'a mut T,
    recheck: F,
}

impl<T: Read + Write, F: FnOnce() -> Res<()>> Source for Disk<'_, T, F> {
    fn read(&mut self, offset: u64, output: &mut [u8]) -> Res<()> {
        nbd::read_data(self.stream, offset, output)
            .map_err(|_| "Read from the frozen Virtuozzo export failed.".into())
    }

    fn finish(self) -> Res<()> {
        (self.recheck)()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{changed::qemu::Server, testdir::TempDir, vadp::BLOCK};
    use std::process::Command;

    const BASE: &str = "abbbbbbb-1111-2222-3333-bbbbbbbbbbbb";
    const NEXT: &str = "cbbbbbbb-1111-2222-3333-bbbbbbbbbbbb";
    const EXPORT: &str = "vda-nova-snapshot";

    fn qemu(tool: &str, args: &[&str], disk: &std::path::Path) {
        let status = Command::new(tool).args(args).arg(disk).status().unwrap();
        assert!(status.success(), "{tool} {args:?}: {status}");
    }

    #[test]
    #[ignore = "requires qemu-img, qemu-io and qemu-nbd"]
    fn nbd_delta_reads_changed_and_discarded_blocks_and_restores_without_base() -> Res<()> {
        let t = TempDir::new("virt-exports");
        let path = t.join("source.qcow2");
        let repo_path = t.join("encrypted");
        let size = BLOCK * 4;
        qemu(
            "qemu-img",
            &["create", "-f", "qcow2", "-o", &format!("size={size}")],
            &path,
        );
        qemu(
            "qemu-io",
            &["-f", "qcow2", "-c", &format!("write -P 90 0 {size}")],
            &path,
        );
        assert!(
            Command::new("qemu-img")
                .args(["bitmap", "--add", "-f", "qcow2"])
                .arg(&path)
                .arg(BASE)
                .status()
                .unwrap()
                .success()
        );
        Repo::init(&repo_path, &[41; 32], 1 << 20, 8 << 20)?;
        let mut repo = Repo::open(&repo_path, &[41; 32])?;
        let opts = format!(
            "driver=qcow2,file.driver=file,file.filename={}",
            path.display()
        );
        let manifest = |timestamp| Snapshot {
            vm: "openstack-fixture".into(),
            run: util::stamp(timestamp),
            time: util::rfc3339(timestamp),
            meta: json!({"source_kind":KIND,"openstack":{"volume":"fixed"}}),
            files: Vec::new(),
        };
        let first = manifest(1);
        let second = manifest(2);
        let address = "192.0.2.5:50000".parse().unwrap();
        {
            let (_server, mut stream) = Server::open(&opts, None, Some(EXPORT)).unwrap();
            nbd::hello(&mut stream).unwrap();
            assert_eq!(nbd::export(&mut stream, size, EXPORT, None).unwrap(), None);
            let point = Export {
                address,
                name: EXPORT,
                size,
                checkpoint: Some(BASE),
                baseline: None,
            };
            let report = save(&mut repo, first.clone(), &mut stream, &point, None, || {
                Ok(())
            })?;
            assert_eq!(report["read_bytes"], size);
        }
        qemu(
            "qemu-io",
            &[
                "-f",
                "qcow2",
                "-c",
                &format!("write -z -u {BLOCK} {BLOCK}"),
                "-c",
                &format!("write -P 17 {} {BLOCK}", BLOCK * 3),
            ],
            &path,
        );
        {
            let (_server, mut stream) = Server::open(&opts, Some(BASE), Some(EXPORT)).unwrap();
            nbd::hello(&mut stream).unwrap();
            let context = nbd::export(
                &mut stream,
                size,
                EXPORT,
                Some(&format!("qemu:dirty-bitmap:{BASE}")),
            )
            .unwrap()
            .unwrap();
            let changes = nbd::dirty_ranges(&mut stream, context, size).unwrap();
            assert_eq!(changes, [(BLOCK, BLOCK), (BLOCK * 3, BLOCK)]);
            let base = prior(&repo, &first.name(), &first.vm, KIND)?;
            let point = Export {
                address,
                name: EXPORT,
                size,
                checkpoint: Some(NEXT),
                baseline: Some(BASE),
            };
            let report = save(
                &mut repo,
                second.clone(),
                &mut stream,
                &point,
                Some((base, changes)),
                || Ok(()),
            )?;
            assert_eq!(report["read_bytes"], 2 * BLOCK);
            assert_eq!(report["reused_bytes"], 2 * BLOCK);
        }
        repo.delete_snapshot(&first.name())?;
        let saved = repo.load_snapshot(&second.name())?;
        let mut restored = Vec::new();
        repo.restore_file(saved.file("disk.raw").unwrap(), &mut restored)?;
        assert_eq!(restored.len() as u64, size);
        let (blocks, _) = restored.as_chunks::<{ BLOCK as usize }>();
        for (read, value) in blocks.iter().zip([90, 0, 90, 17]) {
            assert!(read.iter().all(|byte| *byte == value));
        }
        assert!(Repo::open(&repo_path, &[42; 32]).is_err());
        assert_eq!(
            image_digest(&path, size)?,
            crate::store::crypto::to_hex(
                ring::digest::digest(&ring::digest::SHA256, &restored).as_ref()
            )
        );
        Ok(())
    }
}
