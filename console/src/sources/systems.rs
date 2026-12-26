//! What Inventory knows about each system, as the planner needs it: one entry for one
//! machine, with every way to read it that is set up or could be.
use super::{
    access::{Access, Member, Route, Snapshot, available},
    *,
};
use crate::{
    enrolled::Enrolled,
    plan::{self, Offer, State, Way},
};

/// A way that is set up, with what the backup job needs to use it.
#[derive(Clone, Debug)]
pub(crate) struct Binding {
    pub method: String,
    pub member: Member,
    pub revision: String,
    /// Backups of this system use this one now.
    pub assigned: bool,
    /// Its last access check passed and nothing about it changed since.
    pub checked: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct Known {
    pub plan: plan::System,
    pub kind: &'static str,
    pub label: String,
    pub address: Option<String>,
    /// What a person should know about its state, when it is not simply on or off.
    pub note: Option<String>,
    pub bindings: Vec<Binding>,
    /// The connections it is reached through, by which a page finds what it just added.
    pub connections: Vec<String>,
    /// Where the program on the computer itself sends its backups, if Airgap put one there.
    pub program: Option<String>,
    /// Every source and object that is this machine, the plan's own first.
    pub reached: Vec<(String, String)>,
}

impl Known {
    pub(crate) fn is(&self, source: &str, object: &str) -> bool {
        self.reached.iter().any(|(s, o)| s == source && o == object)
    }

    /// Adds what a person said about a server they connected: that it is often off, which only
    /// a program on the computer itself can deal with.
    pub(crate) fn connected(&mut self, enrolled: &Enrolled) {
        for (id, (source, object)) in self.connections.iter().zip(&self.reached) {
            let Some(system) = enrolled.sources.get(id) else {
                continue;
            };
            if system.profile["often_off"] != true {
                continue;
            }
            self.program = system.profile["program"]["destination"]
                .as_str()
                .map(str::to_owned);
            self.plan.often_off = true;
            self.plan.offers.push(Offer {
                source: source.clone(),
                object: object.clone(),
                method: "program".into(),
                way: Way::Computer,
                state: if self.program.is_some() {
                    State::Installed
                } else {
                    State::Install
                },
            });
        }
    }

    pub(crate) fn binding(&self, method: &plan::Method) -> Option<&Binding> {
        self.bindings.iter().find(|b| {
            b.member.source == method.source
                && b.member.object == method.object
                && b.method == method.method
        })
    }
}

fn label(platform: Platform, kind: &str, computer: bool) -> &'static str {
    match (platform, kind) {
        (Platform::Vcenter | Platform::Esxi | Platform::Tenant, "vm") => "VMware VM",
        (Platform::Proxmox, "vm") => "Proxmox VM",
        (Platform::Proxmox, "container") => "Proxmox container",
        (Platform::Hyperv, "vm") => "Hyper-V VM",
        (Platform::Docker, "container") => "Docker container",
        (Platform::Cloud, "vm") => "Cloud VM",
        (_, "server") if computer => "Computer",
        (_, "server") => "Server",
        (_, "volume") => "Disk volume",
        (_, "database") => "Database",
        (_, "share") => "Shared folder",
        (_, "application") => "Application",
        _ => "System",
    }
}

fn way(route: &Route, source: &Source) -> Way {
    match route {
        Route::Engine => Way::ChangedBlocks,
        Route::Service(_) => Way::Service,
        Route::Workstation(..) => Way::Computer,
        Route::Volume(target, _) if target.is_volume() => Way::Volume,
        Route::Volume(..) => Way::Folder,
        Route::Native(target) => match source.platform {
            Platform::Cloud => Way::Provider,
            Platform::Export if target.kubernetes_projection() => Way::Configuration,
            Platform::Export => Way::Export,
            Platform::Proxmox if target.coordinated_storage() => Way::ProxmoxTogether,
            Platform::Proxmox => Way::Proxmox,
            Platform::Docker => Way::Container,
            Platform::Hyperv => Way::Hyperv,
            Platform::Server => Way::Files { snapshot: None },
            _ => Way::WholeDisks,
        },
    }
}

fn needs(missing: impl Into<String>, fix: impl Into<String>) -> State {
    State::Needs {
        missing: missing.into(),
        fix: fix.into(),
    }
}

/// The way that would work once somebody sets it up, for a system with none.
fn possible(s: &Source, o: &Object, p: Option<&Profile>) -> Option<(&'static str, Way, State)> {
    let login = |what: &str| {
        needs(
            format!("Airgap has no login that may read {what}."),
            "Choose Add a system and enter this server's address with a login.",
        )
    };
    let name = &o.name;
    Some(match (s.platform, o.kind.as_str()) {
        (Platform::Vcenter, "vm") if p.is_some_and(|p| p.primary) => (
            "engine",
            Way::ChangedBlocks,
            needs(
                format!("Airgap cannot tell {name} apart from the other VMs."),
                "Give this VM a name no other VM has, made of letters, digits, dots and dashes. Then refresh Inventory.",
            ),
        ),
        (Platform::Vcenter | Platform::Esxi, "vm") => {
            ("native", Way::WholeDisks, login("this VM's disks"))
        }
        (Platform::Proxmox, "vm" | "container") if o.identity.is_none() => (
            "native",
            Way::Proxmox,
            needs(
                format!(
                    "Proxmox did not give {name} an identity of its own, and it can reuse a number."
                ),
                "Update Proxmox to 9.3 or later, then refresh Inventory.",
            ),
        ),
        (Platform::Proxmox, "vm" | "container") => {
            ("native", Way::Proxmox, login("this machine's disks"))
        }
        (Platform::Hyperv, "vm") => ("native", Way::Hyperv, login("this VM's disks")),
        (Platform::Docker, "container") => ("native", Way::Container, login("this container")),
        (Platform::Server, "server") => {
            ("native", Way::Files { snapshot: None }, login("its files"))
        }
        _ => return None,
    })
}

/// A guest whose files could be read by logging in to it.
fn takes_a_login(o: &Object) -> bool {
    const NAMES: [&str; 12] = [
        "linux", "ubuntu", "debian", "centos", "red hat", "rocky", "alma", "suse", "fedora",
        "photon", "rhel", "gentoo",
    ];
    o.kind == "vm"
        && o.os.as_deref().is_some_and(|os| {
            let os = os.to_ascii_lowercase();
            NAMES.iter().any(|name| os.contains(name))
        })
}

fn running(o: &Object) -> Option<bool> {
    match o.state.as_deref()? {
        "poweredOn" | "running" | "Running" | "connected" | "online" => Some(true),
        "poweredOff" | "stopped" | "Off" | "exited" | "created" | "suspended" => Some(false),
        _ => None,
    }
}

/// The host part of an address, without a port.
fn host(address: &str) -> &str {
    if let Some(ip) = address.strip_prefix('[') {
        return ip.split(']').next().unwrap_or(ip);
    }
    match address.split_once(':') {
        Some((host, port)) if !port.contains(':') => host,
        _ => address,
    }
}

fn known(s: &Source, o: &Object, profiles: &Profiles, engine: bool, t: i64) -> Known {
    let profile = s.profile(profiles).ok();
    let mut offers = vec![];
    let mut bindings = vec![];
    // A hypervisor connected on the page knows better than a guess what a machine lacks.
    let obstacle = profile
        .filter(|p| p.folder.is_some() && matches!(o.kind.as_str(), "vm" | "container"))
        .and_then(|p| connected::obstacle(s, o, p))
        .map(|b| needs(b.reason, b.fix));
    if let Some(p) = profile {
        let access = Access::new(s, o, p, profiles, engine);
        for choice in access.choices() {
            let way = way(&choice.route, s);
            let state = if !available(s, o) {
                needs(
                    format!("{} does not answer right now.", readable_name(o)),
                    "Check that it and the server it runs on are up, then refresh Inventory.",
                )
            } else if !current(s, t) {
                needs(
                    format!("Airgap has not been able to look at {} lately.", s.label),
                    "Open Inventory and refresh it. If that fails, it says what is wrong.",
                )
            } else if let Some(state) = obstacle.clone() {
                state
            } else if way == Way::Container && running(o) != Some(false) {
                needs(
                    format!(
                        "{} is running, and Airgap copies a container only while it is stopped.",
                        o.name
                    ),
                    "Stop the container first, or back up the server it runs on.",
                )
            } else {
                State::Ready
            };
            offers.push(Offer {
                source: s.id.clone(),
                object: o.id.clone(),
                method: choice.id.clone(),
                way,
                state,
            });
            bindings.push(Binding {
                method: choice.id.clone(),
                member: Member {
                    source: s.id.clone(),
                    object: o.id.clone(),
                    selection: access.selection().into(),
                    name: o.name.clone(),
                },
                revision: access.revision().into(),
                assigned: access.selected().is_some_and(|c| c.id == choice.id),
                checked: access.checked(choice),
            });
        }
    }
    if offers.is_empty()
        && let Some((method, way, state)) = possible(s, o, profile)
    {
        offers.push(Offer {
            source: s.id.clone(),
            object: o.id.clone(),
            method: method.into(),
            way,
            state: obstacle.unwrap_or(state),
        });
    }
    if takes_a_login(o) {
        offers.push(Offer {
            source: s.id.clone(),
            object: o.id.clone(),
            method: "login".into(),
            way: Way::Files { snapshot: None },
            state: needs(
                format!("Airgap has no login on {} itself.", o.name),
                "Choose Add a system and enter its own address with a login.",
            ),
        });
    }
    Known {
        plan: plan::System {
            source: s.id.clone(),
            object: o.id.clone(),
            name: if o.kind == "server" && s.objects.len() == 1 {
                s.label.clone()
            } else {
                readable_name(o)
            },
            running: running(o),
            often_off: false,
            bytes: o.disk_bytes.filter(|b| *b > 0),
            offers,
        },
        kind: label(
            s.platform,
            &o.kind,
            profile.is_some_and(|p| p.report.is_some()),
        ),
        label: s.label.clone(),
        address: o.address.clone(),
        note: notice(s, o),
        bindings,
        connections: vec![s.connection.clone()],
        program: None,
        reached: vec![(s.id.clone(), o.id.clone())],
    }
}

/// The id by which a VM is also known to the server inside it.
fn hardware(s: &Source, o: &Object) -> Option<String> {
    match s.platform {
        Platform::Vcenter | Platform::Esxi if o.kind == "vm" => hardware_id(o.identity.as_deref()?),
        _ => o.hardware.clone(),
    }
}

/// A system on the list, whether it is a server, and its hardware id.
type Entry = (Known, bool, Option<String>);

/// What two entries have to share to be one system.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Tie {
    Hardware(String),
    Address(String),
}

/// Joins a VM and the server inside it into one system. It takes exactly one of each: what
/// several entries share says nothing about which is which. An address can be another machine's
/// by now, so it ties only entries that the site file set up, as it always did.
fn join(mut systems: Vec<Entry>) -> Vec<Known> {
    let mut ties: BTreeMap<Tie, (Vec<usize>, Vec<usize>)> = BTreeMap::new();
    for (i, (known, server, hardware)) in systems.iter().enumerate() {
        let address = known
            .address
            .as_deref()
            .map(host)
            .map(str::to_ascii_lowercase);
        let hardware = hardware.clone().map(Tie::Hardware);
        for tie in hardware.into_iter().chain(address.map(Tie::Address)) {
            let entry = ties.entry(tie).or_default();
            if *server {
                entry.1.push(i);
            } else {
                entry.0.push(i);
            }
        }
    }
    let connected = |i: usize| {
        let known: &Known = &systems[i].0;
        known
            .connections
            .iter()
            .any(|c| crate::credentials::id_ok(c))
    };
    let connected: Vec<_> = (0..systems.len()).map(connected).collect();
    let mut joined = vec![];
    for (tie, (vms, servers)) in ties {
        if let ([vm], [server]) = (&vms[..], &servers[..]) {
            // One of the two was connected in the Console.
            let new = connected[*vm] || connected[*server];
            if new != matches!(tie, Tie::Hardware(_)) || joined.contains(server) {
                continue;
            }
            let from = systems[*server].0.clone();
            let into = &mut systems[*vm].0;
            into.plan.offers.retain(|o| o.method != "login");
            into.plan.offers.extend(from.plan.offers);
            into.bindings.extend(from.bindings);
            into.reached.extend(from.reached);
            into.connections.extend(from.connections);
            joined.push(*server);
        }
    }
    systems
        .into_iter()
        .enumerate()
        .filter(|(i, _)| !joined.contains(i))
        .map(|(_, (known, ..))| known)
        .collect()
}

fn list(catalog: &Catalog, profiles: &Profiles, t: i64) -> Vec<Known> {
    let mut systems = vec![];
    for s in &catalog.sources {
        let names = counts(s);
        for o in s.objects.iter().filter(|o| {
            !s.is_removed(o)
                && matches!(
                    o.kind.as_str(),
                    "vm" | "container" | "server" | "volume" | "database" | "application" | "share"
                )
        }) {
            let engine = s.profile(profiles).is_ok_and(|p| primary_vm(p, o, &names));
            let known = known(s, o, profiles, engine, t);
            systems.push((known, o.kind == "server", hardware(s, o)));
        }
    }
    let mut systems = join(systems);
    systems.sort_by_cached_key(|k| (k.plan.name.to_lowercase(), k.reached.clone()));
    systems
}

impl Snapshot {
    /// Every system a person could want to back up, by name.
    pub(crate) fn systems(&self) -> Vec<Known> {
        list(self.catalog(), self.profiles(), now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VC: &str = "20261212T192138-ab1234";
    const PC: &str = "20261212T192138-ab1235";

    fn vm(id: &str, name: &str, address: &str) -> Object {
        Object {
            id: id.into(),
            kind: "vm".into(),
            name: name.into(),
            identity: Some(format!("uuid-{id}")),
            state: Some("poweredOn".into()),
            os: Some("Ubuntu Linux (64-bit)".into()),
            address: Some(address.into()),
            ..Object::default()
        }
    }

    fn lab(vms: Vec<Object>) -> (Catalog, Profiles) {
        let (mut catalog, mut profiles) = super::super::tests::fixture();
        catalog.sources[0].objects = vms;
        let server = Profile {
            platform: Platform::Server,
            address: "192.0.2.10:22".into(),
            primary: false,
            ssh: Some("web01".into()),
            ..profiles["primary"].clone()
        };
        let mut source = Source::new(PC, "web01", "web01 login", &server);
        source.scanned = now();
        source.objects = vec![Object {
            id: "server".into(),
            kind: "server".into(),
            name: "web01".into(),
            address: Some("192.0.2.10:22".into()),
            ..Object::default()
        }];
        catalog.sources.push(source);
        profiles.insert("web01".into(), server);
        (catalog, profiles)
    }

    #[test]
    fn a_vm_and_the_server_at_its_address_are_one_system_with_both_ways() {
        let (catalog, profiles) = lab(vec![vm("vm-1", "web01", "192.0.2.10")]);
        let systems = list(&catalog, &profiles, now());
        assert_eq!(systems.len(), 1);
        let web = &systems[0];
        assert!(web.is(VC, "vm-1") && web.is(PC, "server"));
        let ways: Vec<_> = plan::rank(&web.plan)
            .into_iter()
            .map(|m| (m.source, m.method, m.ready))
            .collect();
        assert_eq!(
            ways,
            [
                (VC.to_string(), "engine".to_string(), true),
                (PC.to_string(), "native".to_string(), false)
            ]
        );
        assert_eq!(web.connections.len(), 2);
    }

    const UUID: &str = "42107a1c-5d2e-9f01-aabb-0123456789ab";
    /// The same id with its first groups turned round, as newer VMware hardware shows it.
    const TURNED: &str = "1c7a1042-2e5d-019f-aabb-0123456789ab";

    /// `lab` with the server connected in the Console, which says it runs on `hardware`.
    fn connected_lab(vms: Vec<Object>, hardware: Option<&str>) -> (Catalog, Profiles) {
        let id = "sys-1a2b3c4d";
        let (mut catalog, mut profiles) = lab(vms);
        let mut server = profiles.remove("web01").unwrap();
        server.native = serde_json::from_value(serde_json::json!({"ssh":id})).ok();
        profiles.insert(id.into(), server);
        let source = &mut catalog.sources[1];
        source.connection = id.into();
        source.objects[0].identity = Some("a".repeat(64));
        source.instance = source.objects[0].identity.clone();
        source.objects[0].state = Some("connected".into());
        source.objects[0].hardware = hardware.and_then(hardware_id);
        (catalog, profiles)
    }

    fn with_uuid(uuid: &str, vm: Object) -> Object {
        Object {
            identity: Some(uuid.into()),
            ..vm
        }
    }

    /// A VM keeps the address it had in the last scan, and another server can have it by now.
    #[test]
    fn an_address_that_another_server_took_over_joins_nothing() {
        let other = "42107a1c-5d2e-9f01-aabb-0123456789ff";
        for said in [Some(other), None] {
            let old = with_uuid(UUID, vm("vm-1", "old-vm", "192.0.2.10"));
            let (catalog, profiles) = connected_lab(vec![old], said);
            let systems = list(&catalog, &profiles, now());
            let rows: Vec<_> = systems.iter().map(|k| k.reached.clone()).collect();
            assert_eq!(
                rows,
                [
                    vec![(VC.into(), "vm-1".into())],
                    vec![(PC.into(), "server".into())]
                ]
            );
            // Each row backs up its own machine and no other.
            for known in &systems {
                assert!(!known.bindings.is_empty());
                assert!(
                    known
                        .bindings
                        .iter()
                        .all(|b| known.reached
                            == [(b.member.source.clone(), b.member.object.clone())])
                );
            }
        }
    }

    #[test]
    fn a_vm_and_a_connected_server_are_one_system_by_their_hardware_id() {
        for said in [UUID, TURNED] {
            // At another address than the last scan of the VM showed.
            let vm_1 = with_uuid(UUID, vm("vm-1", "web01", "192.0.2.99"));
            let (catalog, profiles) = connected_lab(vec![vm_1.clone()], Some(said));
            let systems = list(&catalog, &profiles, now());
            assert_eq!(systems.len(), 1, "{said}");
            assert!(systems[0].is(VC, "vm-1") && systems[0].is(PC, "server"));
            // A clone that kept the id could be the one the server runs in.
            let clone = with_uuid(UUID, vm("vm-2", "web01-copy", "192.0.2.98"));
            let (catalog, profiles) = connected_lab(vec![vm_1, clone], Some(said));
            assert_eq!(list(&catalog, &profiles, now()).len(), 3, "{said}");
        }
    }

    #[test]
    fn systems_of_the_site_file_are_tied_by_address_alone_as_before() {
        let vms = vec![with_uuid(UUID, vm("vm-1", "web01", "192.0.2.99"))];
        let (mut catalog, profiles) = lab(vms);
        catalog.sources[1].objects[0].hardware = hardware_id(UUID);
        assert_eq!(list(&catalog, &profiles, now()).len(), 2);
        catalog.sources[0].objects[0].address = Some("192.0.2.10".into());
        catalog.sources[1].objects[0].hardware = hardware_id(TURNED.replace("ab", "cd").as_str());
        assert_eq!(list(&catalog, &profiles, now()).len(), 1);
    }

    #[test]
    fn a_hardware_id_is_read_in_either_byte_order_or_not_at_all() {
        let id = hardware_id(UUID).unwrap();
        for same in [TURNED, &UUID.to_uppercase(), &format!("{UUID}\n")] {
            assert_eq!(hardware_id(same).as_ref(), Some(&id), "{same}");
        }
        for none in [
            "",
            "Not Settable",
            "00000000-0000-0000-0000-000000000000",
            "FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF",
            "42107a1c5d2e9f01aabb0123456789ab",
            "42107a1c-5d2e-9f01-aabb-0123456789é",
        ] {
            assert_eq!(hardware_id(none), None, "{none}");
        }
    }

    #[test]
    fn an_address_two_vms_report_joins_nothing() {
        let (catalog, profiles) = lab(vec![
            vm("vm-1", "web01", "192.0.2.10"),
            vm("vm-2", "web01-old", "192.0.2.10"),
        ]);
        assert_eq!(list(&catalog, &profiles, now()).len(), 3);
    }

    #[test]
    fn a_vm_whose_guest_takes_a_login_offers_its_files_as_something_to_set_up() {
        let (mut catalog, profiles) = lab(vec![vm("vm-1", "web01", "192.0.2.77")]);
        catalog.sources.truncate(1);
        let web = &list(&catalog, &profiles, now())[0];
        let ranked = plan::rank(&web.plan);
        assert_eq!(ranked.len(), 2);
        assert!(ranked[0].ready && !ranked[1].ready);
        assert_eq!(ranked[1].method, "login");
        assert!(web.binding(&ranked[0]).is_some_and(|b| b.assigned));
        assert!(web.binding(&ranked[1]).is_none());
    }

    #[test]
    fn an_unreachable_or_stale_system_says_so_instead_of_being_ready() {
        let (mut catalog, profiles) = lab(vec![vm("vm-1", "web01", "192.0.2.77")]);
        catalog.sources[0].objects[0].state = Some("disconnected".into());
        let missing = |c: &Catalog| {
            plan::rank(&list(c, &profiles, now())[0].plan)[0]
                .missing
                .clone()
                .unwrap()
        };
        assert!(missing(&catalog).contains("does not answer"));
        catalog.sources[0].objects[0].state = Some("poweredOn".into());
        catalog.sources[0].scanned = now() - SOURCE_FRESH_SECONDS - 60;
        assert!(missing(&catalog).contains("lately"));
    }

    #[test]
    fn a_connected_computer_that_is_often_off_is_offered_a_program_of_its_own() {
        let (catalog, profiles) = lab(vec![vm("vm-1", "web01", "192.0.2.10")]);
        let connection = catalog.sources[1].connection.clone();
        let marked = |profile: serde_json::Value| {
            let mut enrolled = Enrolled::default();
            enrolled.sources.insert(
                connection.clone(),
                crate::enrolled::System {
                    name: "web01".into(),
                    fingerprint: String::new(),
                    profile,
                },
            );
            let mut web = list(&catalog, &profiles, now()).remove(0);
            web.connected(&enrolled);
            let program = web.plan.offers.iter().find(|o| o.method == "program");
            (
                web.plan.often_off,
                program.map(|o| (o.source.clone(), o.state.clone())),
            )
        };
        assert_eq!(marked(serde_json::json!({})), (false, None));
        assert_eq!(
            marked(serde_json::json!({"often_off":true})),
            (true, Some((PC.into(), State::Install)))
        );
        assert_eq!(
            marked(serde_json::json!({"often_off":true,"program":{"destination":"dst-0000000c"}})),
            (true, Some((PC.into(), State::Installed)))
        );
    }

    #[test]
    fn a_machine_of_a_connected_hypervisor_says_what_it_really_lacks() {
        let id = "sys-1a2b3c4d";
        let mut profile = super::super::tests::fixture().1["primary"].clone();
        profile.primary = false;
        profile.credential = Some(crate::credentials::family(id));
        profile.folder = Some(format!("/var/lib/airgap/{id}"));
        profile.check().unwrap();
        let mut source = Source::new(VC, id, "Lab", &profile);
        source.scanned = now();
        source.objects = vec![Object {
            blocked: Some(connected::Blocked {
                reason: "An image file is in its CD drive.".into(),
                fix: "Take the image file out.".into(),
            }),
            ..vm("vm-1", "web01", "192.0.2.77")
        }];
        let catalog = Catalog {
            sources: vec![source],
            ..Catalog::default()
        };
        let profiles = Profiles::from([(id.into(), profile)]);
        let web = &list(&catalog, &profiles, now())[0];
        let first = &plan::rank(&web.plan)[0];
        assert!(!first.ready);
        assert_eq!(
            (first.missing.as_deref(), first.fix.as_deref()),
            (
                Some("An image file is in its CD drive."),
                Some("Take the image file out.")
            )
        );
    }

    #[test]
    fn hosts_are_compared_without_their_port() {
        for (address, expected) in [
            ("192.0.2.1", "192.0.2.1"),
            ("web.example:22", "web.example"),
            ("[2001:db8::1]:22", "2001:db8::1"),
            ("2001:db8::1", "2001:db8::1"),
        ] {
            assert_eq!(host(address), expected);
        }
    }
}
