//! Virtuozzo Infrastructure's Nova 2.53 extension. Its successful finish
//! operation retains one VM checkpoint and removes the others.

use super::{Api, Res, Source, Value, Wait, http::Client, json, rhoso, volume};
use crate::{
    changed::native_nbd::{Export, VolumeCapture},
    openstack_volume::{NativeBinding, uuid},
    store::crypto::{random, to_hex},
};
use serde::Deserialize;
use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::PathBuf,
    time::{Duration, Instant},
};

const MAX_IMAGE_BYTES: u64 = 500 << 30;

trait Nova: Api {
    fn nova(&self, body: Option<&Value>) -> Res<Value>;
}

impl Nova for Client<'_> {
    fn nova(&self, body: Option<&Value>) -> Res<Value> {
        Client::nova(self, body)
    }
}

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
        ("backup", None) => backup(api, source, registration),
        ("status" | "restore", Some(point)) => rhoso::local_point(
            api,
            (source, registration),
            point,
            (op == "restore").then_some(label),
            wait,
        ),
        _ => Err("Invalid Virtuozzo native volume request.".into()),
    }
}

fn new_checkpoint() -> String {
    let mut bytes = random::<16>();
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let text = to_hex(&bytes);
    format!(
        "{}-{}-{}-{}-{}",
        &text[..8],
        &text[8..12],
        &text[12..16],
        &text[16..20],
        &text[20..]
    )
}

fn source_size(api: &impl Nova, source: &Source, binding: &NativeBinding) -> Res<u64> {
    let server = api.nova(None)?;
    let server = &server["server"];
    if server["id"] != binding.server
        || server["tenant_id"] != source.project
        || server["status"] != "ACTIVE"
        || server["OS-EXT-STS:power_state"] != 1
        || server["OS-EXT-STS:task_state"] != Value::Null
    {
        return Err(
            "Nova did not confirm the enrolled server is active in the registered project.".into(),
        );
    }
    let disks = server["os-extended-volumes:volumes_attached"]
        .as_array()
        .ok_or("Nova did not report the server's volume attachments.")?;
    if disks.len() != 1 || disks[0]["id"] != source.volume {
        return Err("Native CBT requires one exclusive Cinder volume on the registered VM.".into());
    }
    let disk = volume(api, source, &source.volume)?;
    let attached = disk["attachments"]
        .as_array()
        .ok_or("Cinder did not report the volume attachments.")?;
    if disk["status"] != "in-use"
        || attached.len() != 1
        || attached[0]["server_id"] != binding.server
    {
        return Err(
            "Cinder did not confirm the registered VM is the volume's sole attachment.".into(),
        );
    }
    disk["size"]
        .as_u64()
        .and_then(|gib| gib.checked_mul(1 << 30))
        .filter(|size| *size <= MAX_IMAGE_BYTES)
        .ok_or_else(|| {
            "Native Virtuozzo recovery needs a Cinder volume within its 500 GiB image limit.".into()
        })
}

fn inspect(api: &impl Nova) -> Res<Value> {
    let view = api.nova(Some(&json!({"getExportingInfo":{}})))?;
    if view.get("task").is_none()
        || !view["snapshots"].is_array()
        || !view["endpoints"].is_array()
        || !view["disks"].is_array()
    {
        return Err("Nova did not confirm the Virtuozzo native export capability.".into());
    }
    Ok(view)
}

fn checkpoints<'a>(info: &'a Value, source: &Source) -> Res<Vec<&'a str>> {
    let disks = info["disks"]
        .as_array()
        .ok_or("Missing Nova disk inventory.")?;
    if disks.len() != 1 || disks[0]["serial"] != source.volume || disks[0]["device_type"] != "disk"
    {
        return Err("Nova backup inventory must contain only the registered Cinder disk.".into());
    }
    let checkpoints = disks[0]["checkpoints"]
        .as_array()
        .ok_or("Missing Nova checkpoint inventory.")?;
    if checkpoints.len() > 16 {
        return Err("Too many checkpoints to prove exclusive ownership.".into());
    }
    checkpoints
        .iter()
        .map(|id| {
            id.as_str().filter(|id| uuid(id)).ok_or_else(|| {
                "The VM has a checkpoint outside the Airgap checkpoint format.".into()
            })
        })
        .collect()
}

fn idle(info: &Value) -> bool {
    (info["task"].is_null() || info["task"]["status"] == "none")
        && info["snapshots"].as_array().is_some_and(Vec::is_empty)
        && info["endpoints"].as_array().is_some_and(Vec::is_empty)
}

#[derive(Deserialize, PartialEq, Eq, Debug)]
struct Endpoint {
    volume_id: String,
    ipaddr: Ipv4Addr,
    port: u16,
    export_name: String,
    checkpoints: Vec<String>,
}

fn endpoint(rows: &Value, source: &Source, binding: &NativeBinding) -> Res<Endpoint> {
    let rows = rows
        .as_array()
        .filter(|rows| rows.len() == 1)
        .ok_or("Nova must report one NBD export for this registration.")?;
    let endpoint: Endpoint = serde_json::from_value(rows[0].clone())
        .map_err(|_| "Virtuozzo returned an unrecognized NBD export.")?;
    if endpoint.volume_id != source.volume
        || !binding.backup_hosts.contains(&endpoint.ipaddr)
        || !(49300..=65535).contains(&endpoint.port)
        || endpoint.export_name.is_empty()
        || endpoint.export_name.len() > 1024
        || endpoint.export_name.chars().any(char::is_control)
        || endpoint.checkpoints.len() > 1
    {
        return Err(
            "Nova's NBD export differs from the registered disk or private backup network.".into(),
        );
    }
    Ok(endpoint)
}

struct Lease<'a, A> {
    api: &'a A,
    source: &'a Source,
    binding: &'a NativeBinding,
    name: String,
    baseline: Option<&'a str>,
    prior: Vec<&'a str>,
}

impl<A: Nova> Lease<'_, A> {
    fn start(&self) -> Res<()> {
        let mut request = json!({"name":self.name,"quiesce":false});
        if let Some(checkpoint) = self.baseline {
            request["checkpoint"] = json!(checkpoint);
        }
        let accepted = self
            .api
            .nova(Some(&json!({"startBackupExporting":request})))?;
        if accepted["name"] != self.name
            || accepted["instance"]["id"] != self.binding.server
            || accepted["checkpoint"].as_str() != self.baseline
        {
            return Err("Nova did not acknowledge the expected VM, export and checkpoint.".into());
        }
        Ok(())
    }

    fn active(&self, info: &Value) -> Res<(Endpoint, bool)> {
        let task = &info["task"];
        let exporting = &task["export"];
        let disks = exporting["instance"]["volumes"].as_array();
        if task["name"] != self.name
            || task["status"] != "exporting"
            || exporting["name"] != self.name
            || exporting["instance"]["id"] != self.binding.server
            || exporting["instance"]["vm_state"] != "active"
            || exporting["checkpoint"].as_str() != self.baseline
            || disks
                .is_none_or(|volumes| volumes.len() != 1 || volumes[0]["id"] != self.source.volume)
            || info["snapshots"]
                .as_array()
                .is_none_or(|ids| ids.len() != 1 || ids[0] != self.name)
        {
            return Err(
                "Nova no longer confirms the exact frozen Virtuozzo backup snapshot.".into(),
            );
        }
        let current = checkpoints(info, self.source)?;
        if current
            .iter()
            .any(|id| *id != self.name && !self.prior.contains(id))
        {
            return Err("The VM's checkpoint ownership changed during export.".into());
        }
        let ep = endpoint(&info["endpoints"], self.source, self.binding)?;
        if ep != endpoint(&exporting["endpoints"], self.source, self.binding)?
            || ep
                .checkpoints
                .first()
                .is_some_and(|id| Some(id.as_str()) != self.baseline)
        {
            return Err(
                "Nova did not attest the exact export or requested bitmap baseline.".into(),
            );
        }
        Ok((ep, current.contains(&self.name.as_str())))
    }

    fn confirm_closed(&self, keep: bool, wait: &Wait) -> Res<()> {
        let retained = [self.name.as_str()];
        let expected = if keep {
            retained.as_slice()
        } else {
            self.prior.as_slice()
        };
        wait.until(
            &self.name,
            || inspect(self.api),
            |info| {
                if idle(info) {
                    let current = checkpoints(info, self.source)?;
                    if current.len() != expected.len()
                        || !expected.iter().all(|id| current.contains(id))
                    {
                        return Err("Nova did not retain the expected backup checkpoints.".into());
                    }
                    return Ok(true);
                }
                if info["task"]["name"] != self.name
                    || !matches!(
                        info["task"]["status"].as_str(),
                        Some("starting" | "exporting" | "finishing")
                    )
                {
                    return Err(
                        "Nova did not confirm that the requested export was closing.".into(),
                    );
                }
                Ok(false)
            },
        )
        .map(drop)
    }

    fn finish(&self, keep: bool, wait: &Wait) -> Res<()> {
        let submitted = self.api.nova(Some(
            &json!({"finishBackupExporting":{"name":self.name,"success":keep}}),
        ));
        // A lost acknowledgement leaves the result uncertain. The follow-up
        // is a read of the exact checkpoint state, never another provider write.
        self.confirm_closed(keep, wait)
            .map_err(|error| match submitted {
                Ok(_) => error,
                Err(submit) => format!("{submit} Checkpoint readback: {error}"),
            })
    }

    fn abort(&self, wait: &Wait) -> Res<()> {
        let info = inspect(self.api)?;
        if idle(&info)
            || (info["task"]["name"] == self.name && info["task"]["status"] == "finishing")
        {
            return self.confirm_closed(false, wait);
        }
        if info["task"]["name"] == self.name && info["task"]["status"] != "none" {
            return self.finish(false, wait);
        }
        Err("Nova reports a different or unowned export. No cancellation was sent.".into())
    }
}

fn backup(api: &impl Nova, source: &Source, registration: &str) -> Res<Value> {
    let binding = source
        .native
        .as_ref()
        .ok_or("No native Virtuozzo registration.")?;
    let capture = VolumeCapture::open(source, registration)?;
    let initial = inspect(api)?;
    if !idle(&initial) {
        return Err("The VM already has a Virtuozzo export or backup snapshot.".into());
    }
    let prior = checkpoints(&initial, source)?;
    if prior.iter().any(|checkpoint| !capture.owns(checkpoint)) {
        return Err(
            "The VM has a checkpoint Airgap cannot account for. The export was not started.".into(),
        );
    }
    let baseline = prior.first().copied();
    let lease = Lease {
        api,
        source,
        binding,
        name: new_checkpoint(),
        baseline,
        prior,
    };
    let size = source_size(api, source, binding)?;
    let wait = Wait {
        deadline: Instant::now() + Duration::from_secs(900),
        interval: Duration::from_secs(2),
    };
    eprintln!("Virtuozzo backup checkpoint {}.", lease.name);
    let result = (|| {
        lease.start()?;
        let info = wait.until(
            &lease.name,
            || inspect(api),
            |info| {
                if info["task"]["name"] != lease.name {
                    return Err("Nova replaced the requested Virtuozzo export.".into());
                }
                match info["task"]["status"].as_str() {
                    Some("exporting") => Ok(true),
                    Some("starting") => Ok(false),
                    _ => Err("Virtuozzo could not prepare the requested frozen export.".into()),
                }
            },
        )?;
        let (endpoint, retains_checkpoint) = lease.active(&info)?;
        let point = Export {
            address: SocketAddr::from((endpoint.ipaddr, endpoint.port)),
            name: &endpoint.export_name,
            size,
            checkpoint: retains_checkpoint.then_some(lease.name.as_str()),
            baseline: if retains_checkpoint {
                endpoint.checkpoints.first().map(String::as_str)
            } else {
                None
            },
        };
        let receipt = capture.capture(&binding.ssh_alias, &point, || {
            let (current, still_tracks) = lease.active(&inspect(api)?)?;
            if current != endpoint || still_tracks != retains_checkpoint {
                return Err("Virtuozzo export identity changed during backup.".into());
            }
            Ok(())
        })?;
        Ok((receipt, retains_checkpoint))
    })();
    let settle = Wait {
        deadline: Instant::now() + Duration::from_secs(120),
        interval: Duration::from_secs(2),
    };
    let (receipt, retains_checkpoint) = match result {
        Ok(receipt) => receipt,
        Err(error) => {
            if let Err(cleanup) = lease.abort(&settle) {
                return Err(format!(
                    "{error} Could not close Virtuozzo export {}: {cleanup}",
                    lease.name
                ));
            }
            return Err(error);
        }
    };
    if let Err(error) = lease.finish(retains_checkpoint, &settle) {
        return Err(format!(
            "Recovery point {} verified. Checkpoint {} could not be confirmed: {error}",
            receipt["snapshot"], lease.name
        ));
    }
    Ok(receipt)
}

pub(super) fn readback(
    api: &Client<'_>,
    volume: &str,
    label: &str,
    size: u64,
    wait: &Wait,
) -> Res<(String, String)> {
    let source = api.source();
    let (snapshot, actual) = rhoso::snapshot(
        api,
        source,
        volume,
        &format!("{label} readback snapshot"),
        wait,
    )?;
    if actual != size {
        return Err("The new Virtuozzo volume has an unexpected size.".into());
    }
    let name = format!("{label} readback image");
    let response=api.cinder("POST",&format!("volumes/{volume}/action"),Some(&json!({
        "os-volume_upload_image":{"image_name":name,"disk_format":"qcow2","container_format":"bare",
            "visibility":"private","snapshot_id":snapshot}
    })))?;
    let action = &response["os-volume_upload_image"];
    let image = super::field_uuid(action, "image_id")?;
    if action["id"] != volume || action["image_name"] != name {
        return Err("Cinder did not confirm the requested readback volume and image name.".into());
    }
    eprintln!("Virtuozzo readback image {image} from snapshot {snapshot}.");
    let expected = wait.until(
        &image,
        || api.glance("GET", &format!("images/{image}"), None),
        |value| {
            if value["id"] != image
                || value["owner"] != source.project
                || value["name"] != name
                || value["visibility"] != "private"
                || value["disk_format"] != "qcow2"
            {
                return Err(
                    "The Virtuozzo readback image did not confirm its identity, type or privacy."
                        .into(),
                );
            }
            match value["status"].as_str() {
                Some("active") => Ok(true),
                Some("queued" | "saving" | "importing") => Ok(false),
                _ => Err("Virtuozzo's volume readback image is unavailable.".into()),
            }
        },
    )?;
    let bytes = expected["size"]
        .as_u64()
        .filter(|bytes| (80..=size.saturating_mul(2).saturating_add(1 << 30)).contains(bytes))
        .ok_or("Glance reported an invalid Virtuozzo readback image length.")?;
    let algorithm = match expected["os_hash_algo"].as_str() {
        Some("sha256") => &ring::digest::SHA256,
        Some("sha512") => &ring::digest::SHA512,
        _ => return Err("Glance did not provide a verifiable readback image hash.".into()),
    };
    let stage = PrivateImage::create()?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(stage.path())
        .map_err(|_| "Cannot open the private readback staging file.")?;
    let mut body = api.download_image(&image)?;
    let mut body = body.as_reader().take(bytes.saturating_add(1));
    let mut buf = vec![0; 1 << 20];
    let mut hashed = ring::digest::Context::new(algorithm);
    let mut copied = 0_u64;
    loop {
        let count = body
            .read(&mut buf)
            .map_err(|_| "Virtuozzo readback download was incomplete.")?;
        if count == 0 {
            break;
        }
        copied += count as u64;
        hashed.update(&buf[..count]);
        file.write_all(&buf[..count])
            .map_err(|_| "Cannot stage the private Virtuozzo readback.")?;
    }
    if copied != bytes || expected["os_hash_value"] != to_hex(hashed.finish().as_ref()) {
        return Err("Virtuozzo readback image failed its Glance content hash.".into());
    }
    drop(file);
    let digest = crate::changed::native_nbd::image_digest(&stage.path(), size)?;
    Ok((snapshot, digest))
}

struct PrivateImage(PathBuf);

impl PrivateImage {
    fn create() -> Res<Self> {
        let path = std::env::temp_dir().join(format!("airgap-vz-{}", to_hex(&random::<16>())));
        DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|_| "Cannot reserve private readback staging.")?;
        Ok(Self(path))
    }

    fn path(&self) -> PathBuf {
        self.0.join("readback.qcow2")
    }
}

impl Drop for PrivateImage {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.path());
        let _ = fs::remove_dir(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        openstack::tests::{BACKUP, Cinder, NEW, ORIGINAL, PROJECT, get, source},
        openstack_volume::Driver,
    };
    use std::{cell::RefCell, collections::VecDeque};

    const CHECKPOINT: &str = "dddddddd-1111-2222-3333-dddddddddddd";

    struct Compute {
        cinder: Cinder,
        calls: RefCell<VecDeque<(Option<Value>, Res<Value>)>>,
    }

    impl Api for Compute {
        fn cinder(&self, method: &str, path: &str, body: Option<&Value>) -> Res<Value> {
            self.cinder.cinder(method, path, body)
        }
    }

    impl Nova for Compute {
        fn nova(&self, body: Option<&Value>) -> Res<Value> {
            let (expected, result) = self
                .calls
                .borrow_mut()
                .pop_front()
                .expect("Unexpected Nova request");
            assert_eq!(body, expected.as_ref());
            result
        }
    }

    fn settled(saved: &[&str]) -> Value {
        json!({"task":null,"snapshots":[],"endpoints":[],
            "disks":[{"serial":ORIGINAL,"device_type":"disk","checkpoints":saved}]})
    }

    fn no_sleep() -> Wait {
        Wait {
            deadline: Instant::now() + Duration::from_secs(1),
            interval: Duration::ZERO,
        }
    }

    fn active() -> Value {
        let endpoint = json!({"volume_id":ORIGINAL,"ipaddr":"192.0.2.17","port":50123,
            "export_name":"vda-frozen","checkpoints":[BACKUP]});
        json!({"task":{"name":CHECKPOINT,"status":"exporting","export":{
            "instance":{"id":NEW,"vm_state":"active","volumes":[{"id":ORIGINAL}]},
            "name":CHECKPOINT,"checkpoint":BACKUP,"endpoints":[endpoint]
        }},"snapshots":[CHECKPOINT],"endpoints":[endpoint],
            "disks":[{"serial":ORIGINAL,"device_type":"disk","checkpoints":[BACKUP,CHECKPOINT]}]})
    }

    #[test]
    fn native_export_binds_server_volume_checkpoint_and_allowlisted_ip() {
        let source = source(Driver::VirtuozzoNative);
        let binding = source.native.as_ref().unwrap();
        let api = Compute {
            cinder: Cinder::new([]),
            calls: RefCell::new(VecDeque::from([
                (
                    Some(
                        json!({"startBackupExporting":{"name":CHECKPOINT,"quiesce":false,"checkpoint":BACKUP}}),
                    ),
                    Ok(json!({"name":CHECKPOINT,"checkpoint":BACKUP,"instance":{"id":NEW}})),
                ),
                (
                    Some(json!({"finishBackupExporting":{"name":CHECKPOINT,"success":true}})),
                    Ok(Value::Null),
                ),
                (
                    Some(json!({"getExportingInfo":{}})),
                    Ok(settled(&[CHECKPOINT])),
                ),
            ])),
        };
        let lease = Lease {
            api: &api,
            source: &source,
            binding,
            name: CHECKPOINT.into(),
            baseline: Some(BACKUP),
            prior: vec![BACKUP],
        };
        lease.start().unwrap();
        let (export, retain) = lease.active(&active()).unwrap();
        assert_eq!(export.export_name, "vda-frozen");
        assert!(retain);
        let mut full = active();
        full["disks"][0]["checkpoints"] = json!([BACKUP]);
        assert!(!lease.active(&full).unwrap().1);
        for (path, value) in [
            ("/task/name", json!(BACKUP)),
            ("/task/export/instance/id", json!(BACKUP)),
            ("/task/export/instance/volumes/0/id", json!(BACKUP)),
            ("/task/export/checkpoint", json!(CHECKPOINT)),
            ("/endpoints/0/ipaddr", json!("192.0.2.199")),
            ("/endpoints/0/port", json!(22)),
            ("/endpoints/0/export_name", json!("different")),
            ("/endpoints/0/volume_id", json!(NEW)),
            ("/disks/0/checkpoints/0", json!(NEW)),
        ] {
            let mut invalid = active();
            *invalid.pointer_mut(path).unwrap() = value;
            assert!(lease.active(&invalid).is_err(), "{path}");
        }
        lease.finish(true, &no_sleep()).unwrap();
        assert!(api.calls.borrow().is_empty());
    }

    #[test]
    fn native_close_handles_delayed_cleanup_and_lost_acknowledgement_without_a_second_write() {
        let source = source(Driver::VirtuozzoNative);
        let binding = source.native.as_ref().unwrap();
        let inspect = || Some(json!({"getExportingInfo":{}}));
        let finish =
            |keep| Some(json!({"finishBackupExporting":{"name":CHECKPOINT,"success":keep}}));
        let mut clearing = active();
        clearing["task"]["status"] = json!("finishing");
        for keep in [false, true] {
            let mut calls = VecDeque::new();
            let expected = if keep {
                [CHECKPOINT]
            } else {
                let mut starting = clearing.clone();
                starting["task"]["status"] = json!("starting");
                calls.push_back((inspect(), Ok(starting)));
                [BACKUP]
            };
            calls.extend([
                (finish(keep), Err("acknowledgement lost".into())),
                (inspect(), Ok(clearing.clone())),
                (inspect(), Ok(settled(&expected))),
            ]);
            let api = Compute {
                cinder: Cinder::new([]),
                calls: RefCell::new(calls),
            };
            let lease = Lease {
                api: &api,
                source: &source,
                binding,
                name: CHECKPOINT.into(),
                baseline: Some(BACKUP),
                prior: vec![BACKUP],
            };
            if keep {
                lease.finish(keep, &no_sleep()).unwrap();
            } else {
                lease.abort(&no_sleep()).unwrap();
            }
            assert!(api.calls.borrow().is_empty());
        }
        let mut foreign = clearing;
        foreign["task"]["name"] = json!(NEW);
        let api = Compute {
            cinder: Cinder::new([]),
            calls: RefCell::new(VecDeque::from([(inspect(), Ok(foreign))])),
        };
        let lease = Lease {
            api: &api,
            source: &source,
            binding,
            name: CHECKPOINT.into(),
            baseline: Some(BACKUP),
            prior: vec![BACKUP],
        };
        assert!(
            lease
                .abort(&no_sleep())
                .unwrap_err()
                .contains("unowned export")
        );
        assert!(api.calls.borrow().is_empty());
    }

    #[test]
    fn native_binding_rejects_stopped_server_or_other_project_before_a_cinder_read() {
        let source = source(Driver::VirtuozzoNative);
        let binding = source.native.as_ref().unwrap();
        let server = json!({"server":{"id":NEW,"tenant_id":PROJECT,"status":"ACTIVE",
            "OS-EXT-STS:power_state":1,"OS-EXT-STS:task_state":null,
            "os-extended-volumes:volumes_attached":[{"id":ORIGINAL}]}});
        for (path, value) in [
            ("/server/tenant_id", json!(BACKUP)),
            ("/server/status", json!("SHUTOFF")),
            ("/server/OS-EXT-STS:power_state", json!(4)),
            (
                "/server/os-extended-volumes:volumes_attached",
                json!([{"id":ORIGINAL},{"id":BACKUP}]),
            ),
        ] {
            let mut wrong = server.clone();
            *wrong.pointer_mut(path).unwrap() = value;
            let api = Compute {
                cinder: Cinder::new([]),
                calls: RefCell::new(VecDeque::from([(None, Ok(wrong))])),
            };
            assert!(source_size(&api, &source, binding).is_err());
        }
        let api = Compute {
            cinder: Cinder::new([get(
                format!("volumes/{ORIGINAL}"),
                json!({"volume":{"id":ORIGINAL,"project_id":PROJECT,"status":"in-use",
                "size":2,"attachments":[{"server_id":NEW}]}}),
            )]),
            calls: RefCell::new(VecDeque::from([(None, Ok(server))])),
        };
        assert_eq!(source_size(&api, &source, binding).unwrap(), 2 << 30);
        api.cinder.done();
    }
}
