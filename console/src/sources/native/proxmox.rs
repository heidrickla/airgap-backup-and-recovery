//! PVE snapshots and restore commands operate on native VMIDs and verified guest UIDs.
pub(in crate::sources) mod replica;
mod retire;
#[path = "proxmox_storage.rs"]
mod storage;

use super::{
    Consistency, CoordinatedStorage, Res, Target,
    wire::{self, Operation, Reply, Stage, Subject},
};
use serde::Deserialize;
use serde_json::Value;
use std::{fs, io::Read, path::Path, process::Stdio};

const PVESH: &str = "/usr/bin/pvesh";
const VZDUMP: &str = "/usr/bin/vzdump";
const QMRESTORE: &str = "/usr/sbin/qmrestore";
const QM: &str = "/usr/sbin/qm";
const PCT: &str = "/usr/sbin/pct";
const ZSTD: &str = "/usr/bin/zstd";
const VMA: &str = "/usr/bin/vma";
const METADATA_LIMIT: u64 = 32 << 20;

pub(in crate::sources) fn valid_uid(v: &str) -> bool {
    v.len() == 20
        && v.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

pub(in crate::sources) fn valid_destination(v: &str) -> bool {
    !v.starts_with('0')
        && v.bytes().all(|b| b.is_ascii_digit())
        && v.parse::<u32>()
            .is_ok_and(|n| (100..=999_999_999).contains(&n))
}

pub(super) fn source(target: &Target) -> Res<(&str, Subject)> {
    let config = target
        .profile
        .native
        .as_ref()
        .ok_or("No native Proxmox connection")?;
    let node = target.node.as_ref().ok_or("Unknown Proxmox guest node")?;
    let alias = config
        .nodes
        .get(node)
        .ok_or("The current Proxmox node has no native connection")?;
    Ok((alias, Subject::new(target, Some(node.clone()))))
}

/// The node behind `alias` and the identity its installation goes by.
pub(in crate::sources) fn identify(alias: &str) -> Res<(String, String)> {
    wire::identify(alias)
}

pub(in crate::sources) fn retire(alias: &str, account: bool) -> Res<Vec<String>> {
    wire::retire(alias, account)
}

/// Why the backup of a guest with these settings would be refused, or None. The node checks
/// again before each backup.
pub(in crate::sources) fn refused(object: &str, config: &Value) -> Option<String> {
    let kind = match object.split_once(':')?.0 {
        "qemu" => Kind::Qemu,
        "lxc" => Kind::Lxc,
        _ => return None,
    };
    protection(kind, config).err()
}

pub(super) fn preflight(target: &Target) -> Res<()> {
    let (alias, subject) = source(target)?;
    if target.coordinated_storage() {
        wire::check_storage(alias, subject)
    } else {
        wire::check(alias, subject)
    }
}

pub(super) fn capture(
    target: &Target,
    bundle: &Path,
    stopped: Option<&str>,
) -> Res<(Consistency, Option<CoordinatedStorage>)> {
    let (alias, subject) = source(target)?;
    let capture = if let Some(owner) = stopped {
        wire::capture_stopped(alias, subject, owner, bundle)?;
        (Consistency::PoweredOff, None)
    } else if target.coordinated_storage() {
        let (consistency, storage) = wire::capture_storage(alias, subject, bundle)?;
        (consistency, Some(storage))
    } else {
        wire::capture(alias, subject, bundle)?;
        (Consistency::ProviderSnapshot, None)
    };
    wire::run(
        wire::provider_command(ZSTD, "4h")
            .args(["-q", "-t"])
            .arg(bundle),
    )
    .map_err(|_| "Proxmox backup did not return a valid Zstandard stream")?;
    Ok(capture)
}

pub(super) fn restore(target: &Target, bundle: &Path, destination: &str) -> Res<String> {
    let settings = target
        .profile
        .native
        .as_ref()
        .ok_or("No native Proxmox connection")?;
    let node = settings
        .restore_node
        .as_ref()
        .ok_or("No Proxmox restore node")?;
    let alias = settings
        .nodes
        .get(node)
        .ok_or("No Proxmox restore connection")?;
    let storage = settings
        .restore_storage
        .clone()
        .ok_or("No Proxmox restore storage")?;
    let subject = Subject::new(target, Some(node.clone()));
    let uid = wire::restore(alias, subject, bundle, destination, Some(storage))?;
    if !valid_uid(&uid) || uid == target.identity {
        return Err("Proxmox did not confirm a distinct restored guest UID".into());
    }
    Ok(format!(
        "Restored guest {destination} on {node}. It is stopped with network links down."
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Qemu,
    Lxc,
}
impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Qemu => "qemu",
            Self::Lxc => "lxc",
        }
    }
    fn tool(self) -> &'static str {
        match self {
            Self::Qemu => QM,
            Self::Lxc => PCT,
        }
    }
    fn extension(self) -> &'static str {
        match self {
            Self::Qemu => "vma.zst",
            Self::Lxc => "tar.zst",
        }
    }
}

struct Guest<'a> {
    kind: Kind,
    id: &'a str,
    node: &'a str,
}

impl<'a> Guest<'a> {
    fn read(subject: &'a Subject) -> Res<Self> {
        let node = subject
            .node
            .as_deref()
            .filter(|n| super::super::key(n))
            .ok_or("Invalid Proxmox node")?;
        let (kind, id) = subject
            .object
            .split_once(':')
            .ok_or("Invalid Proxmox object ID")?;
        let kind = match kind {
            "qemu" => Kind::Qemu,
            "lxc" => Kind::Lxc,
            _ => return Err("The Proxmox target is not a guest".into()),
        };
        if !valid_destination(id) || !valid_uid(&subject.identity) {
            return Err("Invalid Proxmox guest identity".into());
        }
        Ok(Self { kind, id, node })
    }

    fn restore_target(&self, destination: &'a str) -> Res<Self> {
        if !valid_destination(destination) || destination == self.id {
            return Err("Choose a different, free Proxmox VMID".into());
        }
        Ok(Self {
            kind: self.kind,
            id: destination,
            node: self.node,
        })
    }

    fn path(&self, subpath: &str) -> String {
        format!(
            "/nodes/{}/{}/{}/{subpath}",
            self.node,
            self.kind.name(),
            self.id
        )
    }

    fn config(&self, get: &impl Fn(&str, &[&str]) -> Res<Value>) -> Res<Value> {
        get(&self.path("config"), &[])
    }

    fn check(&self, uid: &str, get: &impl Fn(&str, &[&str]) -> Res<Value>) -> Res<()> {
        let status = get(&self.path("status/current"), &[])?;
        if status["uid"].as_str() != Some(uid)
            || !matches!(status["status"].as_str(), Some("running" | "stopped"))
        {
            return Err("The Proxmox guest UID or state changed".into());
        }
        protection(self.kind, &self.config(get)?)
    }

    fn backup_args(&self) -> Vec<&str> {
        let mut args = vec![
            self.id,
            "--mode",
            "snapshot",
            "--stdout",
            "--compress",
            "zstd",
        ];
        if self.kind == Kind::Lxc {
            args.extend(["--stdexcludes", "0"]);
        }
        args
    }

    fn restore_args<'b>(
        &'b self,
        archive: &'b str,
        storage: &'b str,
    ) -> (&'static str, Vec<&'b str>) {
        match self.kind {
            Kind::Qemu => (
                QMRESTORE,
                vec![
                    archive,
                    self.id,
                    "--storage",
                    storage,
                    "--unique",
                    "1",
                    "--force",
                    "0",
                    "--live-restore",
                    "0",
                ],
            ),
            Kind::Lxc => (
                PCT,
                vec![
                    "restore",
                    self.id,
                    archive,
                    "--storage",
                    storage,
                    "--unique",
                    "1",
                    "--force",
                    "0",
                    "--onboot",
                    "0",
                ],
            ),
        }
    }
}

fn numbered(key: &str, prefix: &str) -> bool {
    key.strip_prefix(prefix)
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn option(config: &str, key: &str, value: &str) -> bool {
    config
        .split(',')
        .any(|part| part.split_once('=') == Some((key, value)))
}

fn protection(kind: Kind, config: &Value) -> Res<()> {
    let rows = config.as_object().ok_or("Invalid Proxmox configuration")?;
    if rows.is_empty()
        || config["template"] == true
        || config["template"].as_u64() == Some(1)
        || rows.contains_key("lock")
    {
        return Err("The Proxmox guest is locked, a template, or has no configuration".into());
    }
    for (key, value) in rows {
        let key = key.as_str();
        if matches!(key, "args" | "hookscript")
            || ["hostpci", "usb", "unused", "dev"]
                .iter()
                .any(|p| numbered(key, p))
            || key.starts_with("lxc.")
        {
            return Err(
                "The Proxmox guest uses external hardware, custom host settings or detached disks"
                    .into(),
            );
        }
        let qemu = ["scsi", "virtio", "sata", "ide", "efidisk", "tpmstate"]
            .iter()
            .any(|p| numbered(key, p));
        let volume = kind == Kind::Qemu && qemu
            || kind == Kind::Lxc && (key == "rootfs" || numbered(key, "mp"));
        if !volume {
            continue;
        }
        let value = value
            .as_str()
            .ok_or("Invalid Proxmox disk or mount point")?;
        let media = value.split(',').next().ok_or("Missing Proxmox volume")?;
        if kind == Kind::Qemu
            && option(value, "media", "cdrom")
            && (media == "none" || media.ends_with(":cloudinit"))
        {
            continue;
        }
        if !media.contains(':')
            || media.starts_with('/')
            || option(value, "backup", "0")
            || (kind == Kind::Lxc && key != "rootfs" && !option(value, "backup", "1"))
            || option(value, "media", "cdrom")
        {
            return Err("The Proxmox guest has an excluded or external disk or mount point".into());
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct ClusterStatus {
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "cluster-id")]
    cluster_id: Option<String>,
}

fn cluster(
    get: &impl Fn(&str, &[&str]) -> Res<Value>,
    standalone: impl FnOnce() -> Res<String>,
) -> Res<String> {
    let status: Vec<ClusterStatus> = serde_json::from_value(get("/cluster/status", &[])?)
        .map_err(|_| "Invalid Proxmox cluster identity")?;
    let mut clusters = status.iter().filter(|v| v.kind == "cluster");
    let (entry, single_node) = match (clusters.next(), clusters.next(), status.as_slice()) {
        (Some(cluster), None, _) => (cluster, false),
        (None, None, [node]) if node.kind == "node" => (node, true),
        _ => return Err("Ambiguous Proxmox cluster identity".into()),
    };
    if let Some(id) = &entry.cluster_id {
        if id.is_empty()
            || status
                .iter()
                .any(|row| row.cluster_id.as_ref().is_some_and(|other| other != id))
        {
            return Err("Invalid or inconsistent Proxmox cluster identity".into());
        }
        return Ok(id.clone());
    }
    if single_node {
        standalone()
    } else {
        Err("Missing Proxmox cluster ID".into())
    }
}

fn standalone_identity(machine_id: &str) -> Res<String> {
    let id = machine_id.trim_end_matches(char::is_whitespace);
    if id.len() != 32
        || !id
            .bytes()
            .all(|v| v.is_ascii_digit() || (b'a'..=b'f').contains(&v))
    {
        return Err("Invalid Proxmox standalone installation ID".into());
    }
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, b"airgap-proxmox-native-v1");
    let signature = ring::hmac::sign(&key, id.as_bytes());
    let hex = signature
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    Ok(format!("standalone:{hex}"))
}

fn local_instance() -> Res<String> {
    let id = fs::read_to_string("/etc/machine-id")
        .map_err(|_| "Cannot read Proxmox standalone installation identity")?;
    standalone_identity(&id)
}
fn local_node() -> Res<String> {
    let node = wire::text(
        wire::provider_command("/usr/bin/hostname", "10s").arg("-s"),
        256,
    )?;
    String::from_utf8(node)
        .map(|v| v.trim().into())
        .map_err(|_| "Invalid Proxmox node".into())
}

fn get(path: &str, args: &[&str]) -> Res<Value> {
    let output = wire::text(
        wire::provider_command(PVESH, "30s")
            .args(["get", path, "--output-format", "json"])
            .args(args),
        METADATA_LIMIT,
    )?;
    serde_json::from_slice(&output).map_err(|_| "Invalid Proxmox API response".into())
}

fn bind<'a>(
    subject: &'a Subject,
    node: &str,
    get: &impl Fn(&str, &[&str]) -> Res<Value>,
) -> Res<Guest<'a>> {
    let guest = Guest::read(subject)?;
    if guest.node != node || Some(cluster(get, local_instance)?) != subject.instance {
        return Err("The native Proxmox connection reported a different node or cluster".into());
    }
    Ok(guest)
}

fn free_guest_id(guest: &Guest<'_>, get: &impl Fn(&str, &[&str]) -> Res<Value>) -> Res<()> {
    let next = get("/cluster/nextid", &["--vmid", guest.id])?;
    if next.as_str() != Some(guest.id)
        && next.as_u64().map(|v| v.to_string()).as_deref() != Some(guest.id)
    {
        return Err("The cluster did not confirm that the restore VMID is free".into());
    }
    Ok(())
}

fn isolate(guest: &Guest<'_>, original_uid: &str) -> Res<String> {
    let status = get(&guest.path("status/current"), &[])?;
    let uid = status["uid"]
        .as_str()
        .filter(|uid| valid_uid(uid) && *uid != original_uid)
        .ok_or("Proxmox did not create a distinct guest UID")?;
    if status["status"] != "stopped" {
        return Err("Proxmox did not leave the restored guest stopped".into());
    }
    let config = guest.config(&get)?;
    let arguments = isolated_config(&config)?;
    let mut command = wire::provider_command(guest.kind.tool(), "1m");
    wire::run(command.args(["set", guest.id]).args(arguments))?;
    let after = guest.config(&get)?;
    let status = get(&guest.path("status/current"), &[])?;
    if status["uid"].as_str() != Some(uid)
        || status["status"] != "stopped"
        || !matches!(after["onboot"], Value::Bool(false)) && after["onboot"].as_u64() != Some(0)
        || after.as_object().is_none_or(|rows| {
            rows.iter().any(|(key, v)| {
                numbered(key, "net") && v.as_str().is_none_or(|v| !option(v, "link_down", "1"))
            })
        })
    {
        return Err("Could not confirm that the new Proxmox guest is stopped and isolated".into());
    }
    Ok(uid.into())
}

fn isolated_config(config: &Value) -> Res<Vec<String>> {
    let mut arguments = vec!["--onboot".into(), "0".into()];
    for (key, value) in config
        .as_object()
        .ok_or("Invalid Proxmox clone configuration")?
    {
        if numbered(key, "net") {
            let value = value
                .as_str()
                .ok_or("Invalid Proxmox network configuration")?;
            let mut fields: Vec<_> = value
                .split(',')
                .filter(|part| !part.starts_with("link_down="))
                .collect();
            fields.push("link_down=1");
            arguments.extend([format!("--{key}"), fields.join(",")]);
        }
    }
    Ok(arguments)
}

fn receiver_options(extra: &[String]) -> Res<(Option<&str>, Option<&str>, bool)> {
    let (params, coordinated) = match extra.split_last() {
        Some((flag, left)) if flag == "--coordinated-storage" => (left, true),
        _ => (extra, false),
    };
    if !params.iter().all(|s| super::super::key(s)) {
        return Err("Invalid native restore storage or replica bridge".into());
    }
    match params {
        [] => Ok((None, None, coordinated)),
        [store] => Ok((Some(store), None, coordinated)),
        [store, bridge] => Ok((Some(store), Some(bridge), coordinated)),
        _ => Err("Invalid Proxmox native receiver arguments".into()),
    }
}

use crate::operation_lock::OperationLock;

fn operation_lock(path: &Path, busy: &str) -> Res<OperationLock> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| "Cannot open the Proxmox operation lock")?;
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Err("The Proxmox operation lock must be a regular file".into());
    }
    OperationLock::acquire(file, busy)
}

pub(super) fn receive(
    spool: &Path,
    extra: &[String],
    op: Operation,
    input: &mut dyn Read,
) -> Res<Option<Reply>> {
    let (allowed_storage, replica_bridge, coordinated) = receiver_options(extra)?;
    if !coordinated
        && matches!(
            op,
            Operation::CheckStorage { .. } | Operation::CaptureStorage { .. }
        )
    {
        return Err("This Proxmox receiver key has not enabled coordinated storage backup".into());
    }
    let node = local_node()?;
    match op {
        Operation::Identify {} => {
            wire::no_extra(input)?;
            Ok(Some(Reply::Identity {
                node,
                instance: cluster(&get, local_instance)?,
            }))
        }
        Operation::Retire { account } => {
            wire::no_extra(input)?;
            Ok(Some(Reply::Retired {
                left: retire::retire(spool, account)?,
            }))
        }
        Operation::Replica {
            subject,
            bridge,
            storage,
            command,
        } => {
            let reply = match replica::receive(
                spool,
                allowed_storage,
                replica_bridge,
                &node,
                &subject,
                replica::Request {
                    bridge,
                    storage,
                    command,
                },
                input,
            ) {
                Ok(reply) => reply,
                Err(message) => Reply::ReplicaRejected { message },
            };
            Ok(Some(reply))
        }
        Operation::CheckStorage { subject } => {
            wire::no_extra(input)?;
            storage::check(&bind(&subject, &node, &get)?, &subject)?;
            Ok(Some(Reply::Ready))
        }
        Operation::CaptureStorage { subject } => {
            wire::no_extra(input)?;
            storage::capture(spool, &bind(&subject, &node, &get)?, &subject)?;
            Ok(None)
        }
        Operation::Check { subject } => {
            wire::no_extra(input)?;
            let guest = bind(&subject, &node, &get)?;
            guest.check(&subject.identity, &get)?;
            if !Path::new(VZDUMP).is_file() {
                return Err("Proxmox vzdump is unavailable".into());
            }
            Ok(Some(Reply::Ready))
        }
        Operation::CaptureStopped { subject, owner } => {
            wire::no_extra(input)?;
            if replica_bridge.is_none() {
                return Err("Replica actions are not enabled for this Proxmox key".into());
            }
            let _lock = replica::site_lock(spool)?;
            let guest = bind(&subject, &node, &get)?;
            replica::check_stopped(&guest, &subject, &owner)?;
            wire::run(
                wire::provider_command(VZDUMP, "4h")
                    .args(guest.backup_args())
                    .stdout(Stdio::inherit()),
            )?;
            replica::check_stopped(&guest, &subject, &owner)?;
            Ok(None)
        }
        Operation::Capture { subject } => {
            wire::no_extra(input)?;
            let guest = bind(&subject, &node, &get)?;
            let _lock = storage::lock(spool, &guest)?;
            guest.check(&subject.identity, &get)?;
            wire::run(
                wire::provider_command(VZDUMP, "4h")
                    .args(guest.backup_args())
                    .stdout(Stdio::inherit()),
            )?;
            bind(&subject, &node, &get)?.check(&subject.identity, &get)?;
            Ok(None)
        }
        Operation::Restore {
            subject,
            destination,
            storage,
            bytes,
        } => {
            let original = bind(&subject, &node, &get)?;
            let storage = storage
                .as_deref()
                .filter(|s| Some(*s) == allowed_storage && super::super::key(s))
                .ok_or("This native key cannot restore to the requested Proxmox storage")?;
            let target = original.restore_target(&destination)?;
            let stamp = crate::timefmt::stamp(crate::timefmt::now());
            let archive = format!(
                "vzdump-{}-{}-{}_{}_{}-{}_{}_{}.{}",
                original.kind.name(),
                original.id,
                &stamp[..4],
                &stamp[4..6],
                &stamp[6..8],
                &stamp[9..11],
                &stamp[11..13],
                &stamp[13..],
                original.kind.extension(),
            );
            free_guest_id(&target, &get)?;
            let stage = Stage::new(spool)?;
            let path = stage.path().join(archive);
            wire::accept_bundle(&stage, &path, bytes, input)?;
            free_guest_id(&target, &get)?;
            let (tool, args) =
                target.restore_args(path.to_str().ok_or("Invalid archive path")?, storage);
            wire::run(wire::provider_command(tool, "4h").args(args))?;
            let identity = isolate(&target, &subject.identity)?;
            Ok(Some(Reply::Restored { identity }))
        }
    }
}

pub(super) fn thaw(args: &[String]) -> Res<()> {
    storage::thaw_watchdog(args)
}

#[cfg(test)]
mod tests {
    #[test]
    fn replica_lock_releases_when_a_child_still_holds_a_copy() -> super::Res<()> {
        let spool = crate::testdir::TempDir::new("proxmox-site-lock");
        let first = super::replica::site_lock(&spool)?;
        let inherited = first.inherited_descriptor();
        assert!(matches!(
            super::replica::site_lock(&spool),
            Err(message) if message == "The Proxmox node is running another replica operation"
        ));
        drop(first);
        let _retaken = super::replica::site_lock(&spool)?;
        drop(inherited);
        assert!(super::replica::site_lock(&spool).is_err());
        Ok(())
    }

    #[test]
    fn proxmox_locks_refuse_links_and_non_regular_files() {
        let spool = crate::testdir::TempDir::new("proxmox-lock-files");
        let path = spool.join(".replication.lock");
        let other = spool.join("unrelated");
        std::fs::write(&other, b"intact").unwrap();
        std::os::unix::fs::symlink(&other, path).unwrap();
        assert!(super::replica::site_lock(&spool).is_err());
        assert_eq!(std::fs::read(&other).unwrap(), b"intact");
        assert!(super::operation_lock(std::path::Path::new("/dev/null"), "busy").is_err());
    }

    #[test]
    fn coordinated_storage_and_replica_permissions_are_independent() {
        for (words, expected) in [
            ("", (None, None, false)),
            ("--coordinated-storage", (None, None, true)),
            ("fast", (Some("fast"), None, false)),
            ("fast --coordinated-storage", (Some("fast"), None, true)),
            ("fast vmbr1", (Some("fast"), Some("vmbr1"), false)),
            (
                "fast vmbr1 --coordinated-storage",
                (Some("fast"), Some("vmbr1"), true),
            ),
        ] {
            let args: Vec<_> = words.split_whitespace().map(str::to_string).collect();
            assert_eq!(super::receiver_options(&args).unwrap(), expected);
        }
        for words in [
            "fast vmbr1 unknown",
            "bad/name",
            "fast ../bridge",
            "fast --other",
            "--coordinated-storage vmbr1",
            "--coordinated-storage --coordinated-storage",
        ] {
            let args: Vec<_> = words.split_whitespace().map(str::to_string).collect();
            assert!(super::receiver_options(&args).is_err());
        }
    }

    use super::*;
    use serde_json::json;

    fn guest(object: &str) -> Subject {
        Subject {
            instance: Some("cluster-a".into()),
            object: object.into(),
            identity: "w5qczgiem26qnwzwsoil".into(),
            node: Some("node-a".into()),
        }
    }

    #[test]
    fn restore_keeps_the_provider_and_node_but_uses_only_the_new_vmid() {
        for object in ["qemu:310", "lxc:310"] {
            let subject = guest(object);
            let original = Guest::read(&subject).unwrap();
            assert!(original.restore_target("310").is_err());
            assert!(original.restore_target("0").is_err());
            let target = original.restore_target("417").unwrap();
            assert_eq!(target.id, "417");
            assert_eq!(target.node, original.node);
            assert!(target.kind == original.kind);
            let (_, args) = target.restore_args("/tmp/fixture", "fast");
            assert!(args.contains(&"417"));
            assert!(!args.contains(&"310"));
        }
    }

    #[test]
    fn pve_uid_and_vmid_enforce_exact_provider_boundaries() {
        for good in [
            "00000000000000000000",
            "abcdefghijklmnopqrst",
            "a1b2c3d4e5f6a7b8c9d0",
        ] {
            assert!(valid_uid(good), "{good}");
        }
        for bad in [
            "",
            "a1b2c3d4e5f6a7b8c9d",
            "a1b2c3d4e5f6a7b8c9d00",
            "A1b2c3d4e5f6a7b8c9d0",
            "a1b2c3d4e5f6a7b8c9d-",
            "a1b2c3d4e5f6a7b8c9d\n",
            "a1b2c3d4e5f6a7b8c9é",
        ] {
            assert!(!valid_uid(bad), "{bad:?}");
        }
        for good in ["100", "101", "999999998", "999999999"] {
            assert!(valid_destination(good), "{good}");
        }
        for bad in [
            "",
            "0",
            "99",
            "0100",
            "+100",
            "-100",
            "1e2",
            "100 ",
            "１００",
            "1000000000",
            "4294967296",
        ] {
            assert!(!valid_destination(bad), "{bad:?}");
        }
        let qemu = guest("qemu:310");
        let qemu = Guest::read(&qemu).unwrap();
        let (tool, args) = qemu.restore_args("/backup.vma.zst", "fast");
        assert_eq!(tool, QMRESTORE);
        assert_eq!(
            args,
            [
                "/backup.vma.zst",
                "310",
                "--storage",
                "fast",
                "--unique",
                "1",
                "--force",
                "0",
                "--live-restore",
                "0"
            ]
        );
    }

    #[test]
    fn pve_guests_are_bound_to_node_cluster_and_current_uid() {
        let qemu = guest("qemu:310");
        let response = |path: &str, _: &[&str]| match path {
            "/cluster/status" => Ok(json!([{"type": "cluster", "cluster-id": "cluster-a"}])),
            "/nodes/node-a/qemu/310/status/current" => {
                Ok(json!({"status":"running","uid":qemu.identity}))
            }
            "/nodes/node-a/qemu/310/config" => Ok(
                json!({"scsi0":"data:vm-310-disk-0,iothread=1","net0":"virtio=F2:8E:49:2D:7C:11,bridge=vmbr0"}),
            ),
            _ => Err("unexpected API path".into()),
        };
        assert!(bind(&qemu, "node-b", &response).is_err());
        let target = bind(&qemu, "node-a", &response).unwrap();
        assert!(target.check(&qemu.identity, &response).is_ok());
        assert!(target.check("aaaaaaaaaaaaaaaaaaaa", &response).is_err());
        assert_eq!(
            target.backup_args(),
            [
                "310",
                "--mode",
                "snapshot",
                "--stdout",
                "--compress",
                "zstd"
            ]
        );
    }

    #[test]
    fn standalone_pve_identity_matches_the_collector_without_exposing_machine_id() -> Res<()> {
        let digest = standalone_identity("aabbccddeeaabbccddeeaabbccddee12\n")?;
        assert_eq!(
            digest,
            "standalone:f35da784097c1d3932795a324c6d54a726e2b51e8557910acce6e7e5082bbbad"
        );
        let node = |_: &str, _: &[&str]| Ok(json!([{"type":"node","name":"node-a"}]));
        assert_eq!(cluster(&node, || Ok(digest.clone()))?, digest);
        let advertised = |_: &str, _: &[&str]| {
            Ok(
                json!([{"type":"node","nodeid":0,"name":"node-a","cluster-id":"m4q7z2kd3x6ab5tyw3hc"}]),
            )
        };
        assert_eq!(
            cluster(&advertised, || panic!(
                "unexpected machine identity fallback"
            ))?,
            "m4q7z2kd3x6ab5tyw3hc"
        );
        let conflicting = |_: &str, _: &[&str]| {
            Ok(
                json!([{"type":"cluster","cluster-id":"cluster-a"},{"type":"node","cluster-id":"cluster-b"}]),
            )
        };
        assert!(cluster(&conflicting, || Ok(digest.clone())).is_err());
        let unknown =
            |_: &str, _: &[&str]| Ok(json!([{"type":"cluster"},{"type":"node","name":"node-a"}]));
        assert!(cluster(&unknown, || Ok(digest.clone())).is_err());
        assert!(standalone_identity("invalid-id").is_err());
        Ok(())
    }

    #[test]
    fn pve_restore_is_unique_no_force_and_disables_every_network_link() {
        let ct = guest("lxc:440");
        let target = Guest::read(&ct).unwrap();
        let (tool, args) = target.restore_args("/archive.tar.zst", "fast-storage");
        assert_eq!(tool, PCT);
        assert_eq!(
            args,
            [
                "restore",
                "440",
                "/archive.tar.zst",
                "--storage",
                "fast-storage",
                "--unique",
                "1",
                "--force",
                "0",
                "--onboot",
                "0"
            ]
        );
        assert!(free_guest_id(&target, &|_, _| Ok(json!("440"))).is_ok());
        assert!(free_guest_id(&target, &|_, _| Ok(json!("439"))).is_err());
        assert_eq!(
            isolated_config(
                &json!({"net0":"bridge=vmbr0,link_down=0,ip=dhcp","net9":"bridge=vmbr1"})
            )
            .unwrap(),
            [
                "--onboot",
                "0",
                "--net0",
                "bridge=vmbr0,ip=dhcp,link_down=1",
                "--net9",
                "bridge=vmbr1,link_down=1"
            ]
        );
    }

    #[test]
    fn pve_rejects_partial_capture_and_host_access() {
        assert!(
            protection(
                Kind::Qemu,
                &json!({"scsi0":"fast:vm-102-disk-0","scsi1":"fast:vm-102-disk-1,backup=0"})
            )
            .is_err()
        );
        assert!(
            protection(
                Kind::Lxc,
                &json!({"rootfs":"fast:subvol-303-disk-0,size=8G","mp0":"/host,mp=/data"})
            )
            .is_err()
        );
        assert!(protection(Kind::Lxc, &json!({"rootfs":"fast:subvol-303-disk-0,size=8G","mp0":"fast:subvol-303-disk-1,mp=/data"})).is_err());
        assert!(protection(Kind::Lxc, &json!({"rootfs":"fast:subvol-303-disk-0,size=8G","mp0":"fast:subvol-303-disk-1,mp=/data,backup=1"})).is_ok());
    }
}
