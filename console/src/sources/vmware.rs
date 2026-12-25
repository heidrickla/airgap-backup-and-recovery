//! Import the entire property view, including VMs with no backup. Never fetch guest
//! environment, extraConfig, annotations or other unrelated VM properties.
mod membership;
#[cfg(test)]
mod tests;

use super::{Object, Platform, Res, collect::Scan};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
struct Update {
    obj: Reference,
    #[serde(rename = "changeSet")]
    changes: Vec<Change>,
    #[serde(rename = "missingSet", default)]
    missing: Vec<Value>,
}
#[derive(Deserialize)]
struct Reference {
    #[serde(rename = "type")]
    kind: String,
    value: String,
}
#[derive(Deserialize)]
struct Change {
    name: String,
    #[serde(default)]
    val: Value,
}

fn rows(raw: &str) -> Res<Vec<(Reference, Value)>> {
    serde_json::Deserializer::from_str(raw)
        .into_iter::<Update>()
        .map(|result| {
            let r = result.map_err(|_| "Invalid VMware property response")?;
            let partial = !r.missing.is_empty();
            if partial
                && (!matches!(r.obj.kind.as_str(), "VirtualMachine" | "HostSystem")
                    || r.missing
                        .iter()
                        .any(|e| e["path"].as_str().is_none_or(str::is_empty)))
            {
                return Err("VMware could not read all requested properties".into());
            }
            let mut values = r
                .changes
                .into_iter()
                .map(|c| (c.name, c.val))
                .collect::<serde_json::Map<_, _>>();
            // A property fault affects this object, not its healthy siblings.
            if partial {
                values.insert(
                    "runtime.connectionState".into(),
                    Value::from("inaccessible"),
                );
                values
                    .entry("name")
                    .or_insert_with(|| Value::from(r.obj.value.clone()));
            }
            Ok((r.obj, Value::Object(values)))
        })
        .collect()
}

fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn item(r: &Reference, v: &Value, kind: &str, parent: Option<String>) -> Res<Object> {
    Ok(Object {
        id: r.value.clone(),
        kind: kind.into(),
        parent,
        name: text(&v["name"]).ok_or("Unnamed VMware object")?,
        ..Object::default()
    })
}

/// vCenter's own cluster agents (vCLS). vCenter deletes and recreates them as needed, so a
/// backup of one has no use and an unprotected one is no gap. `managedBy` is what vCenter
/// records about the owner, so a machine someone only named like an agent stays listed.
fn cluster_agent(v: &Value) -> bool {
    let owner = &v["config.managedBy"];
    match (owner["extensionKey"].as_str(), owner["type"].as_str()) {
        (Some("VirtualCenter"), Some("vcls-entity")) => true,
        // Before embedded vCLS, the ESX Agent Manager ran them beside other vendors' agents.
        (Some("com.vmware.vim.eam"), Some("cluster-agent")) => {
            v["name"].as_str().is_some_and(|n| n.starts_with("vCLS"))
        }
        _ => false,
    }
}

/// One of Airgap's own per-host proxies. The engine clones a missing one when a run needs its
/// host and names it `airgap-proxy-<host IP>`, the same rule as `proxy::is_proxy_name` there.
fn airgap_proxy(v: &Value) -> bool {
    v["name"]
        .as_str()
        .and_then(|n| n.strip_prefix("airgap-proxy-"))
        .is_some_and(|ip| ip.parse::<std::net::Ipv4Addr>().is_ok())
}

fn datacenter(mut p: Option<String>, parents: &BTreeMap<String, String>) -> Res<Option<String>> {
    for _ in 0..64 {
        match p.as_ref().and_then(|id| parents.get(id)) {
            Some(next) => p = Some(next.clone()),
            None => return Ok(p),
        }
    }
    Err("Invalid VMware folder hierarchy".into())
}

// govc object.collect waits for the first update, even on an empty view.
// One non-waiting reference listing tells us which views are safe to open.
fn populated_views(raw: &str) -> Res<BTreeSet<&str>> {
    let refs: Vec<&str> = serde_json::from_str(raw).map_err(|_| "Invalid VMware object list")?;
    // find includes its root folder. The property collector only sees its descendants.
    let mut refs = refs.into_iter();
    let root = refs.next().and_then(|s| s.strip_prefix("Folder:"));
    if root.is_none_or(str::is_empty) {
        return Err("Incomplete VMware object list".into());
    }
    let mut kinds = BTreeSet::new();
    for object in refs {
        let (kind, id) = object.split_once(':').ok_or("Invalid VMware reference")?;
        if kind.is_empty() || id.is_empty() {
            return Err("Empty VMware reference".into());
        }
        kinds.insert(match kind {
            "ClusterComputeResource" => "ComputeResource",
            _ => kind,
        });
    }
    Ok(kinds)
}

pub(super) fn discover(platform: Platform, run: impl Fn(&[&str]) -> Res<String>) -> Res<Scan> {
    let about: Value = serde_json::from_str(&run(&["about", "-json"])?)
        .map_err(|_| "Invalid VMware server description")?;
    let mut instance = match (platform, about["about"]["apiType"].as_str()) {
        (Platform::Vcenter, Some("VirtualCenter")) => {
            Some(text(&about["about"]["instanceUuid"]).ok_or("Missing vCenter instance UUID")?)
        }
        (Platform::Esxi, Some("HostAgent")) => None,
        _ => return Err("The endpoint type does not match the selected VMware connection".into()),
    };
    let listing = run(&["find", "-json", "-i", "/"])?;
    let present = populated_views(&listing)?;
    let get = |kind: &str, props: &[&str]| {
        if !present.contains(kind) {
            return Ok(vec![]);
        }
        let mut args = vec!["object.collect", "-json", "-type", kind, "/", "name"];
        args.extend_from_slice(props);
        rows(&run(&args)?)
    };
    let mut objects = Vec::new();
    let mut parents = BTreeMap::new();
    let vcenter = platform == Platform::Vcenter;
    let (centers, folders, compute) = if vcenter {
        let centers = get("Datacenter", &["vmFolder"])?;
        let folders = get("Folder", &["parent"])?;
        let compute = get("ComputeResource", &["parent", "resourcePool"])?;
        for (r, v) in &centers {
            objects.push(item(r, v, "datacenter", None)?);
        }
        for (r, v) in &folders {
            if let Some(p) = text(&v["parent"]["value"]) {
                parents.insert(r.value.clone(), p);
            }
        }
        for (r, v) in &compute {
            let p = datacenter(text(&v["parent"]["value"]), &parents)?;
            if r.kind == "ClusterComputeResource" {
                objects.push(item(r, v, "cluster", p)?);
            } else if let Some(p) = p {
                parents.insert(r.value.clone(), p);
            }
        }
        (centers, folders, compute)
    } else {
        (vec![], vec![], vec![])
    };
    let hosts = get(
        "HostSystem",
        &[
            "parent",
            "hardware.systemInfo.uuid",
            "runtime.connectionState",
            "hardware.memorySize",
            "hardware.cpuInfo.numCpuThreads",
            "summary.config.product.fullName",
        ],
    )?;
    if platform == Platform::Esxi && hosts.len() != 1 {
        return Err("Expected one standalone ESXi host".into());
    }
    for (r, v) in hosts {
        let p = if platform == Platform::Esxi {
            None
        } else {
            datacenter(text(&v["parent"]["value"]), &parents)?
        };
        let mut host = item(&r, &v, "host", p)?;
        host.state = text(&v["runtime.connectionState"]);
        host.identity = text(&v["hardware.systemInfo.uuid"]);
        host.os = text(&v["summary.config.product.fullName"]);
        host.memory_bytes = v["hardware.memorySize"].as_u64();
        host.cpu = v["hardware.cpuInfo.numCpuThreads"].as_u64();
        if platform == Platform::Esxi {
            instance = Some(host.identity.clone().ok_or("Missing ESXi hardware UUID")?);
        }
        objects.push(host);
    }
    let mut vm_props = vec![
        "runtime.host",
        "runtime.powerState",
        "runtime.connectionState",
        "config.uuid",
        "config.template",
        "config.managedBy",
        "summary.config.numCpu",
        "summary.config.memorySizeMB",
        "summary.config.guestFullName",
        "summary.guest.ipAddress",
        "summary.storage.committed",
    ];
    if vcenter {
        vm_props.extend(["parent", "parentVApp", "resourcePool"]);
    }
    let mut vms = get("VirtualMachine", &vm_props)?;
    vms.retain(|(_, v)| !cluster_agent(v) && !airgap_proxy(v));
    for (r, v) in &vms {
        let kind = match v["config.template"].as_bool() {
            Some(false) => "vm",
            Some(true) => "template",
            None => "vm",
        };
        let mut vm = item(r, v, kind, text(&v["runtime.host"]["value"]))?;
        vm.state = text(&v["runtime.connectionState"])
            .filter(|state| state != "connected")
            .or_else(|| text(&v["runtime.powerState"]));
        if v["config.template"] == false {
            vm.identity = text(&v["config.uuid"]).map(|s| s.to_ascii_lowercase());
        }
        vm.address = text(&v["summary.guest.ipAddress"]);
        vm.os = text(&v["summary.config.guestFullName"]);
        vm.cpu = v["summary.config.numCpu"].as_u64();
        vm.memory_bytes = v["summary.config.memorySizeMB"]
            .as_u64()
            .and_then(|n| n.checked_mul(1 << 20));
        vm.disk_bytes = v["summary.storage.committed"].as_u64();
        objects.push(vm);
    }
    let rule_inventory = vcenter.then(|| {
        let vapps = get("VirtualApp", &["parentFolder", "parentVApp", "owner"]);
        let folders = vapps
            .as_ref()
            .ok()
            .and_then(|vapps| membership::folders(&centers, &folders, vapps, &vms).ok());
        let clusters = get("ResourcePool", &["owner"])
            .and_then(|mut pools| {
                pools.extend(vapps.unwrap_or_default());
                membership::clusters(&objects, &compute, &pools, &vms)
            })
            .ok();
        let tags = membership::tags(&run, &vms).ok();
        super::membership::Inventory {
            folders,
            clusters,
            tags,
        }
    });
    Ok(Scan {
        instance,
        objects,
        rule_inventory,
    })
}
