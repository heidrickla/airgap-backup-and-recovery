//! vCenter, ESXi and Proxmox connected in the Console by address and login: what a scan reads
//! there, and which of the machines Airgap can back up over that connection, with the reason.
use super::{collect::Scan, native, platforms, vmware, *};
use crate::connect::{https, pve};
use std::path::PathBuf;

const SYSTEMS: &str = "/etc/airgap/systems";

/// Where the files of one connected system are, readable by root alone.
pub(crate) fn folder(id: &str) -> PathBuf {
    Path::new(SYSTEMS).join(id)
}

/// The file with the day vCenter stops accepting the password of Airgap's user.
pub(crate) const EXPIRES: &str = "password-expires";

/// What the person has to do about a system before a day, though it works now.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Warning {
    pub date: String,
    pub text: String,
}

/// The end of the password of a connection, if vCenter said there is one.
pub(crate) fn expiry(connection: &str) -> Option<Warning> {
    crate::credentials::id_ok(connection)
        .then(|| expiry_in(&folder(connection), connection))
        .flatten()
}

fn expiry_in(folder: &Path, connection: &str) -> Option<Warning> {
    let date = fs::read_to_string(folder.join(EXPIRES)).ok()?;
    crate::timefmt::parse_iso(&format!("{date}T00:00:00Z"))?;
    let user = connection.trim_start_matches("sys-");
    Some(Warning {
        text: format!(
            "vCenter stops accepting the password of Airgap's user on {date}, and backups of it stop then. To prevent that, run on the vCenter appliance: /usr/lib/vmware-vmafd/bin/dir-cli user modify --account airgap-{user} --password-never-expires"
        ),
        date,
    })
}

/// Whether the day of the warning has come.
fn expired(folder: &Path, now: i64) -> bool {
    fs::read_to_string(folder.join(EXPIRES))
        .ok()
        .and_then(|date| crate::timefmt::parse_iso(&format!("{date}T00:00:00Z")))
        .is_some_and(|day| day <= now)
}

/// Why a machine cannot be backed up as it is, and the one step that changes it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Blocked {
    pub reason: String,
    pub fix: String,
}

fn blocked(reason: impl Into<String>, fix: impl Into<String>) -> Blocked {
    Blocked {
        reason: reason.into(),
        fix: fix.into(),
    }
}

/// One way to back up a machine over its connection.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Method {
    /// The route's name in backup jobs.
    pub method: &'static str,
    pub available: bool,
    pub reason: String,
    /// What to do about it when it is not available.
    pub fix: Option<String>,
}

/// One machine of a connected system.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Machine {
    /// The inventory's ids of the system and the machine.
    pub source: String,
    pub object: String,
    pub name: String,
    pub methods: Vec<Method>,
}

pub(crate) fn ssh_name(name: &str) -> bool {
    key(name)
}

/// Refuses a system that is in the inventory or the site file already, before anything is
/// made on it. `instance` is what vCenter calls itself.
pub(crate) fn check_new(platform: &str, address: &str, instance: Option<&str>) -> Res<()> {
    let catalog = load(Path::new(CATALOG))?;
    is_new(
        &catalog,
        &connections(&catalog)?,
        platform,
        address,
        instance,
    )
}

fn is_new(
    catalog: &Catalog,
    profiles: &Profiles,
    platform: &str,
    address: &str,
    instance: Option<&str>,
) -> Res<()> {
    let same = |p: Platform, a: &str| json!(p) == platform && a.eq_ignore_ascii_case(address);
    let taken = catalog.sources.iter().any(|s| {
        same(s.platform, &s.address)
            || (json!(s.platform) == platform
                && instance.is_some()
                && s.instance.as_deref() == instance)
    }) || profiles.values().any(|p| same(p.platform, &p.address));
    if taken {
        Err("Airgap already knows this system. It is in the list under Inventory.".into())
    } else {
        Ok(())
    }
}

/// The inventory entries, id and label, that came from a connection.
pub(crate) fn using(connection: &str) -> Res<Vec<(String, String)>> {
    let catalog = load(Path::new(CATALOG))?;
    let of = catalog
        .sources
        .iter()
        .filter(|s| s.connection == connection);
    Ok(of.map(|s| (s.id.clone(), s.label.clone())).collect())
}

/// Which node answers behind `alias`, and the identity of its installation.
pub(crate) fn identify(alias: &str) -> Res<(String, String)> {
    native::proxmox::identify(alias)
}

/// Has a node take Airgap off itself. Returns what it could not.
pub(crate) fn retire(alias: &str, account: bool) -> Res<Vec<String>> {
    native::proxmox::retire(alias, account)
}

/// For each machine of a system connected in the Console, the ways to back it up over that
/// connection. It reads the last scan and contacts nothing. The access check and every backup
/// look at the machine again.
pub(crate) fn machines(connection: &str) -> Res<Vec<Machine>> {
    let catalog = load(Path::new(CATALOG))?;
    let profiles = connections(&catalog)?;
    let source = catalog
        .sources
        .iter()
        .find(|s| s.connection == connection)
        .ok_or("This system is not in the inventory.")?;
    Ok(methods(source, source.profile(&profiles)?))
}

fn methods(s: &Source, p: &Profile) -> Vec<Machine> {
    s.objects
        .iter()
        .filter(|o| matches!(o.kind.as_str(), "vm" | "container"))
        .map(|o| {
            let method = match obstacle(s, o, p) {
                Some(Blocked { reason, fix }) => Method {
                    method: "native",
                    available: false,
                    reason,
                    fix: Some(fix),
                },
                None => Method {
                    method: "native",
                    available: true,
                    reason: if s.platform == Platform::Proxmox {
                        "Proxmox makes a backup of the whole machine and Airgap stores it. The machine keeps running."
                    } else {
                        "Airgap takes a snapshot, reads every disk in full and removes the snapshot. The machine keeps running."
                    }
                    .into(),
                    fix: None,
                },
            };
            Machine {
                source: s.id.clone(),
                object: o.id.clone(),
                name: o.name.clone(),
                methods: vec![method],
            }
        })
        .collect()
}

const AGAIN: &str = "Remove this system and add it again";

/// Why a machine of a connected hypervisor cannot be backed up over that connection.
pub(super) fn obstacle(s: &Source, o: &Object, p: &Profile) -> Option<Blocked> {
    if let Some(blocked) = &o.blocked {
        return Some(blocked.clone());
    }
    if native::Target::new(s, o, p).is_some() {
        return None;
    }
    if s.platform != Platform::Proxmox {
        return Some(blocked(
            "The server did not give this machine an identity of its own.",
            "Refresh Inventory. If this stays, check the machine in the server's own interface.",
        ));
    }
    if o.identity.is_none() {
        return Some(blocked(
            "Proxmox did not give this machine an identity of its own, and it can use a number again for another one.",
            "Update Proxmox to 9.3 or later, then refresh Inventory.",
        ));
    }
    let node = o
        .parent
        .as_ref()
        .and_then(|id| s.objects.iter().find(|n| n.id == *id))
        .map_or("its node", |n| n.name.as_str());
    Some(match &p.native {
        Some(_) if s.instance.is_some() => blocked(
            format!("Airgap's backup program is not on {node}, where this machine runs."),
            format!("Check that {node} is on. {AGAIN}, with the login root@pam."),
        ),
        _ => blocked(
            "Airgap can see this machine, but its backup program is not on Proxmox yet.",
            format!("{AGAIN}, with the login root@pam and SSH turned on."),
        ),
    })
}

/// Reads a connected system. Unlike a connection from the site file, a failure says whether the
/// address or the certificate is why.
pub(super) fn scan(p: &Profile) -> Res<Scan> {
    let folder = p.folder.as_deref().ok_or("Missing connection files")?;
    let default = if p.platform == Platform::Proxmox {
        pve::PORT
    } else {
        443
    };
    let accepted = accepted(Path::new(folder))?;
    let result = if p.platform == Platform::Proxmox {
        login(p, "USERNAME").and_then(|id| {
            let secret = login(p, "PASSWORD")?;
            proxmox(p, Path::new(folder), &accepted, &id, &secret)
        })
    } else {
        vsphere(p)
    };
    result.map_err(|e| {
        https::trouble(&p.address, default, &accepted).unwrap_or_else(|| {
            if expired(Path::new(folder), now()) {
                "vCenter no longer accepts the password of Airgap's user, because it let it expire. Remove this system and add it again.".into()
            } else {
                e
            }
        })
    })
}

/// The fingerprint of the certificate the person accepted.
fn accepted(folder: &Path) -> Res<String> {
    use rustls_pki_types::{CertificateDer, pem::PemObject};
    CertificateDer::from_pem_file(folder.join("certificate.pem"))
        .map(|der| https::fingerprint(&der))
        .map_err(|_| {
            "The saved certificate of this system is missing. Remove the system and add it again."
                .into()
        })
}

fn login(p: &Profile, suffix: &str) -> Res<String> {
    let family = p.credential.as_deref().ok_or("Missing login")?;
    sys::credential(&format!("{family}_{suffix}"))?.ok_or_else(|| {
        "The saved login of this system is missing. Remove the system and add it again.".into()
    })
}

fn proxmox(p: &Profile, folder: &Path, accepted: &str, id: &str, secret: &str) -> Res<Scan> {
    let http = https::Client::new(&p.address, pve::PORT, Some(accepted))?;
    let api = pve::Api::with_token(http, id, secret);
    let read = api.inventory()?;
    let mut scan = platforms::parse_proxmox(&read.document.to_string())?;
    if scan.instance.is_none() && read.standalone {
        // A node in no cluster is known by its installation, which only the node itself can
        // read. It said so when Airgap's program was put there.
        scan.instance = fs::read_to_string(folder.join("instance")).ok();
    }
    for (id, settings) in read.settings {
        let Some(o) = scan.objects.iter_mut().find(|o| o.id == id) else {
            continue;
        };
        if let Ok(settings) = &settings {
            o.hardware = smbios(settings);
        }
        o.blocked = match settings {
            Ok(settings) => native::proxmox::refused(&id, &settings).map(|e| proxmox_words(&e)),
            Err(e) if e.status == 403 => Some(blocked(
                format!(
                    "Airgap may not read the settings of this machine. {}",
                    e.sentence()
                ),
                "In Proxmox, give Airgap's user the role PVEAuditor on this machine, then refresh Inventory.",
            )),
            // One slow answer says nothing about the machine.
            Err(_) => None,
        };
    }
    Ok(scan)
}

/// The hardware id Proxmox gives a VM, which is one of the settings of its firmware.
fn smbios(settings: &serde_json::Value) -> Option<String> {
    let firmware = settings["smbios1"].as_str()?;
    let id = firmware.split(',').find_map(|s| s.strip_prefix("uuid="))?;
    super::hardware_id(id)
}

fn proxmox_words(refusal: &str) -> Blocked {
    if refusal.contains("locked") {
        blocked(
            "This machine is locked by another task or is a template.",
            "Wait until Proxmox finished with it, then refresh Inventory.",
        )
    } else if refusal.contains("hardware") {
        blocked(
            "This machine uses something a backup would miss: a passed-through device, its own start options or a disk that is not attached.",
            "Take that out of its settings in Proxmox, or add the machine by its own address to back up its files.",
        )
    } else {
        blocked(
            "One of its disks is left out of backups, or is a folder of the node.",
            "In Proxmox, turn on Backup for each of its disks, then refresh Inventory.",
        )
    }
}

fn vsphere(p: &Profile) -> Res<Scan> {
    let mut scan = vmware::discover(p.platform, |args| collect::govc(p, args))?;
    // govc would wait for ever for a machine where there is none.
    if !scan.objects.iter().any(|o| o.kind == "vm") {
        return Ok(scan);
    }
    let mut args = vec!["object.collect", "-json", "-type", "VirtualMachine", "/"];
    args.extend([
        "config.uuid",
        "config.template",
        "config.changeVersion",
        "config.firmware",
        "config.keyId",
        "config.hardware.device",
        "runtime.connectionState",
        "runtime.powerState",
        "effectiveRole",
    ]);
    let machines = collect::govc(p, &args)?;
    let roles = collect::govc(p, &["role.ls", "-json"]).unwrap_or_default();
    let user = login(p, "USERNAME")?;
    let mut reasons = vsphere_reasons(&machines, &roles, &user)?;
    for o in scan.objects.iter_mut().filter(|o| o.kind == "vm") {
        o.blocked = reasons.remove(&o.id);
    }
    Ok(scan)
}

/// What keeps each machine in govc's list from being backed up, by its id.
fn vsphere_reasons(machines: &str, roles: &str, user: &str) -> Res<BTreeMap<String, Blocked>> {
    let roles: Value = serde_json::from_str(roles).unwrap_or_default();
    let mut reasons = BTreeMap::new();
    for row in serde_json::Deserializer::from_str(machines).into_iter::<Value>() {
        let row = row.map_err(|_| "Invalid VMware property response")?;
        let id = row["obj"]["value"]
            .as_str()
            .ok_or("Invalid VMware property response")?;
        let props = native::vmware::parse_properties(&row)?;
        if let Some(why) = vsphere_reason(&row["missingSet"], &props, &roles, user) {
            reasons.insert(id.to_owned(), why);
        }
    }
    Ok(reasons)
}

fn vsphere_reason(missing: &Value, props: &Value, roles: &Value, user: &str) -> Option<Blocked> {
    let grant = |privileges: &str| {
        format!(
            "In VMware, give the user {user} a role with {privileges} on this machine, then refresh Inventory."
        )
    };
    if let Some(fault) = missing.as_array().and_then(|m| m.first()) {
        let privilege = fault["fault"]["fault"]["privilegeId"]
            .as_str()
            .filter(|p| object_id(p))
            .unwrap_or("System.Read");
        return Some(blocked(
            format!("Airgap may not read this machine. The login lacks the privilege {privilege}."),
            grant(privilege),
        ));
    }
    if props["runtime.connectionState"] != "connected" {
        return Some(blocked(
            "VMware itself cannot reach this machine right now.",
            "Check the host and the storage it is on, then refresh Inventory.",
        ));
    }
    let lacking = lacking(&props["effectiveRole"], roles);
    if !lacking.is_empty() {
        let names = lacking.join(", ");
        return Some(blocked(
            format!(
                "The login may not take a snapshot of this machine and read it. It lacks {names}."
            ),
            grant(&names),
        ));
    }
    if native::vmware::has_tpm(props) {
        return Some(blocked(
            "This machine has a virtual TPM. VMware locks it with a key that stays in VMware, so a copy could not use it.",
            "If nothing in the machine needs the TPM (BitLocker does), switch the machine off, remove the TPM from its settings in VMware and refresh Inventory.",
        ));
    }
    let refusal = native::vmware::refused(props)?;
    Some(if refusal.contains("VMDKs") {
        blocked(
            "One of its disks is left out of snapshots, encrypted, or shared with another machine.",
            "Back up its files instead: choose Add a system and enter the machine's own address.",
        )
    } else {
        blocked(
            "This machine is encrypted or uses hardware a copy cannot hold, such as a passed-through device.",
            "Back up its files instead: choose Add a system and enter the machine's own address.",
        )
    })
}

/// The privileges a backup needs that none of the login's roles on this machine has. Empty when
/// the roles cannot be told, since a guess would send the person after nothing.
fn lacking(effective: &Value, roles: &Value) -> Vec<&'static str> {
    let list = |v: &Value| v.as_array().or_else(|| v["_value"].as_array()).cloned();
    let (Some(ids), Some(roles)) = (list(effective), list(roles)) else {
        return vec![];
    };
    let mut held = std::collections::BTreeSet::new();
    for id in &ids {
        let Some(role) = roles.iter().find(|r| r["roleId"] == *id) else {
            return vec![];
        };
        for privilege in list(&role["privilege"]).unwrap_or_default() {
            held.extend(privilege.as_str().map(str::to_owned));
        }
    }
    crate::connect::VSPHERE_PRIVILEGES
        .into_iter()
        .filter(|p| !held.contains(*p))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connect::{fake::Server, pve::tests as pve_fake};

    fn settings(platform: &str) -> Value {
        json!({"platform":platform,"address":"lab.example","credential":"SYS_1A2B3C4D",
            "folder":"/etc/airgap/systems/sys-1a2b3c4d"})
    }

    #[test]
    fn a_connected_profile_has_its_login_and_files_and_no_other_way_in() {
        for platform in ["vcenter", "esxi", "proxmox"] {
            check_connection(&settings(platform)).unwrap();
        }
        for (platform, field, value) in [
            ("vcenter", "credential", Value::Null),
            ("vcenter", "ca_bundle", json!("/etc/ssl/ca.pem")),
            ("vcenter", "folder", json!("systems/x")),
            ("proxmox", "credential", Value::Null),
            ("proxmox", "ssh", json!("pve1")),
            ("proxmox", "jobs", json!({"qemu:1":"airgap-inventory-x"})),
            ("docker", "ssh", json!("lab")),
        ] {
            let mut changed = settings(platform);
            changed[field] = value;
            assert!(check_connection(&changed).is_err(), "{changed}");
        }
        // Without files of its own Proxmox still needs SSH, as in the site file.
        let mut site = settings("proxmox");
        site["folder"] = Value::Null;
        assert!(check_connection(&site).is_err());
    }

    fn server(server: &Server, base: &Path) -> Profile {
        fs::write(
            base.join("certificate.pem"),
            crate::connect::https::pem(&server.der),
        )
        .unwrap();
        let mut value = settings("proxmox");
        value["address"] = json!(server.address);
        value["folder"] = json!(base);
        value["native"] = json!({"nodes":{"pve1":"sys-1a2b3c4d.0"}});
        profile(&value).unwrap()
    }

    fn read(p: &Profile, base: &Path) -> Res<Scan> {
        let secret = "0d6c1f2e-0000-4000-8000-000000000000";
        proxmox(
            p,
            base,
            &accepted(base)?,
            "airgap-1a2b3c4d@pve!airgap",
            secret,
        )
    }

    fn source(p: &Profile, scan: Scan) -> Source {
        let mut s = Source::new("20261225T000000-ab1234", "sys-1a2b3c4d", "Lab", p);
        s.scan(Ok(scan)).unwrap();
        s
    }

    fn method<'a>(all: &'a [Machine], name: &str) -> &'a Method {
        &all.iter().find(|m| m.name == name).unwrap().methods[0]
    }

    #[test]
    fn a_connected_proxmox_is_read_over_its_interface_and_says_what_can_be_backed_up() {
        let base = crate::testdir::TempDir::new("connected-proxmox");
        let fake = pve_fake::proxmox(&[]);
        let mut p = server(&fake, &base);
        // The node stands alone and has not said which installation it is.
        let scan = read(&p, &base).unwrap();
        assert_eq!(scan.instance, None);
        let all = methods(&source(&p, scan), &p);
        assert!(all.iter().all(|m| !m.methods[0].available));
        assert!(method(&all, "web").reason.contains("not on Proxmox yet"));

        fs::write(base.join("instance"), "standalone:abc").unwrap();
        let s = source(&p, read(&p, &base).unwrap());
        assert_eq!(s.instance.as_deref(), Some("standalone:abc"));
        let all = methods(&s, &p);
        assert_eq!(all.len(), 3);
        assert!(method(&all, "web").available && method(&all, "dns").available);
        let gpu = method(&all, "gpu");
        assert!(!gpu.available && gpu.reason.contains("passed-through"));
        assert!(gpu.fix.is_some());

        // The program is on another node than the one the machines run on.
        let native = json!({"nodes":{"pve2":"sys-1a2b3c4d.0"}});
        p.native = serde_json::from_value(native).unwrap();
        let all = methods(&s, &p);
        assert!(method(&all, "web").reason.contains("not on pve1"));
        p.native = None;
        let all = methods(&s, &p);
        assert!(
            method(&all, "web")
                .fix
                .as_ref()
                .unwrap()
                .contains("root@pam")
        );
    }

    #[test]
    fn the_hardware_id_of_a_proxmox_vm_is_in_its_settings() {
        let id = "42107a1c-5d2e-9f01-aabb-0123456789ab";
        let of = |firmware: &str| smbios(&json!({"smbios1": firmware}));
        assert_eq!(
            of(&format!("base64=1,uuid={id}")),
            super::super::hardware_id(id)
        );
        assert!(of(&format!("uuid={id}")).is_some());
        assert_eq!(of("serial=abc"), None);
        assert_eq!(smbios(&json!({"cores": 2})), None);
    }

    #[test]
    fn a_machine_whose_settings_are_hidden_names_the_privilege() {
        let base = crate::testdir::TempDir::new("connected-hidden");
        let fake = pve_fake::proxmox(&["GET /nodes/pve1/qemu/100"]);
        let p = server(&fake, &base);
        fs::write(base.join("instance"), "standalone:abc").unwrap();
        let s = source(&p, read(&p, &base).unwrap());
        let all = methods(&s, &p);
        let web = method(&all, "web");
        assert!(
            !web.available && web.reason.contains("User.Modify"),
            "{web:?}"
        );
        assert!(method(&all, "dns").available);
    }

    #[test]
    fn another_certificate_stops_the_scan_before_the_token_is_sent() {
        let base = crate::testdir::TempDir::new("connected-pin");
        let old = pve_fake::proxmox(&[]);
        let mut p = server(&old, &base);
        let new = pve_fake::proxmox(&[]);
        p.address.clone_from(&new.address);
        assert_eq!(read(&p, &base).err().unwrap(), https::CHANGED);
        assert!(new.asked().is_empty());
    }

    fn vm(id: &str, changes: &[(&str, Value)]) -> String {
        let disk = json!({"key":2000,"deviceInfo":{"label":"Hard disk 1"},"capacityInKB":1024,
            "backing":{"fileName":"[ds] a/a.vmdk","diskMode":"persistent"}});
        let mut props = json!({"config.uuid":"63d40cc5-9cba-5cc1-884a-f7f19070ecea","config.template":false,
            "config.changeVersion":"1","config.firmware":"bios","config.keyId":null,
            "config.hardware.device":{"_value":[{"key":100,"deviceInfo":{"label":"PCI controller 0"}},disk]},
            "runtime.connectionState":"connected","runtime.powerState":"poweredOn",
            "effectiveRole":{"_value":[7]}});
        for (name, value) in changes {
            props[*name] = value.clone();
        }
        let set: Vec<_> = props
            .as_object()
            .unwrap()
            .iter()
            .map(|(name, val)| json!({"name":name,"op":"assign","val":val}))
            .collect();
        json!({"kind":"enter","obj":{"type":"VirtualMachine","value":id},"changeSet":set})
            .to_string()
    }

    fn device(value: Value) -> Value {
        let disk = json!({"deviceInfo":{"label":"Hard disk 1"},"capacityInKB":1024,
            "backing":{"fileName":"[ds] a/a.vmdk","diskMode":"persistent"}});
        json!({"_value":[disk, value]})
    }

    #[test]
    fn each_vmware_machine_that_cannot_be_copied_has_a_reason_and_a_step() {
        let roles = json!([
            {"roleId":7,"name":"Airgap","privilege":["System.Read","VApp.Export",
                "VirtualMachine.State.CreateSnapshot","VirtualMachine.State.RemoveSnapshot"]},
            {"roleId":8,"name":"Look","privilege":["System.Read","VApp.Export"]}
        ]);
        let hidden = json!({"obj":{"type":"VirtualMachine","value":"vm-9"},"changeSet":[],
            "missingSet":[{"path":"config","fault":{"fault":{"privilegeId":"System.Read"}}}]});
        let machines = [
            vm("vm-1", &[]),
            vm("vm-2", &[("config.firmware", json!("efi"))]),
            vm("vm-3", &[("effectiveRole", json!({"_value":[8]}))]),
            vm("vm-4", &[("config.hardware.device", device(json!({"deviceInfo":{"label":"Virtual TPM"}})))]),
            vm("vm-5", &[("config.hardware.device", device(json!({"deviceInfo":{"label":"CD/DVD drive 1"},"backing":{"fileName":"[ds] a.iso"}})))]),
            vm("vm-10", &[("config.hardware.device", device(json!({"deviceInfo":{"label":"Floppy drive 1"}})))]),
            vm("vm-11", &[("config.hardware.device", device(json!({"deviceInfo":{"label":"Serial port 1"}})))]),
            vm("vm-12", &[("config.hardware.device", device(json!({"deviceInfo":{"label":"PCI device 0"}})))]),
            vm("vm-6", &[("config.hardware.device", device(json!({"deviceInfo":{"label":"Hard disk 2"},"capacityInKB":1,"backing":{"fileName":"[ds] b.vmdk","diskMode":"independent_persistent"}})))]),
            vm("vm-7", &[("runtime.connectionState", json!("orphaned"))]),
            // A role that is not in the list says nothing about what it allows.
            vm("vm-8", &[("effectiveRole", json!({"_value":[99]}))]),
            hidden.to_string(),
        ]
        .join("\n");
        let reasons = vsphere_reasons(&machines, &roles.to_string(), "airgap@lab").unwrap();
        let reason = |id: &str| reasons.get(id).map_or("", |b| b.reason.as_str());
        assert_eq!((reason("vm-1"), reason("vm-8")), ("", ""));
        // UEFI is no obstacle over a connection made by login.
        assert_eq!(reason("vm-2"), "");
        assert!(reason("vm-3").ends_with(
            "It lacks VirtualMachine.State.CreateSnapshot, VirtualMachine.State.RemoveSnapshot."
        ));
        assert!(
            reasons["vm-3"]
                .fix
                .contains("give the user airgap@lab a role")
        );
        assert!(reason("vm-4").contains("TPM") && reasons["vm-4"].fix.contains("BitLocker"));
        // A drive or port that holds nothing of the machine is no obstacle, nor is a disc image.
        for id in ["vm-5", "vm-10", "vm-11"] {
            assert_eq!(reason(id), "", "{id}");
        }
        assert!(reason("vm-12").contains("passed-through"));
        assert!(reason("vm-6").contains("disks"));
        assert!(reason("vm-7").contains("cannot reach"));
        assert!(reason("vm-9").contains("System.Read"));
        assert!(reasons.values().all(|b| !b.fix.is_empty()));
    }

    #[test]
    fn the_end_of_a_password_is_told_with_its_day() {
        let base = crate::testdir::TempDir::new("connected-expiry");
        assert_eq!(expiry_in(&base, "sys-1a2b3c4d"), None);
        assert!(!expired(&base, i64::MAX));
        fs::write(base.join(EXPIRES), "2027-03-25").unwrap();
        let warning = expiry_in(&base, "sys-1a2b3c4d").unwrap();
        assert_eq!(warning.date, "2027-03-25");
        assert!(warning.text.contains("on 2027-03-25"));
        assert!(warning.text.contains("--account airgap-1a2b3c4d "));
        let day = crate::timefmt::epoch(2027, 3, 25, 0, 0, 0).unwrap();
        assert!(!expired(&base, day - 1) && expired(&base, day));
        fs::write(base.join(EXPIRES), "soon").unwrap();
        assert_eq!(expiry_in(&base, "sys-1a2b3c4d"), None);
    }

    #[test]
    fn a_system_is_connected_once() {
        let p = profile(&settings("vcenter")).unwrap();
        let mut s = Source::new("20261225T000000-ab1234", "sys-1a2b3c4d", "Lab", &p);
        s.instance = Some("one".into());
        let catalog = Catalog {
            sources: vec![s],
            ..Catalog::default()
        };
        let none = Profiles::new();
        let new = |platform: &str, address: &str, instance: Option<&str>| {
            is_new(&catalog, &none, platform, address, instance)
        };
        assert!(new("vcenter", "LAB.example", None).is_err());
        // The same vCenter by its other address.
        assert!(new("vcenter", "192.0.2.1", Some("one")).is_err());
        new("vcenter", "192.0.2.1", Some("two")).unwrap();
        new("vcenter", "192.0.2.1", None).unwrap();
        new("esxi", "lab.example", None).unwrap();
        // One that is only in the site file so far.
        let site = Profiles::from([("lab".to_string(), p)]);
        assert!(is_new(&Catalog::default(), &site, "vcenter", "lab.example", None).is_err());
    }

    #[test]
    fn nothing_about_a_connection_from_the_site_file_changes() {
        let site = json!({"platform":"vcenter","address":"vc.example","credential":"LAB",
            "ca_bundle":"/etc/airgap/ca.pem"});
        let p = profile(&site).unwrap();
        assert!(p.folder.is_none());
        // Nothing new is written into an inventory that has no connected system.
        let o = serde_json::to_value(Object::default()).unwrap();
        assert!(o.get("blocked").is_none());
    }
}
