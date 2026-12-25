use super::*;
use serde_json::json;

const ABOUT: &str = r#"{"about":{"apiType":"VirtualCenter","instanceUuid":"site"}}"#;

fn change(kind: &str, id: &str, props: Value) -> String {
    let changes: Vec<_> = props
        .as_object()
        .unwrap()
        .iter()
        .map(|(key, val)| json!({"name":key, "val":val}))
        .collect();
    json!({"obj":{"type":kind,"value":id},"changeSet":changes}).to_string()
}

#[test]
fn empty_site_returns_without_waiting_for_the_first_guest() {
    let scan = discover(Platform::Vcenter, |cmd| match cmd {
        ["about", "-json"] => Ok(ABOUT.into()),
        ["find", "-json", "-i", "/"] => Ok(r#"["Folder:root"]"#.into()),
        ["tags.ls", "-json"] => Ok("null".into()),
        _ => panic!("The empty site cannot supply this property update: {cmd:?}"),
    })
    .unwrap();
    assert_eq!(scan.instance.as_deref(), Some("site"));
    assert!(scan.objects.is_empty());
    let membership = scan.rule_inventory.unwrap();
    assert!(membership.folders.unwrap().is_empty());
    assert!(membership.clusters.unwrap().is_empty());
    assert!(membership.tags.unwrap().is_empty());
}

#[test]
fn folder_and_cluster_targets_survive_absent_vapps_and_no_standalone_hosts() {
    let scan = discover(Platform::Vcenter, |cmd| match cmd {
        ["about", "-json"] => Ok(ABOUT.into()),
        ["find", "-json", "-i", "/"] => Ok(json!([
            "Folder:root",
            "Datacenter:dc-1",
            "Folder:group-1",
            "ClusterComputeResource:domain-c1",
            "ResourcePool:rp-1",
            "VirtualMachine:vm-1"
        ])
        .to_string()),
        ["tags.ls", "-json"] => Ok("null".into()),
        ["object.collect", "-json", "-type", kind, "/", "name", ..] => Ok(match *kind {
            "Datacenter" => change(
                "Datacenter",
                "dc-1",
                json!({"name":"Lab","vmFolder":{"value":"group-1"}}),
            ),
            "Folder" => change(
                "Folder",
                "group-1",
                json!({"name":"vm","parent":{"value":"dc-1"}}),
            ),
            "ComputeResource" => change(
                "ClusterComputeResource",
                "domain-c1",
                json!({"name":"Cluster","parent":{"value":"dc-1"}}),
            ),
            "ResourcePool" => change(
                "ResourcePool",
                "rp-1",
                json!({"name":"pool","owner":{"value":"domain-c1"}}),
            ),
            "VirtualMachine" => change(
                "VirtualMachine",
                "vm-1",
                json!({"name":"Guest","config.template":false,
                "resourcePool":{"value":"rp-1"},"parent":{"value":"group-1"}}),
            ),
            _ => panic!("Would wait for a nonexistent {kind}"),
        }),
        _ => panic!("Unexpected VMware request: {cmd:?}"),
    })
    .unwrap()
    .validated()
    .unwrap();
    let membership = scan.rule_inventory.unwrap();
    let guests = std::collections::BTreeSet::from(["vm-1".to_owned()]);
    assert_eq!(membership.folders.unwrap()["group-1"].vms, guests);
    assert_eq!(membership.clusters.unwrap()["domain-c1"].vms, guests);
}

#[test]
fn machines_that_are_recreated_on_demand_are_left_out() {
    let scan = discover(Platform::Vcenter, |cmd| match cmd {
        ["about", "-json"] => Ok(ABOUT.into()),
        ["find", "-json", "-i", "/"] => Ok(json!([
            "Folder:root",
            "Datacenter:dc-1",
            "Folder:group-1",
            "ClusterComputeResource:domain-c1",
            "ResourcePool:rp-1",
            "VirtualMachine:vm-1"
        ])
        .to_string()),
        ["tags.ls", "-json"] => Ok("null".into()),
        [
            "object.collect",
            "-json",
            "-type",
            kind,
            "/",
            "name",
            props @ ..,
        ] => Ok(match *kind {
            "Datacenter" => change(
                "Datacenter",
                "dc-1",
                json!({"name":"Lab","vmFolder":{"value":"group-1"}}),
            ),
            "Folder" => change(
                "Folder",
                "group-1",
                json!({"name":"vm","parent":{"value":"dc-1"}}),
            ),
            "ComputeResource" => change(
                "ClusterComputeResource",
                "domain-c1",
                json!({"name":"Cluster","parent":{"value":"dc-1"}}),
            ),
            "ResourcePool" => change(
                "ResourcePool",
                "rp-1",
                json!({"name":"pool","owner":{"value":"domain-c1"}}),
            ),
            "VirtualMachine" => {
                assert!(props.contains(&"config.managedBy"));
                [
                    ("vm-1", "vCLS-by-name-only", None),
                    (
                        "vm-2",
                        "vCLS-05f6626c",
                        Some(("VirtualCenter", "vcls-entity")),
                    ),
                    (
                        "vm-3",
                        "vCLS (1)",
                        Some(("com.vmware.vim.eam", "cluster-agent")),
                    ),
                    (
                        "vm-4",
                        "Filter agent",
                        Some(("com.vmware.vim.eam", "cluster-agent")),
                    ),
                    (
                        "vm-5",
                        "Appliance",
                        Some(("com.example.plugin", "appliance")),
                    ),
                    ("vm-6", "airgap-proxy-192.0.2.13", None),
                    ("vm-7", "airgap-proxy-notes", None),
                ]
                .map(|(id, name, owner)| {
                    let mut row = json!({"name":name,"config.template":false,
                        "resourcePool":{"value":"rp-1"},"parent":{"value":"group-1"}});
                    if let Some((key, kind)) = owner {
                        row["config.managedBy"] = json!({"extensionKey":key,"type":kind});
                    }
                    change("VirtualMachine", id, row)
                })
                .join("\n")
            }
            _ => panic!("Would wait for a nonexistent {kind}"),
        }),
        _ => panic!("Unexpected VMware request: {cmd:?}"),
    })
    .unwrap()
    .validated()
    .unwrap();
    let kept = ["vm-1", "vm-4", "vm-5", "vm-7"].map(str::to_owned);
    let kept = std::collections::BTreeSet::from(kept);
    let listed = scan.objects.iter().filter(|o| o.kind == "vm");
    let listed: std::collections::BTreeSet<_> = listed.map(|o| o.id.clone()).collect();
    assert_eq!(listed, kept);
    // A rule that selects a whole cluster or folder must not bring them back.
    let membership = scan.rule_inventory.unwrap();
    assert_eq!(membership.folders.unwrap()["group-1"].vms, kept);
    assert_eq!(membership.clusters.unwrap()["domain-c1"].vms, kept);
}

#[test]
fn discovery_does_not_replace_inventory_with_a_failed_or_truncated_listing() {
    for invalid in [
        "null",
        "[",
        "[]",
        r#"["HostSystem:h"]"#,
        r#"["Folder:"]"#,
        r#"["Folder:root","broken"]"#,
        r#"["Folder:root",":vm-1"]"#,
        r#"["Folder:root","VirtualApp:"]"#,
    ] {
        let result = discover(Platform::Vcenter, |cmd| match cmd {
            ["about", "-json"] => Ok(ABOUT.into()),
            ["find", "-json", "-i", "/"] => Ok(invalid.into()),
            _ => panic!("Discovery must stop on an incomplete list"),
        });
        assert!(result.is_err(), "Accepted {invalid}");
    }
}

#[test]
fn inaccessible_vapp_disables_only_affected_rules() {
    let scan = discover(Platform::Vcenter, |cmd| match cmd {
        ["about", "-json"] => Ok(ABOUT.into()),
        ["find", "-json", "-i", "/"] => {
            Ok(r#"["Folder:root","Folder:vm","VirtualApp:app"]"#.into())
        }
        ["object.collect", "-json", "-type", "Folder", ..] => {
            Ok(change("Folder", "root", json!({"name":"root"})))
        }
        ["object.collect", "-json", "-type", "VirtualApp", ..] => Err("Permission denied".into()),
        ["tags.ls", "-json"] => Ok("[]".into()),
        _ => panic!("Unexpected VMware request: {cmd:?}"),
    })
    .unwrap();
    let membership = scan.rule_inventory.unwrap();
    assert!(membership.folders.is_none());
    assert!(membership.clusters.is_some());
    assert!(membership.tags.is_some());
}
