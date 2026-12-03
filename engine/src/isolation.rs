//! The isolation invariant: the engine powers on only VMs it created (`zz-` prefix) whose every
//! NIC is on the `airgap-isolated` port group, and only when that port group sits on a standard
//! vSwitch with no physical uplinks on the VM's host. The one other VM the engine powers on is a
//! per-host proxy (`airgap-proxy-<host IP>`, marked `airgap.role=proxy`), which needs the LAN to
//! reach the backups VM and is never a copy of a production VM: it is checked by
//! `check_proxy_power_on` instead.
//!
//! A restored VM on the real network would take its production twin's IP address and answer
//! its clients (a second secrets server would answer their calls). This module holds the crate's only
//! power-on call; a test checks that no other source file issues one.

use serde_json::Value;

use crate::govc::{Govc, devices, require_own};
use crate::paths::ISOLATED_PG;
use crate::util::{Res, log};

#[derive(Debug, Clone, PartialEq)]
pub struct Nic {
    pub label: String,
    /// The standard port group name; `None` for any other backing (a distributed port group,
    /// an opaque network), which is never isolated as far as this check knows.
    pub network: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VSwitch {
    pub name: String,
    pub portgroups: Vec<String>,
    pub uplinks: usize,
}

/// NICs from `vm.info -json`: any device with a MAC address.
pub fn nics(info: &Value) -> Vec<Nic> {
    devices(info)
        .iter()
        .filter(|d| d.get("macAddress").is_some())
        .map(|d| {
            let b = &d["backing"];
            let standard = b.get("port").is_none() && b.get("opaqueNetworkId").is_none();
            Nic {
                label: d["deviceInfo"]["label"]
                    .as_str()
                    .unwrap_or("NIC")
                    .to_string(),
                network: if standard {
                    b["deviceName"].as_str().map(str::to_string)
                } else {
                    None
                },
            }
        })
        .collect()
}

/// vSwitches from `host.vswitch.info -json`. Port group keys look like
/// `key-vim.host.PortGroup-<name>`.
pub fn vswitches(v: &Value) -> Vec<VSwitch> {
    v["vswitch"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|s| VSwitch {
                    name: s["name"].as_str().unwrap_or("").to_string(),
                    portgroups: s["portgroup"]
                        .as_array()
                        .map(|p| {
                            p.iter()
                                .filter_map(|k| k.as_str())
                                .map(|k| {
                                    k.strip_prefix("key-vim.host.PortGroup-")
                                        .unwrap_or(k)
                                        .to_string()
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                    uplinks: s["pnic"].as_array().map(Vec::len).unwrap_or(0)
                        + s["spec"]["bridge"]["nicDevice"]
                            .as_array()
                            .map(Vec::len)
                            .unwrap_or(0),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The port group exists on exactly one vSwitch of the host, and that vSwitch has no uplink.
pub fn isolated_on_host(switches: &[VSwitch]) -> Res<()> {
    let holding: Vec<&VSwitch> = switches
        .iter()
        .filter(|s| s.portgroups.iter().any(|p| p == ISOLATED_PG))
        .collect();
    match holding.as_slice() {
        [] => Err(format!("port group {ISOLATED_PG} is not on this host")),
        [s] if s.uplinks == 0 => Ok(()),
        [s] => Err(format!(
            "port group {ISOLATED_PG} is on vSwitch {} which has {} uplink(s)",
            s.name, s.uplinks
        )),
        _ => Err(format!(
            "port group {ISOLATED_PG} is on more than one vSwitch"
        )),
    }
}

/// The whole invariant, pure so it is tested without vCenter.
pub fn check_power_on(vm: &str, nics: &[Nic], switches: &[VSwitch]) -> Res<()> {
    require_own(vm)?;
    let stray: Vec<String> = nics
        .iter()
        .filter(|n| n.network.as_deref() != Some(ISOLATED_PG))
        .map(|n| {
            format!(
                "{} on {}",
                n.label,
                n.network.as_deref().unwrap_or("a non-standard network")
            )
        })
        .collect();
    if !stray.is_empty() {
        return Err(format!(
            "refusing to power on {vm}: not every NIC is on {ISOLATED_PG} ({})",
            stray.join(", ")
        ));
    }
    isolated_on_host(switches).map_err(|e| format!("refusing to power on {vm}: {e}"))
}

/// Reads the VM and its host fresh from vCenter, checks the invariant, then powers it on.
/// This is the only power-on in the crate.
pub fn guarded_power_on(g: &Govc, vm: &str) -> Res<()> {
    require_own(vm)?;
    let info = g.vm_info(vm)?.ok_or_else(|| format!("VM {vm} not found"))?;
    let r = &info["runtime"]["host"];
    let host_ref = r["value"]
        .as_str()
        .or_else(|| r.as_str())
        .ok_or("VM has no runtime host")?;
    let host = g.host_path_of_ref(host_ref)?;
    let sw = g.json(
        &["host.vswitch.info", "-json", "-host", &host],
        "host.vswitch.info",
    )?;
    check_power_on(vm, &nics(&info), &vswitches(&sw))?;
    log(&format!(
        "{vm}: every NIC is on {ISOLATED_PG}, which has no uplink; powering on"
    ));
    g.run(&["vm.power", "-on", vm], "vm.power -on").map(|_| ())
}

/// A proxy powers on only when it is an engine proxy by name and marker, it runs on the host
/// its name gives, and no disk but its own is attached (so it can never boot a copied disk).
pub fn check_proxy_power_on(name: &str, info: &Value, host_path: &str) -> Res<()> {
    if !crate::proxy::is_proxy_name(name) || !crate::proxy::has_role(info) {
        return Err(format!("refusing to power on {name}: not an engine proxy"));
    }
    if crate::proxy::name_for(host_path) != name {
        return Err(format!(
            "refusing to power on {name}: it runs on {host_path}, not the host its name gives"
        ));
    }
    let foreign: Vec<String> = crate::proxy::attached(info)
        .into_iter()
        .filter(|d| !crate::proxy::is_own_disk(name, d))
        .map(|d| d.file)
        .collect();
    if !foreign.is_empty() {
        return Err(format!(
            "refusing to power on {name}: disks other than its own are attached ({})",
            foreign.join(", ")
        ));
    }
    Ok(())
}

/// Reads the proxy fresh, checks it, then powers it on.
pub fn proxy_power_on(g: &Govc, name: &str) -> Res<()> {
    let info = g
        .vm_info(name)?
        .ok_or_else(|| format!("VM {name} not found"))?;
    let r = &info["runtime"]["host"];
    let host_ref = r["value"]
        .as_str()
        .or_else(|| r.as_str())
        .ok_or("VM has no runtime host")?;
    let host = g.host_path_of_ref(host_ref)?;
    check_proxy_power_on(name, &info, &host)?;
    log(&format!(
        "{name}: an engine proxy with only its own disk; powering on"
    ));
    g.run(&["vm.power", "-on", name], "vm.power -on")
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn iso_host() -> Vec<VSwitch> {
        vec![
            VSwitch {
                name: "vSwitch0".into(),
                portgroups: vec!["LAN-VLAN54".into(), "IoT-VLAN52".into()],
                uplinks: 1,
            },
            VSwitch {
                name: "airgap-isolated".into(),
                portgroups: vec![ISOLATED_PG.into()],
                uplinks: 0,
            },
        ]
    }

    fn nic(net: &str) -> Nic {
        Nic {
            label: "Network adapter 1".into(),
            network: Some(net.into()),
        }
    }

    #[test]
    fn isolated_vm_may_power_on() {
        assert!(check_power_on("zz-bootcheck-secrets", &[nic(ISOLATED_PG)], &iso_host()).is_ok());
        assert!(check_power_on("zz-bootcheck-secrets", &[], &iso_host()).is_ok());
    }

    /// The guard test: one NIC on the production LAN among isolated ones refuses the power-on.
    #[test]
    fn any_nic_off_the_isolated_group_refuses() {
        let n = [nic(ISOLATED_PG), nic("LAN-VLAN54")];
        let e = check_power_on("zz-bootcheck-sso", &n, &iso_host()).unwrap_err();
        assert!(e.contains("LAN-VLAN54"), "{e}");
        let only_lan = [nic("LAN-VLAN54")];
        assert!(check_power_on("zz-bootcheck-monitor", &only_lan, &iso_host()).is_err());
        let dvs = [Nic {
            label: "Network adapter 1".into(),
            network: None,
        }];
        assert!(check_power_on("zz-bootcheck-monitor", &dvs, &iso_host()).is_err());
    }

    #[test]
    fn production_vms_are_never_powered_on() {
        assert!(check_power_on("secrets", &[nic(ISOLATED_PG)], &iso_host()).is_err());
        assert!(check_power_on("sso", &[], &iso_host()).is_err());
    }

    #[test]
    fn port_group_with_an_uplink_is_not_isolated() {
        let mut h = iso_host();
        h[1].uplinks = 1;
        assert!(check_power_on("zz-bootcheck-secrets", &[nic(ISOLATED_PG)], &h).is_err());
        let moved = vec![VSwitch {
            name: "vSwitch0".into(),
            portgroups: vec![ISOLATED_PG.into()],
            uplinks: 1,
        }];
        assert!(check_power_on("zz-bootcheck-secrets", &[nic(ISOLATED_PG)], &moved).is_err());
        assert!(check_power_on("zz-bootcheck-secrets", &[nic(ISOLATED_PG)], &[]).is_err());
    }

    #[test]
    fn parses_govc_json() {
        let info = json!({"config": {"hardware": {"device": [
            {"key": 4000, "macAddress": "02:00:5e:00:53:20",
             "deviceInfo": {"label": "Network adapter 1"},
             "backing": {"deviceName": "airgap-isolated"}},
            {"key": 4001, "macAddress": "02:00:5e:00:53:21",
             "deviceInfo": {"label": "Network adapter 2"},
             "backing": {"port": {"portgroupKey": "dvportgroup-1"}, "deviceName": "x"}},
            {"key": 2000, "deviceInfo": {"label": "Hard disk 1"}, "backing": {"fileName": "[a] b.vmdk"}}
        ]}}});
        let n = nics(&info);
        assert_eq!(n.len(), 2);
        assert_eq!(n[0].network.as_deref(), Some(ISOLATED_PG));
        assert_eq!(n[1].network, None);
        let sw = json!({"vswitch": [
            {"name": "vSwitch0", "portgroup": ["key-vim.host.PortGroup-LAN-VLAN54"],
             "pnic": ["key-vim.host.PhysicalNic-vmnic0"],
             "spec": {"bridge": {"nicDevice": ["vmnic0"]}}},
            {"name": "airgap-isolated", "portgroup": ["key-vim.host.PortGroup-airgap-isolated"],
             "spec": {"numPorts": 128}}
        ]});
        let s = vswitches(&sw);
        assert_eq!(s[0].uplinks, 2);
        assert_eq!(s[1].uplinks, 0);
        assert!(isolated_on_host(&s).is_ok());
    }

    fn proxy_info(extra_disk: bool, role: bool) -> Value {
        let p = "airgap-proxy-192.0.2.13";
        let mut dev = vec![json!({"key": 2000, "capacityInBytes": 1u64,
            "backing": {"fileName": format!("[local-ds-3] {p}/{p}.vmdk")}})];
        if extra_disk {
            dev.push(json!({"key": 2001, "capacityInBytes": 1u64,
                "backing": {"fileName": "[local-ds-3] secrets/secrets.vmdk"}}));
        }
        let extra = if role {
            json!([{"key": "airgap.role", "value": "proxy"}])
        } else {
            json!([])
        };
        json!({"config": {"extraConfig": extra, "hardware": {"device": dev}}})
    }

    #[test]
    fn a_proxy_powers_on_only_clean_and_on_its_host() {
        let p = "airgap-proxy-192.0.2.13";
        let h = "/DC/host/Cluster 2/192.0.2.13";
        assert!(check_proxy_power_on(p, &proxy_info(false, true), h).is_ok());
        // A production disk attached: it could boot a copy of that VM on the LAN.
        assert!(check_proxy_power_on(p, &proxy_info(true, true), h).is_err());
        assert!(check_proxy_power_on(p, &proxy_info(false, false), h).is_err());
        assert!(check_proxy_power_on(p, &proxy_info(false, true), "/H/192.0.2.15").is_err());
        assert!(check_proxy_power_on("secrets", &proxy_info(false, true), h).is_err());
    }

    /// No source file other than this one may issue a power-on.
    #[test]
    fn power_on_only_here() {
        let mut files = Vec::new();
        let mut dirs = vec![std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src"
        ))];
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    dirs.push(p);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    files.push(p);
                }
            }
        }
        assert!(files.len() > 10, "the scan found too few files");
        for p in files {
            if p.file_name().and_then(|n| n.to_str()) == Some("isolation.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap();
            for bad in ["\"-on\"", "\"-on=true\"", "power.on", "PowerOn"] {
                assert!(
                    !text.contains(bad),
                    "{} contains {bad}: power-on belongs in isolation.rs",
                    p.display()
                );
            }
        }
    }
}
