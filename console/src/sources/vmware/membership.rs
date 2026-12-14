use super::{Object, Reference, Res, text};
use crate::sources::{
    bounded,
    membership::{Group, Groups},
    object_id,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub(super) type Rows = [(Reference, Value)];

#[cfg(test)]
mod tests;

fn reference(v: &Value, key: &str) -> Option<String> {
    text(&v[key]["value"])
}

pub(super) fn folders(datacenters: &Rows, folders: &Rows, vapps: &Rows, vms: &Rows) -> Res<Groups> {
    let roots: BTreeMap<_, _> = datacenters
        .iter()
        .map(|(_, row)| {
            let root = reference(row, "vmFolder").ok_or("No VMware VM folder")?;
            let name = text(&row["name"]).ok_or("Unnamed VMware datacenter")?;
            Ok((root, name))
        })
        .collect::<Res<_>>()?;
    let mut tree = BTreeMap::new();
    for (r, row) in folders {
        if r.kind == "StoragePod" {
            continue;
        }
        if r.kind != "Folder"
            || tree
                .insert(
                    r.value.clone(),
                    (text(&row["name"]), reference(row, "parent")),
                )
                .is_some()
        {
            return Err("Invalid VMware folder view".into());
        }
    }
    for (r, row) in vapps {
        let parent = reference(row, "parentVApp").or_else(|| reference(row, "parentFolder"));
        if r.kind != "VirtualApp" || tree.insert(r.value.clone(), (None, parent)).is_some() {
            return Err("Invalid VMware vApp view".into());
        }
    }
    let ancestry = |start: &str| -> Res<Vec<String>> {
        let mut ids = vec![];
        let mut next = start;
        loop {
            if ids.len() >= 64 {
                return Err("Invalid VMware folder hierarchy".into());
            }
            ids.push(next.to_owned());
            if roots.contains_key(next) {
                return Ok(ids);
            }
            let Some((_, Some(parent))) = tree.get(next) else {
                return Ok(Vec::new());
            };
            next = parent;
        }
    };
    let mut groups = Groups::new();
    for (r, _) in folders.iter().filter(|(r, _)| r.kind == "Folder") {
        let ids = ancestry(&r.value)?;
        if let Some(root) = ids.last() {
            let suffix = ids
                .iter()
                .rev()
                .skip(1)
                .filter_map(|id| tree[id].0.as_deref())
                .collect::<Vec<_>>()
                .join("/");
            let mut label = format!("/{}/vm", roots[root]);
            if !suffix.is_empty() {
                label.push('/');
                label.push_str(&suffix);
            }
            if !bounded(&label, 2048) {
                return Err("VMware folder path is too long".into());
            }
            groups.insert(
                r.value.clone(),
                Group {
                    label,
                    vms: BTreeSet::new(),
                },
            );
        }
    }
    for (r, row) in vms.iter().filter(|(_, row)| row["config.template"] != true) {
        let parent = reference(row, "parentVApp").or_else(|| reference(row, "parent"));
        let ids = ancestry(&parent.ok_or("VM folder placement is unavailable")?)?;
        if ids.is_empty() {
            return Err("VM folder placement is incomplete".into());
        }
        for id in ids {
            if let Some(group) = groups.get_mut(&id) {
                group.vms.insert(r.value.clone());
            }
        }
    }
    Ok(groups)
}

pub(super) fn clusters(
    objects: &[Object],
    compute: &Rows,
    pools: &Rows,
    vms: &Rows,
) -> Res<Groups> {
    let mut groups = Groups::new();
    let mut owners = BTreeMap::new();
    for (r, row) in compute {
        if let Some(pool) = reference(row, "resourcePool") {
            owners.insert(pool, r.value.clone());
        }
    }
    for (r, row) in pools {
        if let Some(owner) = reference(row, "owner") {
            owners.insert(r.value.clone(), owner);
        }
    }
    let parents: BTreeMap<_, _> = objects.iter().map(|o| (o.id.as_str(), o)).collect();
    for o in objects.iter().filter(|o| o.kind == "cluster") {
        let label = o
            .parent
            .as_deref()
            .and_then(|p| parents.get(p))
            .map_or_else(|| o.name.clone(), |dc| format!("{} / {}", dc.name, o.name));
        groups.insert(
            o.id.clone(),
            Group {
                label,
                vms: BTreeSet::new(),
            },
        );
    }
    for (r, row) in vms.iter().filter(|(_, row)| row["config.template"] != true) {
        let host = reference(row, "runtime.host");
        let pool = reference(row, "resourcePool");
        let owner = pool.as_ref().and_then(|id| owners.get(id)).or_else(|| {
            parents
                .get(host.as_deref()?)
                .and_then(|o| o.parent.as_ref())
        });
        if owner.is_none() && (pool.is_some() || host.is_some()) {
            return Err("VM cluster placement is incomplete".into());
        }
        if let Some(group) = owner.and_then(|id| groups.get_mut(id)) {
            group.vms.insert(r.value.clone());
        }
    }
    Ok(groups)
}

#[derive(Deserialize)]
struct Tag {
    id: String,
    name: String,
    #[serde(default)]
    category_id: String,
}

#[derive(Deserialize)]
struct TagObjects {
    tag_id: String,
    object_ids: Vec<TagObject>,
}

#[derive(Deserialize)]
struct TagObject {
    #[serde(rename = "type")]
    kind: String,
    id: String,
}

pub(super) fn tags(run: &impl Fn(&[&str]) -> Res<String>, vms: &Rows) -> Res<Groups> {
    let tags: Option<Vec<Tag>> = serde_json::from_str(&run(&["tags.ls", "-json"])?)
        .map_err(|_| "Invalid VMware tag list")?;
    let mut groups = Groups::new();
    for Tag {
        id,
        name,
        category_id,
    } in tags.unwrap_or_default()
    {
        if !id.starts_with("urn:")
            || !object_id(&id)
            || !bounded(&name, 512)
            || category_id.len() > 512
            || category_id.chars().any(char::is_control)
        {
            return Err("Invalid VMware tag".into());
        }
        let label = if category_id.is_empty() {
            name
        } else {
            format!("{category_id} / {name}")
        };
        if groups
            .insert(
                id,
                Group {
                    label,
                    vms: BTreeSet::new(),
                },
            )
            .is_some()
        {
            return Err("Duplicate VMware tag identity".into());
        }
    }
    let vms: BTreeSet<_> = vms.iter().map(|(r, _)| r.value.as_str()).collect();
    let tags: Vec<_> = groups.keys().cloned().collect();
    if tags.len() > 4096 {
        return Err("Too many VMware tags for a complete membership scan".into());
    }
    let mut associations = 0;
    for batch in tags.chunks(200) {
        let mut args = vec!["tags.attached.ls", "-json", "-l"];
        args.extend(batch.iter().map(String::as_str));
        let reply: Vec<TagObjects> =
            serde_json::from_str(&run(&args)?).map_err(|_| "Invalid VMware tag associations")?;
        let mut missing: BTreeSet<_> = batch.iter().map(String::as_str).collect();
        for row in reply {
            associations += row.object_ids.len();
            if associations > 250_000 {
                return Err("Too many VMware tag associations for a complete scan".into());
            }
            if !missing.remove(row.tag_id.as_str()) {
                return Err("Unexpected VMware tag association".into());
            }
            groups.get_mut(&row.tag_id).ok_or("Unknown VMware tag")?.vms = row
                .object_ids
                .into_iter()
                .filter(|o| o.kind == "VirtualMachine" && vms.contains(o.id.as_str()))
                .map(|o| o.id)
                .collect();
        }
        if !missing.is_empty() {
            return Err("Incomplete VMware tag associations".into());
        }
    }
    Ok(groups)
}
