//! Own one temporary Ceph snapshot per native capture.

mod cephfs;

use crate::{exec, paths::valid_vm_name, store::crypto, util::Res};
use serde_json::Value;
use std::{fs::File, io::Read, path::Path, process::Command, time::Duration};

type Runner<'a> = dyn FnMut(&str, &[&str]) -> Res<Vec<u8>> + 'a;

pub fn probe(kind: &str, target: &str) -> Res<String> {
    match kind {
        "rbd" => Rbd::parse(target)?.identity(&mut run).map(|id| id.token()),
        "cephfs" => cephfs::probe(target),
        _ => Err("use a native Ceph source of kind rbd or cephfs".into()),
    }
}

pub(crate) fn capture_openstack(
    source: &crate::openstack_volume::Source,
    registration: &str,
    snapshot: &str,
    size: u64,
) -> Res<Value> {
    with_openstack_mapping(source, &source.volume, snapshot, |file, identity| {
        super::backup_openstack_rbd(source, registration, snapshot, size, file, identity)
    })
}

fn with_openstack_mapping<T>(
    source: &crate::openstack_volume::Source,
    volume: &str,
    snapshot: &str,
    use_mapping: impl FnOnce(File, Value) -> Res<T>,
) -> Res<T> {
    if !crate::openstack_volume::uuid(volume) || !crate::openstack_volume::uuid(snapshot) {
        return Err("Invalid Cinder volume or snapshot identity.".into());
    }
    let binding = source.rbd.as_ref().ok_or("No RBD image is registered.")?;
    let image = format!("{}/volume-{volume}", binding.pool);
    let name = format!("snapshot-{snapshot}");
    let rbd = Rbd::parse(&image)?;
    let id = rbd.identity(&mut run)?;
    if id.fsid != binding.cluster
        || id.pool_id != binding.pool_id
        || ((volume == source.volume) != (id.image_id == binding.image_id))
    {
        return Err("Cinder's RBD image does not match the enrolled physical identity.".into());
    }
    let snap_id = rbd
        .snap_id(&name, &mut run)?
        .ok_or("The Cinder snapshot is absent from the registered RBD image.")?;
    rbd.with_mapping(
        &MappedSnapshot {
            name: &name,
            id: &id,
            snap_id,
            owned: false,
        },
        &mut run,
        |device, id, snap_id| rbd.open_mapping(device, id, &name, snap_id).map(|_| ()),
        |device, id, snap_id| {
            let (file, identity) = rbd.open_mapping(device, id, &name, snap_id)?;
            use_mapping(file, identity)
        },
    )
}

pub(crate) fn openstack_readback(
    source: &crate::openstack_volume::Source,
    volume: &str,
    snapshot: &str,
    read: impl FnOnce(&mut File) -> Res<String>,
) -> Res<String> {
    with_openstack_mapping(source, volume, snapshot, |mut file, identity| {
        let digest = read(&mut file)?;
        if super::rbd::identity(&file)? != identity {
            return Err("The restored RBD mapping changed during readback.".into());
        }
        Ok(digest)
    })
}

pub fn capture(kind: &str, name: &str, target: &str, expected: &str) -> Res<()> {
    if !valid_vm_name(name) || !valid_vm_name(&format!("{kind}-{name}")) {
        return Err("invalid native backup name".into());
    }
    let attempt = format!("airgap-native-{}", crypto::to_hex(&crypto::random::<16>()));
    match kind {
        "rbd" => {
            let source = Rbd::parse(target)?;
            source.capture(
                &attempt,
                expected,
                &mut run,
                |device, id, snap_id| {
                    source
                        .open_mapping(device, id, &attempt, snap_id)
                        .map(|_| ())
                },
                |device, id, snap_id| {
                    let (file, identity) = source.open_mapping(device, id, &attempt, snap_id)?;
                    super::backup_native_rbd(name, file, identity)
                },
            )
        }
        "cephfs" => cephfs::capture(name, target, expected, &attempt),
        _ => Err("use a native Ceph source of kind rbd or cephfs".into()),
    }
}

fn run(tool: &str, args: &[&str]) -> Res<Vec<u8>> {
    let bin = match tool {
        "rbd" => "/usr/bin/rbd",
        "ceph" => "/usr/bin/ceph",
        _ => return Err("invalid native Ceph tool".into()),
    };
    let operation = args.first().copied().unwrap_or_default();
    let mut command = Command::new(bin);
    command
        .env_clear()
        .env("LC_ALL", "C")
        .env("PATH", "/usr/sbin:/usr/bin")
        .args(["--conf", "/etc/ceph/ceph.conf", "--name", "client.airgap"])
        .args(args);
    let max = 4 * 1024 * 1024;
    let spec = exec::Spec::change(tool, Duration::from_secs(90));
    exec::stream(&mut command, &spec, |reader| {
        let mut output = Vec::new();
        reader
            .take(max + 1)
            .read_to_end(&mut output)
            .map_err(|_| "cannot read Ceph result")?;
        if output.len() as u64 > max {
            return Err("Ceph result is too large".into());
        }
        Ok(output)
    })
    .map_err(|_| format!("{tool} {operation} failed or its result could not be confirmed for client.airgap using /etc/ceph/ceph.conf"))
}

fn json(run: &mut Runner<'_>, tool: &str, args: &[&str]) -> Res<Value> {
    let args: Vec<_> = args.iter().copied().chain(["--format", "json"]).collect();
    serde_json::from_slice(&run(tool, &args)?).map_err(|_| format!("invalid {tool} JSON result"))
}

pub(super) fn rbd_json(tool: &str, args: &[&str]) -> Res<Value> {
    json(&mut run, tool, args)
}

fn component(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with(['-', '.'])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

fn fsid_ok(fsid: &str) -> bool {
    fsid.len() == 36
        && fsid.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

struct Rbd<'a> {
    spec: &'a str,
    pool: &'a str,
    image: &'a str,
}

#[derive(Debug, PartialEq, Eq)]
struct RbdIdentity {
    fsid: String,
    pool_id: u64,
    image_id: String,
}

struct MappedSnapshot<'a> {
    name: &'a str,
    id: &'a RbdIdentity,
    snap_id: u64,
    owned: bool,
}

impl RbdIdentity {
    fn token(&self) -> String {
        format!("rbd:{}:{}:{}", self.fsid, self.pool_id, self.image_id)
    }
}

impl<'a> Rbd<'a> {
    fn parse(spec: &'a str) -> Res<Self> {
        let (pool, image) = spec.split_once('/').ok_or("use an RBD pool/image target")?;
        if !component(pool) || !component(image) {
            return Err("use a live RBD pool/image in the default namespace".into());
        }
        Ok(Self { spec, pool, image })
    }

    fn identity(&self, run: &mut Runner<'_>) -> Res<RbdIdentity> {
        let cluster = json(run, "ceph", &["fsid"])?;
        let fsid = cluster["fsid"]
            .as_str()
            .filter(|id| fsid_ok(id))
            .ok_or("Ceph cluster did not report a UUID")?;
        let pools = json(run, "ceph", &["osd", "lspools"])?;
        let pool = unique(&pools, |row| row["poolname"] == self.pool)?
            .and_then(|row| row["poolnum"].as_u64())
            .ok_or("RBD pool ID is unavailable")?;
        let image = json(run, "rbd", &["info", self.spec])?;
        let image_id = image["id"]
            .as_str()
            .filter(|id| {
                !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
            })
            .ok_or("RBD image ID is unavailable")?;
        if image["format"] != 2
            || image["name"] != self.image
            || image.get("mirroring").is_some_and(|mirror| {
                mirror["state"] != "disabled"
                    && (mirror["state"] != "enabled" || mirror["primary"] != true)
            })
        {
            return Err("need a live RBD v2 image on the primary cluster".into());
        }
        Ok(RbdIdentity {
            fsid: fsid.to_owned(),
            pool_id: pool,
            image_id: image_id.to_owned(),
        })
    }

    fn snap_id(&self, name: &str, run: &mut Runner<'_>) -> Res<Option<u64>> {
        unique(&json(run, "rbd", &["snap", "ls", self.spec])?, |row| {
            row["name"] == name
        })?
        .map(|row| {
            row["id"]
                .as_u64()
                .filter(|id| (1..u64::MAX - 2).contains(id))
                .ok_or_else(|| "invalid RBD snapshot ID".into())
        })
        .transpose()
    }

    fn mapped(&self, name: &str, run: &mut Runner<'_>) -> Res<Option<String>> {
        unique(
            &json(run, "rbd", &["device", "list", "--device-type", "krbd"])?,
            |row| {
                row["pool"] == self.pool
                    && row["name"].as_str().or_else(|| row["image"].as_str()) == Some(self.image)
                    && row["snap"] == name
                    && row.get("namespace").is_none_or(|ns| ns == "")
            },
        )?
        .map(|row| {
            row["device"]
                .as_str()
                .filter(|device| krbd_path(device))
                .map(str::to_owned)
                .ok_or_else(|| "invalid registered krbd path".into())
        })
        .transpose()
    }

    fn check(&self, id: &RbdIdentity, name: &str, snap_id: u64, run: &mut Runner<'_>) -> Res<()> {
        if self.identity(run)? != *id || self.snap_id(name, run)? != Some(snap_id) {
            return Err("RBD image or its temporary snapshot changed".into());
        }
        Ok(())
    }

    fn open_mapping(
        &self,
        device: &Path,
        id: &RbdIdentity,
        name: &str,
        snap_id: u64,
    ) -> Res<(File, Value)> {
        let file = File::open(device).map_err(|_| "cannot open the temporary krbd device")?;
        let identity = super::rbd::identity(&file)?;
        if identity["image"]["cluster_fsid"] != id.fsid
            || identity["image"]["pool"] != self.pool
            || identity["image"]["pool_id"] != id.pool_id
            || identity["image"]["image_id"] != id.image_id
            || identity["image"]["name"] != self.image
            || identity["snap"] != name
            || identity["snap_id"] != snap_id
        {
            return Err("temporary krbd device does not match the registered RBD snapshot".into());
        }
        Ok((file, identity))
    }

    fn capture(
        &self,
        name: &str,
        expected: &str,
        run: &mut Runner<'_>,
        verify_mapping: impl Fn(&Path, &RbdIdentity, u64) -> Res<()>,
        backup: impl FnOnce(&Path, &RbdIdentity, u64) -> Res<()>,
    ) -> Res<()> {
        let id = self.identity(run)?;
        if id.token() != expected {
            return Err("registered RBD target identity changed".into());
        }
        if self.snap_id(name, run)?.is_some() {
            return Err("temporary RBD snapshot name already exists".into());
        }
        let temporary = format!("{}@{name}", self.spec);
        let hint = format!(
            "Inspect {temporary} on {}. If this attempt's krbd mapping remains, unmap that exact mapping before removing that snapshot.",
            id.token()
        );
        eprintln!(
            "Temporary RBD snapshot planned: {temporary} ({})",
            id.token()
        );
        run("rbd", &["snap", "create", &temporary])
            .map_err(|e| format!("{e}. Creation was not confirmed. {hint}"))?;
        let snap_id = self
            .snap_id(name, run)
            .and_then(|id| id.ok_or_else(|| "temporary snapshot did not become visible".into()))
            .map_err(|e| format!("{e}. {hint}"))?;
        self.with_mapping(
            &MappedSnapshot {
                name,
                id: &id,
                snap_id,
                owned: true,
            },
            run,
            verify_mapping,
            backup,
        )
    }

    fn with_mapping<T>(
        &self,
        snapshot: &MappedSnapshot<'_>,
        run: &mut Runner<'_>,
        verify_mapping: impl Fn(&Path, &RbdIdentity, u64) -> Res<()>,
        backup: impl FnOnce(&Path, &RbdIdentity, u64) -> Res<T>,
    ) -> Res<T> {
        let MappedSnapshot {
            name,
            id,
            snap_id,
            owned,
        } = *snapshot;
        let temporary = format!("{}@{name}", self.spec);
        let hint = if owned {
            format!(
                "Inspect {temporary} on {}. Unmap this attempt's exact mapping before removing the snapshot.",
                id.token()
            )
        } else {
            format!(
                "Inspect the Airgap mapping of {temporary} on {}. Keep the Cinder snapshot under Cinder control.",
                id.token()
            )
        };
        if !owned && self.mapped(name, run)?.is_some() {
            return Err(format!("The snapshot already has a kernel mapping. {hint}"));
        }
        let mut attempted_mapping = false;
        let mut mapped_path = None;
        let result = (|| {
            self.check(id, name, snap_id, run)?;
            attempted_mapping = true;
            let created = run(
                "rbd",
                &[
                    "device",
                    "map",
                    "--device-type",
                    "krbd",
                    "--read-only",
                    "--options",
                    "mount_timeout=30",
                    &temporary,
                ],
            )?;
            let device = std::str::from_utf8(&created)
                .ok()
                .map(str::trim)
                .filter(|path| krbd_path(path))
                .ok_or("invalid temporary krbd path")?;
            mapped_path = Some(device.to_owned());
            if self.mapped(name, run)?.as_deref() != Some(device) {
                return Err("temporary krbd mapping could not be matched".into());
            }
            eprintln!("Temporary RBD mapping: {temporary} (snapshot {snap_id}) at {device}");
            backup(Path::new(device), id, snap_id)
        })();
        let cleanup = (|| {
            if !owned && !attempted_mapping {
                return Ok(());
            }
            self.check(id, name, snap_id, run)?;
            let listed = self.mapped(name, run)?;
            if !owned && (mapped_path.is_none() || listed != mapped_path) {
                return Err(
                    "The request did not confirm an exact Airgap mapping for cleanup".into(),
                );
            }
            if listed.as_ref().is_some_and(|listed| {
                mapped_path
                    .as_ref()
                    .is_some_and(|reported| listed != reported)
            }) {
                return Err("temporary krbd mapping changed before cleanup".into());
            }
            if let Some(device) = listed.or(mapped_path) {
                verify_mapping(Path::new(&device), id, snap_id)?;
                run(
                    "rbd",
                    &["device", "unmap", "--device-type", "krbd", &device],
                )?;
            } else if attempted_mapping {
                return Err("cannot rule out a mapping from an unconfirmed krbd request".into());
            }
            if self.mapped(name, run)?.is_some() {
                return Err("temporary krbd mapping is still present".into());
            }
            if owned {
                self.check(id, name, snap_id, run)?;
                run("rbd", &["snap", "rm", &temporary])?;
                if self.snap_id(name, run)?.is_some() {
                    return Err("temporary RBD snapshot is still present".into());
                }
            }
            Ok(())
        })();
        let completed = if owned {
            "Backup committed and verified"
        } else {
            "RBD snapshot read verified"
        };
        cleanup_result(result, cleanup, &hint, completed)
    }
}

fn unique(rows: &Value, matches: impl Fn(&Value) -> bool) -> Res<Option<&Value>> {
    let mut rows = rows
        .as_array()
        .ok_or("Ceph returned an unexpected list")?
        .iter()
        .filter(|row| matches(row));
    let first = rows.next();
    if rows.next().is_some() {
        return Err("Ceph returned duplicate identities".into());
    }
    Ok(first)
}

fn krbd_path(path: &str) -> bool {
    path.strip_prefix("/dev/rbd")
        .is_some_and(|n| !n.is_empty() && n.len() <= 10 && n.bytes().all(|b| b.is_ascii_digit()))
}

fn cleanup_result<T>(backup: Res<T>, cleanup: Res<()>, hint: &str, completed: &str) -> Res<T> {
    match (backup, cleanup) {
        (result, Ok(())) => result,
        (Ok(_), Err(cleanup)) => Err(format!(
            "{completed}. Temporary resource cleanup failed: {cleanup}. {hint}"
        )),
        (Err(backup), Err(cleanup)) => Err(format!(
            "{backup}. Temporary resource cleanup also failed: {cleanup}. {hint}"
        )),
    }
}

#[cfg(test)]
mod tests;
