use super::*;
use std::cell::{Cell, RefCell};

const OWNER: &str = "20261214T030000-000001";
const OTHER: &str = "20261214T030000-000002";
const UUID: &str = "52050820-d76c-5ead-0244-891f0d9c9744";

#[test]
fn vmware_lists_accept_empty_typed_views_but_reject_unrecognized_values() {
    let host = json!({"type":"HostSystem","value":"host-20"});
    for empty in [
        Value::Null,
        json!([]),
        json!({"_value": null}),
        json!({"_value":[]}),
    ] {
        assert!(list(&empty).unwrap().is_empty());
    }
    for row in [json!([host]), json!({"_value":[host]})] {
        assert_eq!(list(&row).unwrap(), std::slice::from_ref(&host));
    }
    for bad in [
        json!({}),
        json!({"fault":null}),
        json!([null]),
        json!({"_value":[host, null]}),
        json!({"_value":null,"fault":"missing"}),
        json!({"_value":[1],"fault":"missing"}),
        json!({"_value":false}),
        json!({"_value":{}}),
        json!(""),
        host,
    ] {
        assert!(list(&bad).is_err());
    }
    assert!(
        autostart_disabled(&json!({"powerInfo":{"_value":null}}), "VirtualMachine:vm-4").is_ok()
    );
}

#[test]
fn vmware_host_port_group_names_can_contain_spaces_in_network_ids() {
    let longest = format!("HaNetwork-VM {}", "a".repeat(115));
    assert_eq!(longest.len(), 128);
    assert!(reference_id("Network", &longest));
    assert!(!reference_id("Network", &format!("{longest}b")));
    for id in [
        "network-6",
        "HaNetwork-VM Network",
        "HaNetwork-Recovery LAN 2",
    ] {
        let reference = format!("Network:{id}");
        assert!(valid_reference(&reference, "Network"));
        assert_eq!(
            moref(&json!({"type":"Network","value":id}), "Network").unwrap(),
            reference
        );
    }
    for id in [
        "",
        " vm-1",
        "network-2 Network",
        "HaNetwork-",
        "HaNetwork-VM  Network",
        "HaNetwork- VM",
        "HaNetwork-VM ",
        "HaNetwork-A/B",
        "HaNetwork-a:b",
        "HaNetwork-VM\nNetwork",
        "HaNetwork-d*",
        "HaNetwork-VM\tNetwork",
    ] {
        assert!(!valid_reference(&format!("Network:{id}"), "Network"));
        assert!(moref(&json!({"type":"Network","value":id}), "Network").is_err());
    }
    for kind in ["VirtualMachine", "HostSystem", "ResourcePool"] {
        assert!(!valid_reference(
            &format!("{kind}:HaNetwork-VM Network"),
            kind
        ));
        assert!(moref(&json!({"type":kind,"value":"HaNetwork-VM Network"}), kind).is_err());
    }
}

fn fixture() -> (SitePin, Vm) {
    let network = |id: &str, name: &str| Network {
        reference: format!("Network:{id}"),
        name: name.into(),
        group: format!("group-{id}"),
        switch: format!("vSwitch-{id}"),
    };
    let site = SitePin {
        dc: "Datacenter:dc-1".into(),
        datastore: "Datastore:datastore-1".into(),
        folder: "Folder:folder-1".into(),
        pool: "ResourcePool:resgroup-1".into(),
        host: "HostSystem:host-1".into(),
        host_uuid: UUID.into(),
        isolated: network("isolated-1", "Isolated"),
        service: network("service-2", "Service"),
    };
    let vm = Vm {
        reference: "VirtualMachine:vm-12".into(),
        name: "app-replica".into(),
        folder: site.folder.clone(),
        pool: site.pool.clone(),
        uuid: UUID.into(),
        annotation: None,
        fenced: false,
        running: false,
        clean_power_off: None,
        nic: Some(Nic {
            pin: NicPin {
                name: "ethernet-0".into(),
                key: 4000,
                mac: "00:50:56:89:15:24".into(),
            },
            link: Link::Isolated,
            connected: false,
            start: false,
        }),
        disks: 2,
    };
    (site, vm)
}

struct FakeVm {
    site: SitePin,
    pin: GuestPin,
    vm: RefCell<Vm>,
    lose_boot_reply: Cell<bool>,
    writes: RefCell<Vec<String>>,
}

impl FakeVm {
    fn new(vm: Vm, site: SitePin) -> Res<Self> {
        Ok(Self {
            pin: vm.pin()?,
            site,
            vm: RefCell::new(vm),
            lose_boot_reply: Cell::new(false),
            writes: RefCell::new(Vec::new()),
        })
    }

    fn run(&self, owner: Option<&str>, operation: Operation) -> Res<State> {
        transition(
            &self.site,
            &self.pin,
            owner,
            operation,
            || {
                let vm = self.vm.borrow();
                check_owner(&vm, owner)?;
                Ok(vm.clone())
            },
            |args| {
                let mut vm = self.vm.borrow_mut();
                assert_eq!(args[2], vm.reference);
                self.writes.borrow_mut().push(args[0].into());
                match args[0] {
                    "device.disconnect" => {
                        let nic = vm.nic.as_mut().unwrap();
                        assert_eq!(args[3], nic.pin.name);
                        nic.connected = false;
                        nic.start = false;
                    }
                    "vm.network.change" => {
                        assert_eq!(args[4], self.site.dc);
                        let nic = vm.nic.as_mut().unwrap();
                        assert_eq!(args[7], nic.pin.name);
                        assert_eq!(args[5], "-net");
                        nic.link = match args[6] {
                            r if r == self.site.service.reference => Link::Service,
                            r if r == self.site.isolated.reference => Link::Isolated,
                            _ => panic!("unexpected port group"),
                        };
                    }
                    "device.connect" => {
                        let nic = vm.nic.as_mut().unwrap();
                        assert_eq!(args[3], nic.pin.name);
                        assert_eq!(nic.link, Link::Service);
                        nic.start = true;
                    }
                    "vm.change" => {
                        assert_eq!(args[3], "-e");
                        assert_eq!(args[4], format!("{FENCE_KEY}={UUID}"));
                        vm.fenced = true;
                    }
                    "device.remove" => {
                        assert_eq!(args[3], vm.nic.as_ref().unwrap().pin.name);
                        vm.nic = None;
                    }
                    "vm.power" => {
                        assert_eq!(args[1], "-on");
                        if let Some(nic) = &mut vm.nic {
                            assert_eq!(nic.link, Link::Service);
                            assert!(nic.start);
                            nic.connected = true;
                        }
                        vm.running = true;
                        if self.lose_boot_reply.replace(false) {
                            return Err("Provider connection closed after power-on".into());
                        }
                    }
                    unexpected => panic!("Unexpected govc operation {unexpected}"),
                }
                Ok(())
            },
        )
    }
}

#[test]
fn vmware_replica_fence_requires_manual_shutdown_and_converges() -> Res<()> {
    let (site, mut vm) = fixture();
    vm.running = true;
    let nic = vm.nic.as_mut().unwrap();
    nic.link = Link::Service;
    nic.connected = true;
    nic.start = true;
    let f = FakeVm::new(vm, site)?;
    let observed = f.run(None, Operation::Inspect { owner: None })?;
    assert!(observed.running && !observed.fenced && !observed.isolated);
    assert!(f.writes.borrow().is_empty());
    let fence = || Operation::Fence { owner: None };
    assert!(f.run(None, fence()).unwrap_err().contains("Shut down"));
    assert!(f.writes.borrow().is_empty());
    f.vm.borrow_mut().running = false;

    let state = f.run(None, fence())?;
    assert!(!state.running && state.isolated && state.fenced);
    assert_eq!(
        *f.writes.borrow(),
        ["device.disconnect", "vm.network.change", "vm.change"]
    );
    assert_eq!(f.run(None, fence())?, state);
    assert_eq!(f.writes.borrow().len(), 3);
    Ok(())
}

#[test]
fn vmware_replica_refuses_a_reported_unclean_shutdown_before_fencing_and_on_resume() -> Res<()> {
    let (site, mut vm) = fixture();
    let nic = vm.nic.as_mut().unwrap();
    nic.link = Link::Service;
    nic.start = true;
    vm.clean_power_off = Some(false);
    let fake = FakeVm::new(vm, site)?;

    let result = fake.run(None, Operation::Fence { owner: None });
    assert!(matches!(result, Err(error) if error.contains("unclean shutdown")));
    assert!(fake.writes.borrow().is_empty());

    fake.vm.borrow_mut().clean_power_off = Some(true);
    let fenced = fake.run(None, Operation::Fence { owner: None })?;
    assert!(fenced.fenced && fenced.isolated && !fenced.running);

    fake.vm.borrow_mut().clean_power_off = Some(false);
    let result = fake.run(None, Operation::Inspect { owner: None });
    assert!(matches!(result, Err(error) if error.contains("unclean shutdown")));
    Ok(())
}

#[test]
fn vmware_replica_promote_reconciles_lost_boot_reply_for_exact_owner() -> Res<()> {
    let (site, mut vm) = fixture();
    vm.annotation = Some(vm.receipt(OWNER));
    let f = FakeVm::new(vm, site)?;
    let promote = || Operation::Promote {
        owner: OWNER.into(),
    };
    assert!(f.run(Some(OTHER), promote()).is_err());
    assert!(f.writes.borrow().is_empty());
    f.lose_boot_reply.set(true);
    assert!(
        f.run(Some(OWNER), promote())
            .unwrap_err()
            .contains("after power-on")
    );
    assert_eq!(
        *f.writes.borrow(),
        ["vm.network.change", "device.connect", "vm.power"]
    );
    let state = f.run(Some(OWNER), promote())?;
    assert!(state.running && !state.isolated && !state.fenced);
    assert_eq!(f.writes.borrow().len(), 3);
    Ok(())
}

#[test]
fn vmware_replica_drill_loses_its_nic_before_boot_and_requires_manual_shutdown() -> Res<()> {
    let (site, mut vm) = fixture();
    vm.annotation = Some(vm.receipt(OWNER));
    let mut f = FakeVm::new(vm, site)?;
    let drill = || Operation::Drill {
        owner: OWNER.into(),
    };
    assert!(f.run(Some(OWNER), drill()).is_err());
    f.pin.drill = true;
    assert!(
        f.run(
            Some(OWNER),
            Operation::Promote {
                owner: OWNER.into()
            }
        )
        .is_err()
    );
    assert!(f.writes.borrow().is_empty());
    let state = f.run(Some(OWNER), drill())?;
    assert!(state.running && state.isolated && !state.fenced);
    assert_eq!(*f.writes.borrow(), ["device.remove", "vm.power"]);
    let stop = || Operation::Stop {
        owner: OWNER.into(),
    };
    assert!(
        f.run(Some(OWNER), stop())
            .unwrap_err()
            .contains("Shut down")
    );
    f.vm.borrow_mut().running = false;
    let stopped = f.run(Some(OWNER), stop())?;
    assert!(!stopped.running && stopped.isolated && !stopped.fenced);
    assert_eq!(f.writes.borrow().len(), 2);
    Ok(())
}

#[test]
fn cleanroom_drill_readback_refuses_running_vmware_with_a_disconnected_nic() -> Res<()> {
    let (site, mut vm) = fixture();
    vm.annotation = Some(vm.receipt(OWNER));
    let mut f = FakeVm::new(vm, site)?;
    f.pin.drill = true;
    let observe = || Operation::InspectDrill {
        owner: OWNER.into(),
    };
    assert!(!f.run(Some(OWNER), observe())?.running);
    f.vm.borrow_mut().running = true;
    assert!(f.run(Some(OWNER), observe()).is_err());
    assert!(f.writes.borrow().is_empty());
    f.vm.borrow_mut().running = false;
    f.run(
        Some(OWNER),
        Operation::Drill {
            owner: OWNER.into(),
        },
    )?;
    assert!(f.run(Some(OWNER), observe())?.running);
    assert_eq!(*f.writes.borrow(), ["device.remove", "vm.power"]);
    Ok(())
}

#[test]
fn vmware_replica_network_states_require_all_link_flags() {
    let (_, mut vm) = fixture();
    for running in [false, true] {
        vm.running = running;
        for link in [Link::Isolated, Link::Service] {
            for (connected, start) in [(false, false), (true, false), (false, true), (true, true)] {
                let nic = vm.nic.as_mut().unwrap();
                nic.link = link;
                nic.connected = connected;
                nic.start = start;
                assert_eq!(
                    vm.state().isolated,
                    (link, connected, start) == (Link::Isolated, false, false)
                );
                assert_eq!(
                    vm.service_ready(),
                    matches!(
                        (link, start, running, connected),
                        (Link::Service, true, false, _) | (Link::Service, true, true, true)
                    )
                );
            }
        }
    }
    vm.nic = None;
    assert!(vm.state().isolated);
    assert!(!vm.service_ready());
}

#[test]
fn vmware_replica_rechecks_isolation_and_liveness_after_an_acknowledged_write() -> Res<()> {
    let (site, mut off) = fixture();
    off.annotation = Some(off.receipt(OWNER));
    let mut on = off.clone();
    on.running = true;
    let live = on.nic.as_mut().unwrap();
    live.link = Link::Service;
    live.start = true;
    live.connected = true;

    // Simulate a provider accepting a write but returning an unexpected state.
    let attempt = |op: Operation, drill: bool, snapshots: Vec<Vm>| {
        let mut pin = off.pin().unwrap();
        pin.drill = drill;
        let mut snapshots = snapshots.into_iter();
        let initial = snapshots.next().unwrap();
        let last = RefCell::new(initial);
        let steps = RefCell::new(snapshots);
        let writes = RefCell::new(Vec::new());
        let result = transition(
            &site,
            &pin,
            Some(OWNER),
            op,
            || Ok(last.borrow().clone()),
            |args| {
                writes.borrow_mut().push(args[0].to_owned());
                if let Some(next) = steps.borrow_mut().next() {
                    *last.borrow_mut() = next;
                }
                Ok(())
            },
        );
        (result, writes.into_inner())
    };
    let mut mapped = off.clone();
    mapped.nic.as_mut().unwrap().link = Link::Service;
    let mut armed = mapped.clone();
    armed.nic.as_mut().unwrap().start = true;
    let mut fenced = off.clone();
    fenced.fenced = true;
    let mut lost = on.clone();
    lost.nic.as_mut().unwrap().connected = false;
    let promote = || Operation::Promote {
        owner: OWNER.into(),
    };
    let drill = || Operation::Drill {
        owner: OWNER.into(),
    };
    let fence = || Operation::Fence {
        owner: Some(OWNER.into()),
    };
    let mut blocked = on.clone();
    blocked.fenced = true;
    for input in [fenced.clone(), blocked.clone(), lost.clone()] {
        let (r, written) = attempt(promote(), false, vec![input]);
        assert!(r.is_err());
        assert!(written.is_empty());
    }
    assert!(attempt(promote(), true, vec![off.clone()]).0.is_err());
    for input in [fenced.clone(), on.clone(), armed.clone()] {
        let (r, written) = attempt(drill(), true, vec![input]);
        assert!(r.is_err());
        assert!(written.is_empty());
    }
    let mut no_nic = off.clone();
    no_nic.nic = None;
    let mut drill_fenced = no_nic.clone();
    drill_fenced.fenced = true;
    let mut drill_on = no_nic.clone();
    drill_on.running = true;
    for after in [off.clone(), drill_fenced.clone()] {
        let (r, written) = attempt(drill(), true, vec![off.clone(), after]);
        assert!(r.is_err());
        assert_eq!(written, ["device.remove"]);
    }
    for after in [
        no_nic.clone(),
        on.clone(),
        Vm {
            fenced: true,
            ..drill_on.clone()
        },
    ] {
        assert!(
            attempt(drill(), true, vec![no_nic.clone(), after])
                .0
                .is_err()
        );
    }
    assert!(attempt(drill(), true, vec![drill_on]).1.is_empty());

    let mut was_connected = mapped.clone();
    was_connected.nic.as_mut().unwrap().connected = true;
    for before in [was_connected.clone(), armed.clone()] {
        for after in [
            was_connected.clone(),
            armed.clone(),
            Vm {
                running: true,
                ..off.clone()
            },
        ] {
            let (r, written) = attempt(fence(), false, vec![before.clone(), after]);
            assert!(r.is_err());
            assert_eq!(written, ["device.disconnect"]);
        }
    }
    for after in [
        mapped.clone(),
        Vm {
            running: true,
            ..off.clone()
        },
    ] {
        let (r, written) = attempt(fence(), false, vec![mapped.clone(), after]);
        assert!(r.is_err());
        assert_eq!(written, ["vm.network.change"]);
    }
    for after in [on.clone(), fenced.clone()] {
        let (r, written) = attempt(promote(), false, vec![off.clone(), after]);
        assert!(r.is_err());
        assert_eq!(written, ["vm.network.change"]);
    }
    for after in [
        on.clone(),
        Vm {
            fenced: true,
            ..armed.clone()
        },
        mapped.clone(),
    ] {
        let (r, written) = attempt(promote(), false, vec![mapped.clone(), after]);
        assert!(r.is_err());
        assert_eq!(written, ["device.connect"]);
    }
    for after in [lost, blocked, armed.clone()] {
        let (r, written) = attempt(promote(), false, vec![armed.clone(), after]);
        assert!(r.is_err());
        assert_eq!(written, ["vm.power"]);
    }
    Ok(())
}

#[test]
fn vmware_replica_receipt_rejects_partial_and_substituted_imports() {
    let (_, mut vm) = fixture();
    vm.annotation = Some(format!("{IMPORTING}{OWNER}"));
    assert!(check_owner(&vm, Some(OWNER)).is_err());
    assert!(check_owner(&vm, None).is_err());
    vm.annotation = Some(vm.receipt(OWNER));
    assert!(check_owner(&vm, Some(OWNER)).is_ok());
    assert!(check_owner(&vm, None).is_err());
    let mut invalid = vm.clone();
    invalid.annotation = Some(vm.receipt("invalid"));
    assert!(check_owner(&invalid, Some("invalid")).is_err());
    assert!(check_owner(&vm, Some(OTHER)).is_err());
    let mut changed = vm.clone();
    changed.reference = "VirtualMachine:vm-99".into();
    assert!(check_owner(&changed, Some(OWNER)).is_err());
    changed = vm.clone();
    changed.uuid = "52050820-d76c-5ead-0244-891f0d9c9745".into();
    assert!(check_owner(&changed, Some(OWNER)).is_err());
    changed = vm;
    changed.folder = "Folder:folder-99".into();
    assert!(check_owner(&changed, Some(OWNER)).is_err());
}

#[test]
fn vmware_replica_rejects_autostart_and_foreign_network_backing() -> Res<()> {
    let (site, vm) = fixture();
    assert!(autostart_disabled(&json!({}), &vm.reference).is_ok());
    let auto = |action| {
        json!({
            "powerInfo":[{"key":{"type":"VirtualMachine","value":"vm-12"},"startAction":action}]
        })
    };
    assert!(autostart_disabled(&auto("none"), &vm.reference).is_ok());
    assert!(autostart_disabled(&auto("powerOn"), "VirtualMachine:vm-13").is_ok());
    assert!(autostart_disabled(&auto("powerOn"), &vm.reference).is_err());
    assert!(autostart_disabled(&Value::Null, &vm.reference).is_err());

    let raw = json!({
        "key":4000,"macAddress":"00:50:56:89:15:24",
        "backing":{"deviceName":"Isolated","network":{"type":"Network","value":"isolated-1"}},
        "connectable":{"connected":false,"startConnected":false}
    });
    let mut props = json!({"config.hardware.device":[raw]});
    let types = [Device {
        name: "ethernet-0".into(),
        kind: "VirtualVmxnet3".into(),
    }];
    assert_eq!(
        nic(&site, &props, &types, false)?.unwrap().link,
        Link::Isolated
    );
    props["config.hardware.device"][0]["backing"]["network"]["value"] = json!("other-network");
    assert!(nic(&site, &props, &types, false).is_err());
    props["config.hardware.device"] = json!([]);
    assert!(nic(&site, &props, &[], false).is_err());
    assert!(nic(&site, &props, &[], true)?.is_none());
    Ok(())
}
