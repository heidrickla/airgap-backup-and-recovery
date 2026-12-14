use super::*;
use serde_json::json;

fn row(kind: &str, value: &str, props: Value) -> (Reference, Value) {
    (
        Reference {
            kind: kind.into(),
            value: value.into(),
        },
        props,
    )
}

#[test]
fn folder_membership_traverses_vapps_and_preserves_empty_targets() {
    let dc = [row(
        "Datacenter",
        "dc-1",
        json!({ "name":"Office", "vmFolder":{"value":"group-1"} }),
    )];
    let fs = [
        row(
            "Folder",
            "group-1",
            json!({ "name":"vm", "parent":{"value":"dc-1"} }),
        ),
        row(
            "Folder",
            "group-2",
            json!({ "name":"Services", "parent":{"value":"group-1"} }),
        ),
        row(
            "Folder",
            "group-3",
            json!({ "name":"Empty", "parent":{"value":"group-2"} }),
        ),
        row(
            "Folder",
            "group-4",
            json!({ "name":"host", "parent":{"value":"dc-1"} }),
        ),
    ];
    let vapps = [
        row(
            "VirtualApp",
            "app-1",
            json!({ "parentFolder":{"value":"group-2"} }),
        ),
        row(
            "VirtualApp",
            "app-2",
            json!({ "parentVApp":{"value":"app-1"} }),
        ),
    ];
    let mut vms = [
        row(
            "VirtualMachine",
            "vm-1",
            json!({ "parentVApp":{"value":"app-2"} }),
        ),
        row(
            "VirtualMachine",
            "vm-2",
            json!({ "parent":{"value":"group-3"}, "config.template":true }),
        ),
    ];
    let groups = folders(&dc, &fs, &vapps, &vms).unwrap();
    assert_eq!(groups["group-2"].label, "/Office/vm/Services");
    assert_eq!(groups["group-2"].vms, BTreeSet::from(["vm-1".into()]));
    assert_eq!(groups["group-1"].vms, groups["group-2"].vms);
    assert!(groups["group-3"].vms.is_empty());
    assert!(!groups.contains_key("group-4"));
    vms[0].1["parentVApp"]["value"] = json!("app-unknown");
    assert!(folders(&dc, &fs, &vapps, &vms).is_err());
}

#[test]
fn cluster_uses_pool_owner_for_powered_off_and_vapp_vms() {
    let object = |kind: &str, id: &str, name: &str, parent: Option<&str>| Object {
        kind: kind.into(),
        id: id.into(),
        name: name.into(),
        parent: parent.map(String::from),
        ..Object::default()
    };
    let objects = [
        object("datacenter", "dc-1", "Office", None),
        object("cluster", "domain-1", "Compute", Some("dc-1")),
        object("host", "host-1", "Node", Some("domain-1")),
    ];
    let compute = [row(
        "ClusterComputeResource",
        "domain-1",
        json!({"resourcePool":{"value":"pool-1"}}),
    )];
    let pools = [row(
        "VirtualApp",
        "app-1",
        json!({"owner":{"value":"domain-1"}}),
    )];
    let vms = [
        row(
            "VirtualMachine",
            "vm-1",
            json!({"resourcePool":{"value":"pool-1"}}),
        ),
        row(
            "VirtualMachine",
            "vm-2",
            json!({"resourcePool":{"value":"app-1"}}),
        ),
        row(
            "VirtualMachine",
            "vm-3",
            json!({"runtime.host":{"value":"host-1"}}),
        ),
    ];
    let result = clusters(&objects, &compute, &pools, &vms).unwrap();
    assert_eq!(result["domain-1"].label, "Office / Compute");
    assert_eq!(
        result["domain-1"].vms,
        BTreeSet::from(["vm-1".into(), "vm-2".into(), "vm-3".into()])
    );
    assert!(clusters(&objects, &compute, &[], &vms).is_err());
}

#[test]
fn tag_selection_uses_urn_and_filters_attachment_type() {
    let vms = [
        row("VirtualMachine", "vm-1", json!({})),
        row("VirtualMachine", "vm-2", json!({})),
    ];
    let call = |partial: bool, args: &[&str]| match args {
        ["tags.ls", "-json"] => Ok(json!([
            {"id":"urn:tag-2","name":"Daily","category_id":"Backup"},
            {"id":"urn:tag-1","name":"Daily","category_id":"Unused"}
        ])
        .to_string()),
        ["tags.attached.ls", "-json", "-l", "urn:tag-1", "urn:tag-2"] => {
            let mut rows = vec![json!({"tag_id":"urn:tag-2","object_ids":[
                {"type":"VirtualMachine","id":"vm-1"}, {"type":"Folder","id":"vm-2"}
            ]})];
            if !partial {
                rows.push(json!({"tag_id":"urn:tag-1","object_ids":[]}));
            }
            Ok(json!(rows).to_string())
        }
        _ => panic!("Unexpected tag collector request"),
    };
    let result = tags(&|args| call(false, args), &vms).unwrap();
    assert_eq!(result["urn:tag-2"].label, "Backup / Daily");
    assert_eq!(result["urn:tag-2"].vms, BTreeSet::from(["vm-1".into()]));
    assert!(result["urn:tag-1"].vms.is_empty());
    assert!(tags(&|args| call(true, args), &vms).is_err());
}
