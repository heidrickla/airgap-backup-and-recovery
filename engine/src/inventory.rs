//! vCenter as the first source: one read per run into `vcenter.json`, shared by the engine and
//! the dashboard. Hosts with their datastores and memory, datastores with their hosts and free
//! space, and each backed-up VM's host, datastore, power and Tools state. Changes since the last
//! read (a VM moved, a datastore or VM appeared or went) become notices; nothing is re-placed.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Value, json};

use crate::govc::{Govc, VmPlace};
use crate::paths::STATE_DIR;
use crate::util::{Res, log, rfc3339, unix_now, write_json_atomic};

pub fn read(g: &Govc, vms: &[String]) -> Res<Value> {
    let ds_all = g.json(&["datastore.info", "-json", "*"], "datastore.info")?;
    let mut ds_by_ref: BTreeMap<String, String> = BTreeMap::new();
    let mut datastores = serde_json::Map::new();
    for d in ds_all["datastores"].as_array().into_iter().flatten() {
        let name = d["name"].as_str().unwrap_or("").to_string();
        ds_by_ref.insert(
            d["self"]["value"].as_str().unwrap_or("").to_string(),
            name.clone(),
        );
        let hosts: Vec<Value> = d["host"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|h| h["key"]["value"].as_str().map(|s| json!(s)))
            .collect();
        datastores.insert(
            name,
            json!({"type": d["summary"]["type"], "capacity": d["summary"]["capacity"],
                   "free": d["summary"]["freeSpace"], "hosts": hosts}),
        );
    }
    let list = g.run(&["find", "/", "-type", "h"], "find hosts")?;
    let mut hosts = serde_json::Map::new();
    for h in list.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let v = g.json(&["host.info", "-json", h], "host.info")?;
        let s = &v["hostSystems"][0];
        let mem_total = s["hardware"]["memorySize"].as_u64().unwrap_or(0) / 1_048_576;
        let mem_used = s["summary"]["quickStats"]["overallMemoryUsage"]
            .as_u64()
            .unwrap_or(0);
        let ds: Vec<String> = s["datastore"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| d["value"].as_str().and_then(|r| ds_by_ref.get(r).cloned()))
            .collect();
        hosts.insert(
            s["self"]["value"].as_str().unwrap_or(h).to_string(),
            json!({"path": h, "memory_mb": mem_total, "memory_used_mb": mem_used,
                   "cpu_used_mhz": s["summary"]["quickStats"]["overallCpuUsage"],
                   "cpu_mhz": s["hardware"]["cpuInfo"]["hz"].as_u64().unwrap_or(0) / 1_000_000
                       * s["hardware"]["cpuInfo"]["numCpuCores"].as_u64().unwrap_or(0),
                   "datastores": ds}),
        );
    }
    let mut out_vms = serde_json::Map::new();
    for vm in vms {
        let Some(i) = g.vm_info(vm)? else {
            out_vms.insert(vm.clone(), json!({"missing": true}));
            continue;
        };
        let place = VmPlace::of(&i).ok();
        let gst = &i["guest"];
        out_vms.insert(
            vm.clone(),
            json!({
                "host": place.as_ref().map(|p| p.host_ref.clone()),
                "datastore": place.as_ref().map(|p| p.datastore.clone()),
                "power": i["runtime"]["powerState"],
                "guest": guest_identity(gst),
                "cbt": i["config"]["changeTrackingEnabled"],
            }),
        );
    }
    Ok(json!({"hosts": hosts, "datastores": datastores, "vms": out_vms}))
}

/// What vCenter knows of the guest: identity, Tools, interfaces with MACs and IPs, disk mappings.
pub fn guest_identity(g: &Value) -> Value {
    let net: Vec<Value> = g["net"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|n| {
            json!({"mac": n["macAddress"], "network": n["network"], "ip": n["ipAddress"],
                        "device_key": n["deviceConfigId"]})
        })
        .collect();
    let disk: Vec<Value> = g["disk"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|d| {
            json!({"path": d["diskPath"], "capacity": d["capacity"], "free": d["freeSpace"],
                        "filesystem": d["filesystemType"]})
        })
        .collect();
    json!({"guest_id": g["guestId"], "family": g["guestFamily"], "full_name": g["guestFullName"],
           "tools": g["toolsRunningStatus"], "tools_version": g["toolsVersionStatus2"],
           "net": net, "disk": disk})
}

/// Differences between two inventories, in words for the dashboard.
pub fn notices(old: &Value, new: &Value) -> Vec<String> {
    let mut n = Vec::new();
    for (vm, v) in new["vms"].as_object().into_iter().flatten() {
        let o = &old["vms"][vm];
        if o.is_null() {
            if !old["vms"].is_null() {
                n.push(format!("{vm} is new in the list"));
            }
            continue;
        }
        for k in ["host", "datastore"] {
            if o[k] != v[k] {
                n.push(format!("{vm} moved: {k} {} -> {}", o[k], v[k]));
            }
        }
    }
    for kind in ["datastores", "hosts"] {
        if old[kind].is_null() {
            continue;
        }
        for k in new[kind].as_object().into_iter().flatten().map(|(k, _)| k) {
            if old[kind][k].is_null() {
                n.push(format!("{kind}: {k} appeared"));
            }
        }
        for k in old[kind].as_object().into_iter().flatten().map(|(k, _)| k) {
            if new[kind][k].is_null() {
                n.push(format!("{kind}: {k} is gone"));
            }
        }
    }
    n
}

/// Reads vCenter and writes `vcenter.json` with notices against the previous read.
pub fn refresh(g: &Govc, vms: &[String]) -> Res<Value> {
    let path = Path::new(STATE_DIR).join("vcenter.json");
    let old: Value = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null);
    let mut inv = read(g, vms)?;
    let notes = notices(&old, &inv);
    for x in &notes {
        log(&format!("vCenter notice: {x}"));
    }
    inv["schema"] = json!(1);
    inv["updated"] = json!(rfc3339(unix_now()));
    inv["notices"] = json!(notes);
    write_json_atomic(&path, &inv)?;
    Ok(inv)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_and_arrivals_become_notices() {
        let old = json!({"vms": {"a": {"host": "host-1", "datastore": "D1"}},
                         "datastores": {"D1": {}}, "hosts": {"host-1": {}}});
        let new = json!({"vms": {"a": {"host": "host-2", "datastore": "D1"}, "b": {}},
                         "datastores": {"D1": {}, "D2": {}}, "hosts": {"host-1": {}}});
        let n = notices(&old, &new);
        assert!(n.iter().any(|x| x.starts_with("a moved: host")), "{n:?}");
        assert!(n.iter().any(|x| x == "b is new in the list"));
        assert!(n.iter().any(|x| x == "datastores: D2 appeared"));
        assert_eq!(n.len(), 3);
        assert!(notices(&Value::Null, &new).is_empty());
    }
}
