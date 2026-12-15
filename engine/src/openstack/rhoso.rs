use super::{Api, Res, Source, Value, Wait, field_uuid, http::Client, json, volume, wait_volume};
use crate::{
    changed,
    store::{self, Repo, crypto::to_hex, snapshot::FileEntry},
    util,
};
use ring::digest::{Context, SHA256, SHA512};
use std::io::{self, Cursor, Read};

const GIB: u64 = 1 << 30;

pub(super) fn run(
    api: &Client<'_>,
    registration: &str,
    source: &Source,
    op: &str,
    point: Option<&str>,
    label: &str,
    wait: &Wait,
) -> Res<Value> {
    match (op, point) {
        ("backup", None) => {
            let (id, size) = snapshot(api, source, &source.volume, label, wait)?;
            changed::native::capture_openstack(source, registration, &id, size)
        }
        ("status" | "restore", Some(point)) => local_point(
            api,
            (source, registration),
            point,
            (op == "restore").then_some(label),
            wait,
        ),
        _ => Err("Invalid RHOSO volume request.".into()),
    }
}

pub(super) fn local_point(
    api: &Client<'_>,
    (source, registration): (&Source, &str),
    point: &str,
    restore_label: Option<&str>,
    wait: &Wait,
) -> Res<Value> {
    let _pin = util::gc_lock(true)?;
    let repo = store::open_default()?;
    let snapshot = repo.load_snapshot(point)?;
    let kind = match source.driver {
        crate::openstack_volume::Driver::RhosoRbd => "openstack-rbd",
        crate::openstack_volume::Driver::VirtuozzoNative => changed::native_nbd::KIND,
        _ => return Err("This registration keeps its backup in Cinder.".into()),
    };
    if snapshot.meta["source_kind"] != kind
        || snapshot.meta["openstack"] != source.lineage(registration)
        || snapshot.vm != source.slot(registration)
    {
        return Err("This recovery point belongs to a different Cinder volume or project.".into());
    }
    let disk = snapshot
        .file("disk.raw")
        .ok_or("Recovery point has no disk image.")?;
    if let Some(label) = restore_label {
        let mut stream = VerifiedDisk::new(&repo, disk)?;
        return restore(api, source, label, point, &mut stream, wait);
    }
    Ok(
        json!({"snapshot":point,"cinder_snapshot":snapshot.meta["cinder_snapshot"],
        "checkpoint":snapshot.meta["checkpoint"],"read_bytes":snapshot.meta["read_bytes"],
        "reused_bytes":snapshot.meta["reused_bytes"],"disk_bytes":disk.size}),
    )
}

pub(super) fn snapshot(
    api: &impl Api,
    source: &Source,
    volume_id: &str,
    label: &str,
    wait: &Wait,
) -> Res<(String, u64)> {
    let original = volume(api, source, volume_id)?;
    if original["encrypted"] != false {
        return Err(
            "Direct RBD capture requires a Cinder volume confirmed to be unencrypted.".into(),
        );
    }
    let size = original["size"]
        .as_u64()
        .and_then(|gib| gib.checked_mul(GIB))
        .ok_or("Cinder volume size is unavailable.")?;
    let force = match original["status"].as_str() {
        Some("available") => false,
        Some("in-use") if volume_id == source.volume => true,
        _ => return Err("The Cinder volume is not accessible for a snapshot.".into()),
    };
    let created = api.cinder(
        "POST",
        "snapshots",
        Some(&json!({"snapshot":{
            "name":label,"volume_id":volume_id,"force":force
        }})),
    )?;
    let id = field_uuid(&created["snapshot"], "id")?;
    eprintln!("Cinder accepted snapshot {id}.");
    wait.until(
        &id,
        || {
            let answer = api.cinder("GET", &format!("snapshots/{id}"), None)?;
            let row = &answer["snapshot"];
            super::owner(row, &source.project)?;
            if row["id"] != id
                || row["volume_id"] != volume_id
                || row["name"] != label
                || row["size"].as_u64() != Some(size / GIB)
            {
                return Err(
                    "Cinder snapshot does not match the registered volume and size.".into(),
                );
            }
            Ok(row.clone())
        },
        |row| match row["status"].as_str() {
            Some("available") => Ok(true),
            Some("creating") => Ok(false),
            _ => Err(format!("Cinder snapshot {id} is unavailable.")),
        },
    )?;
    Ok((id, size))
}

trait Images: Api {
    fn image(&self, method: &str, path: &str, body: Option<&Value>) -> Res<Value>;
    fn upload(&self, id: &str, reader: &mut dyn Read, size: u64) -> Res<()>;
    fn readback(&self, volume: &str, label: &str, size: u64, wait: &Wait) -> Res<(String, String)>;
}

impl Images for Client<'_> {
    fn image(&self, method: &str, path: &str, body: Option<&Value>) -> Res<Value> {
        self.glance(method, path, body)
    }

    fn upload(&self, id: &str, reader: &mut dyn Read, size: u64) -> Res<()> {
        self.upload_image(id, reader, size)
    }

    fn readback(&self, volume: &str, label: &str, size: u64, wait: &Wait) -> Res<(String, String)> {
        if self.source().driver == crate::openstack_volume::Driver::VirtuozzoNative {
            return super::virtuozzo::readback(self, volume, label, size, wait);
        }
        let (id, actual) = snapshot(
            self,
            self.source(),
            volume,
            &format!("{label} readback"),
            wait,
        )?;
        if actual != size {
            return Err("The restored Cinder volume has an unexpected size.".into());
        }
        let digest = changed::native::openstack_readback(self.source(), volume, &id, |file| {
            disk_digest(file, size)
        })?;
        Ok((id, digest))
    }
}

fn disk_digest(input: impl Read, size: u64) -> Res<String> {
    let mut source = input.take(size.saturating_add(1));
    let mut buffer = vec![0; 1 << 20];
    let mut digest = Context::new(&SHA256);
    let mut read = 0_u64;
    loop {
        let n = source
            .read(&mut buffer)
            .map_err(|_| "Unable to read the restored volume.")?;
        if n == 0 {
            break;
        }
        read += n as u64;
        digest.update(&buffer[..n]);
    }
    if read != size {
        return Err("The restored RBD volume size differs from the selected point.".into());
    }
    Ok(to_hex(digest.finish().as_ref()))
}

fn restore(
    api: &impl Images,
    source: &Source,
    label: &str,
    point: &str,
    stream: &mut VerifiedDisk<'_>,
    wait: &Wait,
) -> Res<Value> {
    let bytes = stream.disk.size;
    let size_gib = bytes.div_ceil(GIB);
    let image = api.image(
        "POST",
        "images",
        Some(&json!({
            "name":label,"disk_format":"raw","container_format":"bare",
            "visibility":"private","min_disk":size_gib,
        })),
    )?;
    let image_id = field_uuid(&image, "id")?;
    if image["owner"] != source.project
        || image["visibility"] != "private"
        || image["status"] != "queued"
    {
        return Err(format!(
            "Glance image {image_id} did not confirm a private, empty staging image in the registered project."
        ));
    }
    eprintln!("Glance reserved private restore image {image_id}.");
    api.upload(&image_id, stream, bytes)?;
    if stream.transferred != bytes {
        return Err("Glance did not consume the complete verified disk stream.".into());
    }
    let image = wait.until(
        &image_id,
        || api.image("GET", &format!("images/{image_id}"), None),
        |image| {
            if image["id"] != image_id
                || image["owner"] != source.project
                || image["visibility"] != "private"
            {
                return Err("Glance restore image identity or privacy changed.".into());
            }
            match image["status"].as_str() {
                Some("active") => Ok(true),
                Some("queued" | "saving" | "importing") => Ok(false),
                _ => Err(format!("Glance image {image_id} is unavailable.")),
            }
        },
    )?;
    let digest = match image["os_hash_algo"].as_str() {
        Some("sha256") => stream.sha256.clone().finish(),
        Some("sha512") => stream.sha512.clone().finish(),
        _ => return Err("Glance did not report an established content hash algorithm.".into()),
    };
    if image["size"].as_u64() != Some(bytes) || image["os_hash_value"] != to_hex(digest.as_ref()) {
        return Err(format!(
            "Glance image {image_id} does not match the verified recovery bytes."
        ));
    }
    let created = api.cinder(
        "POST",
        "volumes",
        Some(&json!({"volume":{
           "name":label,"imageRef":image_id,"size":size_gib,"volume_type":source.restore_type
        }})),
    )?;
    let id = field_uuid(&created["volume"], "id")?;
    if id == source.volume {
        return Err(
            "Provider returned the original volume instead of a new recovery volume.".into(),
        );
    }
    eprintln!("Cinder accepted restore to new volume {id}.");
    let restored = wait_volume(api, source, &id, label, size_gib, wait)?;
    if restored["volume_image_metadata"]["image_id"] != image_id {
        return Err(format!(
            "Cinder did not confirm image {image_id} as the source for restored volume {id}."
        ));
    }
    let (readback, readback_digest) = api.readback(&id, label, bytes, wait)?;
    if readback_digest != to_hex(stream.sha256.clone().finish().as_ref()) {
        return Err(format!(
            "Restored Cinder volume {id} failed byte-for-byte verification."
        ));
    }
    wait_volume(api, source, &id, label, size_gib, wait)?;
    Ok(
        json!({"snapshot":point,"restored_volume":id,"glance_image":image_id,
        "readback_snapshot":readback,"verified_bytes":bytes,
        "verification":"SHA-256 of the new Cinder volume matches the authenticated recovery point"}),
    )
}

struct VerifiedDisk<'a> {
    repo: &'a Repo,
    disk: &'a FileEntry,
    next: usize,
    buffer: Cursor<Vec<u8>>,
    transferred: u64,
    sha256: Context,
    sha512: Context,
}

impl<'a> VerifiedDisk<'a> {
    fn new(repo: &'a Repo, disk: &'a FileEntry) -> Res<Self> {
        if disk.size == 0
            || disk.chunks.iter().map(|(_, n)| u64::from(*n)).sum::<u64>() != disk.size
        {
            return Err("Recovery disk has inconsistent chunk geometry.".into());
        }
        Ok(Self {
            repo,
            disk,
            next: 0,
            buffer: Cursor::new(Vec::new()),
            transferred: 0,
            sha256: Context::new(&SHA256),
            sha512: Context::new(&SHA512),
        })
    }
}

impl Read for VerifiedDisk<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        if self.buffer.position() == self.buffer.get_ref().len() as u64 {
            let Some((id, len)) = self.disk.chunks.get(self.next) else {
                return Ok(0);
            };
            let data = self.repo.read_chunk(id).map_err(io::Error::other)?;
            if data.len() != *len as usize {
                return Err(io::Error::other("Recovery disk chunk is the wrong size"));
            }
            self.buffer = Cursor::new(data);
            self.next += 1;
        }
        let read = self.buffer.read(output)?;
        self.transferred += read as u64;
        self.sha256.update(&output[..read]);
        self.sha512.update(&output[..read]);
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        hash::Cpu,
        openstack::{
            Driver,
            tests::{BACKUP, Cinder, LABEL, NEW, ORIGINAL, PROJECT, get, immediate, post, source},
        },
        store::IngestStats,
        testdir::TempDir,
    };
    use std::cell::RefCell;

    const IMAGE: &str = "dddddddd-1111-2222-3333-dddddddddddd";

    #[test]
    fn cinder_snapshot_must_match_enrolled_volume_and_project() {
        let source = source(Driver::RhosoRbd);
        for project in [PROJECT, NEW] {
            let cinder = Cinder::new([
                get(
                    format!("volumes/{ORIGINAL}"),
                    json!({"volume":{"id":ORIGINAL,
                    "status":"in-use","size":3,"encrypted":false,"project_id":PROJECT}}),
                ),
                post(
                    "snapshots",
                    json!({"snapshot":{"name":LABEL,"volume_id":ORIGINAL,"force":true}}),
                    json!({"snapshot":{"id":BACKUP}}),
                ),
                get(
                    format!("snapshots/{BACKUP}"),
                    json!({"snapshot":{"id":BACKUP,"volume_id":ORIGINAL,
                    "name":LABEL,"size":3,"status":"available","os-extended-snapshot-attributes:project_id":project}}),
                ),
            ]);
            let result = snapshot(&cinder, &source, ORIGINAL, LABEL, &immediate());
            assert_eq!(
                result.ok(),
                (project == PROJECT).then_some((BACKUP.into(), 3 * GIB))
            );
            cinder.done();
        }
    }

    struct RestoreFixture {
        cinder: Cinder,
        staged: RefCell<Vec<u8>>,
        wrong_glance_hash: bool,
        wrong_target_hash: bool,
    }

    impl Api for RestoreFixture {
        fn cinder(&self, method: &str, path: &str, body: Option<&Value>) -> Res<Value> {
            self.cinder.cinder(method, path, body)
        }
    }

    impl Images for RestoreFixture {
        fn image(&self, method: &str, path: &str, body: Option<&Value>) -> Res<Value> {
            match (method, path) {
                ("POST", "images") => {
                    assert_eq!(
                        body,
                        Some(&json!({"name":LABEL,"disk_format":"raw",
                        "container_format":"bare","visibility":"private","min_disk":1}))
                    );
                    Ok(json!({"id":IMAGE,"owner":PROJECT,"visibility":"private","status":"queued"}))
                }
                ("GET", path) if path == format!("images/{IMAGE}") => {
                    let bytes = self.staged.borrow();
                    let digest = disk_digest(bytes.as_slice(), bytes.len() as u64)?;
                    Ok(
                        json!({"id":IMAGE,"owner":PROJECT,"visibility":"private","status":"active",
                        "os_hash_algo":"sha256","os_hash_value":if self.wrong_glance_hash {String::new()} else {digest},
                        "size":bytes.len()}),
                    )
                }
                _ => panic!("Unexpected Glance request: {method} {path}"),
            }
        }

        fn upload(&self, id: &str, reader: &mut dyn Read, size: u64) -> Res<()> {
            assert_eq!(id, IMAGE);
            let mut data = self.staged.borrow_mut();
            reader.read_to_end(&mut data).unwrap();
            assert_eq!(data.len() as u64, size);
            Ok(())
        }

        fn readback(
            &self,
            volume: &str,
            label: &str,
            size: u64,
            _: &Wait,
        ) -> Res<(String, String)> {
            assert_eq!((volume, label), (NEW, LABEL));
            let mut readback = self.staged.borrow().clone();
            if self.wrong_target_hash {
                readback[0] ^= 0xff;
            }
            Ok((BACKUP.into(), disk_digest(readback.as_slice(), size)?))
        }
    }

    #[test]
    fn restore_authenticates_stored_chunks_and_checks_glance_and_cinder_bytes() -> Res<()> {
        let dir = TempDir::new("rhoso-restore");
        Repo::init(&dir.0, &[4; 32], 1 << 20, 8 << 20)?;
        let mut repo = Repo::open(&dir.0, &[4; 32])?;
        let disk_bytes = [
            vec![0; 1500],
            (0..1000).map(|n| (n % 0x100) as u8).collect(),
        ];
        let size = disk_bytes.iter().map(|bytes| bytes.len() as u64).sum();
        let mut writer = repo.writer();
        let chunks = writer
            .put_blocks(&disk_bytes, &Cpu, &mut IngestStats::default())?
            .into_iter()
            .zip(disk_bytes.iter().map(|bytes| bytes.len() as u32))
            .collect();
        let disk = FileEntry {
            name: "disk.raw".into(),
            size,
            chunks,
        };
        writer.commit(&store::snapshot::Snapshot {
            vm: "openstack-test".into(),
            run: util::stamp(1),
            time: util::rfc3339(1),
            files: vec![disk.clone()],
            meta: json!({}),
        })?;
        let source = source(Driver::RhosoRbd);
        let new_volume = || {
            json!({"volume":{"id":NEW,"name":LABEL,"size":1,"status":"available",
            "attachments":[],"project_id":PROJECT,"volume_image_metadata":{"image_id":IMAGE}}})
        };
        for (glance, target) in [(false, false), (true, false), (false, true)] {
            let mut requests = Vec::new();
            if !glance {
                requests.push(post(
                    "volumes",
                    json!({"volume":{"name":LABEL,"imageRef":IMAGE,
                    "size":1,"volume_type":"default"}}),
                    json!({"volume":{"id":NEW}}),
                ));
                requests.push(get(format!("volumes/{NEW}"), new_volume()));
                if !target {
                    requests.push(get(format!("volumes/{NEW}"), new_volume()));
                }
            }
            let provider = RestoreFixture {
                cinder: Cinder::new(requests),
                staged: RefCell::new(Vec::new()),
                wrong_glance_hash: glance,
                wrong_target_hash: target,
            };
            let mut stream = VerifiedDisk::new(&repo, &disk)?;
            let result = restore(
                &provider,
                &source,
                LABEL,
                "point",
                &mut stream,
                &immediate(),
            );
            provider.cinder.done();
            assert_eq!(*provider.staged.borrow(), disk_bytes.concat());
            assert_eq!(
                result.map(|receipt| receipt["verified_bytes"].as_u64()),
                if glance {
                    Err(format!(
                        "Glance image {IMAGE} does not match the verified recovery bytes."
                    ))
                } else if target {
                    Err(format!(
                        "Restored Cinder volume {NEW} failed byte-for-byte verification."
                    ))
                } else {
                    Ok(Some(size))
                }
            );
        }
        Ok(())
    }
}
