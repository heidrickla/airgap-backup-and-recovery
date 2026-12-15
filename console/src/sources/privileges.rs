//! Read the effective roles of the service identity, including inherited privileges.
//! Do not create a snapshot as a side effect of opening or testing a connection.
use super::*;
use std::collections::BTreeSet;

fn property<'a>(changes: &'a Value, name: &str) -> Res<&'a Value> {
    changes
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["name"] == name))
        .map(|c| &c["val"])
        .ok_or_else(|| format!("vSphere did not return {name}"))
}

fn items(v: &Value) -> Res<&[Value]> {
    v.as_array()
        .or_else(|| v["_value"].as_array())
        .map(Vec::as_slice)
        .ok_or_else(|| "Unexpected vSphere array".into())
}
fn effective<'a>(changes: &Value, roles: &'a Value) -> Res<BTreeSet<&'a str>> {
    let mut out = BTreeSet::new();
    for id in items(property(changes, "effectiveRole")?)? {
        if id.as_i64().is_none() {
            return Err("Invalid vSphere role".into());
        }
        let role = items(roles)?
            .iter()
            .find(|r| r["roleId"] == *id)
            .ok_or("Effective role could not be resolved")?;
        for name in items(&role["privilege"])? {
            out.insert(name.as_str().ok_or("Invalid privilege name")?);
        }
    }
    Ok(out)
}

pub(super) fn permissions(
    profile: &Profile,
    o: &Object,
    checks: &mut Vec<Value>,
    require_running: bool,
) -> Res<()> {
    let read = |args: &[&str]| -> Res<Value> {
        serde_json::from_str(&collect::govc(profile, args)?)
            .map_err(|_| "Could not read the vSphere service account's privileges".into())
    };
    let roles = read(&["role.ls", "-json"])?;
    let changes = read(&[
        "object.collect",
        "-json",
        &format!("VirtualMachine:{}", o.id),
        "config.uuid",
        "effectiveRole",
        "datastore",
        "runtime.powerState",
    ])?;
    if property(&changes, "config.uuid")?
        .as_str()
        .map(str::to_ascii_lowercase)
        != o.identity
        || o.identity.is_none()
    {
        return Err("VM identity changed during permission check".into());
    }
    if require_running && property(&changes, "runtime.powerState")? != "poweredOn" {
        return Err("The domain controller stopped before automatic backup.".into());
    }
    let privileges = effective(&changes, &roles)?;
    let mut test = |name: &str, ok: bool, role: &str| {
        checks.push(json!({"name":name,"ok":ok,"message":if ok{format!("Granted · {role}")}else{format!("Missing · {role}")}}));
        ok
    };
    let snapshot = [
        "VirtualMachine.State.CreateSnapshot",
        "VirtualMachine.State.RemoveSnapshot",
    ];
    let can_snapshot = test(
        "Create and remove snapshots",
        snapshot.iter().all(|v| privileges.contains(v)),
        &snapshot.join(", "),
    );
    let disk = "VirtualMachine.Provisioning.DiskRandomRead";
    let read_disk = test("Read virtual disks", privileges.contains(disk), disk);
    let clone = "VirtualMachine.Provisioning.Clone";
    let can_clone = test("Clone fallback", privileges.contains(clone), clone);
    let cbt = "VirtualMachine.Config.ChangeTracking";
    test(
        "Configure changed block tracking",
        privileges.contains(cbt),
        cbt,
    );
    let stores = items(property(&changes, "datastore")?)?;
    if stores.is_empty() || stores.len() > 64 {
        return Err("Cannot confirm the VM datastores".into());
    }
    for ds in stores {
        let key = ds["value"]
            .as_str()
            .filter(|k| super::key(k))
            .ok_or("Invalid datastore reference")?;
        if ds["type"] != "Datastore" {
            return Err("Invalid datastore type".into());
        }
        let data = read(&[
            "object.collect",
            "-json",
            &format!("Datastore:{key}"),
            "effectiveRole",
        ])?;
        let privs = effective(&data, &roles)?;
        let browse = test(
            &format!("Browse {key}"),
            privs.contains("Datastore.Browse"),
            "Datastore.Browse",
        );
        if require_running && !browse {
            return Err("The backup account cannot browse a domain controller datastore.".into());
        }
    }
    if !can_snapshot || !(read_disk || can_clone) {
        return Err(
            "The vCenter account lacks VM backup privileges. Check the missing permissions.".into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn effective_roles_are_unioned_without_including_unassigned_roles() {
        let roles = json!([{"roleId":-1,"privilege":["deny"]},{"roleId":5,"privilege":["snapshot"]},{"roleId":6,"privilege":["read"]}]);
        let entity = |ids: Value| json!([{"name":"effectiveRole","val":ids}]);
        let expected = BTreeSet::from(["snapshot", "read"]);
        for ids in [json!([5, 6]), json!({"_value":[6,5,5]})] {
            assert_eq!(effective(&entity(ids), &roles).unwrap(), expected);
        }
        for bad in [json!([0]), json!(["-1"]), json!({})] {
            assert!(effective(&entity(bad), &roles).is_err());
        }
    }
}
