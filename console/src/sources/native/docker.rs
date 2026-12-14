//! A Docker bundle contains container configuration, the committed image, and local volumes.
use super::{
    Res, Target,
    wire::{self, Operation, Reply, Stage, Subject},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, Read, Write},
    path::Path,
    process::{Command, Stdio},
};

mod image;

const DOCKER: &str = "/usr/bin/docker";
const CURL: &str = "/usr/bin/curl";
const SOCKET: &str = "/var/run/docker.sock";
const METADATA_LIMIT: u64 = 4 << 20;
const MAX_VOLUMES: usize = 64;
const BUNDLE_MAGIC: &[u8] = b"AIRGAP-DOCKER-1\n";
const IMAGE: &str = "image.tar";

pub(super) fn container_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn image_id(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(container_id)
}

pub(super) fn valid_destination(value: &str) -> bool {
    crate::validate::name_ok(value, 128) && !container_id(value)
}

fn connection(target: &Target) -> Res<(&str, Subject)> {
    let alias = target
        .profile
        .native
        .as_ref()
        .and_then(|p| p.ssh.as_deref())
        .ok_or("No native Docker connection")?;
    Ok((alias, Subject::new(target, None)))
}

pub(super) fn preflight(target: &Target) -> Res<()> {
    let (alias, subject) = connection(target)?;
    wire::check(alias, subject)
}

pub(super) fn capture(target: &Target, bundle: &Path) -> Res<()> {
    let (alias, subject) = connection(target)?;
    wire::capture(alias, subject, bundle)?;
    let mut file = File::open(bundle).map_err(|_| "Cannot open the Docker bundle")?;
    let size = file
        .metadata()
        .map_err(|_| "Cannot measure the Docker bundle")?
        .len();
    let header = read_header(&mut file, size)?;
    header.matches(target.instance.as_deref(), &target.object)
}

fn check_new_id(id: &str, original: &str) -> Res<()> {
    if !container_id(id) || id == original {
        return Err("Docker did not confirm a distinct restored container ID".into());
    }
    Ok(())
}

pub(super) fn restore(target: &Target, bundle: &Path, destination: &str) -> Res<String> {
    let (alias, subject) = connection(target)?;
    let id = wire::restore(alias, subject, bundle, destination, None)?;
    check_new_id(&id, &target.identity)?;
    Ok(format!(
        "Restored {destination} ({}). The container is stopped and has no network.",
        &id[..12]
    ))
}

fn docker() -> Command {
    let mut command = wire::provider_command(DOCKER, "4h");
    command.args(["--host", "unix:///var/run/docker.sock"]);
    command
}

fn json_response<T: serde::de::DeserializeOwned>(command: &mut Command) -> Res<T> {
    let bytes = wire::text(command, METADATA_LIMIT)?;
    serde_json::from_slice(&bytes).map_err(|_| "Invalid Docker provider response".into())
}

fn docker_text(command: &mut Command, limit: u64) -> Res<String> {
    String::from_utf8(wire::text(command, limit)?)
        .map(|v| v.trim().into())
        .map_err(|_| "Invalid Docker provider output".into())
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
struct State {
    status: String,
    running: bool,
    started_at: String,
    finished_at: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
struct Mount {
    #[serde(rename = "Type")]
    kind: String,
    #[serde(default)]
    name: String,
    driver: Option<String>,
    destination: String,
    #[serde(rename = "RW")]
    writable: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
struct Container {
    id: String,
    name: String,
    state: State,
    config: Value,
    host_config: Value,
    mounts: Vec<Mount>,
}

impl Container {
    fn open(id: &str) -> Res<Self> {
        let rows: Vec<Self> = json_response(docker().args(["container", "inspect", id]))?;
        Self::from_inspect(rows, id)
    }

    fn from_inspect(rows: Vec<Self>, id: &str) -> Res<Self> {
        let [mut row]: [Self; 1] = rows
            .try_into()
            .map_err(|_| "Docker did not report exactly one container")?;
        if row.id != id {
            return Err("Docker reported a different container ID".into());
        }
        // Docker enumerates the mount map in an arbitrary order on each inspect.
        row.mounts
            .sort_unstable_by(|a, b| a.destination.cmp(&b.destination));
        Ok(row)
    }

    fn volumes(&self) -> Res<BTreeSet<String>> {
        if self.state.running || !matches!(self.state.status.as_str(), "created" | "exited") {
            return Err("Stop the Docker container before a native backup".into());
        }
        if !self.config.is_object()
            || !self.host_config.is_object()
            || self.config["Labels"]
                .as_object()
                .is_some_and(|labels| labels.keys().any(|k| k.starts_with("com.docker.swarm.")))
            || self.host_config["Tmpfs"]
                .as_object()
                .is_some_and(|v| !v.is_empty())
        {
            return Err(
                "This Docker configuration requires a standalone container with local volumes"
                    .into(),
            );
        }
        let mut targets = BTreeSet::new();
        let mut volumes = BTreeSet::new();
        for m in &self.mounts {
            if m.kind != "volume"
                || m.driver.as_deref() != Some("local")
                || !crate::validate::name_ok(&m.name, 128)
                || !valid_mount_target(&m.destination)
                || !targets.insert(&m.destination)
            {
                return Err(
                    "Docker backup requires local volume mounts with distinct destinations".into(),
                );
            }
            volumes.insert(m.name.clone());
        }
        if self.mounts.len() > MAX_VOLUMES
            || self.config["Volumes"]
                .as_object()
                .is_some_and(|declared| declared.keys().any(|v| !targets.contains(v)))
        {
            return Err("Docker reported unaccounted image volumes or too many mounts".into());
        }
        Ok(volumes)
    }
}

fn valid_mount_target(path: &str) -> bool {
    path.len() <= 4096
        && path.strip_prefix('/').is_some_and(|p| {
            p.split('/').all(|part| {
                !part.is_empty()
                    && part != "."
                    && part != ".."
                    && !part.chars().any(char::is_control)
            })
        })
}

fn daemon(subject: &Subject) -> Res<String> {
    if subject.node.is_some()
        || !container_id(&subject.object)
        || subject.identity != subject.object
    {
        return Err("Invalid native Docker identity".into());
    }
    let raw = docker_text(
        docker().args(["info", "--format", "{{.OSType}} {{.ID}}"]),
        512,
    )?;
    let id = raw
        .strip_prefix("linux ")
        .filter(|id| super::super::platforms::docker_daemon_id(id))
        .ok_or("The native Docker worker requires a Linux daemon with a stable ID")?;
    if subject.instance.as_deref() != Some(id) {
        return Err("The native Docker connection reported a different daemon".into());
    }
    Ok(id.into())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct VolumeInfo {
    name: String,
    driver: String,
    scope: String,
    options: Option<Value>,
    labels: Option<BTreeMap<String, String>>,
}

fn volume(name: &str) -> Res<VolumeInfo> {
    let rows: Vec<VolumeInfo> = json_response(docker().args(["volume", "inspect", name]))?;
    let [row]: [VolumeInfo; 1] = rows
        .try_into()
        .map_err(|_| "Docker did not report exactly one volume")?;
    if row.name != name
        || row.driver != "local"
        || row.scope != "local"
        || row
            .options
            .as_ref()
            .is_some_and(|v| v.as_object().is_none_or(|v| !v.is_empty()))
    {
        return Err("The Docker volume driver or options reference external data".into());
    }
    Ok(row)
}

fn available_volume(name: &str) -> Res<()> {
    volume(name)?;
    let filter = format!("volume={name}");
    let running = docker_text(
        docker().args(["container", "ls", "-q", "--filter", &filter]),
        64 << 10,
    )?;
    if !running.is_empty() {
        return Err("A running Docker container uses a selected volume".into());
    }
    Ok(())
}

fn utility(image: &str) -> Res<()> {
    if !image_id(image) {
        return Err("Configure a pinned Docker utility image ID".into());
    }
    let id = docker_text(
        docker().args(["image", "inspect", "--format", "{{.Id}}", image]),
        256,
    )?;
    if id != image {
        return Err("The pinned Docker utility image is not installed".into());
    }
    Ok(())
}

fn tar_volume(image: &str, volume: &str, extract: bool) -> Command {
    let mut command = docker();
    // The utility image is provisioned locally. Its container can only access a
    // single named volume and never shares the original workload's namespaces.
    let access = if extract { "" } else { ",readonly" };
    command.args([
        "container",
        "run",
        "--rm",
        "--interactive",
        "--pull",
        "never",
        "--network",
        "none",
        "--read-only",
        "--user",
        "0:0",
        "--cap-drop",
        "ALL",
        "--cap-add",
        "DAC_OVERRIDE",
        "--security-opt",
        "no-new-privileges",
    ]);
    if extract {
        command.args(["--cap-add", "CHOWN", "--cap-add", "FOWNER"]);
    }
    command
        .arg("--mount")
        .arg(format!(
            "type=volume,src={volume},dst=/payload,volume-nocopy{access}"
        ))
        .args([
            "--entrypoint",
            "/usr/bin/tar",
            image,
            "--numeric-owner",
            "--acls",
            "--xattrs",
            "--sparse",
            if extract { "-xpf" } else { "-cpf" },
            "-",
            "-C",
            "/payload",
        ]);
    if !extract {
        command.arg(".");
    }
    command
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct VolumeMember {
    name: String,
    bytes: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Header {
    daemon: String,
    container: Container,
    image: String,
    image_bytes: u64,
    volumes: Vec<VolumeMember>,
}

impl Header {
    fn matches(&self, daemon: Option<&str>, container: &str) -> Res<()> {
        if Some(self.daemon.as_str()) != daemon || self.container.id != container {
            return Err("The Docker bundle belongs to a different daemon or container".into());
        }
        Ok(())
    }

    fn payload_len(&self) -> Res<u64> {
        let expected = self.container.volumes()?;
        let actual: BTreeSet<_> = self.volumes.iter().map(|v| v.name.clone()).collect();
        if !image_id(&self.image)
            || self.image_bytes == 0
            || actual != expected
            || actual.len() != self.volumes.len()
            || self.volumes.iter().any(|v| v.bytes == 0)
        {
            return Err("The Docker bundle is missing an image or volume member".into());
        }
        self.volumes
            .iter()
            .try_fold(self.image_bytes, |total, volume| {
                total
                    .checked_add(volume.bytes)
                    .ok_or_else(|| "Invalid Docker member lengths".into())
            })
    }
}

fn read_header(file: &mut File, total: u64) -> Res<Header> {
    let mut magic = [0; BUNDLE_MAGIC.len()];
    let mut length = [0; 4];
    file.read_exact(&mut magic)
        .and_then(|_| file.read_exact(&mut length))
        .map_err(|_| "Incomplete Docker bundle header")?;
    let len = u32::from_be_bytes(length) as u64;
    if magic != BUNDLE_MAGIC || len > METADATA_LIMIT {
        return Err("Unsupported Docker bundle format".into());
    }
    let mut bytes = vec![0; len as usize];
    file.read_exact(&mut bytes)
        .map_err(|_| "Incomplete Docker bundle metadata")?;
    let header: Header =
        serde_json::from_slice(&bytes).map_err(|_| "Invalid Docker bundle metadata")?;
    let prefix = BUNDLE_MAGIC.len() as u64 + length.len() as u64 + len;
    if prefix.checked_add(header.payload_len()?) != Some(total) {
        return Err("Docker bundle payload does not match its member sizes".into());
    }
    Ok(header)
}

fn emit(stage: &Path, header: &Header, output: &mut dyn Write) -> Res<()> {
    let metadata =
        serde_json::to_vec(header).map_err(|_| "Cannot encode Docker bundle metadata")?;
    if metadata.len() as u64 > METADATA_LIMIT {
        return Err("Docker configuration exceeds the bundle metadata limit".into());
    }
    output
        .write_all(BUNDLE_MAGIC)
        .and_then(|_| output.write_all(&(metadata.len() as u32).to_be_bytes()))
        .and_then(|_| output.write_all(&metadata))
        .map_err(|_| "Cannot send Docker bundle header")?;
    let mut image = File::open(stage.join(IMAGE)).map_err(|_| "Missing Docker image archive")?;
    copy_member(&mut image, output, header.image_bytes)?;
    wire::no_extra(&mut image)?;
    for (index, volume) in header.volumes.iter().enumerate() {
        let mut file =
            File::open(volume_path(stage, index)).map_err(|_| "Missing Docker volume archive")?;
        copy_member(&mut file, output, volume.bytes)?;
        wire::no_extra(&mut file)?;
    }
    output
        .flush()
        .map_err(|_| "Cannot finish sending the Docker bundle".into())
}

fn copy_member(input: &mut dyn Read, out: &mut dyn Write, length: u64) -> Res<()> {
    if io::copy(&mut input.take(length), out).map_err(|_| "Cannot transfer Docker bundle member")?
        != length
    {
        return Err("Docker bundle member ended early".into());
    }
    Ok(())
}

fn volume_path(stage: &Path, index: usize) -> std::path::PathBuf {
    stage.join(format!("volume-{index}.tar"))
}

fn save_member(mut command: Command, path: &Path, stage: &Stage) -> Res<u64> {
    let limit = stage.capacity()?;
    if limit == 0 {
        return Err("The Docker spool has reached its reserve".into());
    }
    let mut file = wire::new_file(path)?;
    let mut child = command
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| "Cannot start Docker capture")?;
    let out = child.stdout.take().expect("piped output");
    let copied = io::copy(&mut out.take(limit.saturating_add(1)), &mut file);
    let status = child.wait().map_err(|_| "Cannot wait for Docker capture")?;
    let bytes = copied.map_err(|_| "Cannot save Docker bundle member")?;
    if !status.success() || bytes == 0 || bytes > limit {
        return Err(
            "Docker did not produce a complete bundle member within the spool capacity".into(),
        );
    }
    Ok(bytes)
}

fn stage_id(stage: &Stage) -> &str {
    stage
        .path()
        .file_name()
        .and_then(|v| v.to_str())
        .expect("generated native staging name")
}

// The Docker CLI can print flag warnings on stdout before a successful commit ID.
// Use the local Engine response for both creates so an ID never comes from display text.
#[derive(Deserialize)]
struct Created {
    #[serde(rename = "Id")]
    id: String,
}

fn post_id(path: &str, mut body: &[u8], timeout: &str) -> Res<String> {
    let mut command = wire::provider_command(CURL, timeout);
    command
        .args([
            "-q",
            "--unix-socket",
            SOCKET,
            "--fail",
            "--silent",
            "--noproxy",
            "*",
            "--header",
            "Content-Type: application/json",
            "--data-binary",
            "@-",
        ])
        .arg(format!("http://localhost/{path}"));
    let bytes = body.len() as u64;
    let reply = feed(command, &mut body, bytes)?;
    serde_json::from_slice::<Created>(&reply)
        .map(|created| created.id)
        .map_err(|_| "Invalid Docker creation response".into())
}

fn capture_bundle(spool: &Path, image: &str, daemon: String, subject: &Subject) -> Res<()> {
    let container = Container::open(&subject.object)?;
    let volumes = container.volumes()?;
    for name in &volumes {
        available_volume(name)?;
    }
    let stage = Stage::new(spool)?;
    let id = post_id(
        &format!(
            "commit?container={}&pause=0&comment={}",
            container.id,
            stage_id(&stage)
        ),
        b"{}",
        "4h",
    )?;
    if !image_id(&id) {
        return Err("Docker did not return the captured image ID".into());
    }
    let captured: Res<Header> = (|| {
        let mut command = docker();
        command.args(["image", "save", &id]);
        let image_bytes = save_member(command, &stage.path().join(IMAGE), &stage)?;
        let mut members = vec![];
        for (index, name) in volumes.into_iter().enumerate() {
            available_volume(&name)?;
            let bytes = save_member(
                tar_volume(image, &name, false),
                &volume_path(stage.path(), index),
                &stage,
            )?;
            available_volume(&name)?;
            members.push(VolumeMember { name, bytes });
        }
        if Container::open(&subject.object)? != container {
            return Err("Docker container state or configuration changed during backup".into());
        }
        Ok(Header {
            daemon,
            container,
            image: id.clone(),
            image_bytes,
            volumes: members,
        })
    })();
    let clean = wire::run(docker().args(["image", "rm", "--no-prune", &id]));
    let header = captured?;
    clean.map_err(|_| "The temporary Docker image could not be released")?;
    emit(stage.path(), &header, &mut io::stdout().lock())
}

fn orchestration_label(key: &str) -> bool {
    [
        "com.docker.compose.",
        "com.docker.stack.",
        "com.docker.swarm.",
    ]
    .iter()
    .any(|prefix| key.starts_with(prefix))
}

fn managed(config: &Value) -> bool {
    config["Labels"]
        .as_object()
        .is_some_and(|labels| labels.keys().any(|key| orchestration_label(key)))
}

fn strip_labels(config: &mut Map<String, Value>) {
    if let Some(labels) = config.get_mut("Labels").and_then(Value::as_object_mut) {
        labels.retain(|key, _| !orchestration_label(key));
    }
}

fn isolated_create(header: &Header, volumes: &BTreeMap<String, String>) -> Res<Value> {
    let mut config = header
        .container
        .config
        .as_object()
        .ok_or("Invalid Docker container config")?
        .clone();
    config.insert("Image".into(), json!(header.image));
    for identity in ["Hostname", "Domainname", "MacAddress"] {
        config.remove(identity);
    }
    strip_labels(&mut config);
    let original = &header.container.host_config;
    let mut host = Map::new();
    for key in [
        "Memory",
        "MemorySwap",
        "MemoryReservation",
        "CpuShares",
        "NanoCpus",
        "CpuQuota",
        "CpuPeriod",
        "CpusetCpus",
        "CpusetMems",
        "PidsLimit",
        "ShmSize",
        "ReadonlyRootfs",
        "Init",
        "Ulimits",
    ] {
        if let Some(value) = original.get(key) {
            host.insert(key.into(), value.clone());
        }
    }
    let mounts: Vec<Value> = header.container.mounts.iter().map(|m| {
        let volume = volumes.get(&m.name).ok_or("Missing restored Docker volume")?;
        Ok(json!({"Type":"volume","Source":volume,"Target":m.destination,"ReadOnly":!m.writable,"VolumeOptions":{"NoCopy":true}}))
    }).collect::<Res<_>>()?;
    host.insert("Mounts".into(), json!(mounts));
    host.insert("NetworkMode".into(), json!("none"));
    host.insert("RestartPolicy".into(), json!({"Name":"no"}));
    config.insert("HostConfig".into(), json!(host));
    config.insert("NetworkingConfig".into(), json!({}));
    Ok(json!(config))
}

fn feed(mut command: Command, input: &mut (impl Read + Send), bytes: u64) -> Res<Vec<u8>> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| "Cannot start a Docker command")?;
    let mut stdin = child.stdin.take().expect("piped input");
    let stdout = child.stdout.take().expect("piped output");
    let mut reply = vec![];
    let (read, written) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || copy_member(input, &mut stdin, bytes));
        let read = stdout.take(METADATA_LIMIT + 1).read_to_end(&mut reply);
        (read, writer.join().is_ok_and(|written| written.is_ok()))
    });
    let status = child
        .wait()
        .map_err(|_| "Cannot wait for a Docker command")?;
    if status.success() && written && read.is_ok() && reply.len() as u64 <= METADATA_LIMIT {
        Ok(reply)
    } else {
        Err("Docker could not complete the requested transfer".into())
    }
}

fn clone_exists(destination: &str) -> Res<bool> {
    let names = docker_text(
        docker().args(["container", "ls", "--all", "--format", "{{.Names}}"]),
        METADATA_LIMIT,
    )?;
    Ok(names.lines().any(|name| name == destination))
}

fn new_volume(stage: &Stage, index: usize) -> Res<String> {
    let owner = stage_id(stage);
    let name = format!("airgap-{owner}-{index}");
    let label = format!("airgap.restore={owner}");
    let reply = docker_text(
        docker().args([
            "volume", "create", "--driver", "local", "--label", &label, &name,
        ]),
        256,
    )?;
    let volume = volume(&name)?;
    if reply != name
        || volume
            .labels
            .as_ref()
            .and_then(|v| v.get("airgap.restore"))
            .map(String::as_str)
            != Some(owner)
    {
        return Err("Docker did not confirm the ownership of a fresh restore volume".into());
    }
    Ok(name)
}

fn confirm_clone(
    container: &Container,
    destination: &str,
    header: &Header,
    volumes: &BTreeMap<String, String>,
) -> Res<()> {
    let mut observed = BTreeSet::new();
    if container.name.strip_prefix('/') != Some(destination)
        || container.state.status != "created"
        || container.state.running
        || managed(&container.config)
        || container.host_config["NetworkMode"] != "none"
        || container.host_config["RestartPolicy"]["Name"] != "no"
        || container.mounts.len() != header.container.mounts.len()
        || container.mounts.iter().any(|mounted| {
            mounted.kind != "volume"
                || mounted.driver.as_deref() != Some("local")
                || !observed.insert(&mounted.destination)
                || !header.container.mounts.iter().any(|original| {
                    original.destination == mounted.destination
                        && original.writable == mounted.writable
                        && volumes.get(&original.name) == Some(&mounted.name)
                })
        })
    {
        return Err(
            "Docker could not confirm the stopped, isolated container and its independent volumes"
                .into(),
        );
    }
    Ok(())
}

fn restore_bundle(
    spool: &Path,
    image: &str,
    subject: &Subject,
    destination: &str,
    bytes: u64,
    input: &mut dyn Read,
) -> Res<String> {
    if !valid_destination(destination) || clone_exists(destination)? {
        return Err("Choose a new Docker container name".into());
    }
    let stage = Stage::new(spool)?;
    let path = stage.path().join("restore.bundle");
    wire::accept_bundle(&stage, &path, bytes, input)?;
    let mut file = File::options()
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|_| "Cannot reopen the Docker bundle")?;
    let mut header = read_header(&mut file, bytes)?;
    header.matches(subject.instance.as_deref(), &subject.object)?;
    if managed(&header.container.config) {
        header.image = image::isolate(&mut file, header.image_bytes, &header.image)?;
    }
    let mut command = docker();
    command.args(["image", "load", "--quiet"]);
    feed(command, &mut file, header.image_bytes)?;
    utility(&header.image)?;
    let mut volumes = BTreeMap::new();
    let restored = (|| {
        for (index, member) in header.volumes.iter().enumerate() {
            let name = new_volume(&stage, index)?;
            volumes.insert(member.name.clone(), name.clone());
            feed(tar_volume(image, &name, true), &mut file, member.bytes)?;
        }
        wire::no_extra(&mut file)?;
        let config = serde_json::to_vec(&isolated_create(&header, &volumes)?)
            .map_err(|_| "Cannot encode isolated Docker container configuration")?;
        let id = post_id(
            &format!("containers/create?name={destination}"),
            &config,
            "1m",
        )?;
        check_new_id(&id, &subject.identity)?;
        confirm_clone(&Container::open(&id)?, destination, &header, &volumes)?;
        Ok(id)
    })();
    if restored.is_err() {
        for volume in volumes.values() {
            // The daemon refuses removal when an unconfirmed copy references a volume.
            let _ = wire::run(docker().args(["volume", "rm", volume]));
        }
    }
    restored
}

pub(super) fn receive(
    spool: &Path,
    image: &str,
    operation: Operation,
    input: &mut dyn Read,
) -> Res<Option<Reply>> {
    utility(image)?;
    match operation {
        Operation::Check { subject } => {
            wire::no_extra(input)?;
            daemon(&subject)?;
            for name in Container::open(&subject.object)?.volumes()? {
                available_volume(&name)?;
            }
            Ok(Some(Reply::Ready))
        }
        Operation::Capture { subject } => {
            wire::no_extra(input)?;
            let instance = daemon(&subject)?;
            capture_bundle(spool, image, instance, &subject)?;
            Ok(None)
        }
        Operation::Restore {
            subject,
            destination,
            storage: None,
            bytes,
        } => {
            daemon(&subject)?;
            let identity = restore_bundle(spool, image, &subject, &destination, bytes, input)?;
            Ok(Some(Reply::Restored { identity }))
        }
        _ => Err("Docker restore targets a container name and separate local volumes".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checked_header() -> Header {
        let container = json!({
            "Id":"a".repeat(64),"Name":"/store","State":{"Status":"exited","Running":false,"StartedAt":"2026-01-14T03:02:01Z","FinishedAt":"2026-01-14T03:04:01Z"},
            "Config":{"Image":"example/app:12","Hostname":"old","Env":["MODE=offline"],"Entrypoint":["/run"],"Volumes":{"/var/data":{}},"Labels":{"org.example.app":"store","com.docker.compose.project":"old"}},
            "HostConfig":{"NetworkMode":"host","Privileged":true,"Binds":["/host:/host"],"Memory":536870912,"RestartPolicy":{"Name":"always"}},
            "Mounts":[{"Type":"volume","Name":"store-vol","Driver":"local","Destination":"/var/data","RW":true}]
        });
        Header {
            daemon: "fixture-daemon".into(),
            container: serde_json::from_value(container).unwrap(),
            image: format!("sha256:{}", "b".repeat(64)),
            image_bytes: 8192,
            volumes: vec![VolumeMember {
                name: "store-vol".into(),
                bytes: 16384,
            }],
        }
    }

    #[test]
    fn clone_uses_captured_runtime_config_and_private_volume_without_host_bindings() -> Res<()> {
        let header = checked_header();
        assert_eq!(header.payload_len()?, 24576);
        assert!(
            header
                .matches(Some("wrong-daemon"), &"a".repeat(64))
                .is_err()
        );
        let config = isolated_create(
            &header,
            &BTreeMap::from([("store-vol".into(), "new-vol".into())]),
        )?;
        assert_eq!(config["Env"], json!(["MODE=offline"]));
        assert_eq!(config["Entrypoint"], json!(["/run"]));
        assert_eq!(config["Hostname"], Value::Null);
        assert_eq!(config["Labels"]["com.docker.compose.project"], Value::Null);
        assert_eq!(config["Labels"]["org.example.app"], "store");
        assert_eq!(config["HostConfig"]["Memory"], 536870912);
        assert_eq!(config["HostConfig"]["Binds"], Value::Null);
        assert_eq!(config["HostConfig"]["Privileged"], Value::Null);
        assert_eq!(config["HostConfig"]["Mounts"][0]["Source"], "new-vol");
        assert_eq!(config["HostConfig"]["Mounts"][0]["Target"], "/var/data");
        assert_eq!(config["HostConfig"]["NetworkMode"], "none");
        assert_eq!(config["HostConfig"]["RestartPolicy"]["Name"], "no");
        Ok(())
    }

    #[test]
    fn inspect_ignores_mount_order_only_and_requires_the_selected_identity() -> Res<()> {
        let mut row = checked_header().container;
        let mut mount = row.mounts[0].clone();
        mount.destination = "/tmp2".into();
        row.mounts.push(mount);
        let id = row.id.clone();
        let check = |row: Container| Container::from_inspect(vec![row], &id);
        let original = check(row.clone())?;
        row.mounts.reverse();
        assert_eq!(original, check(row.clone())?);
        row.mounts[0].writable = !row.mounts[0].writable;
        assert_ne!(original, check(row.clone())?);
        assert!(Container::from_inspect(vec![row.clone(), row.clone()], &id).is_err());
        row.id = "d".repeat(64);
        assert!(check(row).is_err());
        Ok(())
    }

    #[test]
    fn engine_creation_uses_a_single_structured_id() {
        let id = format!("sha256:{}", "e".repeat(64));
        let parsed = serde_json::from_value::<Created>(json!({"Id":id,"Warnings":[]})).unwrap();
        assert_eq!(parsed.id, id);
        let original = "1".repeat(64);
        assert!(check_new_id(&"a".repeat(64), &original).is_ok());
        assert!(check_new_id(&original, &original).is_err());
        assert!(check_new_id("truncated", &original).is_err());
        assert!(serde_json::from_str::<Created>(&format!("warning\\n{id}")).is_err());
        assert!(serde_json::from_value::<Created>(json!({"message":id})).is_err());
    }

    #[test]
    fn docker_names_and_absolute_mount_paths_have_closed_boundaries() {
        assert!(valid_destination("clone-1.data_2"));
        assert!(valid_destination(&"a".repeat(128)));
        for invalid in [
            "",
            "-flag",
            "name/child",
            "web&other=1",
            "clone\n",
            "über",
            &"a".repeat(64),
            &"z".repeat(129),
        ] {
            assert!(!valid_destination(invalid), "{invalid:?}");
        }
        for valid in ["/data", "/var/lib/shared space", "/État/.local"] {
            assert!(valid_mount_target(valid), "{valid}");
        }
        assert!(valid_mount_target(&format!("/{}", "x".repeat(4095))));
        assert!(!valid_mount_target(&format!("/{}", "x".repeat(4096))));
        for invalid in [
            "",
            "/",
            "//data",
            "data",
            "/data/",
            "/./data",
            "/data/../etc",
            "/data/.",
            "/data//child",
            "/data/evil\x00",
            "/data/evil\n",
        ] {
            assert!(!valid_mount_target(invalid), "{invalid:?}");
        }
    }

    #[test]
    fn docker_restore_receipt_requires_an_isolated_clone_and_all_local_mounts() -> Res<()> {
        let mut header = checked_header();
        let mut cache = header.container.mounts[0].clone();
        cache.name = "cache".into();
        cache.destination = "/var/cache".into();
        cache.writable = false;
        header.container.mounts.push(cache);
        let volumes: BTreeMap<String, String> = BTreeMap::from([
            ("store-vol".into(), "airgap-data-copy".into()),
            ("cache".into(), "airgap-cache-copy".into()),
        ]);
        let mut clone = header.container.clone();
        clone.id = "c".repeat(64);
        clone.name = "/isolated".into();
        clone.state.status = "created".into();
        clone.host_config = json!({"NetworkMode":"none","RestartPolicy":{"Name":"no"}});
        for mount in &mut clone.mounts {
            mount.name = volumes.get(&mount.name).unwrap().clone();
        }
        clone.mounts.reverse();
        assert!(confirm_clone(&clone, "isolated", &header, &volumes).is_err());
        strip_labels(clone.config.as_object_mut().unwrap());
        confirm_clone(&clone, "isolated", &header, &volumes)?;
        assert!(confirm_clone(&clone, "wrong-name", &header, &volumes).is_err());

        let cases: &[fn(&mut Container)] = &[
            |v| v.config["Labels"]["com.docker.compose.project"] = json!(""),
            |v| v.config["Labels"]["com.docker.stack.namespace"] = json!("old"),
            |v| v.config["Labels"]["com.docker.swarm.service.name"] = json!("original"),
            |v| v.state.running = true,
            |v| v.state.status = "exited".into(),
            |v| v.host_config["NetworkMode"] = json!("bridge"),
            |v| v.host_config["RestartPolicy"]["Name"] = json!("always"),
            |v| v.mounts.clear(),
            |v| v.mounts[0].name = "cache".into(),
            |v| v.mounts[0].writable = true,
            |v| v.mounts[0].kind = "bind".into(),
            |v| v.mounts[0].driver = Some("nfs".into()),
            |v| v.mounts[0].driver = None,
            |v| v.mounts[0].destination = "/var/elsewhere".into(),
            |v| v.mounts[1] = v.mounts[0].clone(),
        ];
        for (case, modify) in cases.iter().enumerate() {
            let mut bad = clone.clone();
            modify(&mut bad);
            assert!(
                confirm_clone(&bad, "isolated", &header, &volumes).is_err(),
                "case {case}"
            );
        }
        Ok(())
    }

    #[test]
    fn live_containers_missing_members_and_external_mounts_fail_closed() {
        let mut header = checked_header();
        header.container.state.running = true;
        assert!(header.payload_len().is_err());
        header.container.state.running = false;
        header.container.mounts[0].kind = "bind".into();
        assert!(header.payload_len().is_err());
        header.container.mounts[0].kind = "volume".into();
        header.volumes.clear();
        assert!(header.payload_len().is_err());
    }

    #[test]
    fn docker_bundle_keeps_configuration_image_and_volume_payloads_in_order() -> Res<()> {
        let stage = crate::testdir::TempDir::new("docker-bundle");
        let mut header = checked_header();
        let image = b"image tar\0bytes";
        let volume = b"volume tar\xffbytes";
        header.image_bytes = image.len() as u64;
        header.volumes[0].bytes = volume.len() as u64;
        std::fs::write(stage.join(IMAGE), image).unwrap();
        std::fs::write(volume_path(&stage, 0), volume).unwrap();
        let mut archive = vec![];
        emit(&stage, &header, &mut archive)?;
        let saved = stage.join("archive");
        std::fs::write(&saved, &archive).unwrap();
        let mut file = File::open(saved).unwrap();
        let opened = read_header(&mut file, archive.len() as u64)?;
        assert_eq!(opened.container, header.container);
        assert_eq!(opened.image, header.image);
        opened.matches(Some("fixture-daemon"), &header.container.id)?;
        let mut restored = vec![];
        copy_member(&mut file, &mut restored, opened.image_bytes)?;
        assert_eq!(restored, image);
        restored.clear();
        copy_member(&mut file, &mut restored, opened.volumes[0].bytes)?;
        assert_eq!(restored, volume);
        wire::no_extra(&mut file)?;
        std::fs::write(volume_path(&stage, 0), b"truncated").unwrap();
        assert!(emit(&stage, &header, &mut io::sink()).is_err());
        Ok(())
    }
}
