use super::*;
use crate::native_point::{Consistency, Workload};

const PLAN: &str = "20261214T030000-000001";
const PREPARE: &str = "20261214T030000-000002";
const DRILL: &str = "20261214T030000-000003";
const STOP: &str = "20261214T030000-000004";
const CUTOVER: &str = "20261214T030000-000005";
const RETURN: &str = "20261214T030000-000006";

struct Vm {
    state: State,
    owner: Option<String>,
    payload: String,
}

enum ReportFault {
    Off,
    WrongNetwork,
    Fenced,
}

struct Sites {
    readback: Option<ReportFault>,
    vms: BTreeMap<(String, String), Vm>,
    archives: BTreeMap<String, (Point, String)>,
    disconnected: Option<String>,
    lose_promotion_reply: bool,
    lose_import_reply: bool,
    imports: usize,
    boots: usize,
}

fn select(site: &Site, guest: &Guest) -> (String, String) {
    (site.instance.clone(), guest.vmid.clone())
}

impl Sites {
    fn vm(&mut self, site: &Site, guest: &Guest) -> &mut Vm {
        self.vms.get_mut(&select(site, guest)).unwrap()
    }

    fn materialized(&self, site: &Site, state: State) -> Res<Materialized> {
        if is_vmware(site.platform) {
            let id = &state.identity[state.identity.len() - 4..];
            let suffix = id.parse::<u16>().map_err(|e| e.to_string())?;
            let pin = vmware_pin(&format!("vm-{id}"), suffix)?;
            return Ok((state, pin).into());
        }
        Ok(state.into())
    }
}

impl Backend for Sites {
    fn verify_site(&mut self, site: &Site, _: &Guest) -> Res<()> {
        if Some(&site.instance) == self.disconnected.as_ref() {
            return Err("Site unreachable or identity changed".into());
        }
        Ok(())
    }

    fn control(&mut self, site: &Site, guest: &Guest, command: Command) -> Res<State> {
        let reports_boot = matches!(command, Command::Drill { .. } | Command::Promote { .. });
        let serving = self
            .vms
            .values()
            .filter(|v| v.state.running && !v.state.isolated)
            .count();
        let vm = self.vm(site, guest);
        assert_eq!(vm.state.identity, guest.uid);
        assert_eq!(vm.owner, guest.owner);
        match command {
            Command::Inspect { owner } => assert_eq!(owner, vm.owner),
            Command::Fence { owner } => {
                assert_eq!(owner, vm.owner);
                if vm.state.running {
                    return Err("Source still running".into());
                }
                vm.state.fenced = true;
                vm.state.isolated = true;
            }
            Command::Drill { owner } => {
                assert_eq!(Some(owner), vm.owner);
                assert!(vm.state.isolated);
                vm.state.running = true;
            }
            Command::Stop { owner } => {
                assert_eq!(Some(owner), vm.owner);
                if is_vmware(site.platform) && vm.state.running {
                    return Err("Shut down the VMware guest before resuming".into());
                }
                vm.state.isolated = true;
                vm.state.running = false;
            }
            Command::Promote { owner } => {
                assert_eq!(Some(owner), vm.owner);
                assert!(!vm.state.fenced);
                if !vm.state.running {
                    assert_eq!(serving, 0);
                    vm.state.isolated = false;
                    vm.state.running = true;
                    self.boots += 1;
                } else {
                    assert_eq!(serving, 1);
                }
                if self.lose_promotion_reply {
                    self.lose_promotion_reply = false;
                    return Err("Connection closed after qm start".into());
                }
            }
            _ => unreachable!(),
        }
        let mut reported = self.vm(site, guest).state.clone();
        if reports_boot {
            match self.readback.take() {
                Some(ReportFault::Off) => reported.running = false,
                Some(ReportFault::WrongNetwork) => reported.isolated = !reported.isolated,
                Some(ReportFault::Fenced) => reported.fenced = true,
                None => {}
            }
        }
        Ok(reported)
    }

    fn existing(&mut self, site: &Site, guest: &Guest, owner: &str) -> Res<Option<Materialized>> {
        if let Some(vm) = self.vms.get(&select(site, guest)) {
            if vm.owner.as_deref() != Some(owner) {
                return Err("VMID is occupied".into());
            }
            return Ok(Some(self.materialized(site, vm.state.clone())?));
        }
        Ok(None)
    }

    fn import(
        &mut self,
        site: &Site,
        guest: &Guest,
        point: &Point,
        owner: &str,
    ) -> Res<Materialized> {
        let (verified, body) = &self.archives[&point.snapshot];
        assert_eq!(verified, point);
        let state = State {
            identity: if is_vmware(site.platform) {
                format!("52050820-d76c-5ead-0244-{:012}", 1000 + self.imports)
            } else {
                format!("{:020}", 1000 + self.imports)
            },
            running: false,
            fenced: false,
            isolated: true,
        };
        assert!(
            self.vms
                .insert(
                    select(site, guest),
                    Vm {
                        state: state.clone(),
                        owner: Some(owner.into()),
                        payload: body.clone(),
                    }
                )
                .is_none()
        );
        self.imports += 1;
        if self.lose_import_reply {
            self.lose_import_reply = false;
            return Err("Connection closed after marking the freshly restored VM".into());
        }
        self.materialized(site, state)
    }

    fn capture(&mut self, site: &Site, guest: &Guest, stopped: bool) -> Res<Point> {
        let vm = self.vm(site, guest);
        if stopped {
            if is_vmware(site.platform) {
                require_fenced(vm.state.clone())?;
            } else {
                assert!(passive(&vm.state));
            }
        }
        let body = vm.payload.clone();
        let lineage = lineage(site, guest);
        let point = Point {
            snapshot: format!(
                "20261214-0300{:02}_{}",
                self.archives.len(),
                lineage.slot()?
            ),
            time: "2026-12-14T03:00:00Z".into(),
            bytes: body.len() as u64,
            workload: Workload {
                lineage,
                name: "replication fixture".into(),
                label: site.label.clone(),
                coordinated_storage: None,
                origin: None,
                server: None,
                consistency: Some(if stopped {
                    Consistency::PoweredOff
                } else {
                    Consistency::ProviderSnapshot
                }),
            },
        };
        self.archives
            .insert(point.snapshot.clone(), (point.clone(), body));
        Ok(point)
    }

    fn exact(&mut self, snapshot: &str) -> Res<Point> {
        Ok(self.archives[snapshot].0.clone())
    }
}

fn setup() -> (Plan, Sites) {
    let site = |name: &str| Site {
        source: name.into(),
        instance: name.into(),
        node: format!("pve-{name}"),
        revision: "fixture profile digest".into(),
        label: name.into(),
        platform: Platform::Proxmox,
        vmware: None,
    };
    let guest = Guest {
        vmid: "110".into(),
        uid: "aaaaaaaaaaaaaaaaaaaa".into(),
        owner: None,
        vmware: None,
    };
    let plan = Plan {
        id: PLAN.into(),
        revision: PLAN.into(),
        label: "Replication fixture".into(),
        origin: site("east"),
        recovery: site("west"),
        active: Location {
            side: Side::Origin,
            guest: guest.clone(),
        },
        copies: Vec::new(),
        drills: Vec::new(),
        fenced: Vec::new(),
        pending: None,
    };
    let sites = Sites {
        readback: None,
        vms: [(
            select(&plan.origin, &guest),
            Vm {
                state: State {
                    identity: guest.uid,
                    running: true,
                    fenced: false,
                    isolated: false,
                },
                owner: None,
                payload: "database before cutover".into(),
            },
        )]
        .into(),
        archives: BTreeMap::new(),
        disconnected: None,
        lose_promotion_reply: false,
        lose_import_reply: false,
        imports: 0,
        boots: 0,
    };
    (plan, sites)
}

#[test]
fn a_plan_names_the_backups_it_made_and_the_next_one() {
    let (mut plan, _) = setup();
    let slot = |site: &Site, guest: &Guest| lineage(site, guest).slot().unwrap();
    let first = slot(&plan.origin, &plan.active.guest);
    assert_eq!(plan.slots(), [first.clone()].into());
    let moved = Guest {
        vmid: "210".into(),
        ..plan.active.guest.clone()
    };
    let workload = Workload {
        lineage: lineage(&plan.origin, &plan.active.guest),
        name: "vm".into(),
        label: "east".into(),
        consistency: None,
        coordinated_storage: None,
        origin: None,
        server: None,
    };
    plan.copies.push(Copy {
        operation: PREPARE.into(),
        point: Point {
            snapshot: format!("20261214-030000_{first}"),
            time: "2026-12-14T03:00:00Z".into(),
            bytes: 1,
            workload,
        },
        location: plan.active.clone(),
        created: 1,
    });
    plan.active = Location {
        side: Side::Recovery,
        guest: moved,
    };
    let now = slot(&plan.recovery, &plan.active.guest);
    assert_eq!(plan.slots(), [first, now].into());
}

#[test]
fn replica_sites_must_pin_distinct_controllers_and_hosts() -> Res<()> {
    let (mut plan, _) = setup();
    assert!(!plan.origin.same_instance(&plan.recovery));
    let mut alias = plan.origin.clone();
    alias.instance.make_ascii_uppercase();
    assert!(alias.same_instance(&plan.origin));
    let network = json!({"reference":"n","name":"net","group":"group","switch":"vswitch"});
    let pin: vmware_replica::SitePin = serde_json::from_value(json!({
        "dc":"dc", "datastore":"ds", "folder":"folder", "pool":"pool", "host":"host",
        "host_uuid":"first", "isolated":network, "service":network
    }))
    .map_err(|e| e.to_string())?;
    plan.origin.vmware = Some(pin.clone());
    plan.recovery.vmware = Some(pin);
    assert!(plan.origin.same_instance(&plan.recovery));
    plan.recovery.vmware.as_mut().unwrap().host_uuid = "second".into();
    assert!(!plan.origin.same_instance(&plan.recovery));
    Ok(())
}

#[test]
fn replicas_refuse_a_resume_with_a_reused_identity_or_an_unsafe_target() -> Res<()> {
    let (mut plan, mut sites) = setup();
    let mut save = |_: &Plan| Ok(());
    begin(
        &mut plan,
        PREPARE,
        Step::Replicate {
            vmid: "210".into(),
            snapshot: None,
        },
        &mut save,
    )?;
    sites.lose_import_reply = true;
    assert!(run(&mut plan, &mut sites, &mut save).is_err());
    let key = (plan.recovery.instance.clone(), "210".to_owned());
    let stored = sites.vms[&key].state.clone();
    for changed in [
        State {
            identity: plan.active.guest.uid.clone(),
            ..stored.clone()
        },
        State {
            running: true,
            ..stored.clone()
        },
        State {
            isolated: false,
            ..stored.clone()
        },
        State {
            fenced: true,
            ..stored.clone()
        },
    ] {
        sites.vms.get_mut(&key).unwrap().state = changed;
        assert!(
            run(&mut plan, &mut sites, &mut save)
                .unwrap_err()
                .contains("distinct")
        );
        assert!(plan.pending.as_ref().unwrap().materialized.is_none());
        assert!(plan.copies.is_empty());
    }
    sites.vms.get_mut(&key).unwrap().state = stored;
    run(&mut plan, &mut sites, &mut save)?;
    assert_eq!(sites.imports, 1);
    assert_eq!(sites.boots, 0);
    Ok(())
}

#[test]
fn replicas_refuse_partial_drill_and_activation_reports() -> Res<()> {
    let (mut plan, mut sites) = setup();
    let mut save = |_: &Plan| Ok(());
    begin(
        &mut plan,
        PREPARE,
        Step::Replicate {
            vmid: "210".into(),
            snapshot: None,
        },
        &mut save,
    )?;
    run(&mut plan, &mut sites, &mut save)?;
    begin(
        &mut plan,
        DRILL,
        Step::Drill {
            vmid: "211".into(),
            replica: PREPARE.into(),
        },
        &mut save,
    )?;
    for fault in [
        ReportFault::Off,
        ReportFault::WrongNetwork,
        ReportFault::Fenced,
    ] {
        sites.readback = Some(fault);
        assert!(
            run(&mut plan, &mut sites, &mut save)
                .unwrap_err()
                .contains("isolated drill boot")
        );
        assert!(plan.drills.is_empty());
    }
    run(&mut plan, &mut sites, &mut save)?;
    sites.vm(&plan.origin, &plan.active.guest).state.running = false;
    begin(
        &mut plan,
        CUTOVER,
        Step::Cutover {
            replica: PREPARE.into(),
        },
        &mut save,
    )?;
    for fault in [
        ReportFault::Off,
        ReportFault::WrongNetwork,
        ReportFault::Fenced,
    ] {
        sites.readback = Some(fault);
        assert!(
            run(&mut plan, &mut sites, &mut save)
                .unwrap_err()
                .contains("service link")
        );
        assert_eq!(plan.active.side, Side::Origin);
    }
    run(&mut plan, &mut sites, &mut save)?;
    assert_eq!(plan.active.side, Side::Recovery);
    assert_eq!(sites.boots, 1);
    Ok(())
}

#[test]
fn legacy_proxmox_replica_plans_keep_their_selection_and_revisions() -> Res<()> {
    let (plan, _) = setup();
    let mut legacy = serde_json::to_value(&plan).map_err(|error| error.to_string())?;
    for side in ["origin", "recovery"] {
        legacy[side].as_object_mut().unwrap().remove("platform");
    }
    let restored: Plan = serde_json::from_value(legacy).map_err(|error| error.to_string())?;
    assert_eq!(restored.revision, plan.revision);
    assert_eq!(restored.origin.platform, Platform::Proxmox);
    let uid = &restored.active.guest.uid;
    let selected = restored.origin.selection(Some(("qemu:110", uid)));
    let prior_selection = json!([
        plan.origin.source,
        plan.origin.instance,
        plan.origin.node,
        plan.origin.revision,
        uid
    ]);
    assert_eq!(
        selected,
        crate::repository::checksum(prior_selection.to_string().as_bytes())
    );
    Ok(())
}

fn vmware_pin(object: &str, suffix: u16) -> Res<vmware_replica::GuestPin> {
    serde_json::from_value(json!({
        "object": object, "folder": "Folder:vm-folder", "pool": "ResourcePool:root",
        "nic": {"name":"ethernet-0","key":4000,"mac":format!("00:50:56:89:{:02x}:{:02x}", suffix >> 8, suffix & 255)},
        "drill": false
    })).map_err(|error| error.to_string())
}

#[test]
fn vmware_replica_round_trip_captures_the_fenced_recovery_guest_and_keeps_old_copies() -> Res<()> {
    let (mut plan, mut sites) = setup();
    let initial = sites
        .vms
        .remove(&select(&plan.origin, &plan.active.guest))
        .unwrap();
    plan.origin.platform = Platform::Vcenter;
    plan.recovery.platform = Platform::Esxi;
    plan.active.guest.vmid = "app-primary".into();
    plan.active.guest.uid = "52050820-d76c-5ead-0244-000000000001".into();
    plan.active.guest.vmware = Some(vmware_pin("vm-1", 1)?);
    let original = plan.active.guest.clone();
    let old_path = select(&plan.origin, &original);
    sites.vms.insert(
        old_path,
        Vm {
            state: State {
                identity: original.uid.clone(),
                ..initial.state
            },
            ..initial
        },
    );
    let mut save = |_: &Plan| Ok(());
    begin(
        &mut plan,
        PREPARE,
        Step::Replicate {
            vmid: "app-replica".into(),
            snapshot: None,
        },
        &mut save,
    )?;
    run(&mut plan, &mut sites, &mut save)?;
    assert_eq!(plan.copies[0].point.workload.lineage.platform, "vcenter");
    assert_eq!(plan.copies[0].point.workload.lineage.object, "vm-1");
    begin(
        &mut plan,
        CUTOVER,
        Step::Cutover {
            replica: PREPARE.into(),
        },
        &mut save,
    )?;
    assert!(run(&mut plan, &mut sites, &mut save).is_err());
    sites.vm(&plan.origin, &original).state.running = false;
    run(&mut plan, &mut sites, &mut save)?;
    let recovered = plan.active.guest.clone();
    sites.vm(&plan.recovery, &recovered).payload = "database changes at recovery".into();
    begin(
        &mut plan,
        RETURN,
        Step::Return {
            vmid: "app-returned".into(),
        },
        &mut save,
    )?;
    assert!(run(&mut plan, &mut sites, &mut save).is_err());
    assert!(plan.pending.as_ref().unwrap().point.is_none());
    sites.vm(&plan.recovery, &recovered).state.running = false;
    sites.lose_import_reply = true;
    assert!(run(&mut plan, &mut sites, &mut save).is_err());
    let staged = plan.pending.as_ref().unwrap().point.clone().unwrap();
    let stored = serde_json::to_vec(&plan).unwrap();
    plan = serde_json::from_slice(&stored).unwrap();
    sites.vm(&plan.recovery, &recovered).state.fenced = false;
    assert!(
        run(&mut plan, &mut sites, &mut save)
            .unwrap_err()
            .contains("fence")
    );
    assert_eq!(sites.imports, 2);
    assert_eq!(sites.boots, 1);
    sites.vm(&plan.recovery, &recovered).state.fenced = true;
    sites.lose_promotion_reply = true;
    assert!(run(&mut plan, &mut sites, &mut save).is_err());
    assert!(plan.pending.as_ref().unwrap().activation_authorized);
    let stored = serde_json::to_vec(&plan).unwrap();
    plan = serde_json::from_slice(&stored).unwrap();
    run(&mut plan, &mut sites, &mut save)?;
    assert_eq!(plan.copies.last().unwrap().point, staged);
    assert_eq!(sites.imports, 2);
    assert_eq!(sites.boots, 2);
    assert_eq!(plan.active.side, Side::Origin);
    assert_ne!(plan.active.guest.uid, original.uid);
    assert_eq!(
        sites.vm(&plan.origin, &plan.active.guest).payload,
        "database changes at recovery"
    );
    assert_eq!(
        plan.copies.last().unwrap().point.workload.lineage.platform,
        "esxi"
    );
    assert_eq!(
        plan.copies.last().unwrap().point.workload.lineage.identity,
        recovered.uid
    );
    assert_eq!(plan.fenced.len(), 2);
    for old in &plan.fenced {
        require_fenced(sites.vm(plan.site(old.side), &old.guest).state.clone())?;
    }
    assert_eq!(sites.vms.values().filter(|vm| vm.state.running).count(), 1);
    assert_eq!(sites.vms.len(), 3);
    Ok(())
}

#[test]
fn replicas_round_trip_two_sites_with_isolated_drill_and_restart_after_lost_receipts() -> Res<()> {
    let (mut plan, mut sites) = setup();
    let original = plan.active.guest.clone();
    let mut saved = Vec::new();
    let mut journal = |plan: &Plan| -> Res<()> {
        saved = serde_json::to_vec(plan).map_err(|err| err.to_string())?;
        Ok(())
    };
    begin(
        &mut plan,
        PREPARE,
        Step::Replicate {
            vmid: "210".into(),
            snapshot: None,
        },
        &mut journal,
    )?;
    run(&mut plan, &mut sites, &mut journal)?;
    let replica = plan.copies[0].location.guest.clone();
    assert!(passive(&sites.vm(&plan.recovery, &replica).state));
    assert!(sites.vm(&plan.origin, &original).state.running);

    begin(
        &mut plan,
        DRILL,
        Step::Drill {
            vmid: "211".into(),
            replica: PREPARE.into(),
        },
        &mut journal,
    )?;
    run(&mut plan, &mut sites, &mut journal)?;
    let drill = plan.drills[0].copy.location.guest.clone();
    assert!(sites.vm(&plan.recovery, &drill).state.running);
    assert!(sites.vm(&plan.recovery, &drill).state.isolated);
    sites.vm(&plan.recovery, &drill).payload = "changes inside drill".into();
    assert_eq!(
        sites.vm(&plan.recovery, &replica).payload,
        "database before cutover"
    );
    begin(
        &mut plan,
        STOP,
        Step::StopDrill {
            drill: DRILL.into(),
        },
        &mut journal,
    )?;
    run(&mut plan, &mut sites, &mut journal)?;
    assert!(!sites.vm(&plan.recovery, &drill).state.running);

    begin(
        &mut plan,
        CUTOVER,
        Step::Cutover {
            replica: PREPARE.into(),
        },
        &mut journal,
    )?;
    assert!(
        run(&mut plan, &mut sites, &mut journal)
            .unwrap_err()
            .contains("Shut down")
    );
    assert_eq!(sites.boots, 0);
    sites.vm(&plan.origin, &original).state.running = false;
    sites.lose_promotion_reply = true;
    assert!(
        run(&mut plan, &mut sites, &mut journal)
            .unwrap_err()
            .contains("after qm start")
    );
    assert!(sites.vm(&plan.origin, &original).state.fenced);
    assert!(sites.vm(&plan.recovery, &replica).state.running);

    let mut plan: Plan = serde_json::from_slice(&saved).map_err(|err| err.to_string())?;
    let mut journal = |p: &Plan| -> Res<()> {
        saved = serde_json::to_vec(p).map_err(|err| err.to_string())?;
        Ok(())
    };
    assert!(plan.pending.as_ref().unwrap().activation_authorized);
    run(&mut plan, &mut sites, &mut journal)?;
    assert_eq!(sites.boots, 1);
    assert_eq!(plan.active.side, Side::Recovery);
    sites.vm(&plan.recovery, &replica).payload = "database with writes at the recovery site".into();

    begin(
        &mut plan,
        RETURN,
        Step::Return { vmid: "310".into() },
        &mut journal,
    )?;
    sites.lose_import_reply = true;
    assert!(
        run(&mut plan, &mut sites, &mut journal)
            .unwrap_err()
            .contains("freshly restored VM")
    );

    let mut plan: Plan = serde_json::from_slice(&saved).map_err(|err| err.to_string())?;
    assert!(plan.pending.as_ref().unwrap().point.is_some());
    assert!(plan.pending.as_ref().unwrap().materialized.is_none());
    let mut journal = |p: &Plan| -> Res<()> {
        saved = serde_json::to_vec(p).map_err(|err| err.to_string())?;
        Ok(())
    };
    sites.lose_promotion_reply = true;
    assert!(
        run(&mut plan, &mut sites, &mut journal)
            .unwrap_err()
            .contains("after qm start")
    );
    let mut plan: Plan = serde_json::from_slice(&saved).map_err(|err| err.to_string())?;
    assert!(plan.pending.as_ref().unwrap().activation_authorized);
    // Never recreate a lost fence after the destination may have accepted writes.
    sites.vm(&plan.recovery, &replica).state.fenced = false;
    assert!(
        run(&mut plan, &mut sites, &mut |_| Ok(()))
            .unwrap_err()
            .contains("fence")
    );
    assert!(!sites.vm(&plan.recovery, &replica).state.fenced);
    sites.vm(&plan.recovery, &replica).state.fenced = true;
    run(&mut plan, &mut sites, &mut |_| Ok(()))?;
    let restored = &plan.active.guest;
    assert_eq!(plan.active.side, Side::Origin);
    assert_eq!(restored.vmid, "310");
    assert_eq!(
        sites.vm(&plan.origin, restored).payload,
        "database with writes at the recovery site"
    );
    assert!(sites.vm(&plan.origin, restored).state.running);
    assert!(sites.vm(&plan.origin, &original).state.fenced);
    assert!(sites.vm(&plan.recovery, &replica).state.fenced);
    assert_eq!(
        sites.vm(&plan.origin, &original).payload,
        "database before cutover"
    );
    assert_eq!(sites.imports, 3);
    assert_eq!(sites.boots, 2);
    assert_eq!(
        plan.copies[1].point.workload.consistency,
        Some(Consistency::PoweredOff)
    );
    assert!(plan.replica(PREPARE).is_err());
    Ok(())
}

#[test]
fn replicas_block_activation_with_unreachable_or_unfenced_source_and_keep_pending() -> Res<()> {
    let (mut plan, mut sites) = setup();
    let mut saved = |_: &Plan| Ok(());
    begin(
        &mut plan,
        PREPARE,
        Step::Replicate {
            vmid: "210".into(),
            snapshot: None,
        },
        &mut saved,
    )?;
    run(&mut plan, &mut sites, &mut saved)?;
    begin(
        &mut plan,
        CUTOVER,
        Step::Cutover {
            replica: PREPARE.into(),
        },
        &mut saved,
    )?;
    sites.disconnected = Some(plan.origin.instance.clone());
    assert!(
        run(&mut plan, &mut sites, &mut saved)
            .unwrap_err()
            .contains("Site unreachable")
    );
    assert_eq!(sites.boots, 0);
    sites.disconnected = None;
    let original = plan.active.guest.clone();
    sites.vm(&plan.origin, &original).state.running = false;
    plan.pending.as_mut().unwrap().activation_authorized = true;
    assert!(
        run(&mut plan, &mut sites, &mut saved)
            .unwrap_err()
            .contains("fence is not verifiable")
    );
    assert!(!sites.vm(&plan.origin, &original).state.fenced);
    assert_eq!(sites.boots, 0);
    assert!(
        begin(
            &mut plan,
            DRILL,
            Step::Drill {
                vmid: "212".into(),
                replica: PREPARE.into()
            },
            &mut saved
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn occupied_slot_stops_before_capture_and_can_be_reassigned_without_destroying_any_vm() -> Res<()> {
    let (mut plan, mut sites) = setup();
    let blocked = Guest {
        vmid: "210".into(),
        ..plan.active.guest.clone()
    };
    sites.vms.insert(
        select(&plan.recovery, &blocked),
        Vm {
            state: State {
                identity: "bbbbbbbbbbbbbbbbbbbb".into(),
                running: false,
                fenced: false,
                isolated: false,
            },
            owner: None,
            payload: "existing guest".into(),
        },
    );
    let mut save = |_: &Plan| Ok(());
    begin(
        &mut plan,
        PREPARE,
        Step::Replicate {
            vmid: "210".into(),
            snapshot: None,
        },
        &mut save,
    )?;
    assert!(
        run(&mut plan, &mut sites, &mut save)
            .unwrap_err()
            .contains("occupied")
    );
    assert!(sites.archives.is_empty());
    reassign(plan.pending.as_mut().unwrap(), "212")?;
    run(&mut plan, &mut sites, &mut save)?;
    assert_eq!(plan.copies[0].location.guest.vmid, "212");
    assert_eq!(sites.vm(&plan.recovery, &blocked).payload, "existing guest");
    Ok(())
}

#[test]
fn replica_action_requires_exact_operator_confirmation_for_cutover_return_and_resume() {
    let action = |task| crate::validate::Action::Replica {
        task,
        confirm: String::new(),
    };
    for (task, expected) in [
        (
            Task::Run {
                plan: PLAN.into(),
                revision: CUTOVER.into(),
                step: Step::Cutover {
                    replica: PREPARE.into(),
                },
            },
            "CUTOVER",
        ),
        (
            Task::Run {
                plan: PLAN.into(),
                revision: RETURN.into(),
                step: Step::Return { vmid: "310".into() },
            },
            "RETURN",
        ),
        (
            Task::Resume {
                plan: PLAN.into(),
                revision: RETURN.into(),
                vmid: None,
            },
            "RESUME",
        ),
    ] {
        task.validate().unwrap();
        let action = action(task);
        assert_eq!(
            crate::validate::expected_confirmation(&action).as_deref(),
            Some(format!("{expected} {PLAN}").as_str())
        );
        assert!(!crate::validate::confirmation_ok(&action));
    }
}
