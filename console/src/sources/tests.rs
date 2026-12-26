use super::collect::Scan;
use super::*;
const ID: &str = "20261212T192138-ab1234";

fn home() -> Profile {
    Profile {
        platform: Platform::Vcenter,
        address: "vc.example".into(),
        primary: true,
        credential: None,
        ca_bundle: None,
        folder: None,
        ssh: None,
        report: None,
        jobs: BTreeMap::new(),
        native: None,
        storage: None,
    }
}

pub(super) fn guest() -> Object {
    Object {
        id: "vm-9".into(),
        kind: "vm".into(),
        name: "mail".into(),
        identity: Some("uuid-vm-9".into()),
        ..Object::default()
    }
}

fn scan(rows: Vec<Object>) -> Res<Scan> {
    Ok(Scan {
        instance: Some("a".into()),
        rule_inventory: None,
        objects: rows,
    })
}

pub(super) fn fixture() -> (Catalog, Profiles) {
    let mut c = Catalog::default();
    c.add(ID, "primary", "Lab", &home(), || scan(vec![guest()]))
        .unwrap();
    (c, Profiles::from([("primary".into(), home())]))
}

#[test]
fn pre_import_probe_requires_a_configured_connection_and_reports_eligible_objects() {
    let profile = Profile {
        platform: Platform::Docker,
        primary: false,
        ssh: Some("lab".into()),
        jobs: BTreeMap::from([("container-1".into(), "airgap-inventory-lab".into())]),
        ..home()
    };
    let profiles = Profiles::from([("lab".into(), profile)]);
    assert!(
        probe_preview("unprovisioned", &profiles, |_| panic!(
            "unknown connection ran"
        ))
        .is_err()
    );
    let row = |id: &str| Object {
        id: id.into(),
        kind: "container".into(),
        name: id.into(),
        ..Object::default()
    };
    let report = probe_preview("lab", &profiles, |p| {
        assert_eq!(p.ssh.as_deref(), Some("lab"));
        scan(vec![row("container-1"), row("container-2")])
    })
    .unwrap();
    assert!(report.contains("Read 2 inventory objects"));
    assert!(report.contains("Backup routes cover 1 of 2 systems"));
    assert!(report.contains("current job eligibility for 1"));
    assert!(!report.contains("airgap-inventory-lab"));
    assert!(
        probe_preview("lab", &profiles, |_| {
            scan(vec![row("container-1"), row("container-1")])
        })
        .is_err()
    );
}

#[test]
fn inventory_distinguishes_configured_routes_from_available_workloads() {
    let (mut catalog, profiles) = fixture();
    let current = source_view(&catalog.sources[0], &profiles, now());
    assert_eq!(
        current["coverage"],
        json!({"workloads":1,"bound":1,"available":1})
    );
    catalog.sources[0].objects[0].state = Some("disconnected".into());
    let offline = source_view(&catalog.sources[0], &profiles, now());
    assert_eq!(
        offline["coverage"],
        json!({"workloads":1,"bound":1,"available":0})
    );
    assert!(!offline["objects"][0]["backup_token"].is_string());
}

#[test]
fn a_proxmox_guest_without_a_uid_remains_visible_but_cannot_be_targeted() {
    let profile = Profile {
        platform: Platform::Proxmox,
        primary: false,
        ssh: Some("lab".into()),
        jobs: BTreeMap::from([("vm-9".into(), "airgap-inventory-mail".into())]),
        ..home()
    };
    let mut c = Catalog::default();
    let mut row = guest();
    row.identity = None;
    c.add(ID, "lab", "Test", &profile, || scan(vec![row]))
        .unwrap();
    let p = Profiles::from([("lab".into(), profile)]);
    let get = |c: &Catalog| document(c, &p, now())["sources"][0]["objects"][0].clone();
    let old = get(&c);
    assert_eq!(old["name"], "mail");
    assert!(
        old["access"]["message"]
            .as_str()
            .unwrap()
            .contains("guest UID")
    );
    assert!(old["backup_token"].is_null() && old["job_type"].is_null());
    c.sources[0].scan(scan(vec![guest()])).unwrap();
    let updated = get(&c);
    assert_eq!(updated["job_type"], "job");
    assert_ne!(updated["selection"], old["selection"]);
    assert!(updated["backup_token"].is_string());
}

#[test]
fn replacement_advice_keeps_the_existing_schedule_and_history() {
    let (mut c, _) = fixture();
    let s = &mut c.sources[0];
    s.storage = Some(storage::Target {
        driver: "lvm".into(),
        name: "data".into(),
        target: "vg/data".into(),
    });
    let error = s
        .scan(Ok(Scan {
            instance: Some("replacement".into()),
            rule_inventory: None,
            objects: vec![],
        }))
        .unwrap_err();
    assert!(error.contains("Replace source"));
    assert_eq!(s.instance.as_deref(), Some("a"));
}

#[test]
fn refreshed_inventory_replaces_rows_but_a_failure_keeps_the_last_good_scan() {
    let (mut c, p) = fixture();
    assert!(document(&c, &p, now())["sources"][0]["current"] == true);
    let mut other = guest();
    other.name = "new".into();
    let s = &mut c.sources[0];
    assert!(
        s.scan(Ok(Scan {
            instance: Some("impersonator".into()),
            rule_inventory: None,
            objects: vec![]
        }))
        .is_err()
    );
    assert_eq!(s.objects[0].name, "mail");
    let doc = source_view(s, &p, now());
    assert_eq!(doc["current"], false);
    assert!(doc["objects"][0].get("backup_token").is_none());
    s.scan(scan(vec![other])).unwrap();
    assert_eq!(s.objects[0].name, "new");
    assert!(s.error.is_none());
    assert!(!current(s, now() + 3601));
    let mut changed = home();
    changed.address = "another.example".into();
    let doc = source_view(s, &Profiles::from([("primary".into(), changed)]), now());
    assert_eq!(doc["available"], false);
    assert!(doc["objects"][0].get("engine_vm").is_none());
    assert!(s.scan(Err("host busy".into())).is_err());
    assert_eq!(s.objects[0].name, "new");
}

#[test]
fn duplicate_or_reparented_targets_never_select_the_wrong_machine() {
    let (mut c, p) = fixture();
    let mut other = guest();
    other.id = "vm-20".into();
    other.identity = Some("other".into());
    let doc = document(&c, &p, now());
    let token = doc["sources"][0]["objects"][0]["backup_token"]
        .as_str()
        .unwrap();
    let request = Action::InventoryBackup {
        source: ID.into(),
        object: "vm-9".into(),
        selection: token.into(),
        options: Default::default(),
    };
    validate_request(&request, &c, &p).unwrap();
    c.sources[0].objects.push(other);
    assert!(validate_request(&request, &c, &p).is_err());
    c.sources[0].objects.pop();
    c.sources[0].objects[0].identity = Some("replacement".into());
    assert!(validate_request(&request, &c, &p).is_err());
    c.sources[0].objects[0] = guest();
    let mut p = p;
    p.get_mut("primary")
        .unwrap()
        .jobs
        .insert("vm-9".into(), "airgap-inventory-new".into());
    assert!(validate_request(&request, &c, &p).is_err());
    assert!(
        c.add(
            "20261212T192139-123abc",
            "second",
            "Other",
            &home(),
            || panic!()
        )
        .is_err()
    );
    let mut alias = home();
    alias.address = "alias.example".into();
    assert!(
        c.add(
            "20261212T192139-123abc",
            "second",
            "Other",
            &alias,
            || scan(vec![])
        )
        .is_err()
    );
}

#[test]
fn same_vm_name_on_another_endpoint_has_no_primary_engine_actions() {
    let (mut c, mut p) = fixture();
    let mut host = home();
    host.primary = false;
    host.platform = Platform::Esxi;
    host.credential = Some("BUILD_ESXI".into());
    host.address = "esx2.example".into();
    host.check().unwrap();
    c.add("20261212T192139-123abc", "single", "ESXi", &host, || {
        scan(vec![guest()])
    })
    .unwrap();
    p.insert("single".into(), host);
    let d = document(&c, &p, now());
    assert_eq!(d["sources"][0]["objects"][0]["engine_vm"], "mail");
    assert!(d["sources"][1]["objects"][0].get("backup_token").is_none());
    assert!(d["sources"][1]["objects"][0].get("engine_vm").is_none());
    assert!(!d.to_string().contains("BUILD_ESXI"));
    let remove = |confirm: &str| Action::InventoryRemove {
        source: ID.into(),
        confirm: confirm.into(),
    };
    assert!(validate_request(&remove("Lab"), &c, &p).is_ok());
    assert!(validate_request(&remove("ESXi"), &c, &p).is_err());
}

#[test]
fn plain_endpoints_and_jobs_only() {
    for s in ["example", "esx.test:443", "[2001:db8::1]:8443", "192.0.2.1"] {
        assert!(endpoint(s), "{s}")
    }
    for s in [
        "",
        "-o",
        "host:65536",
        "user@host",
        "host:0",
        "a..b",
        "https://vc.test",
        "a?q",
        "bad host",
        "foo:bar",
        "[not an ip]",
    ] {
        assert!(!endpoint(s), "{s}")
    }
    let mut p = home();
    p.jobs.insert("vm-1".into(), "reboot".into());
    assert!(p.check().is_err());
    p.jobs.insert("vm-1".into(), "airgap-inventory-mail".into());
    p.check().unwrap();
    p.ssh = Some("sshhost".into());
    assert!(p.check().is_err());
    assert!(
        serde_json::from_value::<Profile>(
            json!({"platform":"server","address":"other","password":"disallowed"})
        )
        .is_err()
    );
    let (c, p) = fixture();
    for (cn, address, valid) in [
        ("worker", "new.example", true),
        ("primary", "new.example", false),
        ("another", "vc.example", false),
        ("x", "host/path", false),
    ] {
        let r = Action::InventoryRegister {
            platform: Platform::Vcenter,
            address: address.into(),
            connection: cn.into(),
            label: "Worker".into(),
        };
        assert_eq!(validate_request(&r, &c, &p).is_ok(), valid);
    }
}

#[test]
fn malformed_import_cannot_replace_the_ui_with_an_invalid_tree() {
    assert!(validate_objects(&mut [guest(), guest()]).is_err());
    for parent in ["missing", "vm-9"] {
        let mut o = guest();
        o.parent = Some(parent.into());
        assert!(validate_objects(&mut [o]).is_err());
    }
    let mut ctrl = guest();
    ctrl.name = "foo\nbar".into();
    assert!(validate_objects(&mut [ctrl]).is_err());
}

#[test]
fn vmware_reads_unprotected_vms_and_rejects_partial_or_wrong_kind_responses() {
    let driver = |missing: bool, cmd: &[&str]| -> Res<String> {
        if cmd[0] == "about" {
            return Ok(json!({"about":{"apiType":"HostAgent"}}).to_string());
        }
        if cmd == ["find", "-json", "-i", "/"] {
            return Ok(
                json!(["Folder:root", "HostSystem:host-1", "VirtualMachine:vm-2"]).to_string(),
            );
        }
        Ok(match cmd[3]{
            "HostSystem"=>json!({"obj":{"type":"HostSystem","value":"host-1"},"changeSet":[{"name":"name","val":"host"},{"name":"hardware.systemInfo.uuid","val":"hardware"}]}).to_string(),
            "VirtualMachine"=>json!({"obj":{"type":"VirtualMachine","value":"vm-2"},"changeSet":[{"name":"name","val":"new-guest"},{"name":"runtime.host","val":{"value":"host-1"}},{"name":"config.template","val":false},{"name":"config.uuid","val":"UUID"}],"missingSet":if missing{vec![1]}else{vec![]}}).to_string(),
            _=>panic!("wrong collector")
        })
    };
    let s = vmware::discover(Platform::Esxi, |cmd| driver(false, cmd)).unwrap();
    assert_eq!(s.instance.as_deref(), Some("hardware"));
    assert_eq!(s.objects[0].id, "host-1");
    assert_eq!(s.objects[1].id, "vm-2");
    assert_eq!(s.objects[1].parent.as_deref(), Some("host-1"));
    assert_eq!(s.objects[1].identity.as_deref(), Some("uuid"));
    assert!(vmware::discover(Platform::Vcenter, |cmd| driver(false, cmd)).is_err());
    assert!(vmware::discover(Platform::Esxi, |cmd| driver(true, cmd)).is_err());
    assert!(vmware::discover(Platform::Esxi, |_| Ok("garbage".into())).is_err());
    let restored=vmware::discover(Platform::Esxi,|cmd|{
        let mut raw=driver(false,cmd)?;
        if cmd[0]=="object.collect"&&cmd[3]=="VirtualMachine"{
            raw.push_str(&json!({"obj":{"type":"VirtualMachine","value":"vm-4"},"changeSet":[{"name":"name","val":"unavailable"}],"missingSet":[{"path":"config.uuid"}]}).to_string());
        }
        Ok(raw)
    }).unwrap();
    assert_eq!(restored.objects[1].identity.as_deref(), Some("uuid"));
    assert_eq!(restored.objects[2].state.as_deref(), Some("inaccessible"));
    assert_eq!(restored.objects[2].identity, None);
}

#[test]
fn manual_backup_options_are_closed_and_preserve_default_behavior() {
    let options = |v: Value| serde_json::from_value::<validate::BackupOptions>(v);
    assert!(options(json!({"command":"bad"})).is_err());
    for v in [
        json!({"transport":"ssh"}),
        json!({"read":"--arg"}),
        json!({"read":"hotadd","transport":"clone"}),
    ] {
        assert!(options(v).unwrap().validate().is_err());
    }
    let o = options(json!({"read":"nbdssl","transport":"vadp","verify_full":true})).unwrap();
    let cmd = o.command("sample").unwrap();
    assert_eq!(
        cmd.get_args().collect::<Vec<_>>(),
        [
            "backup",
            "--vms",
            "sample",
            "--transport",
            "vadp",
            "--read",
            "nbdssl",
            "--verify-full"
        ]
    );
    assert!(o.command("a,b").is_err());
}
