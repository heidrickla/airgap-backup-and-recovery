//! Secondary vSphere sources export OVF disks through the provider's NFC lease.
mod ovf;
mod place;
pub(in crate::sources) mod replica;

use super::{Platform, Res, Target, collect, wire};
use crate::native_point::Consistency;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{collections::BTreeSet, fs, path::Path, process::Command};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    #[serde(default)]
    pub quiesce: bool,
    pub restore: Option<Placement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replica_network: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Placement {
    datacenter: String,
    datastore: String,
    folder: String,
    pool: String,
    host: String,
    network: String,
}

impl Settings {
    pub(super) fn check(&self) -> bool {
        self.restore.as_ref().is_none_or(|r| {
            [
                &r.datacenter,
                &r.datastore,
                &r.folder,
                &r.pool,
                &r.host,
                &r.network,
            ]
            .into_iter()
            .all(|p| exact_path(p))
        }) && self.replica_network.as_deref().is_none_or(|service| {
            exact_path(service) && self.restore.as_ref().is_some_and(|r| r.network != service)
        })
    }
}

fn exact_path(p: &str) -> bool {
    p.len() <= 1024
        && p.strip_prefix('/').is_some_and(|parts| {
            parts.split('/').all(|part| {
                !part.trim().is_empty()
                    && !matches!(part, "." | "..")
                    && !part
                        .chars()
                        .any(|c| c.is_control() || "*?[]\\%".contains(c))
            })
        })
}

pub(in crate::sources) fn valid_destination(value: &str) -> bool {
    crate::validate::name_ok(value, 80)
}

pub(in crate::sources) fn valid_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

pub(in crate::sources) fn object_ref(value: &str) -> bool {
    crate::validate::name_ok(value, 128)
}

pub(super) fn restore_label(target: &Target) -> Option<String> {
    if connected(target) {
        return Some(format!(
            "{} (switched off, with its network disconnected)",
            target.label
        ));
    }
    let p = settings(target).ok()?.restore.as_ref()?;
    Some(format!("{} · {} · {}", p.folder, p.datastore, p.network))
}

/// Whether the system was connected by login. Such a system has no settings made by hand, so a
/// restore finds its own place, and UEFI machines are copied with their boot settings. The
/// connections of the site file, and the replicas built on them, stay with BIOS.
fn connected(target: &Target) -> bool {
    target.profile.folder.is_some()
}

fn settings(target: &Target) -> Res<&Settings> {
    target
        .profile
        .native
        .as_ref()
        .and_then(|p| p.vmware.as_ref())
        .ok_or_else(|| "Missing native VMware settings".into())
}

fn json_output(target: &Target, args: &[&str]) -> Res<Value> {
    let raw = collect::govc(&target.profile, args)?;
    serde_json::from_str(&raw).map_err(|_| "Invalid VMware API response".into())
}

fn command(target: &Target, timeout: &str, args: &[&str]) -> Res<Command> {
    let mut command = collect::govc_command(&target.profile, timeout)?;
    command.args(args);
    Ok(command)
}

fn endpoint(target: &Target) -> Res<()> {
    let about = json_output(target, &["about", "-json"])?;
    let about = &about["about"];
    let instance = match (target.profile.platform, about["apiType"].as_str()) {
        (Platform::Vcenter | Platform::Tenant, Some("VirtualCenter")) => {
            about["instanceUuid"].as_str().map(str::to_owned)
        }
        (Platform::Esxi, Some("HostAgent")) => {
            let hosts = collect::govc(&target.profile, &["find", "-i", "-type", "h", "/"])?;
            let mut hosts = hosts.lines();
            let host = hosts
                .next()
                .filter(|v| valid_reference(v, "HostSystem"))
                .ok_or("No standalone ESXi host")?;
            if hosts.next().is_some() {
                return Err("More than one ESXi host reported".into());
            }
            properties(target, host, &["hardware.systemInfo.uuid"])?["hardware.systemInfo.uuid"]
                .as_str()
                .map(str::to_owned)
        }
        _ => return Err("The VMware endpoint reported a different provider type".into()),
    };
    let expected = if target.profile.platform == Platform::Tenant {
        Some(super::tenant::enrolled(target)?.vcenter.as_str())
    } else {
        target.instance.as_deref()
    };
    if instance
        .as_deref()
        .zip(expected)
        .is_none_or(|(actual, expected)| !actual.eq_ignore_ascii_case(expected))
    {
        return Err("The VMware endpoint reported a different instance identity".into());
    }
    Ok(())
}

fn valid_reference(candidate: &str, kind: &str) -> bool {
    candidate
        .split_once(':')
        .is_some_and(|(kind_name, id)| kind_name == kind && reference_id(kind, id))
}

fn reference_id(kind: &str, id: &str) -> bool {
    // Direct ESXi embeds the port group name in the MoRef, e.g. HaNetwork-VM Network.
    if kind == "Network"
        && let Some(name) = id.strip_prefix("HaNetwork-")
    {
        return id.len() <= 128 && name.split(' ').all(object_ref);
    }
    object_ref(id)
}

fn reference(target: &Target) -> Res<String> {
    if target.profile.platform == Platform::Tenant {
        let binding = super::tenant::enrolled(target)?.member(&target.object, &target.identity)?;
        return Ok(format!("VirtualMachine:{}", binding.moref));
    }
    if !object_ref(&target.object) || !valid_uuid(&target.identity) {
        return Err("Invalid VMware workload identity".into());
    }
    Ok(format!("VirtualMachine:{}", target.object))
}

fn properties(target: &Target, object: &str, names: &[&str]) -> Res<Value> {
    let mut args = vec!["object.collect", "-json", object];
    args.extend_from_slice(names);
    parse_properties(&json_output(target, &args)?)
}

pub(in crate::sources) fn parse_properties(raw: &Value) -> Res<Value> {
    let list = if raw.is_array() {
        raw
    } else {
        &raw["changeSet"]
    };
    let mut properties = Map::new();
    for p in list
        .as_array()
        .ok_or("VMware did not return a property list")?
    {
        let name = p["name"]
            .as_str()
            .ok_or("VMware returned an unnamed property")?;
        if properties.insert(name.into(), p["val"].clone()).is_some() {
            return Err("VMware returned duplicate property values".into());
        }
    }
    Ok(json!(properties))
}

/// The longest one machine may take to be read or written. VMware packs the disks as it sends
/// them, at about 25 MB/s on an ordinary host, so 4 hours end at 360 GB.
const WHOLE_MACHINE: &str = "23h";

const CONFIG: &[&str] = &[
    "config.uuid",
    "config.template",
    "config.changeVersion",
    "config.firmware",
    "config.keyId",
    "config.hardware.device",
    "runtime.connectionState",
    "runtime.powerState",
    "guest.toolsRunningStatus",
];

fn uuid<'a>(props: &'a Value, expected: &str) -> Res<&'a str> {
    props["config.uuid"]
        .as_str()
        .filter(|v| v.eq_ignore_ascii_case(expected))
        .ok_or_else(|| "The VMware workload UUID changed".into())
}

fn hardware(props: &Value) -> Res<&Vec<Value>> {
    let raw = &props["config.hardware.device"];
    raw.as_array()
        .or_else(|| raw["_value"].as_array())
        .ok_or_else(|| "VMware did not report the workload hardware".into())
}

#[derive(Clone, Debug, Deserialize)]
struct Device {
    name: String,
    #[serde(rename = "type")]
    kind: String,
}

fn devices(target: &Target, reference: &str) -> Res<Vec<Device>> {
    let list = json_output(target, &["device.ls", "-json", "-vm", reference])?;
    serde_json::from_value(list["devices"].clone())
        .map_err(|_| "Cannot read VMware device types".into())
}

struct Ready {
    state: String,
    change: String,
    tools_running: bool,
    disks: usize,
    network: usize,
    bytes: u64,
    uefi: bool,
}

/// `uefi`: whether a machine that starts with UEFI can be taken as well.
fn mountable_config(props: &Value, devices: &[Device], uefi: bool) -> Res<Ready> {
    let state = props["runtime.powerState"]
        .as_str()
        .filter(|s| matches!(*s, "poweredOn" | "poweredOff"))
        .ok_or("Expected a running or powered-off VMware guest")?;
    let firmware = props["config.firmware"].as_str().unwrap_or("bios");
    if props["runtime.connectionState"] != "connected"
        || props["config.template"] != false
        || !props["config.keyId"].is_null()
        || !(firmware == "bios" || uefi && firmware == "efi")
    {
        return Err("Native OVF requires a connected, unencrypted BIOS virtual machine".into());
    }
    let change = props["config.changeVersion"]
        .as_str()
        .ok_or("VMware did not report the configuration version")?;
    let raw = hardware(props)?;
    if devices.len() != raw.len()
        || devices.iter().any(|d| {
            d.kind.contains("Passthrough")
                || d.kind.contains("Sriov")
                || matches!(
                    d.kind.as_str(),
                    "VirtualTPM"
                        | "VirtualUSB"
                        | "VirtualUSBRemoteClientBackingInfo"
                        | "VirtualNVDIMM"
                )
        })
    {
        return Err("The VMware guest uses hardware outside the native OVF backup boundary".into());
    }
    let mut sizes = Vec::new();
    for device in raw {
        let backing = &device["backing"];
        if !device["capacityInKB"].is_number() && !device["capacityInBytes"].is_number() {
            // A disc image in a CD or floppy drive is no part of the machine. The restored one
            // has the drive without it.
            continue;
        }
        let bytes = device["capacityInBytes"]
            .as_u64()
            .or_else(|| {
                device["capacityInKB"]
                    .as_u64()
                    .and_then(|v| v.checked_mul(1024))
            })
            .filter(|v| *v != 0)
            .ok_or("Missing VMware disk capacity")?;
        if !backing["fileName"]
            .as_str()
            .is_some_and(|v| v.ends_with(".vmdk"))
            || backing["diskMode"] != "persistent"
            || !backing["compatibilityMode"].is_null()
            || !backing["keyId"].is_null()
            || backing["sharing"] == "sharingMultiWriter"
        {
            return Err("Native VMware capture requires persistent VMDKs without RDMs, encryption or shared writes".into());
        }
        sizes.push(bytes);
    }
    if sizes.is_empty() || sizes.len() != devices.iter().filter(|d| d.kind == "VirtualDisk").count()
    {
        return Err("VMware hardware did not identify every virtual disk".into());
    }
    let bytes = sizes
        .iter()
        .try_fold(0u64, |total, bytes| total.checked_add(*bytes))
        .ok_or("VMware disk capacity exceeds the supported range")?;
    Ok(Ready {
        state: state.into(),
        change: change.into(),
        tools_running: props["guest.toolsRunningStatus"] == "guestToolsRunning",
        disks: sizes.len(),
        network: devices
            .iter()
            .filter(|d| d.name.starts_with("ethernet-"))
            .count(),
        bytes,
        uefi: firmware == "efi",
    })
}

/// Whether the machine has a virtual TPM, by the name VMware gives the device.
pub(in crate::sources) fn has_tpm(props: &Value) -> bool {
    hardware(props).is_ok_and(|all| {
        all.iter().any(|d| {
            d["deviceInfo"]["label"]
                .as_str()
                .is_some_and(|l| l.starts_with("Virtual TPM"))
        })
    })
}

/// Why a machine of a connected system would be refused, or None. A list of all machines does
/// not give the type of each device, so this goes by the names VMware gives them, and the
/// check before each backup has the last word.
pub(in crate::sources) fn refused(props: &Value) -> Option<String> {
    let kind = |device: &Value| {
        let label = device["deviceInfo"]["label"].as_str().unwrap_or_default();
        let known = [
            ("Virtual TPM", "VirtualTPM"),
            ("USB device", "VirtualUSB"),
            ("NVDIMM", "VirtualNVDIMM"),
            ("PCI device", "VirtualPCIPassthrough"),
        ];
        if device["capacityInKB"].is_number() || device["capacityInBytes"].is_number() {
            "VirtualDisk"
        } else {
            known
                .iter()
                .find(|(name, _)| label.starts_with(name))
                .map_or("", |(_, kind)| kind)
        }
    };
    let devices: Vec<_> = match hardware(props) {
        Ok(all) => all
            .iter()
            .map(|d| Device {
                name: String::new(),
                kind: kind(d).into(),
            })
            .collect(),
        Err(e) => return Some(e),
    };
    mountable_config(props, &devices, true).err()
}

fn ready(target: &Target, reference: &str) -> Res<Ready> {
    let props = properties(target, reference, CONFIG)?;
    uuid(&props, &target.identity)?;
    mountable_config(&props, &devices(target, reference)?, connected(target))
}

pub(super) fn preflight(target: &Target) -> Res<()> {
    endpoint(target)?;
    let reference = reference(target)?;
    if ready(target, &reference)?.uefi {
        uefi(target, &reference)?;
    }
    let help = wire::text(
        &mut command(target, "10s", &["export.ovf", "-h"])?,
        128 << 10,
    )?;
    if !String::from_utf8_lossy(&help).contains("-snapshot=") {
        return Err("Install a govc release with export.ovf snapshot support".into());
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    snapshot: Value,
    name: String,
    description: String,
    #[serde(default)]
    quiesced: bool,
    #[serde(default)]
    child_snapshot_list: Vec<Snapshot>,
}

fn owned_snapshot(properties: &Value, marker: &str) -> Res<Option<Snapshot>> {
    let info = &properties["snapshot"];
    if info.is_null() {
        return Ok(None);
    }
    let mut pending: Vec<Snapshot> = serde_json::from_value(info["rootSnapshotList"].clone())
        .map_err(|_| "Cannot read the VMware snapshot tree")?;
    let mut found = None;
    while let Some(mut snap) = pending.pop() {
        pending.append(&mut snap.child_snapshot_list);
        if snap.name == marker
            && (snap.description != marker || snap.moid().is_err() || found.replace(snap).is_some())
        {
            return Err("VMware returned an ambiguous native backup snapshot".into());
        }
    }
    Ok(found)
}

impl Snapshot {
    fn moid(&self) -> Res<&str> {
        self.snapshot["value"]
            .as_str()
            .filter(|id| self.snapshot["type"] == "VirtualMachineSnapshot" && object_ref(id))
            .ok_or_else(|| "VMware did not report the snapshot ID".into())
    }
}

fn snapshot(target: &Target, reference: &str, marker: &str) -> Res<Option<Snapshot>> {
    let props = properties(target, reference, &["config.uuid", "snapshot"])?;
    uuid(&props, &target.identity)?;
    owned_snapshot(&props, marker)
}

fn cleanup(target: &Target, reference: &str, marker: &str) -> Res<()> {
    if let Some(snap) = snapshot(target, reference, marker)? {
        wire::run(&mut command(
            target,
            "30m",
            &[
                "snapshot.remove",
                "-vm",
                reference,
                "-r=false",
                "-c=true",
                snap.moid()?,
            ],
        )?)?;
    }
    if snapshot(target, reference, marker)?.is_some() {
        return Err("VMware still reports the temporary native backup snapshot".into());
    }
    Ok(())
}

pub(super) fn capture(target: &Target, bundle: &Path, stopped: bool) -> Res<Consistency> {
    endpoint(target)?;
    let reference = reference(target)?;
    let ready = ready(target, &reference)?;
    if stopped && ready.state != "poweredOff" {
        return Err("The VMware recovery VM must remain powered off for its final point".into());
    }
    let parent = bundle.parent().ok_or("Missing VMware bundle stage")?;
    let stage = wire::Stage::new(parent)?;
    let start = if ready.uefi {
        Some(uefi(target, &reference)?)
    } else {
        None
    };
    // Export files and their bundle coexist briefly. Reserve room for both up front so
    // concurrent staging cannot consume the backup mount.
    let layout = properties(target, &reference, &["layoutEx.file"])?;
    let copy = exported_size(&layout, ready.bytes);
    stage.require(copy.saturating_mul(2).saturating_add(64 << 20))?;
    let state = if ready.state == "poweredOn" {
        let marker = stage
            .path()
            .file_name()
            .and_then(|v| v.to_str())
            .ok_or("Invalid private stage")?;
        let marker = format!("airgap-{marker}");
        if snapshot(target, &reference, &marker)?.is_some() {
            return Err("A native backup snapshot with this name already exists".into());
        }
        let quiesce = ready.tools_running && settings(target)?.quiesce;
        let create = wire::run(&mut command(
            target,
            "10m",
            &[
                "snapshot.create",
                "-vm",
                &reference,
                "-m=false",
                if quiesce { "-q=true" } else { "-q=false" },
                "-d",
                &marker,
                &marker,
            ],
        )?);
        let exported = create.and_then(|()| {
            let snap = snapshot(target, &reference, &marker)?
                .ok_or("The VMware snapshot was not observed")?;
            export(target, &reference, Some(snap.moid()?), stage.path())?;
            unchanged(target, &reference, &ready)?;
            Ok(if quiesce && snap.quiesced {
                Consistency::Quiesced
            } else {
                Consistency::CrashConsistent
            })
        });
        let release = cleanup(target, &reference, &marker);
        if release.is_err() {
            return Err(format!(
                "Check VMware snapshot {marker} on {}. Airgap could not confirm cleanup.",
                target.name
            ));
        }
        exported.map_err(|e| format!("{e} VMware backup snapshot {marker} was checked."))?
    } else {
        export(target, &reference, None, stage.path())?;
        unchanged(target, &reference, &ready)?;
        Consistency::PoweredOff
    };
    let exported = stage.path().join("workload");
    ovf::tidy(&exported)?;
    if let Some((_, nvram)) = &start {
        ovf::add_nvram(&exported, nvram)?;
    }
    ovf::build(
        &exported,
        bundle,
        &target.workload().lineage,
        &ovf::Shape {
            disks: ready.disks,
            network: ready.network,
            uefi: start.map(|(uefi, _)| uefi),
        },
    )?;
    Ok(state)
}

/// A file on a datastore, from `[storage] folder/name`.
fn split(file: &str) -> Option<(&str, &str)> {
    let (store, path) = file.strip_prefix('[')?.split_once("] ")?;
    (!store.is_empty() && !path.is_empty()).then_some((store, path))
}

/// Where VMware keeps the UEFI settings of the machine whose settings file is `vmx`.
fn beside(vmx: &str) -> Option<String> {
    Some(format!("{}.nvram", vmx.strip_suffix(".vmx")?))
}

fn read_file(target: &Target, datacenter: &str, file: &str) -> Res<Vec<u8>> {
    let (store, path) = split(file).ok_or("Invalid VMware file name")?;
    wire::text(
        &mut command(
            target,
            "2m",
            &[
                "datastore.download",
                "-dc",
                datacenter,
                "-ds",
                store,
                path,
                "-",
            ],
        )?,
        4 << 20,
    )
}

/// The files VMware keeps for a machine.
fn files(props: &Value) -> impl Iterator<Item = &Value> {
    let listed = &props["layoutEx.file"];
    listed
        .as_array()
        .or_else(|| listed["_value"].as_array())
        .into_iter()
        .flatten()
}

/// How large the compressed copy of a machine's disks can get. A thin disk takes only what is
/// in use on the datastore, and a snapshot's part counts beside it. `capacity` is the size the
/// disks have for the machine, and the answer where VMware does not tell the first.
fn exported_size(props: &Value, capacity: u64) -> u64 {
    let used = files(props)
        .filter(|f| f["type"] == "diskExtent")
        .map(|f| f["size"].as_u64())
        .try_fold(0u64, |sum, size| sum.checked_add(size?))
        .filter(|used| *used > 0);
    // Data that does not compress grows by the headers of its blocks.
    used.map_or(capacity, |used| {
        capacity.min(used.saturating_add(used / 16).saturating_add(256 << 20))
    })
}

/// Reads how a UEFI machine starts: its boot entries and keys, which are in a file beside the
/// disks that an export leaves out. Without them many systems do not start again.
fn uefi(target: &Target, reference: &str) -> Res<(ovf::Uefi, Vec<u8>)> {
    let props = properties(
        target,
        reference,
        &[
            "config.bootOptions.efiSecureBootEnabled",
            "config.files.vmPathName",
            "layoutEx.file",
        ],
    )?;
    let named = files(&props)
        .find(|f| f["type"] == "nvram")
        .and_then(|f| f["name"].as_str())
        .map(str::to_owned);
    let file = named
        .or_else(|| beside(props["config.files.vmPathName"].as_str()?))
        .ok_or("VMware did not say where the machine's UEFI settings are")?;
    let nvram = read_file(target, &place::datacenter(target, reference)?, &file)
        .ok()
        .filter(|data| !data.is_empty())
        .ok_or("Airgap cannot read the machine's UEFI settings, the .nvram file beside its disks. Start the machine once if it never ran. If Airgap uses a login of yours, it needs the privileges Datastore.Browse and Datastore.FileManagement on that storage.")?;
    let secure_boot = props["config.bootOptions.efiSecureBootEnabled"] == true;
    Ok((ovf::Uefi { secure_boot }, nvram))
}

/// Whether a machine with these properties starts as `wanted`. VMware leaves out Secure Boot
/// where it was never set.
fn starts_as(props: &Value, wanted: ovf::Uefi) -> bool {
    props["config.firmware"] == "efi"
        && (props["config.bootOptions.efiSecureBootEnabled"] == true) == wanted.secure_boot
}

/// Makes a restored machine start the way the original did.
fn restore_uefi(
    target: &Target,
    reference: &str,
    datacenter: &str,
    wanted: ovf::Uefi,
    nvram: &Path,
) -> Res<()> {
    let names = [
        "config.firmware",
        "config.bootOptions.efiSecureBootEnabled",
        "config.files.vmPathName",
    ];
    let mut props = properties(target, reference, &names)?;
    if !starts_as(&props, wanted) {
        let secure = format!("-secure={}", wanted.secure_boot);
        let args = ["device.boot", "-vm", reference, "-firmware", "efi", &secure];
        wire::run(&mut command(target, "2m", &args)?)?;
        props = properties(target, reference, &names)?;
    }
    let file = props["config.files.vmPathName"]
        .as_str()
        .and_then(beside)
        .ok_or("Invalid VMware file name")?;
    let (store, path) = split(&file).ok_or("Invalid VMware file name")?;
    let mut upload = command(
        target,
        "2m",
        &["datastore.upload", "-dc", datacenter, "-ds", store],
    )?;
    wire::run(upload.arg(nvram).arg(path))?;
    let written = fs::read(nvram).map_err(|_| "Cannot read the UEFI settings of this point")?;
    if !starts_as(&props, wanted) || read_file(target, datacenter, &file)? != written {
        return Err("VMware did not keep the UEFI settings".into());
    }
    Ok(())
}

fn unchanged(target: &Target, reference: &str, ready: &Ready) -> Res<()> {
    let props = properties(
        target,
        reference,
        &["config.uuid", "config.changeVersion", "runtime.powerState"],
    )?;
    uuid(&props, &target.identity)?;
    if props["config.changeVersion"].as_str() != Some(ready.change.as_str())
        || props["runtime.powerState"].as_str() != Some(ready.state.as_str())
    {
        return Err("The VMware guest configuration or power state changed during export".into());
    }
    Ok(())
}

fn export(target: &Target, reference: &str, snapshot: Option<&str>, stage: &Path) -> Res<()> {
    let mut command = command(
        target,
        WHOLE_MACHINE,
        &[
            "export.ovf",
            "-vm",
            reference,
            "-name",
            "workload",
            "-sha",
            "256",
        ],
    )?;
    if let Some(snapshot) = snapshot {
        command.args(["-snapshot", snapshot]);
    }
    wire::run(command.arg(stage)).map_err(|_| "VMware OVF export did not complete".into())
}

fn find(target: &Target, folder: &str, name: &str) -> Res<Option<String>> {
    find_child(folder, name, |args| collect::govc(&target.profile, args))
}

fn find_child(
    folder: &str,
    name: &str,
    run: impl FnOnce(&[&str]) -> Res<String>,
) -> Res<Option<String>> {
    if !valid_destination(name) || !exact_path(folder) {
        return Err("Invalid VMware restore destination".into());
    }
    // An exact path lookup fails when the VM does not exist yet. List only
    // direct matches under the verified import folder and propagate lookup errors.
    let found = run(&[
        "find",
        "-i",
        "-maxdepth",
        "1",
        "-type",
        "m",
        "-name",
        name,
        folder,
    ])?;
    let mut found = found.lines();
    match (found.next(), found.next()) {
        (Some(r), None) if valid_reference(r, "VirtualMachine") => Ok(Some(r.into())),
        (None, None) => Ok(None),
        _ => Err("Ambiguous VMware restore destination".into()),
    }
}

fn import_options() -> Value {
    json!({
        "DiskProvisioning":"thin",
        "PowerOn":false,
        "WaitForIP":false,
        "InjectOvfEnv":false,
        "MarkAsTemplate":false
    })
}

fn isolated_copy(
    target: &Target,
    reference: &str,
    destination: &str,
    expected: &ovf::Shape,
) -> Res<()> {
    let props = properties(
        target,
        reference,
        &[
            "name",
            "config.uuid",
            "runtime.powerState",
            "config.hardware.device",
        ],
    )?;
    if props["name"].as_str() != Some(destination)
        || props["runtime.powerState"] != "poweredOff"
        || props["config.uuid"]
            .as_str()
            .is_none_or(|v| !valid_uuid(v) || v.eq_ignore_ascii_case(&target.identity))
    {
        return Err("VMware did not confirm a new powered-off virtual machine".into());
    }
    let types = devices(target, reference)?;
    let nics = restored_nics(&types, expected)?;
    if !nics.is_empty() {
        let mut command = command(target, "2m", &["device.disconnect", "-vm", reference])?;
        wire::run(command.args(nics))?;
    }
    let after = properties(
        target,
        reference,
        &[
            "config.uuid",
            "runtime.powerState",
            "config.hardware.device",
        ],
    )?;
    confirm_disconnected(&after, &props["config.uuid"], expected.network)
}

fn restored_nics<'a>(types: &'a [Device], expected: &ovf::Shape) -> Res<BTreeSet<&'a str>> {
    let mut nics = BTreeSet::new();
    for device in types {
        if device.name.starts_with("ethernet-")
            && (!object_ref(&device.name) || !nics.insert(device.name.as_str()))
        {
            return Err("VMware did not report stable restored network device IDs".into());
        }
    }
    if types.iter().filter(|v| v.kind == "VirtualDisk").count() != expected.disks
        || nics.len() != expected.network
    {
        return Err("VMware did not restore every exported disk and network adapter".into());
    }
    Ok(nics)
}

fn confirm_disconnected(after: &Value, uid: &Value, expected_adapters: usize) -> Res<()> {
    let all = hardware(after)?;
    let connections: Vec<_> = all
        .iter()
        .filter(|dev| dev["macAddress"].as_str().is_some())
        .collect();
    if &after["config.uuid"] != uid
        || after["runtime.powerState"] != "poweredOff"
        || connections.len() != expected_adapters
        || connections.iter().any(|dev| {
            dev["connectable"]["startConnected"] != false
                || dev["connectable"]["connected"] != false
        })
    {
        return Err(
            "Could not confirm that all restored VMware network adapters are disconnected".into(),
        );
    }
    Ok(())
}

pub(super) fn restore(target: &Target, bundle: &Path, destination: &str) -> Res<String> {
    endpoint(target)?;
    let configured = settings(target)?.restore.as_ref();
    let free = |placement: &Placement, taken: &str| -> Res<()> {
        match find(target, &placement.folder, destination)? {
            Some(_) => Err(taken.into()),
            None => Ok(()),
        }
    };
    const TAKEN: &str = "A virtual machine already uses this name in the VMware restore folder";
    if let Some(placement) = configured {
        free(placement, TAKEN)?;
    } else if !connected(target) {
        return Err("No VMware restore placement is configured".into());
    }
    let stage = wire::Stage::new(bundle.parent().ok_or("Missing VMware restore stage")?)?;
    let size = fs::metadata(bundle)
        .map_err(|_| "Cannot measure the verified OVF bundle")?
        .len();
    stage.require(size)?;
    let shape = ovf::extract(bundle, stage.path(), &target.workload().lineage)?;
    let found;
    let placement = match configured {
        Some(placement) => placement,
        None => {
            found = place::find(target, ovf::needs(stage.path(), size)?)?;
            free(&found, TAKEN)?;
            &found
        }
    };
    if placement.network.is_empty() && shape.network > 0 {
        return Err("The VMware host has no network for the machine's adapter. Add a virtual machine port group there, then restore again.".into());
    }
    let options = stage.path().join("import-options.json");
    fs::write(&options, import_options().to_string())
        .map_err(|_| "Cannot prepare VMware import options")?;
    free(
        placement,
        "The VMware restore name was taken during staging",
    )?;
    import_ovf(target, placement, destination, &options, stage.path())?;
    let reference = find(target, &placement.folder, destination)?
        .ok_or("VMware did not report the restored virtual machine")?;
    isolated_copy(target, &reference, destination, &shape)?;
    if let Some(uefi) = shape.uefi {
        restore_uefi(
            target,
            &reference,
            &placement.datacenter,
            uefi,
            &stage.path().join(ovf::NVRAM),
        )
        .map_err(|_| {
            format!("The disks of {destination} are back on VMware, but not the UEFI settings it needs to start. Delete {destination} there and restore again.")
        })?;
    }
    Ok(format!(
        "Restored {destination} on VMware with power off and network adapters disconnected."
    ))
}

fn import_ovf(
    target: &Target,
    placement: &Placement,
    destination: &str,
    options: &Path,
    stage: &Path,
) -> Res<()> {
    let mut command = command(
        target,
        WHOLE_MACHINE,
        &[
            "import.ovf",
            "-name",
            destination,
            "-dc",
            &placement.datacenter,
            "-ds",
            &placement.datastore,
            "-folder",
            &placement.folder,
            "-host",
            &placement.host,
            "-pool",
            &placement.pool,
        ],
    )?;
    if !placement.network.is_empty() {
        command.args(["-net", &placement.network]);
    }
    command.arg("-options");
    wire::run(command.arg(options).arg(stage.join("workload.ovf"))).map_err(|_| {
        if connected(target) {
            return format!("VMware did not take the machine. If a machine named {destination} is there, it is incomplete: delete it. If Airgap uses a login of yours, compare its privileges with the list in the manual, then restore again.");
        }
        "VMware import was not confirmed. Inspect the restore folder for a stopped partial copy.".into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const UUID: &str = "72b63402-5903-4af0-b556-bc8ff8eea4be";

    fn device(name: &str, kind: &str) -> Device {
        Device {
            name: name.into(),
            kind: kind.into(),
        }
    }

    #[test]
    fn vmware_destination_lookup_distinguishes_absence_from_an_unavailable_folder() {
        let folder = "/DC0/vm/Isolated copies";
        let name = "restore-2";
        let lookup = |answer: Res<String>| {
            find_child(folder, name, |args| {
                assert_eq!(
                    args,
                    [
                        "find",
                        "-i",
                        "-maxdepth",
                        "1",
                        "-type",
                        "m",
                        "-name",
                        name,
                        folder
                    ]
                );
                answer
            })
        };
        assert_eq!(lookup(Ok(String::new())), Ok(None));
        assert_eq!(
            lookup(Ok("VirtualMachine:vm-23\n".into())),
            Ok(Some("VirtualMachine:vm-23".into()))
        );
        assert_eq!(
            lookup(Err("folder inaccessible".into())),
            Err("folder inaccessible".into())
        );
        for bad in [
            "HostSystem:ha-host",
            "VirtualMachine:vm-23\nVirtualMachine:vm-24",
            "VirtualMachine:",
        ] {
            assert!(lookup(Ok(bad.into())).is_err());
        }
        for (folder, name) in [
            ("not/absolute", name),
            (folder, "vm*"),
            (folder, "../restore"),
        ] {
            assert!(find_child(folder, name, |_| panic!("unsafe selection")).is_err());
        }
    }

    #[test]
    fn vmware_uses_exact_managed_object_references_and_safe_destination_names() {
        for good in [
            "VirtualMachine:vm-23",
            "VirtualMachine:107",
            "VirtualMachine:MOR_32.2",
        ] {
            assert!(valid_reference(good, "VirtualMachine"), "{good}");
        }
        assert!(valid_reference("HostSystem:ha-host", "HostSystem"));
        for bad in [
            "",
            ":vm-2",
            "vm-2",
            "VirtualMachine:",
            "virtualmachine:vm-2",
            "HostSystem:vm-2",
            "VirtualMachine:vm:2",
            "VirtualMachine:-vm-2",
            "VirtualMachine:vm-2/other",
            "VirtualMachine:*",
            "VirtualMachine:vm-2\n",
            "VirtualMachine: vm-2",
        ] {
            assert!(!valid_reference(bad, "VirtualMachine"), "{bad:?}");
        }
        assert!(valid_reference(
            &format!("VirtualMachine:{}", "v".repeat(128)),
            "VirtualMachine"
        ));
        assert!(!valid_reference(
            &format!("VirtualMachine:{}", "v".repeat(129)),
            "VirtualMachine"
        ));
        assert!(valid_uuid(UUID));
        assert!(valid_uuid(&UUID.to_uppercase()));
        for bad in [
            "",
            "72b63402-5903-4af0-b556-bc8ff8eea4bz",
            "72b6340-25903-4af0-b556-bc8ff8eea4be",
            "72b63402-5903-4af0-b556-bc8ff8eea4be0",
            "{72b63402-5903-4af0-b556-bc8ff8eea4be}",
        ] {
            assert!(!valid_uuid(bad), "{bad:?}");
        }
        assert!(valid_destination("recovered-VM_01.example"));
        assert!(valid_destination(&"v".repeat(80)));
        for bad in [
            "",
            "-vm",
            "_vm",
            "other/vm",
            "clone*",
            "clone[1]",
            "clone\n",
            "clône",
            &"v".repeat(81),
        ] {
            assert!(!valid_destination(bad), "{bad:?}");
        }
    }

    #[test]
    fn vmware_restore_refuses_incomplete_device_inventory_or_any_unproven_isolation() -> Res<()> {
        let shape = ovf::Shape {
            disks: 1,
            network: 2,
            uefi: None,
        };
        let devices = [
            device("disk-200-0", "VirtualDisk"),
            device("ethernet-0", "VirtualVmxnet3"),
            device("ethernet-1", "VirtualE1000"),
        ];
        assert_eq!(
            restored_nics(&devices, &shape)?,
            BTreeSet::from(["ethernet-0", "ethernet-1"])
        );
        assert!(restored_nics(&devices[1..], &shape).is_err());
        assert!(restored_nics(&devices[..2], &shape).is_err());
        assert!(
            restored_nics(
                &[
                    device("disk-200-0", "VirtualDisk"),
                    device("ethernet-0", "VirtualE1000"),
                    device("ethernet-0", "VirtualE1000"),
                ],
                &shape
            )
            .is_err()
        );
        assert!(
            restored_nics(
                &[
                    device("disk-200-0", "VirtualDisk"),
                    device("ethernet-0/other", "VirtualE1000"),
                    device("ethernet-1", "VirtualE1000"),
                ],
                &shape
            )
            .is_err()
        );

        let uid = json!(UUID);
        let mut good = json!({
            "config.uuid": uid,
            "runtime.powerState":"poweredOff",
            "config.hardware.device":{"_value":[
                {"capacityInBytes":2048},
                {"macAddress":"02:00:00:00:00:01","connectable":{"connected":false,"startConnected":false}},
                {"macAddress":"02:00:00:00:00:02","connectable":{"connected":false,"startConnected":false}}
            ]}
        });
        confirm_disconnected(&good, &uid, shape.network)?;
        assert!(
            confirm_disconnected(
                &good,
                &json!("72b63402-5903-4af0-b556-bc8ff8eea4bf"),
                shape.network
            )
            .is_err()
        );
        assert!(confirm_disconnected(&good, &uid, 1).is_err());
        for (field, value) in [
            ("connected", json!(true)),
            ("startConnected", json!(true)),
            ("connected", Value::Null),
            ("startConnected", json!("false")),
        ] {
            let mut after = good.clone();
            after["config.hardware.device"]["_value"][2]["connectable"][field] = value;
            assert!(
                confirm_disconnected(&after, &uid, shape.network).is_err(),
                "{field}"
            );
        }
        good["runtime.powerState"] = json!("poweredOn");
        assert!(confirm_disconnected(&good, &uid, shape.network).is_err());
        Ok(())
    }

    #[test]
    fn vmware_requires_complete_portable_disks_and_stable_workload_identity() -> Res<()> {
        let changes = json!([
            {"name":"config.uuid","val":UUID},
            {"name":"config.template","val":false},
            {"name":"config.firmware","val":"bios"},
            {"name":"config.changeVersion","val":"42"},
            {"name":"runtime.connectionState","val":"connected"},
            {"name":"runtime.powerState","val":"poweredOn"},
            {"name":"guest.toolsRunningStatus","val":"guestToolsRunning"},
            {"name":"config.hardware.device","val":{"_value":[
                {"capacityInKB":1024,"backing":{"fileName":"[Datastore] fixture/disk.vmdk","diskMode":"persistent"}},
                {"capacityInBytes":2097152,"backing":{"fileName":"[Datastore] fixture/disk2.vmdk","diskMode":"persistent"}},
                {"macAddress":"02:00:00:00:00:01"}
            ]}}
        ]);
        let props = parse_properties(&changes)?;
        let devices = [
            device("disk-200-0", "VirtualDisk"),
            device("disk-200-1", "VirtualDisk"),
            device("ethernet-0", "VirtualE1000"),
        ];
        assert_eq!(uuid(&props, UUID)?, UUID);
        assert!(uuid(&props, "00b63402-5903-4af0-b556-bc8ff8eea4be").is_err());
        let ready = mountable_config(&props, &devices, false)?;
        assert_eq!((ready.disks, ready.network, ready.bytes), (2, 1, 3145728));
        assert!(ready.tools_running);
        assert_eq!(ready.state, "poweredOn");
        let mut shared = props.clone();
        shared["config.hardware.device"]["_value"][1]["backing"]["sharing"] =
            json!("sharingMultiWriter");
        assert!(mountable_config(&shared, &devices, true).is_err());
        let mut efi = props;
        efi["config.firmware"] = json!("efi");
        // Only a system connected by login takes UEFI. The site file's connections stay as they are.
        assert!(mountable_config(&efi, &devices, false).is_err());
        assert!(mountable_config(&efi, &devices, true)?.uefi);
        efi["config.firmware"] = json!("other");
        assert!(mountable_config(&efi, &devices, true).is_err());
        Ok(())
    }

    #[test]
    fn a_thin_machine_needs_room_for_what_it_uses() {
        let gb = 1u64 << 30;
        let layout = |sizes: &[Value]| {
            let mut files = vec![
                json!({"type":"config","size":4096}),
                json!({"type":"nvram"}),
            ];
            files.extend(sizes.iter().map(|s| json!({"type":"diskExtent","size":s})));
            json!({"layoutEx.file":{"_value":files}})
        };
        let thin = exported_size(&layout(&[json!(15 * gb), json!(gb)]), 64 * gb);
        assert!((16 * gb..18 * gb).contains(&thin), "{thin}");
        // Never more than the disks themselves, however many snapshots there are.
        assert_eq!(exported_size(&layout(&[json!(70 * gb)]), 64 * gb), 64 * gb);
        for unknown in [json!({}), layout(&[]), layout(&[json!(gb), Value::Null])] {
            assert_eq!(exported_size(&unknown, 64 * gb), 64 * gb);
        }
    }

    #[test]
    fn a_connected_system_restores_without_settings_and_the_site_file_s_do_not() -> Res<()> {
        let mut profile = crate::sources::profile(&json!({"platform":"vcenter",
            "address":"lab.example","credential":"SYS_1A2B3C4D",
            "folder":"/etc/airgap/systems/sys-1a2b3c4d",
            "native":{"vmware":{"quiesce":true}}}))?;
        let target = |profile: &crate::sources::Profile| Target {
            profile: profile.clone(),
            source: "fixture".into(),
            instance: None,
            object: "vm-12".into(),
            identity: UUID.into(),
            kind: "vm".into(),
            name: "web".into(),
            node: None,
            label: "Lab".into(),
        };
        let label = restore_label(&target(&profile)).unwrap();
        assert_eq!(label, "Lab (switched off, with its network disconnected)");
        profile.folder = None;
        assert_eq!(restore_label(&target(&profile)), None);
        Ok(())
    }

    #[test]
    fn uefi_settings_are_found_beside_the_machine_and_checked_after_a_restore() {
        let vmx = "[SAN 1] web shop/web.vmx";
        let file = beside(vmx).unwrap();
        assert_eq!(split(&file), Some(("SAN 1", "web shop/web.nvram")));
        for bad in ["", "web/web.vmx", "[SAN 1]", "[SAN 1] ", "[] web/web.vmx"] {
            assert_eq!(split(bad), None, "{bad}");
        }
        assert_eq!(beside("[SAN 1] web/web.vmtx"), None);
        let props = |firmware: &str, secure: Value| json!({"config.firmware":firmware,"config.bootOptions.efiSecureBootEnabled":secure});
        let uefi = |secure_boot| ovf::Uefi { secure_boot };
        assert!(starts_as(&props("efi", json!(true)), uefi(true)));
        assert!(starts_as(&props("efi", Value::Null), uefi(false)));
        assert!(!starts_as(&props("efi", Value::Null), uefi(true)));
        assert!(!starts_as(&props("efi", json!(true)), uefi(false)));
        assert!(!starts_as(&props("bios", json!(true)), uefi(true)));
    }

    #[test]
    fn vmware_snapshot_cleanup_addresses_only_the_owned_native_snapshot() -> Res<()> {
        let own = "airgap-native-abc123";
        let mut props = json!({"snapshot":{"rootSnapshotList":[
            {"snapshot":{"type":"VirtualMachineSnapshot","value":"snapshot-6"},
             "name":"User snapshot","description":"Daily maintenance","childSnapshotList":[
                {"snapshot":{"type":"VirtualMachineSnapshot","value":"snapshot-7"},"name":own,
                 "description":own,"quiesced":true}
             ]}
        ]}});
        let selected = owned_snapshot(&props, own)?.unwrap();
        assert_eq!(selected.moid()?, "snapshot-7");
        assert!(selected.quiesced);
        assert!(owned_snapshot(&props, "other-native-request")?.is_none());
        props["snapshot"]["rootSnapshotList"][0]["childSnapshotList"][0]["description"] =
            json!("different owner");
        assert!(owned_snapshot(&props, own).is_err());
        assert!(owned_snapshot(&json!({"snapshot":null}), own)?.is_none());
        for path in ["/DC/vm/Results", "/ha-datacenter/network/Isolated network"] {
            assert!(exact_path(path));
        }
        for path in ["/DC/vm/*", "/DC/vm/..", "/DC/vm/a%2Fb", "/DC/vm/[a]"] {
            assert!(!exact_path(path));
        }
        let options = import_options();
        assert_eq!(options["PowerOn"], false);
        assert_eq!(options["InjectOvfEnv"], false);
        Ok(())
    }
}
