//! Planned replica operations on standalone VMware hosts.
use super::*;
use crate::sources::native::proxmox::replica::{Command as Operation, State};

const FENCE_KEY: &str = "airgap.replica.fence";
const FENCE: &str = "config.extraConfig[\"airgap.replica.fence\"]";
const IMPORTING: &str = "Airgap replica import ";
const COMPLETE: &str = "Airgap replica verified ";

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(in crate::sources) struct SitePin {
    dc: String,
    datastore: String,
    folder: String,
    pool: String,
    host: String,
    pub host_uuid: String,
    isolated: Network,
    service: Network,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Network {
    reference: String,
    name: String,
    group: String,
    switch: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(in crate::sources) struct GuestPin {
    pub object: String,
    folder: String,
    pool: String,
    nic: NicPin,
    pub drill: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct NicPin {
    name: String,
    key: i64,
    mac: String,
}

impl GuestPin {
    pub fn same_mac(&self, other: &Self) -> bool {
        self.nic.mac.eq_ignore_ascii_case(&other.nic.mac)
    }
}

pub(in crate::sources::native) fn configured_host(settings: &Settings) -> Option<&str> {
    settings.replica_network.as_ref()?;
    Some(&settings.restore.as_ref()?.host)
}

fn exact(target: &Target, path: &str, kind: &str) -> Res<Option<String>> {
    let output = collect::govc(
        &target.profile,
        &["find", "-i", "-maxdepth", "0", "-type", kind, path],
    )?;
    let mut found = output.lines();
    match (found.next(), found.next()) {
        (Some(reference), None) if valid_reference(reference, kind) => Ok(Some(reference.into())),
        (None, None) => Ok(None),
        _ => Err(format!("Ambiguous VMware {kind} placement")),
    }
}

fn placement(target: &Target, path: &str, kind: &str) -> Res<String> {
    exact(target, path, kind)?.ok_or_else(|| format!("Cannot resolve the enrolled VMware {kind}"))
}

fn moref(value: &Value, kind: &str) -> Res<String> {
    let id = value["value"].as_str().filter(|v| reference_id(kind, v));
    match id {
        Some(id) if value["type"] == kind => Ok(format!("{kind}:{id}")),
        _ => Err(format!("VMware did not report an exact {kind} reference")),
    }
}

fn list(value: &Value) -> Res<&[Value]> {
    // govc returns a typed empty array such as config.network.consoleVnic
    // as {"_value":null}. Only unwrap the exact list envelope.
    let rows = match value {
        Value::Object(fields) if fields.len() == 1 => fields.get("_value").unwrap_or(value),
        _ => value,
    };
    match rows {
        Value::Null => Ok(&[]),
        Value::Array(items) if !items.iter().any(Value::is_null) => Ok(items),
        _ => Err("Invalid VMware list property".into()),
    }
}

fn unique(rows: &[Value], matches: impl FnMut(&&Value) -> bool) -> Res<&Value> {
    let mut found = rows.iter().filter(matches);
    match (found.next(), found.next()) {
        (Some(row), None) => Ok(row),
        _ => Err("VMware did not identify a unique standard port group or switch".into()),
    }
}

fn standard_network(
    target: &Target,
    path: &str,
    host: &str,
    config: &Value,
    isolated: bool,
) -> Res<Network> {
    let reference = placement(target, path, "Network")?;
    let props = properties(target, &reference, &["name", "host", "summary.accessible"])?;
    let name = props["name"]
        .as_str()
        .ok_or("VMware port group has no name")?;
    if props["summary.accessible"] != true
        || !list(&props["host"])?
            .iter()
            .any(|row| moref(row, "HostSystem").is_ok_and(|r| r == host))
    {
        return Err("VMware port group is unavailable on the pinned host".into());
    }
    let groups = list(&config["config.network.portgroup"])?;
    let group = unique(groups, |row| row["spec"]["name"] == name)?;
    let switches = list(&config["config.network.vswitch"])?;
    let switch = unique(switches, |row| row["name"] == group["spec"]["vswitchName"])?;
    let group_key = group["key"]
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or("Missing VMware port group identity")?;
    let switch_key = switch["key"]
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or("Missing VMware switch identity")?;
    if group["vswitch"]
        .as_str()
        .is_some_and(|value| value != switch_key)
        || group["spec"]["vlanId"].as_u64().is_none_or(|v| v >= 4095)
    {
        return Err("The VMware port group uses an unsupported backing or trunk".into());
    }
    if isolated {
        let on_switch = |nic: &Value| {
            groups.iter().any(|group| {
                group["spec"]["vswitchName"] == switch["name"]
                    && group["spec"]["name"] == nic["portgroup"]
            })
        };
        if !list(&switch["pnic"])?.is_empty()
            || !switch["spec"]["bridge"].is_null()
            || list(&config["config.network.vnic"])?.iter().any(on_switch)
            || list(&config["config.network.consoleVnic"])?
                .iter()
                .any(on_switch)
        {
            return Err("The isolated VMware switch has an uplink or host adapter".into());
        }
    }
    Ok(Network {
        reference,
        name: name.into(),
        group: group_key.into(),
        switch: switch_key.into(),
    })
}

pub(in crate::sources) fn site(target: &Target) -> Res<SitePin> {
    endpoint(target)?;
    let settings = settings(target)?;
    let r = settings
        .restore
        .as_ref()
        .ok_or("Missing VMware replica placement")?;
    let service_path = settings
        .replica_network
        .as_deref()
        .ok_or("Missing VMware service port group")?;
    let inside = |path: &str, section: &str| {
        path.strip_prefix(&r.datacenter)
            .and_then(|p| p.strip_prefix(section))
            .is_some_and(|p| p.is_empty() || p.starts_with('/'))
    };
    if !inside(&r.datastore, "/datastore")
        || !inside(&r.folder, "/vm")
        || !inside(&r.pool, "/host")
        || !inside(&r.host, "/host")
        || !inside(&r.network, "/network")
        || !inside(service_path, "/network")
    {
        return Err("Use exact VMware inventory paths in the configured datacenter".into());
    }
    let dc = placement(target, &r.datacenter, "Datacenter")?;
    let datastore = placement(target, &r.datastore, "Datastore")?;
    let folder = placement(target, &r.folder, "Folder")?;
    let pool = placement(target, &r.pool, "ResourcePool")?;
    let host = placement(target, &r.host, "HostSystem")?;
    let config = properties(
        target,
        &host,
        &[
            "parent",
            "hardware.systemInfo.uuid",
            "config.autoStart",
            "runtime.connectionState",
            "runtime.inMaintenanceMode",
            "datastore",
            "config.network.portgroup",
            "config.network.vswitch",
            "config.network.vnic",
            "config.network.consoleVnic",
        ],
    )?;
    let compute = moref(&config["parent"], "ComputeResource")
        .map_err(|_| "Replication requires a standalone VMware host outside a cluster")?;
    let compute_props = properties(target, &compute, &["host", "resourcePool"])?;
    let hosts = list(&compute_props["host"])?;
    if hosts.len() != 1
        || moref(&hosts[0], "HostSystem")? != host
        || moref(&compute_props["resourcePool"], "ResourcePool")? != pool
        || config["runtime.connectionState"] != "connected"
        || config["runtime.inMaintenanceMode"] != false
        || !list(&config["datastore"])?
            .iter()
            .any(|row| moref(row, "Datastore").is_ok_and(|r| r == datastore))
    {
        return Err(
            "VMware requires a connected standalone host, its root pool and an available datastore"
                .into(),
        );
    }
    let host_uuid = config["hardware.systemInfo.uuid"]
        .as_str()
        .filter(|v| valid_uuid(v))
        .ok_or("Missing VMware hardware UUID")?
        .to_ascii_lowercase();
    if !config["config.autoStart"].is_object() {
        return Err("VMware did not report the host AutoStart configuration".into());
    }
    let isolated = standard_network(target, &r.network, &host, &config, true)?;
    let service = standard_network(target, service_path, &host, &config, false)?;
    if isolated.reference == service.reference || isolated.switch == service.switch {
        return Err("Configure the VMware service port group on a separate standard switch".into());
    }
    Ok(SitePin {
        dc,
        datastore,
        folder,
        pool,
        host,
        host_uuid,
        isolated,
        service,
    })
}

pub(in crate::sources) fn verify_site(target: &Target, pin: &SitePin) -> Res<()> {
    if &site(target)? != pin {
        return Err("A pinned VMware host, placement or network changed".into());
    }
    Ok(())
}

fn autostart_disabled(config: &Value, reference: &str) -> Res<()> {
    if !config.is_object() {
        return Err("VMware did not report the host AutoStart configuration".into());
    }
    for entry in list(&config["powerInfo"])? {
        if moref(&entry["key"], "VirtualMachine")? == reference && entry["startAction"] != "none" {
            return Err("Disable VMware AutoStart for the replica VM".into());
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Link {
    Isolated,
    Service,
}

#[derive(Clone)]
struct Nic {
    pin: NicPin,
    link: Link,
    connected: bool,
    start: bool,
}

fn nic(site: &SitePin, props: &Value, devices: &[Device], can_remove: bool) -> Res<Option<Nic>> {
    let types: Vec<_> = devices
        .iter()
        .filter(|d| d.name.starts_with("ethernet-"))
        .collect();
    let raw: Vec<_> = hardware(props)?
        .iter()
        .filter(|d| !d["macAddress"].is_null())
        .collect();
    let (device, row) = match (types.as_slice(), raw.as_slice()) {
        ([], []) if can_remove => return Ok(None),
        ([device], [row]) => (*device, *row),
        _ => return Err("VMware replication requires exactly one portable network adapter".into()),
    };
    if !matches!(
        device.kind.as_str(),
        "VirtualE1000" | "VirtualE1000e" | "VirtualVmxnet3"
    ) || !object_ref(&device.name)
    {
        return Err("VMware replication requires a standard virtual network adapter".into());
    }
    let backing = &row["backing"];
    let network = |network: &Network| {
        backing["deviceName"] == network.name
            && (backing["network"].is_null()
                || moref(&backing["network"], "Network").is_ok_and(|r| r == network.reference))
            && backing["port"].is_null()
            && backing["opaqueNetworkId"].is_null()
    };
    let link = if network(&site.isolated) {
        Link::Isolated
    } else if network(&site.service) {
        Link::Service
    } else {
        return Err("VMware adapter backing is outside the enrolled port groups".into());
    };
    let mac = row["macAddress"]
        .as_str()
        .filter(|v| {
            v.len() == 17
                && v.split(':')
                    .all(|octet| octet.len() == 2 && u8::from_str_radix(octet, 16).is_ok())
        })
        .ok_or("Missing VMware virtual MAC address")?;
    let key = row["key"]
        .as_i64()
        .filter(|k| *k > 0)
        .ok_or("Missing VMware virtual device key")?;
    let connectable = &row["connectable"];
    Ok(Some(Nic {
        pin: NicPin {
            name: device.name.clone(),
            key,
            mac: mac.to_ascii_lowercase(),
        },
        link,
        connected: connectable["connected"]
            .as_bool()
            .ok_or("Missing VMware adapter runtime state")?,
        start: connectable["startConnected"]
            .as_bool()
            .ok_or("Missing VMware adapter power-on state")?,
    }))
}

#[derive(Clone)]
struct Vm {
    reference: String,
    name: String,
    folder: String,
    pool: String,
    uuid: String,
    annotation: Option<String>,
    fenced: bool,
    running: bool,
    clean_power_off: Option<bool>,
    nic: Option<Nic>,
    disks: usize,
}

impl Vm {
    fn pin(&self) -> Res<GuestPin> {
        Ok(GuestPin {
            object: self
                .reference
                .strip_prefix("VirtualMachine:")
                .ok_or("Invalid VMware VM reference")?
                .into(),
            folder: self.folder.clone(),
            pool: self.pool.clone(),
            nic: self.nic.as_ref().ok_or("No VMware NIC to pin")?.pin.clone(),
            drill: false,
        })
    }

    fn receipt(&self, owner: &str) -> String {
        let digest = crate::repository::checksum(
            &serde_json::to_vec(&[owner, &self.reference, &self.uuid, &self.name, &self.folder])
                .expect("VM identity strings serialize"),
        );
        format!("{COMPLETE}{digest}")
    }

    fn state(&self) -> State {
        State {
            identity: self.uuid.clone(),
            fenced: self.fenced,
            running: self.running,
            isolated: self
                .nic
                .as_ref()
                .is_none_or(|nic| nic.link == Link::Isolated && !nic.connected && !nic.start),
        }
    }

    fn service_ready(&self) -> bool {
        self.nic.as_ref().is_some_and(|nic| {
            nic.link == Link::Service && nic.start && (!self.running || nic.connected)
        })
    }
}

fn inspect_vm(
    target: &Target,
    site: &SitePin,
    reference: &str,
    pin: Option<&GuestPin>,
    managed: bool,
) -> Res<Vm> {
    let mut names = CONFIG.to_vec();
    names.extend([
        "name",
        "parent",
        "resourcePool",
        "runtime.host",
        "runtime.cleanPowerOff",
        "runtime.dasVmProtection",
        "parentVApp",
        "config.managedBy",
        "config.ftInfo",
        "config.annotation",
        "datastore",
        FENCE,
    ]);
    let props = properties(target, reference, &names)?;
    let devices = devices(target, reference)?;
    let ready = mountable_config(&props, &devices, false)?;
    let uuid = props["config.uuid"]
        .as_str()
        .filter(|v| valid_uuid(v))
        .ok_or("Missing VMware VM UUID")?;
    let folder = moref(&props["parent"], "Folder")?;
    let pool = moref(&props["resourcePool"], "ResourcePool")?;
    if moref(&props["runtime.host"], "HostSystem")? != site.host
        || [
            "runtime.dasVmProtection",
            "parentVApp",
            "config.managedBy",
            "config.ftInfo",
        ]
        .iter()
        .any(|name| !props[*name].is_null())
    {
        return Err(
            "VMware VM moved from the pinned host or is managed by HA, FT or external automation"
                .into(),
        );
    }
    if managed {
        let stores = list(&props["datastore"])?;
        if folder != site.folder
            || pool != site.pool
            || stores.len() != 1
            || moref(&stores[0], "Datastore")? != site.datastore
        {
            return Err("The VMware replica moved outside its pinned import placement".into());
        }
    }
    let auto = properties(target, &site.host, &["config.autoStart"])?;
    autostart_disabled(&auto["config.autoStart"], reference)?;
    let nic = nic(site, &props, &devices, pin.is_some_and(|pin| pin.drill))?;
    let name = props["name"]
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or("Missing VMware VM name")?;
    if let Some(pin) = pin
        && (reference.strip_prefix("VirtualMachine:") != Some(pin.object.as_str())
            || pin.folder != folder
            || pin.pool != pool
            || name != target.name
            || nic.as_ref().is_some_and(|nic| nic.pin != pin.nic)
            || !uuid.eq_ignore_ascii_case(&target.identity))
    {
        return Err("The pinned VMware VM identity, placement or NIC changed".into());
    }
    let fenced = match &props[FENCE] {
        Value::Null => false,
        marker
            if marker["key"] == FENCE_KEY
                && marker["value"]
                    .as_str()
                    .is_some_and(|v| v.eq_ignore_ascii_case(uuid)) =>
        {
            true
        }
        _ => return Err("The VMware VM fence marker does not match its identity".into()),
    };
    Ok(Vm {
        reference: reference.into(),
        name: name.into(),
        folder,
        pool,
        uuid: uuid.to_ascii_lowercase(),
        annotation: props["config.annotation"].as_str().map(str::to_owned),
        fenced,
        running: ready.state == "poweredOn",
        clean_power_off: props["runtime.cleanPowerOff"].as_bool(),
        nic,
        disks: ready.disks,
    })
}

fn check_owner(vm: &Vm, owner: Option<&str>) -> Res<()> {
    let marked = vm.annotation.as_deref().unwrap_or_default();
    let valid = match owner {
        Some(owner) => crate::validate::id_ok(owner) && marked == vm.receipt(owner),
        None => !marked.starts_with(IMPORTING) && !marked.starts_with(COMPLETE),
    };
    if !valid {
        return Err("The VMware VM ownership receipt is missing or changed".into());
    }
    Ok(())
}

pub(in crate::sources) fn pin_original(target: &Target, site: &SitePin) -> Res<GuestPin> {
    let vm = inspect_vm(target, site, &reference(target)?, None, false)?;
    check_owner(&vm, None)?;
    if !vm.uuid.eq_ignore_ascii_case(&target.identity)
        || vm.name != target.name
        || vm.fenced
        || vm.nic.as_ref().is_none_or(|nic| nic.link != Link::Service)
    {
        return Err(
            "The enrolled VMware VM must match inventory and use the configured service port group"
                .into(),
        );
    }
    vm.pin()
}

fn lookup(target: &Target, destination: &str) -> Res<Option<String>> {
    if !valid_destination(destination) {
        return Err(
            "Enter a new VMware VM name using letters, digits, period, hyphen or underscore".into(),
        );
    }
    let folder = &settings(target)?
        .restore
        .as_ref()
        .ok_or("Missing VMware import folder")?
        .folder;
    find(target, folder, destination)
}

pub(in crate::sources) fn existing(
    target: &Target,
    site: &SitePin,
    destination: &str,
    owner: &str,
) -> Res<Option<(State, GuestPin)>> {
    verify_site(target, site)?;
    let Some(reference) = lookup(target, destination)? else {
        return Ok(None);
    };
    let vm = inspect_vm(target, site, &reference, None, true)?;
    let state = vm.state();
    if check_owner(&vm, Some(owner)).is_err()
        || vm.name != destination
        || vm.uuid.eq_ignore_ascii_case(&target.identity)
        || state.running
        || state.fenced
        || !state.isolated
    {
        return Err("The VMware name is occupied or its import was never verified. Inspect the VM and choose a fresh name on Resume.".into());
    }
    Ok(Some((state, vm.pin()?)))
}

fn mutate(target: &Target, args: &[&str]) -> Res<()> {
    wire::run(&mut super::command(target, "2m", args)?)
}

fn stage_import(
    point: &crate::native_point::Point,
    bundle: &Path,
) -> Res<(wire::Stage, ovf::Shape)> {
    let stage = wire::Stage::new(bundle.parent().ok_or("Missing VMware replica stage")?)?;
    stage.require(point.bytes)?;
    let shape = ovf::extract_replica(bundle, stage.path(), &point.workload.lineage)?;
    Ok((stage, shape))
}

fn require_empty_name(target: &Target, site: &SitePin, destination: &str) -> Res<()> {
    verify_site(target, site)?;
    if lookup(target, destination)?.is_some() {
        return Err("The VMware replica name was taken during staging".into());
    }
    Ok(())
}

pub(in crate::sources) fn check_import(
    target: &Target,
    site: &SitePin,
    point: &crate::native_point::Point,
    bundle: &Path,
    destination: &str,
) -> Res<()> {
    let (_stage, _) = stage_import(point, bundle)?;
    require_empty_name(target, site, destination)
}

pub(in crate::sources) fn import(
    target: &Target,
    site: &SitePin,
    point: &crate::native_point::Point,
    bundle: &Path,
    destination: &str,
    owner: &str,
) -> Res<(State, GuestPin)> {
    if !crate::validate::id_ok(owner) || !valid_destination(destination) {
        return Err("Invalid VMware replica import operation or destination name".into());
    }
    let (stage, shape) = stage_import(point, bundle)?;
    let initial = format!("{IMPORTING}{owner}");
    let mut config = import_options();
    config["Annotation"] = json!(initial);
    let options = stage.path().join("import-options.json");
    fs::write(&options, config.to_string())
        .map_err(|_| "Cannot stage VMware replica import options")?;
    require_empty_name(target, site, destination)?;
    let placement = Placement {
        datacenter: site.dc.clone(),
        datastore: site.datastore.clone(),
        folder: site.folder.clone(),
        pool: site.pool.clone(),
        host: site.host.clone(),
        network: site.isolated.reference.clone(),
    };
    import_ovf(target, &placement, destination, &options, stage.path())?;
    verify_site(target, site)?;
    let reference =
        lookup(target, destination)?.ok_or("VMware did not report the imported replica")?;
    let vm = inspect_vm(target, site, &reference, None, true)?;
    if vm.annotation.as_deref() != Some(initial.as_str())
        || vm.name != destination
        || vm.running
        || vm.fenced
        || vm.uuid.eq_ignore_ascii_case(&target.identity)
        || vm.disks != shape.disks
    {
        return Err("VMware did not confirm the newly imported replica identity and disks".into());
    }
    let pin = vm.pin()?;
    if vm.nic.as_ref().is_none_or(|nic| nic.link != Link::Isolated) {
        return Err("VMware imported the replica onto an unexpected port group".into());
    }
    mutate(
        target,
        &["device.disconnect", "-vm", &reference, &pin.nic.name],
    )?;
    let after = inspect_vm(target, site, &reference, None, true)?;
    if after.annotation != vm.annotation
        || after.uuid != vm.uuid
        || after.pin()? != pin
        || after.running
        || after.fenced
        || !after.state().isolated
        || after.disks != vm.disks
    {
        return Err("VMware did not verify the replica stopped and isolated".into());
    }
    mutate(
        target,
        &[
            "vm.change",
            "-vm",
            &reference,
            "-annotation",
            &after.receipt(owner),
        ],
    )?;
    existing(target, site, destination, owner)?
        .ok_or("The verified VMware replica disappeared".into())
}

fn move_nic(
    site: &SitePin,
    vm: &Vm,
    network: &Network,
    write: &impl Fn(&[&str]) -> Res<()>,
) -> Res<()> {
    let nic = vm
        .nic
        .as_ref()
        .ok_or("Missing pinned VMware network adapter")?;
    write(&[
        "vm.network.change",
        "-vm",
        &vm.reference,
        "-dc",
        &site.dc,
        "-net",
        &network.reference,
        &nic.pin.name,
    ])
}

pub(in crate::sources) fn control(
    target: &Target,
    site: &SitePin,
    pin: &GuestPin,
    owner: Option<&str>,
    operation: Operation,
) -> Res<State> {
    let reference = reference(target)?;
    let read = || {
        let vm = inspect_vm(target, site, &reference, Some(pin), owner.is_some())?;
        check_owner(&vm, owner)?;
        Ok::<_, String>(vm)
    };
    verify_site(target, site)?;
    transition(site, pin, owner, operation, read, |args| {
        mutate(target, args)
    })
}

fn transition(
    site: &SitePin,
    pin: &GuestPin,
    owner: Option<&str>,
    operation: Operation,
    read: impl Fn() -> Res<Vm>,
    write: impl Fn(&[&str]) -> Res<()>,
) -> Res<State> {
    let requested = match &operation {
        Operation::Inspect { owner } | Operation::Fence { owner } => owner.as_deref(),
        Operation::InspectDrill { owner }
        | Operation::Stop { owner }
        | Operation::Drill { owner }
        | Operation::Promote { owner } => Some(owner.as_str()),
        _ => return Err("Unsupported VMware replica operation".into()),
    };
    if requested != owner {
        return Err("VMware replica control requires the pinned operation owner".into());
    }
    let fencing = matches!(operation, Operation::Fence { .. });
    let read = || {
        let vm = read()?;
        if (fencing || vm.fenced) && !vm.running && vm.clean_power_off == Some(false) {
            return Err(format!(
                "VMware reports an unclean shutdown for {}. Recover the guest and shut it down gracefully before resuming.",
                vm.name
            ));
        }
        Ok(vm)
    };
    let mut vm = read()?;
    let reference = format!("VirtualMachine:{}", pin.object);
    match operation {
        Operation::Inspect { .. } => return Ok(vm.state()),
        Operation::InspectDrill { .. } if pin.drill && !vm.fenced => {
            let state = vm.state();
            if state.isolated && (!state.running || vm.nic.is_none()) {
                return Ok(state);
            }
            return Err(
                "The VMware drill has no verified isolation or is running with a network adapter"
                    .into(),
            );
        }
        Operation::Stop { .. } | Operation::Fence { .. } => {
            if vm.running {
                return Err("Shut down the VMware guest gracefully in vSphere, then resume".into());
            }
            if !vm.state().isolated {
                let nic = vm
                    .nic
                    .as_ref()
                    .ok_or("Missing pinned VMware network adapter")?;
                if nic.connected || nic.start {
                    write(&["device.disconnect", "-vm", &reference, &nic.pin.name])?;
                    vm = read()?;
                }
                let nic = vm
                    .nic
                    .as_ref()
                    .ok_or("Missing pinned VMware network adapter")?;
                if vm.running || nic.connected || nic.start {
                    return Err(
                        "The VMware guest must stay powered off with its adapter disconnected"
                            .into(),
                    );
                }
                if nic.link != Link::Isolated {
                    move_nic(site, &vm, &site.isolated, &write)?;
                    vm = read()?;
                }
            }
            if vm.running || !vm.state().isolated {
                return Err("VMware did not confirm stopped and isolated state".into());
            }
            if fencing && !vm.fenced {
                write(&[
                    "vm.change",
                    "-vm",
                    &reference,
                    "-e",
                    &format!("{FENCE_KEY}={}", vm.uuid),
                ])?;
            }
        }
        Operation::Drill { .. } if pin.drill => {
            if vm.fenced || !vm.state().isolated {
                return Err("The VMware drill has no verified isolation".into());
            }
            if let Some(nic) = &vm.nic {
                if vm.running {
                    return Err("Stop the VMware drill before removing its adapter".into());
                }
                write(&["device.remove", "-vm", &reference, &nic.pin.name])?;
                vm = read()?;
            }
            if vm.nic.is_some() || vm.fenced {
                return Err("VMware did not confirm removal of the drill adapter".into());
            }
            if !vm.running {
                write(&["vm.power", "-on", &reference])?;
            }
            let after = read()?;
            if !after.running || after.fenced || after.nic.is_some() {
                return Err("VMware did not confirm a running drill without an adapter".into());
            }
            return Ok(after.state());
        }
        Operation::Promote { .. } if !pin.drill => {
            if vm.fenced || (vm.running && !vm.service_ready()) {
                return Err("The VMware target fence or service link is inconsistent".into());
            }
            if !vm.running {
                let nic = vm
                    .nic
                    .as_ref()
                    .ok_or("Missing pinned VMware network adapter")?;
                if nic.link != Link::Service {
                    if !vm.state().isolated {
                        return Err(
                            "VMware promotion requires an isolated adapter before mapping".into(),
                        );
                    }
                    move_nic(site, &vm, &site.service, &write)?;
                    vm = read()?;
                }
                if vm.running || vm.fenced {
                    return Err(
                        "The VMware target must stay powered off while mapping its service link"
                            .into(),
                    );
                }
                if !vm.service_ready() {
                    write(&["device.connect", "-vm", &reference, &pin.nic.name])?;
                    vm = read()?;
                }
                if vm.running || vm.fenced || !vm.service_ready() {
                    return Err(
                        "VMware did not confirm the service adapter while powered off".into(),
                    );
                }
                write(&["vm.power", "-on", &reference])?;
            }
            let after = read()?;
            if !after.running || after.fenced || !after.service_ready() {
                return Err(
                    "VMware did not observe the replica serving on its pinned port group".into(),
                );
            }
            return Ok(after.state());
        }
        _ => return Err("Unsupported VMware replica operation or owner".into()),
    }
    read().map(|vm| vm.state())
}

#[cfg(test)]
mod tests;
