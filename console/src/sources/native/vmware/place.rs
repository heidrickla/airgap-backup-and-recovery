//! Where a restored machine goes on a system that was connected by login, which has no restore
//! settings of its own: the host and storage the original is on if they can take it, else the
//! ones with the most room.
use super::{
    Placement, Res, Target, collect, exact_path, object_ref, parse_properties, properties,
    reference_id,
};
use serde_json::Value;
use std::collections::BTreeMap;

/// Left free beside the restored disks, for the machine's own small files.
const SPARE: u64 = 1 << 30;

#[derive(Clone, Debug, Default, PartialEq)]
struct Reference {
    kind: String,
    id: String,
}

impl Reference {
    fn read(value: &Value) -> Option<Self> {
        let (kind, id) = (value["type"].as_str()?, value["value"].as_str()?);
        (object_ref(kind) && reference_id(kind, id)).then(|| Self {
            kind: kind.into(),
            id: id.into(),
        })
    }

    fn name(&self) -> String {
        format!("{}:{}", self.kind, self.id)
    }
}

fn references(value: &Value) -> Vec<Reference> {
    let list = value.as_array().or_else(|| value["_value"].as_array());
    list.into_iter()
        .flatten()
        .filter_map(Reference::read)
        .collect()
}

#[derive(Debug)]
struct Host {
    id: Reference,
    stores: Vec<Reference>,
    networks: Vec<Reference>,
}

/// The objects in govc's list with their properties.
fn rows(text: &str) -> Res<Vec<(Reference, Value)>> {
    serde_json::Deserializer::from_str(text)
        .into_iter::<Value>()
        .map(|row| {
            let row = row.map_err(|_| "Invalid VMware property response")?;
            let id = Reference::read(&row["obj"]).ok_or("Invalid VMware property response")?;
            Ok((id, parse_properties(&row)?))
        })
        .collect()
}

/// The hosts that can take a machine now.
fn hosts(text: &str) -> Res<Vec<Host>> {
    Ok(rows(text)?
        .into_iter()
        .filter(|(_, p)| {
            p["runtime.connectionState"] == "connected" && p["runtime.inMaintenanceMode"] == false
        })
        .map(|(id, p)| Host {
            id,
            stores: references(&p["datastore"]),
            networks: references(&p["network"]),
        })
        .collect())
}

/// The free bytes of each datastore that can be written.
fn stores(text: &str) -> Res<BTreeMap<String, u64>> {
    Ok(rows(text)?
        .into_iter()
        .filter(|(_, p)| {
            p["summary.accessible"] == true
                // A single host does not report this one.
                && p["summary.maintenanceMode"]
                    .as_str()
                    .is_none_or(|m| m == "normal")
        })
        .filter_map(|(id, p)| Some((id.id, p["summary.freeSpace"].as_u64()?)))
        .collect())
}

/// Picks a host and one of its datastores with `bytes` free. `home` is where the original is.
fn choose<'a>(
    hosts: &'a [Host],
    free: &BTreeMap<String, u64>,
    home: &[Reference],
    bytes: u64,
) -> Option<(&'a Host, &'a Reference)> {
    let near = |r: &Reference| home.contains(r);
    hosts
        .iter()
        .flat_map(|host| host.stores.iter().map(move |store| (host, store)))
        .filter_map(|(host, store)| Some((host, store, *free.get(&store.id)?)))
        .filter(|(_, _, free)| *free >= bytes)
        .max_by_key(|(host, store, free)| (near(store), near(&host.id), *free))
        .map(|(host, store, _)| (host, store))
}

/// A port group a machine may be on. vCenter also lists the uplinks of its own switches.
fn network(target: &Target, all: &[Reference]) -> Res<String> {
    for found in all {
        let plain = found.kind == "Network"
            || found.kind == "DistributedVirtualPortgroup"
                && properties(target, &found.name(), &["config.uplink"])
                    .is_ok_and(|p| p["config.uplink"] != true);
        if plain {
            return path(target, found);
        }
    }
    // A machine without a network adapter needs none.
    Ok(String::new())
}

/// The inventory path of an object.
fn path(target: &Target, object: &Reference) -> Res<String> {
    path_of(target, &object.name())
}

fn path_of(target: &Target, name: &str) -> Res<String> {
    let text = collect::govc(&target.profile, &["ls", "-L", name])?;
    Some(text.trim_end_matches('\n'))
        .filter(|p| exact_path(p))
        .map(str::to_owned)
        .ok_or_else(|| {
            "VMware gives something there a name Airgap cannot use. Rename hosts, storage and networks with a slash, percent sign or bracket in the name.".into()
        })
}

/// The datacenter a machine is in.
pub(super) fn datacenter(target: &Target, reference: &str) -> Res<String> {
    datacenter_of(&path_of(target, reference)?)
        .map(str::to_owned)
        .ok_or_else(|| "VMware did not say which datacenter the machine is in".into())
}

/// An inventory path is the datacenter's, then one of four folders every datacenter has.
fn datacenter_of(path: &str) -> Option<&str> {
    ["/vm/", "/host/"]
        .iter()
        .filter_map(|folder| path.find(folder))
        .min()
        .map(|end| &path[..end])
        .filter(|path| !path.is_empty())
}

pub(super) fn find(target: &Target, bytes: u64) -> Res<Placement> {
    let list = |kind: &str, names: &[&str]| {
        let mut args = vec!["object.collect", "-json", "-type", kind, "/"];
        args.extend_from_slice(names);
        collect::govc(&target.profile, &args)
    };
    let hosts = hosts(&list(
        "HostSystem",
        &[
            "runtime.connectionState",
            "runtime.inMaintenanceMode",
            "datastore",
            "network",
        ],
    )?)?;
    // govc would wait for ever for a datastore where there is none.
    if hosts.iter().all(|h| h.stores.is_empty()) {
        return Err("No VMware host with storage can take a machine now. Check that a host is connected and not in maintenance mode.".into());
    }
    let free = stores(&list(
        "Datastore",
        &[
            "summary.accessible",
            "summary.freeSpace",
            "summary.maintenanceMode",
        ],
    )?)?;
    // The original may be gone. That is what a restore is for.
    let original = format!("VirtualMachine:{}", target.object);
    let home = properties(target, &original, &["runtime.host", "datastore"])
        .map(|p| {
            let mut home = references(&p["datastore"]);
            home.extend(Reference::read(&p["runtime.host"]));
            home
        })
        .unwrap_or_default();
    let needed = bytes.saturating_add(SPARE);
    let (host, store) = choose(&hosts, &free, &home, needed).ok_or_else(|| {
        format!(
            "No VMware storage has {} GB free for this machine. Free some room there, then restore again.",
            needed.div_ceil(1_000_000_000)
        )
    })?;
    let path_of_host = path(target, &host.id)?;
    let (compute, _) = path_of_host.rsplit_once('/').ok_or("Invalid VMware host")?;
    let datacenter = datacenter_of(&path_of_host).ok_or("Invalid VMware host")?;
    Ok(Placement {
        datacenter: datacenter.into(),
        datastore: path(target, store)?,
        folder: format!("{datacenter}/vm"),
        pool: format!("{compute}/Resources"),
        network: network(target, &host.networks)?,
        host: path_of_host,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(kind: &str, id: &str, props: Value) -> String {
        let set: Vec<_> = props
            .as_object()
            .unwrap()
            .iter()
            .map(|(name, val)| json!({"name":name,"op":"assign","val":val}))
            .collect();
        json!({"kind":"enter","obj":{"type":kind,"value":id},"changeSet":set}).to_string()
    }

    fn host(id: &str, state: &str, maintenance: bool, stores: &[&str]) -> String {
        let stores: Vec<_> = stores
            .iter()
            .map(|s| json!({"type":"Datastore","value":s}))
            .collect();
        row(
            "HostSystem",
            id,
            json!({"runtime.connectionState":state,"runtime.inMaintenanceMode":maintenance,
                "datastore":{"_value":stores},
                "network":{"_value":[{"type":"Network","value":"HaNetwork-VM Network"}]}}),
        )
    }

    fn store(id: &str, free: u64, accessible: bool, mode: &str) -> String {
        row(
            "Datastore",
            id,
            json!({"summary.accessible":accessible,"summary.freeSpace":free,"summary.maintenanceMode":mode}),
        )
    }

    #[test]
    fn a_restored_machine_goes_home_if_it_fits_and_else_where_there_is_room() {
        let all = hosts(
            &[
                host("host-1", "connected", false, &["ds-1", "ds-2"]),
                host(
                    "host-2",
                    "connected",
                    false,
                    &["ds-2", "ds-3", "ds-4", "ds-5"],
                ),
                host("host-3", "disconnected", false, &["ds-6"]),
                host("host-4", "connected", true, &["ds-6"]),
            ]
            .join("\n"),
        )
        .unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].networks[0].id, "HaNetwork-VM Network");
        let free = stores(
            &[
                store("ds-1", 50, true, "normal"),
                store("ds-2", 100, true, "normal"),
                store("ds-3", 500, true, "normal"),
                store("ds-4", 9000, false, "normal"),
                store("ds-5", 9000, true, "inMaintenance"),
                store("ds-6", 9000, true, "normal"),
            ]
            .join("\n"),
        )
        .unwrap();
        let reference = |kind: &str, id: &str| Reference {
            kind: kind.into(),
            id: id.into(),
        };
        let home = [
            reference("Datastore", "ds-2"),
            reference("HostSystem", "host-1"),
        ];
        let pick = |home: &[Reference], bytes| {
            choose(&all, &free, home, bytes).map(|(h, s)| (h.id.id.as_str(), s.id.as_str()))
        };
        assert_eq!(pick(&home, 60), Some(("host-1", "ds-2")));
        // It no longer fits beside the original, or the original is gone.
        assert_eq!(pick(&home, 200), Some(("host-2", "ds-3")));
        assert_eq!(pick(&[], 60), Some(("host-2", "ds-3")));
        // Storage that cannot be written, or whose host is away, does not count.
        assert_eq!(pick(&[], 1000), None);
    }

    #[test]
    fn the_datacenter_is_read_from_a_path() {
        for (path, datacenter) in [
            ("/DC0/vm/web", Some("/DC0")),
            ("/Europe/DC0/vm/Shop/vm/web", Some("/Europe/DC0")),
            ("/DC0/host/Cluster/Resources/app/web", Some("/DC0")),
            ("/ha-datacenter/vm/web", Some("/ha-datacenter")),
            ("/vm/web", None),
            ("/DC0", None),
        ] {
            assert_eq!(datacenter_of(path), datacenter, "{path}");
        }
    }
}
