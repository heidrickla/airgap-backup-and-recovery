use super::*;
use serde_json::json;

const VM: &str = "00000000-0000-4000-8000-000000000001";
const BIOS: &str = "00000000-0000-4000-8000-000000000002";
const INSTANCE: &str = "00000000-0000-4000-8000-000000000003";
const VCENTER: &str = "00000000-0000-4000-8000-000000000004";
const ORG: &str = "00000000-0000-4000-8000-000000000005";
const VDC: &str = "00000000-0000-4000-8000-000000000006";
const VIM: &str = "00000000-0000-4000-8000-000000000007";
fn config(control: Control) -> Config {
    let vm_name = matches!(control, Control::VcfAutomation { .. }).then(|| "test-vm".into());
    Config {
        vcenter: VCENTER.into(),
        access: "red".into(),
        trust: None,
        control,
        workloads: vec![Binding {
            resource: VM.into(),
            moref: "vm-35".into(),
            bios_uuid: BIOS.into(),
            instance_uuid: INSTANCE.into(),
            vm_name,
        }],
    }
}

#[test]
fn cloud_director_checks_tenant_virtual_datacenter_vcenter_and_live_vm() -> Res<()> {
    let cfg = config(Control::CloudDirector {
        host: "director.example".into(),
        version: "39.0".into(),
        org: ORG.into(),
        vdc: VDC.into(),
        vim_server: VIM.into(),
    });
    cfg.check()?;
    let b = &cfg.workloads[0];
    let xml = format!(
        r#"<QueryResultRecords xmlns="http://www.vmware.com/vcloud/v1.5" total="1"><AdminVMRecord id="urn:vcloud:vm:{VM}" org="urn:vcloud:org:{ORG}" vdc="urn:vcloud:vdc:{VDC}" vc="urn:vcloud:vimserver:{VIM}" moref="vm-35" isDeleted="false" isVAppTemplate="false"/></QueryResultRecords>"#
    );
    assert!(cfg.director(b, &xml));
    for bad in [ORG, VDC, VIM, VM, "vm-35", "false", "total="] {
        assert!(!cfg.director(b, &xml.replace(bad, "other")));
    }
    Ok(())
}

#[test]
fn morpheus_guest_cannot_change_account_zone_or_resource_and_reuse_a_point() -> Res<()> {
    let cfg = config(Control::MorpheusEnterprise {
        host: "tenant.example".into(),
        account: 17,
        zone: 22,
    });
    cfg.check()?;
    let b = &cfg.workloads[0];
    let response = json!({"server":{"accountId":17,"account":{"id":17},"zone":{"id":22},"uuid":VM,"externalId":"vm-35"}});
    assert!(cfg.morpheus(b, &response));
    for attr in ["account", "accountId", "zone", "uuid", "externalId"] {
        let mut bad = response.clone();
        bad["server"][attr] = json!(null);
        assert!(!cfg.morpheus(b, &bad));
    }
    let props = json!({"name":"server","config.template":false,"config.uuid":BIOS,"config.instanceUuid":INSTANCE,
        "runtime.connectionState":"connected","runtime.powerState":"poweredOn"});
    let o = b.object(&props)?;
    assert_eq!(o.state.as_deref(), Some("poweredOn"));
    for attr in ["config.template", "config.uuid", "config.instanceUuid"] {
        let mut bad = props.clone();
        bad[attr] = json!(null);
        assert!(b.object(&bad).is_err());
    }
    let lineage = |cfg: &Config| crate::native_point::Lineage {
        platform: "tenant".into(),
        source: "test".into(),
        instance: Some(cfg.scope()),
        object: o.id.clone(),
        identity: BIOS.into(),
    };
    let c2 = config(Control::MorpheusEnterprise {
        host: "tenant.example".into(),
        account: 18,
        zone: 22,
    });
    assert_ne!(lineage(&cfg).slot()?, lineage(&c2).slot()?);
    let mut dup = cfg.clone();
    dup.workloads.push(b.clone());
    assert!(dup.check().is_err());
    Ok(())
}

#[test]
fn automation_validates_both_namespace_and_guest_immutable_identifiers() -> Res<()> {
    let cfg = config(Control::VcfAutomation {
        supervisor: "managed.example:6443".into(),
        context: "production".into(),
        org: "org-a".into(),
        project: "project-1".into(),
        namespace: "finance".into(),
        namespace_uid: ORG.into(),
        org_label: "corp.example/organization".into(),
        project_label: "corp.example/project".into(),
    });
    cfg.check()?;
    let b = &cfg.workloads[0];
    let ns = json!({"kind":"Namespace","status":{"phase":"Active"},"metadata":{"uid":ORG,"name":"finance",
        "labels":{"corp.example/organization":"org-a","corp.example/project":"project-1"}}});
    let vm = json!({"apiVersion":"vmoperator.vmware.com/v1alpha5","kind":"VirtualMachine","spec":{"instanceUUID":INSTANCE},
        "metadata":{"uid":VM,"name":"test-vm","namespace":"finance"}});
    assert!(cfg.automation(b, &ns, &vm));
    for attr in ["labels", "uid", "name", "deletionTimestamp"] {
        let mut bad = ns.clone();
        bad["metadata"][attr] = json!("replaced");
        assert!(!cfg.automation(b, &bad, &vm));
    }
    for attr in ["uid", "name", "namespace", "deletionTimestamp"] {
        let mut bad = vm.clone();
        bad["metadata"][attr] = json!("replaced");
        assert!(!cfg.automation(b, &ns, &bad));
    }
    let mut bad = vm.clone();
    bad["spec"]["instanceUUID"] = json!(VCENTER);
    assert!(!cfg.automation(b, &ns, &bad));
    Ok(())
}
