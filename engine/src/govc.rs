//! vCenter through govc: the environment, inventory reads, clones and teardown.
//!
//! Power-on is not here. It lives in `isolation.rs`, behind the check that every NIC of the VM is
//! on the isolated port group; nothing else in the crate may power a VM on.

use std::collections::BTreeMap;
use std::process::Command;
use std::time::Duration;

use serde_json::{Value, json};

use crate::exec::{self, Spec};
use crate::paths::{CREDS_ENV, OWN_PREFIX};
use crate::util::{Res, log, read_credentials};
use crate::vmware_identity::VmwareIdentity;

/// How long a govc call may run and whether it may be repeated, from its verb. Reads are retried
/// over about two minutes; a change is tried once (again only if it never reached vCenter), with
/// a limit sized to the slowest real case: a 322 GB clone, a snapshot removal that consolidates a
/// day's delta. A change cut off by its limit is reported `[unknown]`: vCenter's task may still
/// run, and the job journal keeps what it may have made.
pub fn spec_for(args: &[&str], what: &str) -> Spec {
    let m = |n: u64| Duration::from_secs(n * 60);
    match args.first().copied().unwrap_or("") {
        "vm.info" | "ls" | "find" | "object.collect" | "host.info" | "datastore.ls"
        | "datastore.info" | "device.ls" | "about" | "snapshot.tree" => Spec::read(what, m(5)),
        "datastore.download" => Spec::read(what, m(30)),
        "snapshot.create" | "snapshot.revert" => Spec::change(what, m(60)),
        // A guest step (an initramfs rebuild, an MSI install) or a file copied into the guest.
        "guest.run" => Spec::change(what, m(30)),
        "guest.upload" => Spec::change(what, m(20)),
        "snapshot.remove" => Spec::change(what, m(180)),
        "vm.clone" => Spec::change(what, m(240)),
        "vm.create"
        | "vm.destroy"
        | "vm.change"
        | "vm.disk.attach"
        | "vm.disk.create"
        | "device.remove"
        | "device.connect"
        | "device.cdrom.insert"
        | "device.cdrom.eject"
        | "datastore.rm"
        | "vm.power" => Spec::change(what, m(20)),
        _ => Spec::change(what, m(120)),
    }
}

/// govc's environment from creds.env, as the weekly job's `govc_env` builds it: vCenter is
/// UCM-signed and this VM may not carry the UCM CA, so INSECURE is deliberate.
pub struct Govc {
    bin: String,
    env: BTreeMap<String, String>,
}

impl Govc {
    pub fn from_creds() -> Res<Self> {
        let c = read_credentials(CREDS_ENV)?;
        let need = |k: &str| {
            c.get(k)
                .filter(|v| !v.is_empty())
                .cloned()
                .ok_or_else(|| format!("{k} missing from {CREDS_ENV}"))
        };
        let mut env = BTreeMap::new();
        // creds.env's VCENTER_FQDN, if set, overrides the site file's vcenter_fqdn.
        let url = match c.get("VCENTER_FQDN").filter(|v| !v.is_empty()) {
            Some(v) => v.clone(),
            None => crate::site::vcenter_fqdn()?,
        };
        env.insert("GOVC_URL".to_string(), url);
        env.insert("GOVC_USERNAME".to_string(), need("VCENTER_USERNAME")?);
        env.insert("GOVC_PASSWORD".to_string(), need("VCENTER_PASSWORD")?);
        env.insert("GOVC_INSECURE".to_string(), "1".to_string());
        Ok(Govc {
            bin: "govc".into(),
            env,
        })
    }

    /// A stand-in govc (a test script) with its own environment.
    #[cfg(test)]
    pub fn fake(bin: &str, env: BTreeMap<String, String>) -> Self {
        Govc {
            bin: bin.into(),
            env,
        }
    }

    /// A govc command with only the vCenter variables added; no other credential reaches it.
    pub fn cmd(&self) -> Command {
        let mut c = Command::new(&self.bin);
        c.envs(&self.env);
        c
    }

    /// Runs govc bounded and retried by `spec_for`; stdout on success.
    pub fn run(&self, args: &[&str], what: &str) -> Res<String> {
        self.run_spec(args, &spec_for(args, what))
    }

    pub fn run_spec(&self, args: &[&str], spec: &Spec) -> Res<String> {
        self.outcome(args, spec)
            .into_res()
            .map(|r| String::from_utf8_lossy(&r.stdout).into_owned())
    }

    pub fn outcome(&self, args: &[&str], spec: &Spec) -> exec::Outcome {
        exec::run(self.cmd().args(args), None, spec)
    }

    /// A small datastore file read whole (a .vmx or .nvram), retried as a read.
    pub fn download_small(&self, ds: &str, path: &str) -> Res<Vec<u8>> {
        let args = ["datastore.download", "-ds", ds, path, "-"];
        self.outcome(&args, &spec_for(&args, &format!("download [{ds}] {path}")))
            .into_res()
            .map(|r| r.stdout)
    }

    pub fn json(&self, args: &[&str], what: &str) -> Res<Value> {
        let s = self.run(args, what)?;
        serde_json::from_str(&s).map_err(|e| format!("{what}: bad JSON: {e}"))
    }

    /// `vm.info -json` of one VM, `None` when vCenter has no VM by that name.
    pub fn vm_info(&self, name: &str) -> Res<Option<Value>> {
        Ok(self.vm_info_rows(name)?.into_iter().next())
    }

    fn vm_info_rows(&self, name: &str) -> Res<Vec<Value>> {
        let s = self.run(&["vm.info", "-json", name], &format!("vm.info {name}"))?;
        let mut v: Value = serde_json::from_str(&s).map_err(|e| format!("vm.info {name}: {e}"))?;
        Ok(match v["virtualMachines"].take() {
            Value::Array(rows) => rows,
            _ => Vec::new(),
        })
    }

    fn backup_info(&self, name: &str) -> Res<Value> {
        let mut rows = self.vm_info_rows(name)?;
        match rows.len() {
            0 => Err(format!("VM {name} not found")),
            1 => Ok(rows.pop().expect("one VM")),
            _ => Err(format!("vm.info {name}: more than one VM matched")),
        }
    }

    pub(crate) fn vcenter_instance(&self) -> Res<Option<String>> {
        let doc = self.json(&["about", "-json"], "vCenter identity")?;
        Ok(doc["about"]["instanceUuid"]
            .as_str()
            .filter(|_| doc["about"]["apiType"] == "VirtualCenter")
            .map(str::to_owned))
    }

    pub(crate) fn backup_source<'a>(
        &self,
        name: &'a str,
        instance: Option<&str>,
        expected: Option<&VmwareIdentity>,
    ) -> Res<BackupSource<'a>> {
        let info = self.backup_info(name)?;
        let identity = instance.and_then(|instance| vmware_identity(instance, &info));
        if expected.is_some() && expected != identity.as_ref() {
            return Err("The VM identity changed after inventory selection".into());
        }
        let selector = identity.as_ref().map_or_else(
            || name.into(),
            |identity| format!("VirtualMachine:{}", identity.object),
        );
        Ok(BackupSource {
            name,
            selector,
            identity,
        })
    }

    pub fn host_path_of_ref(&self, host_ref: &str) -> Res<String> {
        let s = self.run(&["ls", "-L", &format!("HostSystem:{host_ref}")], "ls host")?;
        Ok(s.trim().to_string())
    }

    /// Clones a VM powered off onto its own host and config datastore. A stale clone of the same
    /// name, left by an interrupted run, is destroyed first.
    pub fn clone_off(&self, source: &str, clone: &str) -> Res<ClonedVm> {
        require_own(clone)?;
        self.destroy_if_present(clone)?;
        let info = self
            .vm_info(source)?
            .ok_or_else(|| format!("VM {source} not found"))?;
        let place = VmPlace::of(&info)?;
        let host = self.host_path_of_ref(&place.host_ref)?;
        let before = SourceState::of(&info);
        let captured_at = crate::util::unix_now();
        self.run(
            &[
                "vm.clone",
                "-vm",
                source,
                "-on=false",
                "-host",
                &host,
                "-ds",
                &place.datastore,
                clone,
            ],
            "vm.clone",
        )?;
        let after = match self.vm_info(source) {
            Ok(Some(info)) => SourceState::of(&info),
            Ok(None) | Err(_) => {
                log(&format!("{source}: source state unavailable after clone"));
                SourceState::default()
            }
        };
        Ok(ClonedVm {
            captured_at,
            place: VmPlace {
                host_path: host,
                ..place
            },
            capture: Capture {
                before,
                after,
                quiesce: Quiesce::NotRequested,
            },
        })
    }

    /// Powers off and destroys an engine-created VM. Refuses any name without the `zz-` prefix.
    pub fn destroy_if_present(&self, name: &str) -> Res<bool> {
        require_own(name)?;
        if self.vm_info(name)?.is_none() {
            return Ok(false);
        }
        let _ = self.run(&["vm.power", "-off", "-force", name], "vm.power -off");
        self.run(&["vm.destroy", name], "vm.destroy")?;
        Ok(true)
    }

    /// Free memory on a host in MB: total minus `quickStats.overallMemoryUsage`.
    pub fn host_free_mb(&self, host_path: &str) -> Res<u64> {
        let v = self.json(&["host.info", "-json", host_path], "host.info")?;
        let h = &v["hostSystems"][0];
        let total = h["hardware"]["memorySize"].as_u64().unwrap_or(0) / 1_048_576;
        let used = h["summary"]["quickStats"]["overallMemoryUsage"]
            .as_u64()
            .unwrap_or(u64::MAX);
        Ok(total.saturating_sub(used))
    }

    /// A datastore file's size in bytes (govc omits `fileSize` when it is 0).
    pub fn ds_file_size(&self, ds: &str, path: &str) -> Res<u64> {
        let v = self.json(
            &["datastore.ls", "-l", "-json", "-ds", ds, path],
            "datastore.ls",
        )?;
        let f = &v[0]["file"][0];
        if f.is_null() {
            return Err(format!("[{ds}] {path} is missing"));
        }
        Ok(f["fileSize"].as_u64().unwrap_or(0))
    }
}

pub(crate) struct BackupSource<'a> {
    pub(crate) name: &'a str,
    pub(crate) selector: String,
    pub(crate) identity: Option<VmwareIdentity>,
}

impl BackupSource<'_> {
    pub(crate) fn info(&self, g: &Govc) -> Res<Value> {
        let info = g.backup_info(&self.selector)?;
        if let Some(expected) = &self.identity
            && vmware_identity(&expected.instance, &info).as_ref() != Some(expected)
        {
            return Err("The source VM identity changed during capture".into());
        }
        Ok(info)
    }
}

fn vmware_identity(instance: &str, info: &Value) -> Option<VmwareIdentity> {
    if info["self"]["type"] != "VirtualMachine" || info["config"]["template"] == true {
        return None;
    }
    VmwareIdentity::new(
        instance,
        info["self"]["value"].as_str()?,
        info["config"]["uuid"].as_str()?,
    )
}

/// Engine-created VMs carry the `zz-` prefix; destructive calls refuse anything else.
pub fn require_own(name: &str) -> Res<()> {
    if name.starts_with(OWN_PREFIX) && name.len() > OWN_PREFIX.len() {
        Ok(())
    } else {
        Err(format!(
            "refusing: {name} is not an engine VM (no {OWN_PREFIX} prefix)"
        ))
    }
}

pub struct ClonedVm {
    pub captured_at: u64,
    pub place: VmPlace,
    pub capture: Capture,
}

#[derive(Default, PartialEq, Eq)]
enum ToolsState {
    Running,
    Stopped,
    NotInstalled,
    #[default]
    Unknown,
}

/// vCenter's report of the source VM's runtime, independent of the clone or snapshot state.
#[derive(Default)]
pub struct SourceState {
    power: Option<String>,
    tools: ToolsState,
}

impl SourceState {
    pub fn of(info: &Value) -> Self {
        let guest = &info["guest"];
        let running = guest["toolsRunningStatus"].as_str();
        let version = guest["toolsVersionStatus2"]
            .as_str()
            .or_else(|| guest["toolsVersionStatus"].as_str());
        let tools = match (running, version) {
            (Some("guestToolsRunning"), _) => ToolsState::Running,
            (None | Some("guestToolsNotRunning"), Some("guestToolsNotInstalled")) => {
                ToolsState::NotInstalled
            }
            (
                Some("guestToolsNotRunning"),
                Some(
                    "guestToolsNeedUpgrade"
                    | "guestToolsCurrent"
                    | "guestToolsUnmanaged"
                    | "guestToolsTooOld"
                    | "guestToolsSupportedOld"
                    | "guestToolsSupportedNew"
                    | "guestToolsTooNew"
                    | "guestToolsBlacklisted",
                ),
            ) => ToolsState::Stopped,
            _ => ToolsState::Unknown,
        };
        Self {
            power: info["runtime"]["powerState"].as_str().map(str::to_string),
            tools,
        }
    }

    pub fn can_quiesce(&self) -> bool {
        self.power.as_deref() == Some("poweredOn") && self.tools == ToolsState::Running
    }
}

pub enum Quiesce {
    NotRequested,
    Unconfirmed,
    Confirmed,
    Failed,
}

impl Quiesce {
    pub fn with_confirmation(self, reported: Option<bool>) -> Self {
        match (self, reported) {
            (Self::Unconfirmed, Some(true)) => Self::Confirmed,
            (Self::Unconfirmed, Some(false)) => Self::Failed,
            (outcome, _) => outcome,
        }
    }
}

pub struct Capture {
    pub before: SourceState,
    pub after: SourceState,
    pub quiesce: Quiesce,
}

impl Capture {
    fn consistency(&self) -> &'static str {
        match (self.before.power.as_deref(), self.after.power.as_deref()) {
            (Some("poweredOff"), Some("poweredOff")) => "powered-off",
            (Some("suspended"), Some("suspended")) => "suspended",
            (Some("poweredOn"), Some("poweredOn")) => {
                match (&self.quiesce, &self.before.tools, &self.after.tools) {
                    (Quiesce::Confirmed, _, _) => "quiesced",
                    (Quiesce::Failed, _, _) => "quiesce-failed",
                    (Quiesce::Unconfirmed, _, _) => "not-quiesced",
                    (_, ToolsState::NotInstalled, ToolsState::NotInstalled) => "running-no-tools",
                    (_, ToolsState::Stopped, ToolsState::Stopped) => "tools-stopped",
                    _ => "running-unquiesced",
                }
            }
            _ => "not-quiesced",
        }
    }

    pub fn write_meta(&self, meta: &mut Value) {
        meta["consistency"] = json!(self.consistency());
        meta["source_power_before"] = json!(self.before.power);
        meta["source_power_after"] = json!(self.after.power);
    }
}

/// Where a VM lives: its host and the datastore holding its config.
#[derive(Debug, Clone, PartialEq)]
pub struct VmPlace {
    pub host_ref: String,
    pub host_path: String,
    pub datastore: String,
}

impl VmPlace {
    /// From `vm.info -json`. The datastore is the vmx home (`config.files.vmPathName`), never the
    /// `datastore[]` array, which also lists a mounted ISO's datastore (the weekly job's 2026-08-02
    /// regression).
    pub fn of(info: &Value) -> Res<Self> {
        let r = &info["runtime"]["host"];
        let host_ref = r["value"]
            .as_str()
            .or_else(|| r.as_str())
            .ok_or("VM has no runtime host")?
            .to_string();
        let ds = datastore_of(info["config"]["files"]["vmPathName"].as_str().unwrap_or(""));
        if ds.is_empty() {
            return Err(
                "cannot read config.files.vmPathName; refusing to guess a datastore".into(),
            );
        }
        Ok(VmPlace {
            host_ref,
            host_path: String::new(),
            datastore: ds,
        })
    }
}

/// `[local-ds-2] Wiki/Wiki.vmx` -> `local-ds-2`; empty without a bracketed prefix.
pub fn datastore_of(path: &str) -> String {
    let p = path.trim();
    match (p.starts_with('['), p.find(']')) {
        (true, Some(i)) => p[1..i].trim().to_string(),
        _ => String::new(),
    }
}

/// `[local-ds-2] Wiki/Wiki-flat.vmdk` -> `Wiki/Wiki-flat.vmdk`.
pub fn ds_relative(path: &str) -> String {
    match path.find(']') {
        Some(i) => path[i + 1..].trim().to_string(),
        None => path.trim().to_string(),
    }
}

/// One virtual disk of a VM, from `vm.info -json`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Disk {
    /// `disk0`, `disk1`, ... in device-key order: the file name in a snapshot (`disk0.raw`).
    pub part: String,
    pub key: i64,
    pub label: String,
    pub capacity: u64,
    /// The descriptor, `[DS] dir/name.vmdk`.
    pub file: String,
    pub thin: bool,
    pub controller_key: i64,
    pub unit: i64,
    /// The controller's type in neutral words: `pvscsi`, `lsilogic`, `nvme`, `sata`, `ide`.
    #[serde(default)]
    pub controller: String,
}

impl Disk {
    /// The flat extent the descriptor names, `dir/name-flat.vmdk`, relative to the datastore.
    /// Only valid on a consolidated disk (a fresh clone): a snapshot delta has no flat extent.
    pub fn flat_path(&self) -> String {
        let rel = ds_relative(&self.file);
        match rel.strip_suffix(".vmdk") {
            Some(stem) => format!("{stem}-flat.vmdk"),
            None => rel,
        }
    }
}

pub fn disks(info: &Value) -> Vec<Disk> {
    let mut v: Vec<Disk> = devices(info)
        .iter()
        .filter(|d| d["capacityInBytes"].is_u64() && d["backing"]["fileName"].is_string())
        .map(|d| Disk {
            part: String::new(),
            key: d["key"].as_i64().unwrap_or(0),
            label: d["deviceInfo"]["label"].as_str().unwrap_or("").to_string(),
            capacity: d["capacityInBytes"].as_u64().unwrap_or(0),
            file: d["backing"]["fileName"].as_str().unwrap_or("").to_string(),
            thin: d["backing"]["thinProvisioned"].as_bool().unwrap_or(false),
            controller_key: d["controllerKey"].as_i64().unwrap_or(0),
            unit: d["unitNumber"].as_i64().unwrap_or(0),
            controller: String::new(),
        })
        .collect();
    v.sort_by_key(|d| d.key);
    for (i, d) in v.iter_mut().enumerate() {
        d.part = format!("disk{i}");
    }
    v
}

pub fn devices(info: &Value) -> Vec<Value> {
    info["config"]["hardware"]["device"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// The hardware a restore needs, kept with each backup as `manifest.json`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Hardware {
    pub cpus: u64,
    pub memory_mb: u64,
    pub guest_id: String,
    pub firmware: String,
    /// govc `-disk.controller` value of the boot disk's controller: `pvscsi`, `lsilogic`, `nvme`.
    pub controller: String,
    /// govc `-net.adapter` value of the first NIC: `vmxnet3`, `e1000e`, `e1000`.
    pub nic_adapter: String,
    pub disks: Vec<Disk>,
    /// EFI secure boot (false on BIOS).
    #[serde(default)]
    pub secure_boot: bool,
    /// Every NIC: MAC, adapter type and port group, so a restore on another hypervisor can
    /// rebuild the network side.
    #[serde(default)]
    pub nics: Vec<NicHw>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct NicHw {
    pub mac: String,
    pub adapter: String,
    pub port_group: Option<String>,
}

impl Hardware {
    /// From `vm.info -json` and `device.ls -vm` (whose type column the JSON lacks).
    pub fn of(info: &Value, device_ls: &str) -> Self {
        let hw = &info["config"]["hardware"];
        let mut disks = disks(info);
        let ls = parse_device_ls(device_ls);
        let kind_of = |ckey: i64| {
            ls.iter().find_map(|(name, _)| {
                let (kind, key) = name.rsplit_once('-')?;
                (key.parse::<i64>().ok() == Some(ckey)).then(|| kind.to_string())
            })
        };
        for d in &mut disks {
            d.controller = kind_of(d.controller_key).unwrap_or_default();
        }
        let nics: Vec<NicHw> = devices(info)
            .iter()
            .filter(|d| d["macAddress"].is_string())
            .enumerate()
            .map(|(i, d)| {
                // govc names NICs ethernet-0, -1, ... in device order.
                let adapter = ls
                    .iter()
                    .find(|(name, _)| name == &format!("ethernet-{i}"))
                    .map(|(_, t)| nic_kind(t))
                    .unwrap_or_default();
                NicHw {
                    mac: d["macAddress"].as_str().unwrap_or("").to_string(),
                    adapter,
                    port_group: d["backing"]["deviceName"].as_str().map(str::to_string),
                }
            })
            .collect();
        let controller = disks
            .first()
            .and_then(|d| {
                ls.iter().find_map(|(name, _)| {
                    let (kind, key) = name.rsplit_once('-')?;
                    (key.parse::<i64>().ok() == Some(d.controller_key)).then(|| kind.to_string())
                })
            })
            .unwrap_or_else(|| "pvscsi".to_string());
        let nic_adapter = ls
            .iter()
            .find(|(name, _)| name.starts_with("ethernet-"))
            .map(|(_, t)| nic_kind(t))
            .unwrap_or_else(|| "vmxnet3".to_string());
        Hardware {
            cpus: hw["numCPU"].as_u64().unwrap_or(1),
            memory_mb: hw["memoryMB"].as_u64().unwrap_or(1024),
            guest_id: info["config"]["guestId"]
                .as_str()
                .unwrap_or("otherGuest64")
                .to_string(),
            firmware: info["config"]["firmware"]
                .as_str()
                .unwrap_or("bios")
                .to_string(),
            controller,
            nic_adapter,
            disks,
            secure_boot: info["config"]["bootOptions"]["efiSecureBootEnabled"]
                .as_bool()
                .unwrap_or(false),
            nics,
        }
    }
}

/// `device.ls` lines to (name, type): `pvscsi-1000  ParaVirtualSCSIController  VMware ...`.
pub fn parse_device_ls(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            Some((it.next()?.to_string(), it.next()?.to_string()))
        })
        .collect()
}

fn nic_kind(t: &str) -> String {
    match t {
        "VirtualE1000e" => "e1000e",
        "VirtualE1000" => "e1000",
        _ => "vmxnet3",
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> Value {
        json!({
          "name": "CertStore",
          "runtime": {"host": {"type": "HostSystem", "value": "host-1017"}},
          "config": {
            "guestId": "ubuntu64Guest", "firmware": "bios",
            "files": {"vmPathName": "[local-ds-3] CertStore/CertStore.vmx"},
            "hardware": {"numCPU": 2, "memoryMB": 4096, "device": [
              {"key": 1000, "deviceInfo": {"label": "SCSI controller 0"}},
              {"key": 2001, "controllerKey": 1000, "unitNumber": 1,
               "deviceInfo": {"label": "Hard disk 2"}, "capacityInBytes": 1073741824u64,
               "backing": {"fileName": "[local-ds-3] CertStore/CertStore_1.vmdk", "thinProvisioned": true}},
              {"key": 2000, "controllerKey": 1000, "unitNumber": 0,
               "deviceInfo": {"label": "Hard disk 1"}, "capacityInBytes": 42949672960u64,
               "backing": {"fileName": "[local-ds-3] CertStore/CertStore.vmdk", "thinProvisioned": true}},
              {"key": 4000, "macAddress": "02:00:5e:00:53:01",
               "deviceInfo": {"label": "Network adapter 1", "summary": "LAN-VLAN54"},
               "backing": {"deviceName": "LAN-VLAN54"}}
            ]}
          }
        })
    }

    #[test]
    fn source_capture_consistency_uses_runtime_and_explicit_tools_status() {
        let off = json!({"runtime": {"powerState": "poweredOff"}});
        let suspended = json!({"runtime": {"powerState": "suspended"}});
        let running = json!({
            "runtime": {"powerState": "poweredOn"},
            "guest": {"toolsRunningStatus": "guestToolsRunning", "toolsVersionStatus2": "guestToolsCurrent"},
        });
        let absent = json!({
            "runtime": {"powerState": "poweredOn"},
            "guest": {"toolsRunningStatus": "guestToolsNotRunning", "toolsVersionStatus2": "guestToolsNotInstalled"},
        });
        let stopped = json!({
            "runtime": {"powerState": "poweredOn"},
            "guest": {"toolsRunningStatus": "guestToolsNotRunning", "toolsVersionStatus": "guestToolsUnmanaged"},
        });
        let unknown_tools = json!({
            "runtime": {"powerState": "poweredOn"},
            "guest": {"toolsRunningStatus": "guestToolsNotRunning", "toolsStatus": "toolsNotInstalled"},
        });
        let unknown_power = json!({"runtime": {"powerState": "unknown"}});
        let missing = json!({});
        let cases = [
            (&off, &off, Quiesce::NotRequested, "powered-off"),
            (&suspended, &suspended, Quiesce::NotRequested, "suspended"),
            (
                &running,
                &running,
                Quiesce::Unconfirmed.with_confirmation(Some(true)),
                "quiesced",
            ),
            (
                &running,
                &running,
                Quiesce::Unconfirmed.with_confirmation(Some(false)),
                "quiesce-failed",
            ),
            (
                &running,
                &running,
                Quiesce::Unconfirmed.with_confirmation(None),
                "not-quiesced",
            ),
            (
                &running,
                &running,
                Quiesce::Failed.with_confirmation(Some(true)),
                "quiesce-failed",
            ),
            (
                &running,
                &running,
                Quiesce::NotRequested,
                "running-unquiesced",
            ),
            (&absent, &absent, Quiesce::NotRequested, "running-no-tools"),
            (&stopped, &stopped, Quiesce::NotRequested, "tools-stopped"),
            (
                &unknown_tools,
                &unknown_tools,
                Quiesce::NotRequested,
                "running-unquiesced",
            ),
            (
                &running,
                &absent,
                Quiesce::NotRequested,
                "running-unquiesced",
            ),
            (&off, &running, Quiesce::NotRequested, "not-quiesced"),
            (&running, &off, Quiesce::Confirmed, "not-quiesced"),
            (&suspended, &off, Quiesce::NotRequested, "not-quiesced"),
            (&off, &missing, Quiesce::NotRequested, "not-quiesced"),
            (
                &unknown_power,
                &unknown_power,
                Quiesce::NotRequested,
                "not-quiesced",
            ),
        ];
        let mut stale = running.clone();
        stale["runtime"]["powerState"] = json!("poweredOff");
        assert!(!SourceState::of(&stale).can_quiesce());
        assert!(SourceState::of(&running).can_quiesce());
        for (before, after, quiesce, expected) in cases {
            let capture = Capture {
                before: SourceState::of(before),
                after: SourceState::of(after),
                quiesce,
            };
            let mut meta = json!({});
            capture.write_meta(&mut meta);
            assert_eq!(meta["consistency"], expected, "{before} to {after}");
            assert_eq!(meta["source_power_before"], before["runtime"]["powerState"]);
            assert_eq!(meta["source_power_after"], after["runtime"]["powerState"]);
        }
    }

    #[test]
    fn backup_source_uses_a_managed_reference_and_rejects_a_replacement() {
        let dir = crate::testdir::TempDir::new("backup-source");
        let bin = dir.join("govc");
        crate::testdir::stub(
            &bin,
            r#"#!/bin/sh
case "$1:$2:$3" in
    about:-json:) printf '{"about":{"apiType":"VirtualCenter","instanceUuid":"aaaaaaaa-0000-4000-8000-aaaaaaaaaaaa"}}\n' ;;
    vm.info:-json:source) cat "$CAPTURE_DIR/initial" ;;
    vm.info:-json:VirtualMachine:vm-7) cat "$CAPTURE_DIR/current" ;;
    *) exit 2 ;;
esac
"#,
        );
        let instance = "aaaaaaaa-0000-4000-8000-aaaaaaaaaaaa";
        let bios = "bbbbbbbb-0000-4000-8000-bbbbbbbbbbbb";
        let mut row = json!({"self":{"type":"VirtualMachine","value":"vm-7"},
            "config":{"uuid":bios.to_ascii_uppercase(),"template":false}});
        let write = |file, rows| {
            std::fs::write(dir.join(file), json!({"virtualMachines":rows}).to_string()).unwrap();
        };
        write("initial", vec![row.clone()]);
        write("current", vec![row.clone()]);
        let env = BTreeMap::from([("CAPTURE_DIR".into(), dir.display().to_string())]);
        let g = Govc::fake(&bin.to_string_lossy(), env);
        let actual_endpoint = g.vcenter_instance().unwrap();
        assert_eq!(actual_endpoint.as_deref(), Some(instance));
        let wanted = VmwareIdentity::new(instance, "vm-7", bios).unwrap();
        let source = g
            .backup_source("source", actual_endpoint.as_deref(), Some(&wanted))
            .unwrap();
        assert_eq!(source.selector, "VirtualMachine:vm-7");
        assert_eq!(source.identity, Some(wanted));
        assert_eq!(source.info(&g).unwrap()["self"]["value"], "vm-7");

        row["config"]["uuid"] = json!("cccccccc-0000-4000-8000-cccccccccccc");
        write("current", vec![row.clone()]);
        assert!(source.info(&g).unwrap_err().contains("identity changed"));
        write("initial", vec![row.clone(), row]);
        assert!(
            g.backup_source("source", Some(instance), None)
                .err()
                .unwrap()
                .contains("more than one VM")
        );
    }

    #[test]
    fn powered_off_clone_does_not_decide_source_consistency() {
        use crate::testdir::{TempDir, stub};

        let dir = TempDir::new("clone-capture");
        let bin = dir.join("govc");
        stub(
            &bin,
            r#"#!/bin/sh
case "$1:$2:$3" in
    vm.info:-json:source)
        if [ -f "$CAPTURE_DIR/cloned" ]; then
            cat "$CAPTURE_DIR/after"
        else
            cat "$CAPTURE_DIR/before"
        fi ;;
    vm.info:-json:zz-clone) printf '{"virtualMachines":[]}\n' ;;
    ls:-L:HostSystem:host-1017) printf '/host\n' ;;
    vm.clone:-vm:source)
        [ "$4" = '-on=false' ] && touch "$CAPTURE_DIR/cloned" ;;
    *) exit 2 ;;
esac
"#,
        );
        let mut before = sample();
        before["runtime"]["powerState"] = json!("poweredOn");
        before["guest"] = json!({"toolsVersionStatus2": "guestToolsNotInstalled"});
        let mut after = before.clone();
        after["runtime"]["powerState"] = json!("poweredOff");
        for (name, info) in [("before", before), ("after", after)] {
            std::fs::write(
                dir.join(name),
                json!({"virtualMachines": [info]}).to_string(),
            )
            .unwrap();
        }
        let env = BTreeMap::from([("CAPTURE_DIR".into(), dir.display().to_string())]);
        let g = Govc::fake(&bin.to_string_lossy(), env);
        let cloned = g.clone_off("source", "zz-clone").unwrap();
        let mut meta = json!({});
        cloned.capture.write_meta(&mut meta);
        assert!(dir.join("cloned").exists());
        assert_eq!(meta["source_power_before"], "poweredOn");
        assert_eq!(meta["source_power_after"], "poweredOff");
        assert_eq!(meta["consistency"], "not-quiesced");
    }

    #[test]
    fn place_uses_vmx_home() {
        let p = VmPlace::of(&sample()).unwrap();
        assert_eq!(p.datastore, "local-ds-3");
        assert_eq!(p.host_ref, "host-1017");
        let mut bad = sample();
        bad["config"]["files"]["vmPathName"] = json!("");
        assert!(VmPlace::of(&bad).is_err());
    }

    #[test]
    fn disks_in_key_order_with_flat_paths() {
        let d = disks(&sample());
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].part, "disk0");
        assert_eq!(d[0].label, "Hard disk 1");
        assert_eq!(d[0].flat_path(), "CertStore/CertStore-flat.vmdk");
        assert_eq!(d[1].part, "disk1");
        assert_eq!(d[1].capacity, 1_073_741_824);
    }

    #[test]
    fn hardware_for_restore() {
        let ls = "pvscsi-1000      ParaVirtualSCSIController  VMware paravirtual SCSI\n\
                  disk-1000-0      VirtualDisk                41,943,040 KB\n\
                  ethernet-0       VirtualE1000e              LAN-VLAN54\n";
        let h = Hardware::of(&sample(), ls);
        assert_eq!(h.nic_adapter, "e1000e");
        let nvme = Hardware::of(
            &sample(),
            "nvme-1000  VirtualNVMEController  NVME controller 0\n",
        );
        assert_eq!(nvme.controller, "nvme");
        assert_eq!(h.controller, "pvscsi");
        assert_eq!(h.cpus, 2);
        assert_eq!(h.guest_id, "ubuntu64Guest");
    }

    #[test]
    fn datastore_parsing() {
        assert_eq!(datastore_of("[local-ds-2] Wiki/Wiki.vmx"), "local-ds-2");
        assert_eq!(datastore_of("Wiki/Wiki.vmx"), "");
        assert_eq!(ds_relative("[SSD] a/b.vmdk"), "a/b.vmdk");
    }

    #[test]
    fn reads_are_retried_and_changes_are_not() {
        assert!(spec_for(&["vm.info", "-json", "x"], "w").idempotent);
        assert!(spec_for(&["object.collect"], "w").attempts > 1);
        let c = spec_for(&["snapshot.create", "-vm", "x"], "w");
        assert!(!c.idempotent);
        assert!(spec_for(&["vm.clone"], "w").overall.unwrap() >= Duration::from_secs(4 * 3600));
        assert!(!spec_for(&["frobnicate"], "w").idempotent);
    }

    #[test]
    fn only_own_vms_are_destroyable() {
        assert!(require_own("zz-airgap-Wiki").is_ok());
        assert!(require_own("Wiki").is_err());
        assert!(require_own("zz-").is_err());
        assert!(require_own("secrets").is_err());
    }
}
