use super::{Object, Platform};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

// The final row distinguishes a complete Docker result from a truncated stream.
const DOCKER_COMMAND: &str = r#"docker container ls --all --no-trunc --format '{"id":{{json .ID}},"name":{{json .Names}},"state":{{json .State}}}' && printf '%s\n' '{"complete":true}'"#;
const DOCKER_END: &str = r#"{"complete":true}"#;

// Keep both queries in one SSH request and check both exit statuses before writing stdout.
const PROXMOX_COMMAND: &str = r#"perl -MJSON::PP=decode_json,encode_json -e '
sub resources {
    my ($path, $types, @fields) = @_;
    open my $command, "-|", "/usr/bin/pvesh", "get", $path, "--output-format", "json"
        or die "cannot run pvesh\n";
    my $json = do { local $/; <$command> };
    close $command or die "pvesh failed\n";
    my $rows = decode_json($json);
    die "expected a pvesh resource list\n" unless ref($rows) eq "ARRAY";
    my @selected;
    for my $row (@$rows) {
        die "invalid pvesh resource\n"
            unless ref($row) eq "HASH" && defined($row->{type}) && !ref($row->{type});
        next unless $row->{type} =~ $types;
        push @selected, {map { $_ => $row->{$_} } @fields};
    }
    return \@selected;
}
my $status = resources("/cluster/status", qr/\A(?:node|cluster)\z/, qw(type name nodeid ip cluster-id));
my $members = [grep { $_->{type} eq "node" } @$status];
my %identities = map { $_->{"cluster-id"} => 1 } grep { defined($_->{"cluster-id"}) } @$status;
die "inconsistent Proxmox cluster identity\n" if keys(%identities) > 1;
my ($cluster_id) = keys %identities;
if (@ARGV && !defined($cluster_id)) {
    die "missing Proxmox cluster identity\n" unless @$status == 1 && @$members == 1;
    require Digest::SHA;
    open my $identity, "<", "/etc/machine-id" or die "cannot read standalone identity\n";
    my $id = <$identity>;
    close $identity or die "cannot read standalone identity\n";
    die "invalid standalone identity\n" unless defined($id) && $id =~ /\A([0-9a-f]{32})\s*\z/;
    $cluster_id = "standalone:" . Digest::SHA::hmac_sha256_hex($1, "airgap-proxmox-native-v1");
}
my $inventory = resources("/cluster/resources", qr/\A(?:node|qemu|lxc)\z/,
    qw(type node vmid name status maxcpu maxmem maxdisk uid));
print encode_json({cluster_id => $cluster_id, members => $members, resources => $inventory}), "\n";
'"#;

// Avoid shell-dependent variable expansion in the command passed to OpenSSH.
const HYPERV_COMMAND: &str = concat!(
    "powershell.exe -NoLogo -NoProfile -NonInteractive -Command \"",
    "Set-Variable ErrorActionPreference Stop; ",
    "Set-Variable InventoryOutput ([IO.StreamWriter]::new([Console]::OpenStandardOutput())); ",
    "(Get-Variable InventoryOutput -ValueOnly).Write((ConvertTo-Json -Compress -InputObject @(Get-VM | Select-Object ",
    "@{Name='Id';Expression={[string]((Get-Variable _ -ValueOnly).Id)}},",
    "Name,@{Name='State';Expression={[string]((Get-Variable _ -ValueOnly).State)}},",
    "ProcessorCount,MemoryStartup))); ",
    "(Get-Variable InventoryOutput -ValueOnly).Dispose()\"",
);

// Build the array inline. Windows PowerShell 5.1 wraps a Get-Variable array
// in a {value, Count} object when serializing the outer inventory record.
const HYPERV_NATIVE_COMMAND: &str = concat!(
    "powershell.exe -NoLogo -NoProfile -NonInteractive -Command \"",
    "Set-Variable ErrorActionPreference Stop; ",
    "Set-Variable HostIdentity ([string](Get-CimInstance -ClassName Win32_ComputerSystemProduct).UUID); ",
    "Set-Variable InventoryOutput ([IO.StreamWriter]::new([Console]::OpenStandardOutput())); ",
    "(Get-Variable InventoryOutput -ValueOnly).Write((ConvertTo-Json -Depth 5 -Compress -InputObject ",
    "@{Instance=(Get-Variable HostIdentity -ValueOnly); Machines=@(Get-VM | Select-Object ",
    "@{Name='Id';Expression={[string]((Get-Variable _ -ValueOnly).Id)}},",
    "Name,@{Name='State';Expression={[string]((Get-Variable _ -ValueOnly).State)}},",
    "ProcessorCount,MemoryStartup)})); ",
    "(Get-Variable InventoryOutput -ValueOnly).Dispose()\"",
);

pub(super) fn collect(
    kind: Platform,
    run: impl FnOnce(&str) -> Result<String, String>,
) -> Result<super::collect::Scan, String> {
    let objects = match kind {
        Platform::Docker => parse_docker(&run(DOCKER_COMMAND)?)?,
        Platform::Proxmox => return parse_proxmox(&run(PROXMOX_COMMAND)?),
        Platform::Hyperv => parse_hyperv(&run(HYPERV_COMMAND)?)?,
        Platform::Storage
        | Platform::Server
        | Platform::Vcenter
        | Platform::Esxi
        | Platform::Cloud
        | Platform::Tenant
        | Platform::Export => {
            return Err("platform has no SSH inventory collector here".into());
        }
    };
    Ok(super::collect::Scan {
        instance: None,
        objects,
        rule_inventory: None,
    })
}

#[derive(Deserialize)]
struct DockerRow {
    id: String,
    name: String,
    state: String,
}

pub(super) fn docker_with_identity(
    run: impl FnOnce(&str) -> Result<String, String>,
) -> Result<super::collect::Scan, String> {
    let command = format!("{DOCKER_COMMAND} && docker info --format '{{{{json .ID}}}}'");
    let output = run(&command)?;
    let (list, instance) = output
        .trim_end_matches('\n')
        .rsplit_once('\n')
        .ok_or("Docker did not report a daemon ID")?;
    let instance: String =
        serde_json::from_str(instance).map_err(|_| "Invalid Docker daemon ID")?;
    if !docker_daemon_id(&instance) {
        return Err("Invalid Docker daemon ID".into());
    }
    Ok(super::collect::Scan {
        instance: Some(instance),
        objects: parse_docker(list)?,
        rule_inventory: None,
    })
}

pub(super) fn docker_daemon_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-:".contains(&b))
}

pub(super) fn proxmox_with_identity(
    run: impl FnOnce(&str) -> Result<String, String>,
) -> Result<super::collect::Scan, String> {
    let scan = parse_proxmox(&run(&format!("{PROXMOX_COMMAND} native"))?)?;
    if scan.instance.is_none() {
        return Err("Native Proxmox inventory did not report a stable source identity".into());
    }
    Ok(scan)
}

fn parse_docker(output: &str) -> Result<Vec<Object>, String> {
    let mut rows = output.lines();
    if rows.next_back() != Some(DOCKER_END) {
        return Err("Docker inventory did not finish".into());
    }
    rows.map(|line| {
        let row: DockerRow =
            serde_json::from_str(line).map_err(|_| "invalid Docker inventory row")?;
        if row.id.len() != 64
            || !row.id.bytes().all(|byte| byte.is_ascii_hexdigit())
            || row.name.trim().is_empty()
            || row.state.trim().is_empty()
        {
            return Err("invalid Docker container ID, name or state".into());
        }
        Ok(Object {
            id: row.id.to_ascii_lowercase(),
            kind: "container".into(),
            name: row.name,
            state: Some(row.state),
            ..Object::default()
        })
    })
    .collect()
}

#[derive(Deserialize)]
struct ProxmoxInventory {
    cluster_id: Option<String>,
    members: Vec<ProxmoxMember>,
    resources: Vec<ProxmoxResource>,
}

#[derive(Deserialize)]
struct ProxmoxMember {
    name: String,
    nodeid: Option<u64>,
    ip: Option<String>,
}

#[derive(Deserialize)]
struct ProxmoxResource {
    #[serde(rename = "type")]
    kind: String,
    node: String,
    vmid: Option<u64>,
    name: Option<String>,
    status: Option<String>,
    maxcpu: Option<serde_json::Number>,
    maxmem: Option<u64>,
    maxdisk: Option<u64>,
    uid: Option<String>,
}

pub(super) fn parse_proxmox(output: &str) -> Result<super::collect::Scan, String> {
    let inventory: ProxmoxInventory =
        serde_json::from_str(output).map_err(|_| "invalid Proxmox inventory document")?;
    let mut members = BTreeMap::new();
    for member in &inventory.members {
        if member.name.trim().is_empty() || members.insert(member.name.as_str(), member).is_some() {
            return Err("invalid or duplicate Proxmox member name".into());
        }
    }
    if members.is_empty() {
        return Err("Proxmox inventory has no cluster members".into());
    }

    let mut nodes = BTreeSet::new();
    let mut objects = Vec::with_capacity(inventory.resources.len());
    for row in inventory.resources {
        let member = members
            .get(row.node.as_str())
            .ok_or("Proxmox resource refers to an unknown node")?;
        // Proxmox assigns ID 0 to a standalone node.
        let node_number = member
            .nodeid
            .or_else(|| (members.len() == 1).then_some(0))
            .ok_or("missing Proxmox cluster node ID")?;
        let node_id = format!("node:{node_number}");
        let mut object = Object {
            state: row.status,
            cpu: row.maxcpu.and_then(|count| count.as_u64()),
            memory_bytes: row.maxmem,
            disk_bytes: row.maxdisk,
            ..Object::default()
        };
        match row.kind.as_str() {
            "node" => {
                if !nodes.insert(node_number) {
                    return Err("duplicate Proxmox node ID".into());
                }
                object.id = node_id;
                object.kind = "node".into();
                object.name = row.node;
                object.address = member.ip.clone();
            }
            "qemu" | "lxc" => {
                let vmid = row
                    .vmid
                    .filter(|id| *id != 0)
                    .ok_or("missing Proxmox VMID")?;
                object.id = format!("{}:{vmid}", row.kind);
                object.kind = if row.kind == "qemu" {
                    "vm"
                } else {
                    "container"
                }
                .into();
                object.parent = Some(node_id);
                object.name = row
                    .name
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| vmid.to_string());
                object.identity = row.uid;
            }
            _ => return Err("unexpected Proxmox inventory resource type".into()),
        }
        objects.push(object);
    }

    if nodes.len() != members.len() {
        return Err("Proxmox membership and resource lists differ".into());
    }
    Ok(super::collect::Scan {
        instance: inventory.cluster_id,
        objects,
        rule_inventory: None,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct HypervVm {
    id: String,
    name: String,
    state: String,
    processor_count: Option<u64>,
    memory_startup: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct HypervInventory {
    instance: String,
    machines: Vec<HypervVm>,
}

pub(super) fn hyperv_with_identity(
    run: impl FnOnce(&str) -> Result<String, String>,
) -> Result<super::collect::Scan, String> {
    let output = run(HYPERV_NATIVE_COMMAND)?;
    let inventory: HypervInventory =
        serde_json::from_str(&output).map_err(|_| "invalid Hyper-V native inventory document")?;
    let instance = inventory.instance.to_ascii_lowercase();
    if !super::native::hyperv::guid(&instance) {
        return Err("The Hyper-V host does not report a usable SMBIOS UUID".into());
    }
    Ok(super::collect::Scan {
        instance: Some(instance),
        objects: hyperv_rows(inventory.machines)?,
        rule_inventory: None,
    })
}

fn parse_hyperv(output: &str) -> Result<Vec<Object>, String> {
    let rows = serde_json::from_str(output).map_err(|_| "invalid Hyper-V inventory document")?;
    hyperv_rows(rows)
}

fn hyperv_rows(rows: Vec<HypervVm>) -> Result<Vec<Object>, String> {
    rows.into_iter()
        .map(|row| {
            let id = row.id.to_ascii_lowercase();
            if !super::native::hyperv::guid(&id)
                || row.name.trim().is_empty()
                || row.state.trim().is_empty()
            {
                return Err("invalid Hyper-V VM ID, name or state".into());
            }
            Ok(Object {
                id: id.clone(),
                kind: "vm".into(),
                name: row.name,
                state: Some(row.state),
                cpu: row.processor_count,
                memory_bytes: row.memory_startup,
                identity: Some(id),
                ..Object::default()
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOCKER_ROWS: &str = r#"{"id":"a762a2b37a1d471490f9bc65acb3fd0e3254a28934ba59349fbd5b169e655f85","name":"store","state":"running"}
{"id":"9833437217a5b423e0b7bf3d83b2d1497fd9356a9bc86d44ed435df428943979","name":"old-store","state":"exited"}
{"complete":true}
"#;
    const PROXMOX_ROWS: &str = r#"{
        "members":[{"name":"pve-a","nodeid":1,"ip":"192.0.2.10"},{"name":"pve-b","nodeid":2,"ip":"192.0.2.11"}],
        "resources":[
            {"type":"qemu","node":"pve-a","vmid":100,"name":"storage","status":"running","maxcpu":4,"maxmem":4294967296,"maxdisk":34359738368},
            {"type":"lxc","node":"pve-b","vmid":101,"name":"jobs","status":"stopped","maxcpu":1.5,"maxmem":1073741824,"maxdisk":8589934592},
            {"type":"node","node":"pve-a","status":"online","maxcpu":16,"maxmem":34359738368,"maxdisk":549755813888},
            {"type":"node","node":"pve-b","status":"offline"},
            {"type":"qemu","node":"pve-b","vmid":102,"status":"unknown"}
        ]
    }"#;
    const HYPERV_ROWS: &str = r#"[
        {"Id":"61FAB13A-11B2-4DA4-BB60-F1E87512F2C3","Name":"Archive Démo","State":"Off","ProcessorCount":2,"MemoryStartup":2147483648},
        {"Id":"ec9cba23-538f-4a41-96d0-5921ff516bf1","Name":"Archive Démo","State":"Running","ProcessorCount":4,"MemoryStartup":4294967296}
    ]"#;

    #[test]
    fn docker_lists_stopped_containers_with_full_ids() {
        let objects = collect(Platform::Docker, |command| {
            assert_eq!(command, DOCKER_COMMAND);
            Ok(DOCKER_ROWS.into())
        })
        .unwrap()
        .objects;
        assert_eq!(objects.len(), 2);
        assert_eq!(objects[0].kind, "container");
        assert_eq!(objects[0].id.len(), 64);
        assert_eq!(objects[1].name, "old-store");
        assert_eq!(objects[1].state.as_deref(), Some("exited"));
        assert!(parse_docker(DOCKER_END).unwrap().is_empty());
        assert!(parse_docker("").is_err());
        assert!(parse_docker(DOCKER_ROWS.split(DOCKER_END).next().unwrap()).is_err());
        assert!(parse_docker(&DOCKER_ROWS.replace("9833437217a5", "9833437217")).is_err());
        assert!(parse_docker(&DOCKER_ROWS.replace(r#""name":"old-store""#, "broken")).is_err());
    }

    #[test]
    fn proxmox_links_guests_to_native_node_ids() {
        let objects = collect(Platform::Proxmox, |command| {
            assert_eq!(command, PROXMOX_COMMAND);
            Ok(PROXMOX_ROWS.into())
        })
        .unwrap()
        .objects;
        assert_eq!(objects.len(), 5);
        assert_eq!(objects[0].id, "qemu:100");
        assert_eq!(objects[0].kind, "vm");
        assert_eq!(objects[0].parent.as_deref(), Some("node:1"));
        assert_eq!(objects[0].cpu, Some(4));
        assert_eq!(objects[0].memory_bytes, Some(4294967296));
        assert_eq!(objects[1].id, "lxc:101");
        assert_eq!(objects[1].kind, "container");
        assert_eq!(objects[1].parent.as_deref(), Some("node:2"));
        assert_eq!(objects[1].state.as_deref(), Some("stopped"));
        assert_eq!(objects[1].cpu, None);
        assert_eq!(objects[2].id, "node:1");
        assert_eq!(objects[2].address.as_deref(), Some("192.0.2.10"));
        assert_eq!(objects[3].state.as_deref(), Some("offline"));
        assert_eq!(objects[4].name, "102");
        let migrated = parse_proxmox(&PROXMOX_ROWS.replace(
            r#""node":"pve-a","vmid":100"#,
            r#""node":"pve-b","vmid":100"#,
        ))
        .unwrap();
        let migrated = migrated.objects;
        assert_eq!(migrated[0].id, objects[0].id);
        assert_eq!(migrated[0].parent.as_deref(), Some("node:2"));
    }

    #[test]
    fn proxmox_pins_a_reported_cluster_and_checks_membership_before_any_action() {
        let rows = PROXMOX_ROWS.replacen('{', r#"{"cluster_id":"primary-cluster","#, 1);
        let scan = parse_proxmox(&rows).unwrap().validated().unwrap();
        assert_eq!(scan.instance.as_deref(), Some("primary-cluster"));
        let duplicate = rows.replace(r#""vmid":102"#, r#""vmid":100"#);
        assert!(parse_proxmox(&duplicate).unwrap().validated().is_err());
    }

    #[test]
    fn proxmox_distinguishes_a_host_without_guests_from_a_partial_listing() {
        let single = r#"{
            "members":[{"name":"pve","nodeid":0}],
            "resources":[{"type":"node","node":"pve","status":"unknown"}]
        }"#;
        assert_eq!(parse_proxmox(single).unwrap().objects[0].id, "node:0");
        let missing_id = single.replace(r#","nodeid":0"#, "");
        assert_eq!(parse_proxmox(&missing_id).unwrap().objects[0].id, "node:0");
        assert!(parse_proxmox(r#"{"members":[],"resources":[]}"#).is_err());
        assert!(
            parse_proxmox(
                &single.replace(r#"{"type":"node","node":"pve","status":"unknown"}"#, "")
            )
            .is_err()
        );
        assert!(
            parse_proxmox(&PROXMOX_ROWS.replace(r#""name":"pve-b""#, r#""name":"pve-c""#)).is_err()
        );
        assert!(parse_proxmox(&PROXMOX_ROWS.replace(r#""vmid":101"#, r#""vmid":"101""#)).is_err());
        assert!(parse_proxmox(&PROXMOX_ROWS.replace(r#""nodeid":2"#, r#""nodeid":1"#)).is_err());
        assert!(parse_proxmox(&PROXMOX_ROWS.replace(r#","nodeid":2"#, "")).is_err());
    }

    #[test]
    fn hyperv_lists_guests_by_guid_and_accepts_empty_arrays() {
        let objects = collect(Platform::Hyperv, |command| {
            assert_eq!(command, HYPERV_COMMAND);
            Ok(HYPERV_ROWS.into())
        })
        .unwrap()
        .objects;
        assert_eq!(objects.len(), 2);
        assert_eq!(objects[0].id, "61fab13a-11b2-4da4-bb60-f1e87512f2c3");
        assert_eq!(objects[0].kind, "vm");
        assert_eq!(objects[0].name, objects[1].name);
        assert_ne!(objects[0].id, objects[1].id);
        assert_eq!(objects[0].state.as_deref(), Some("Off"));
        assert_eq!(objects[0].cpu, Some(2));
        assert_eq!(objects[1].memory_bytes, Some(4294967296));
        assert!(parse_hyperv("[]\r\n").unwrap().is_empty());
        assert!(parse_hyperv("").is_err());
        assert!(parse_hyperv("null").is_err());
        assert!(parse_hyperv(&HYPERV_ROWS.replace("ec9cba23-", "")).is_err());
        assert!(
            parse_hyperv(&HYPERV_ROWS.replace(r#""State":"Running""#, r#""State":2"#)).is_err()
        );
    }

    #[test]
    fn every_provider_propagates_transport_failure() {
        for kind in [Platform::Docker, Platform::Proxmox, Platform::Hyperv] {
            assert!(matches!(
                collect(kind, |_| Err("SSH command failed".into())),
                Err(error) if error == "SSH command failed"
            ));
        }
    }
}
