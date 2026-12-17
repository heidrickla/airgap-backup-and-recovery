//! Restricted Proxmox actions for stopped copies, private drills and fenced promotion.
use super::*;
use serde::Serialize;
use std::{os::unix::process::ExitStatusExt, path::PathBuf};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(in crate::sources) enum Command {
    Site,
    Inspect { owner: Option<String> },
    InspectDrill { owner: String },
    Find { owner: String },
    CheckImport { owner: String, bytes: u64 },
    Import { owner: String, bytes: u64 },
    Fence { owner: Option<String> },
    Drill { owner: String },
    Stop { owner: String },
    Promote { owner: String },
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(in crate::sources) struct State {
    pub identity: String,
    pub running: bool,
    pub fenced: bool,
    pub isolated: bool,
}

fn tag(owner: &str) -> Res<String> {
    if !crate::validate::id_ok(owner) {
        return Err("Invalid replica operation identity".into());
    }
    Ok(format!("agrep-{}", owner.to_ascii_lowercase()))
}

fn tags(config: &Value) -> impl Iterator<Item = &str> {
    config["tags"]
        .as_str()
        .unwrap_or_default()
        .split(';')
        .filter(|v| !v.is_empty())
}

fn has_owner(config: &Value, owner: Option<&str>) -> Res<bool> {
    let owned: Vec<_> = tags(config).filter(|v| v.starts_with("agrep-")).collect();
    match owner {
        Some(id) => Ok(owned == [tag(id)?]),
        None => Ok(owned.is_empty()),
    }
}

fn disabled(config: &Value) -> bool {
    matches!(config["onboot"], Value::Null | Value::Bool(false))
        || config["onboot"].as_u64() == Some(0)
}

fn net(config: &Value) -> Res<&str> {
    let value = config["net0"]
        .as_str()
        .ok_or("Replication requires one bridged NIC at net0")?;
    let mut bridges = value
        .split(',')
        .filter_map(|part| part.strip_prefix("bridge="));
    let valid = bridges.next().is_some_and(super::super::super::key)
        && bridges.next().is_none()
        && config.as_object().is_some_and(|fields| {
            fields
                .keys()
                .all(|key| key == "net0" || !numbered(key, "net"))
        })
        && !value
            .split(',')
            .any(|part| part.starts_with("tag=") || part.starts_with("trunks="));
    if !valid {
        return Err(
            "Replication requires exactly one bridged NIC without a VLAN tag or trunk".into(),
        );
    }
    Ok(value)
}

fn mapped_net(config: &Value, bridge: Option<&str>, down: bool) -> Res<String> {
    let mut fields: Vec<_> = net(config)?
        .split(',')
        .filter(|part| {
            !part.starts_with("link_down=") && (bridge.is_none() || !part.starts_with("bridge="))
        })
        .map(str::to_owned)
        .collect();
    if let Some(bridge) = bridge {
        fields.push(format!("bridge={bridge}"));
    }
    fields.push(format!("link_down={}", u8::from(down)));
    Ok(fields.join(","))
}

fn unmanaged(guest: &Guest<'_>, get: &impl Fn(&str, &[&str]) -> Res<Value>) -> Res<()> {
    let id = format!("vm:{}", guest.id);
    let resources = get("/cluster/ha/resources", &[])?;
    if resources
        .as_array()
        .is_none_or(|rows| rows.iter().any(|v| v["sid"] == id))
    {
        return Err("Remove the VM from Proxmox HA before using Airgap replication".into());
    }
    Ok(())
}

fn observe(
    guest: &Guest<'_>,
    uid: Option<&str>,
    owner: Option<&str>,
    imported: bool,
    no_nic_ok: bool,
    get: &impl Fn(&str, &[&str]) -> Res<Value>,
) -> Res<(State, Value)> {
    unmanaged(guest, get)?;
    let status = get(&guest.path("status/current"), &[])?;
    let identity = status["uid"]
        .as_str()
        .filter(|v| valid_uid(v) && uid.is_none_or(|uid| *v == uid))
        .ok_or("The VM identity changed")?;
    let running = match status["status"].as_str() {
        Some("running") if status["qmpstatus"] == "running" => true,
        Some("stopped") => false,
        _ => return Err("The VM has an unsupported or transitional power state".into()),
    };
    let pending = get(&guest.path("pending"), &[])?;
    if pending.as_array().is_none_or(|rows| {
        rows.iter().any(|v| {
            !v["pending"].is_null()
                || v["delete"].as_u64().is_some_and(|v| v != 0)
                || v["delete"] == true
        })
    }) {
        return Err(
            "Apply or clear the VM's pending Proxmox configuration before continuing".into(),
        );
    }
    let config = get(&guest.path("config"), &["--current", "1"])?;
    if (!imported && !has_owner(&config, owner)?)
        || !disabled(&config)
        || !config["cicustom"].is_null()
    {
        return Err("The VM ownership marker or disabled autostart could not be confirmed".into());
    }
    let fenced = config["lock"] == "migrate";
    let mut protection_config = config.clone();
    if fenced && !running {
        protection_config
            .as_object_mut()
            .ok_or("Missing Proxmox VM config")?
            .remove("lock");
    }
    protection(Kind::Qemu, &protection_config)?;
    let fields = config.as_object().ok_or("Missing Proxmox configuration")?;
    if fields.iter().any(|(name, value)| {
        name.starts_with("virtiofs")
            || name.starts_with("ivshmem")
            || numbered(name, "parallel")
            || (numbered(name, "serial") && value != "socket")
    }) {
        return Err("The VM has a host device or shared host filesystem".into());
    }
    let no_nic = fields.keys().all(|key| !numbered(key, "net"));
    let isolated = if no_nic && no_nic_ok {
        true
    } else {
        option(net(&config)?, "link_down", "1")
    };
    Ok((
        State {
            identity: identity.into(),
            running,
            fenced,
            isolated,
        },
        config,
    ))
}

fn set(guest: &Guest<'_>, config: &Value, args: &[&str]) -> Res<()> {
    let digest = config["digest"]
        .as_str()
        .filter(|v| v.len() == 40 && v.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("Proxmox did not provide a configuration digest")?;
    wire::run(
        wire::provider_command(QM, "1m")
            .args(["set", guest.id, "--digest", digest])
            .args(args),
    )
}

fn bridge_available(node: &str, bridge: &str) -> Res<()> {
    let available = get(&format!("/nodes/{node}/network"), &[])?;
    if available.as_array().is_none_or(|rows| {
        !rows.iter().any(|row| {
            row["iface"] == bridge
                && matches!(row["type"].as_str(), Some("bridge" | "OVSBridge"))
                && (row["active"] == true || row["active"].as_u64() == Some(1))
        })
    }) {
        return Err("The configured replica bridge is unavailable on this node".into());
    }
    Ok(())
}

pub(super) fn site_lock(spool: &Path) -> Res<OperationLock> {
    operation_lock(
        &spool.join(".replication.lock"),
        "The Proxmox node is running another replica operation",
    )
}

pub(super) fn check_stopped(guest: &Guest<'_>, subject: &Subject, owner: &str) -> Res<()> {
    let (state, _) = observe(
        guest,
        Some(&subject.identity),
        Some(owner),
        false,
        false,
        &get,
    )?;
    if guest.kind != Kind::Qemu || state.running || !state.isolated || state.fenced {
        return Err(
            "Final capture requires the owned, stopped, isolated and unlocked QEMU VM".into(),
        );
    }
    Ok(())
}

fn find(guest: &Guest<'_>, source_uid: &str, owner: &str) -> Res<Option<State>> {
    tag(owner)?;
    unmanaged(guest, &get)?;
    let rows = get("/cluster/resources", &["--type", "vm"])?;
    let vmid = guest
        .id
        .parse::<u64>()
        .map_err(|_| "Invalid replica VMID")?;
    let Some(row) = rows
        .as_array()
        .ok_or("Cannot list existing VMIDs")?
        .iter()
        .find(|row| row["vmid"].as_u64() == Some(vmid))
    else {
        free_guest_id(guest, &get)?;
        return Ok(None);
    };
    if row["node"] != guest.node || row["type"] != "qemu" {
        return Err("The replica VMID is already taken on the target cluster".into());
    }
    let (state, _) = observe(guest, None, Some(owner), false, false, &get).map_err(
        |_| "The replica VMID contains an unconfirmed copy. Inspect Proxmox before retrying.",
    )?;
    if state.identity == source_uid || state.running || state.fenced || !state.isolated {
        return Err("The VMID does not hold the requested stopped and isolated replica".into());
    }
    Ok(Some(state))
}

fn archive_config(path: &Path) -> Res<()> {
    // Staging is outside Proxmox storage. pvesm extractconfig expects a volume ID.
    let mut decode = wire::provider_command(ZSTD, "30s");
    decode.args(["-q", "-d", "-c"]).arg(path);
    let mut config = wire::provider_command(VMA, "30s");
    config.args(["config", "-"]);
    read_config(decode, config)
}

fn read_config(mut decode: std::process::Command, mut config: std::process::Command) -> Res<()> {
    let mut child = decode
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| "Cannot start Proxmox replica archive decoder")?;
    let output = wire::text(
        config.stdin(child.stdout.take().expect("piped decoder")),
        128 << 10,
    );
    drop(config);
    let status = child
        .wait()
        .map_err(|_| "Cannot wait for Proxmox replica archive decoder")?;
    let output = output.map_err(|_| "Cannot read the Proxmox replica archive configuration")?;
    // vma config closes its input after the header. zstd reports a broken
    // output pipe as write error 70 or SIGPIPE. qmrestore reads the full stream.
    if !status.success() && status.code() != Some(70) && status.signal() != Some(libc::SIGPIPE) {
        return Err("Cannot decompress the Proxmox replica archive configuration".into());
    }
    let config = std::str::from_utf8(&output)
        .map_err(|_| "The replica archive has invalid configuration")?;
    check_archive_config(config)
}

fn check_archive_config(config: &str) -> Res<()> {
    let mut values = serde_json::Map::new();
    for line in config.lines().take_while(|line| !line.starts_with('[')) {
        if let Some((name, value)) = line.split_once(':') {
            values.insert(name.into(), Value::String(value.trim().into()));
        }
    }
    let values = Value::Object(values);
    if values["onboot"].as_str().is_some_and(|v| v != "0") || !values["cicustom"].is_null() {
        return Err(
            "The recovery point contains autostart or external cloud-init configuration".into(),
        );
    }
    net(&values)?;
    Ok(())
}

struct Import<'a> {
    owner: &'a str,
    storage: &'a str,
    bytes: u64,
}

fn accept_archive(
    stage: &Stage,
    guest: &Guest<'_>,
    bytes: u64,
    input: &mut dyn Read,
) -> Res<PathBuf> {
    // A standard archive filename lets qmrestore select the VMA reader.
    let path = stage.path().join(format!(
        "vzdump-qemu-{}-2000_01_01-00_00_00.vma.zst",
        guest.id
    ));
    wire::accept_bundle(stage, &path, bytes, input)?;
    Ok(path)
}

fn import(
    spool: &Path,
    guest: &Guest<'_>,
    source_uid: &str,
    requested: Import<'_>,
    input: &mut dyn Read,
) -> Res<State> {
    let Import {
        owner,
        storage,
        bytes,
    } = requested;
    let owner_tag = tag(owner)?;
    let stage = Stage::new(spool)?;
    let path = accept_archive(&stage, guest, bytes, input)?;
    if let Some(state) = find(guest, source_uid, owner)? {
        return Ok(state);
    }
    archive_config(&path)?;
    let (tool, args) = guest.restore_args(
        path.to_str().ok_or("Invalid replica archive path")?,
        storage,
    );
    wire::run(wire::provider_command(tool, "4h").args(args))?;
    let uid = isolate(guest, source_uid)?;
    let (state, config) = observe(guest, Some(&uid), None, true, false, &get)?;
    if state.running || !state.isolated || state.fenced {
        return Err("The restored copy changed during replica creation".into());
    }
    let marked = tags(&config)
        .filter(|v| !v.starts_with("agrep-"))
        .chain(std::iter::once(owner_tag.as_str()))
        .collect::<Vec<_>>()
        .join(";");
    set(guest, &config, &["--tags", &marked])?;
    find(guest, source_uid, owner)?.ok_or("The replica disappeared after restore".into())
}

fn control(guest: &Guest<'_>, uid: &str, bridge: &str, command: Command) -> Res<State> {
    let owner = match &command {
        Command::Inspect { owner } | Command::Fence { owner } => owner.as_deref(),
        Command::InspectDrill { owner }
        | Command::Drill { owner }
        | Command::Stop { owner }
        | Command::Promote { owner } => Some(owner.as_str()),
        _ => return Err("Invalid replica control operation".into()),
    };
    let no_nic_ok = matches!(
        command,
        Command::InspectDrill { .. } | Command::Drill { .. } | Command::Stop { .. }
    );
    let check = || observe(guest, Some(uid), owner, false, no_nic_ok, &get);
    let (state, config) = check()?;
    match command {
        Command::Inspect { .. } => return Ok(state),
        Command::InspectDrill { .. } if drill_readback(&state, &config) => {
            return Ok(state);
        }
        Command::Fence { .. } if !state.running => {
            if !state.isolated && !state.fenced {
                set(
                    guest,
                    &config,
                    &["--net0", &mapped_net(&config, None, true)?],
                )?;
            }
            let (current, config) = check()?;
            if !current.running && current.isolated {
                if !current.fenced {
                    set(guest, &config, &["--lock", "migrate", "--onboot", "0"])?;
                }
                let (after, _) = check()?;
                if after.fenced && after.isolated && !after.running {
                    return Ok(after);
                }
            }
        }
        Command::Drill { .. } if state.isolated && !state.fenced => {
            if !state.running {
                if !config["net0"].is_null() {
                    set(guest, &config, &["--delete", "net0"])?;
                }
                let (before, config) = check()?;
                if before.running || !before.isolated || !config["net0"].is_null() {
                    return Err("The drill must have no network adapter before startup".into());
                }
                wire::run(wire::provider_command(QM, "2m").args(["start", guest.id]))?;
            }
            let (after, config) = check()?;
            if after.running && drill_readback(&after, &config) {
                return Ok(after);
            }
        }
        Command::Stop { .. } if !state.fenced => {
            if !state.isolated {
                set(
                    guest,
                    &config,
                    &["--net0", &mapped_net(&config, None, true)?],
                )?;
            }
            let (current, _) = check()?;
            if !current.isolated {
                return Err("The replica network did not disconnect".into());
            }
            if current.running {
                wire::run(wire::provider_command(QM, "6m").args([
                    "shutdown",
                    guest.id,
                    "--timeout",
                    "300",
                    "--forceStop",
                    "0",
                ]))?;
            }
            let (after, _) = check()?;
            if !after.running && after.isolated && !after.fenced {
                return Ok(after);
            }
        }
        Command::Promote { .. } if !state.fenced => {
            bridge_available(guest.node, bridge)?;
            if !state.running {
                set(
                    guest,
                    &config,
                    &["--net0", &mapped_net(&config, Some(bridge), false)?],
                )?;
                wire::run(wire::provider_command(QM, "2m").args(["start", guest.id]))?;
            }
            let (after, config) = check()?;
            if after.running
                && !after.isolated
                && !after.fenced
                && option(net(&config)?, "bridge", bridge)
            {
                return Ok(after);
            }
        }
        _ => {}
    }
    Err("Proxmox did not confirm the requested replica power, fence or network state".into())
}

fn drill_readback(state: &State, config: &Value) -> bool {
    state.isolated && !state.fenced && (!state.running || config["net0"].is_null())
}

pub(super) struct Request {
    pub bridge: String,
    pub storage: String,
    pub command: Command,
}

pub(super) fn receive(
    spool: &Path,
    allowed_storage: Option<&str>,
    bridge: Option<&str>,
    node: &str,
    subject: &Subject,
    request: Request,
    input: &mut dyn Read,
) -> Res<Reply> {
    let Request {
        bridge: expected_bridge,
        storage,
        command,
    } = request;
    let bridge = bridge
        .filter(|v| *v == expected_bridge && super::super::super::key(v))
        .ok_or("The Proxmox key is not enabled for the pinned replica bridge")?;
    if Some(storage.as_str()) != allowed_storage || !super::super::super::key(&storage) {
        return Err("The Proxmox key is not enabled for the pinned replica storage".into());
    }
    let guest = bind(subject, node, &get)?;
    if guest.kind != Kind::Qemu {
        return Err("Replica actions require a Proxmox QEMU VM".into());
    }
    let _lock = site_lock(spool)?;
    match command {
        Command::CheckImport { owner, bytes } => {
            let stage = Stage::new(spool)?;
            let archive = accept_archive(&stage, &guest, bytes, input)?;
            if find(&guest, &subject.identity, &owner)?.is_some() {
                return Err("The dry run requires an unused recovery slot".into());
            }
            archive_config(&archive)?;
            Ok(Reply::ReplicaImportChecked)
        }
        Command::Import { owner, bytes } => import(
            spool,
            &guest,
            &subject.identity,
            Import {
                owner: &owner,
                storage: &storage,
                bytes,
            },
            input,
        )
        .map(|guest| Reply::Replica { guest: Some(guest) }),
        command => {
            wire::no_extra(input)?;
            let guest = match command {
                Command::Site => {
                    bridge_available(node, bridge)?;
                    None
                }
                Command::Find { owner } => find(&guest, &subject.identity, &owner)?,
                control_command => {
                    Some(control(&guest, &subject.identity, bridge, control_command)?)
                }
            };
            Ok(Reply::Replica { guest })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cleanroom_drill_readback_requires_no_nic_on_a_running_proxmox_copy() {
        let mut state = State {
            identity: "recovery".into(),
            running: true,
            fenced: false,
            isolated: true,
        };
        let disconnected = json!({"net0":"virtio=BC:24:11:01:02:03,bridge=vmbr0,link_down=1"});
        let no_nic = json!({});
        assert!(!drill_readback(&state, &disconnected));
        assert!(drill_readback(&state, &no_nic));
        state.fenced = true;
        assert!(!drill_readback(&state, &no_nic));
        state.fenced = false;
        state.running = false;
        assert!(drill_readback(&state, &disconnected));
    }

    #[test]
    fn cleanroom_and_replication_check_only_a_complete_successful_vma_header() -> Res<()> {
        fn pipe(script: &str, reader: &str) -> Res<()> {
            let mut decoder = wire::provider_command("/bin/sh", "3s");
            decoder.args(["-c", script]);
            let mut config = wire::provider_command("/bin/sh", "3s");
            config.args(["-c", reader]);
            read_config(decoder, config)
        }
        let net = "echo 'net0: virtio=BC:24:11:01:02:03,bridge=vmbr1'";
        pipe(net, "cat")?;
        pipe(&format!("{net}; exit 70"), "cat")?;
        pipe(&format!("{net}; kill -PIPE $$"), "cat")?;
        for code in [1, 69, 71, 124] {
            assert!(pipe(&format!("{net}; exit {code}"), "cat").is_err());
        }
        assert!(pipe(net, "cat; exit 1").is_err());
        assert!(pipe("exit 70", "cat").is_err());
        assert!(pipe(&format!("{net}; echo 'onboot: 1'"), "cat").is_err());
        assert!(pipe(&format!("{net}; printf '\\377'"), "cat").is_err());
        assert!(pipe(&format!("{net}; head -c 131072 /dev/zero"), "cat").is_err());
        Ok(())
    }

    #[test]
    fn cleanroom_and_replication_refuse_incompatible_historical_archives() -> Res<()> {
        let nc = "net0: virtio=BC:24:11:01:02:03,bridge=vmbr1,firewall=1\n";
        check_archive_config(nc)?;
        check_archive_config(&format!("onboot: 0\n{nc}"))?;
        for invalid in [
            format!("onboot: 1\n{nc}"),
            format!("cicustom: user=local:snippets/user.yml\n{nc}"),
            format!("{nc}net1: virtio=BC:24:11:01:02:04,bridge=vmbr2\n"),
            format!("{},tag=20\n", nc.trim()),
            nc.replace("vmbr1", ""),
        ] {
            assert!(check_archive_config(&invalid).is_err(), "{invalid}");
        }
        Ok(())
    }

    #[test]
    fn proxmox_fixture_preserves_nic_properties_and_fails_closed_on_ha_and_pending_config()
    -> Res<()> {
        let guest = Guest {
            kind: Kind::Qemu,
            id: "210",
            node: "pve-west",
        };
        let uid = "a1b2c3d4e5f6a7b8c9d0";
        let owner = "20261214T030000-aaaaaa";
        let config = json!({
            "digest":"e".repeat(40),"onboot":0,"net0":"virtio=BC:24:11:01:02:03,bridge=vmbr0,firewall=1,link_down=1,mtu=1400",
            "tags":format!("tenant;{}",tag(owner)?),
            "scsi0":"local-lvm:vm-210-disk-0,cache=writeback,iothread=1,size=32G",
            "lock":"migrate"
        });
        let status = json!({"status":"stopped","qmpstatus":"stopped","uid":uid});
        let fixture = |ha: Value, pending: Value, current: Value, config: Value| {
            move |route: &str, args: &[&str]| match route {
                "/cluster/ha/resources" => Ok(ha.clone()),
                "/nodes/pve-west/qemu/210/status/current" => Ok(current.clone()),
                "/nodes/pve-west/qemu/210/pending" => Ok(pending.clone()),
                "/nodes/pve-west/qemu/210/config" if args == ["--current", "1"] => {
                    Ok(config.clone())
                }
                _ => Err("Unexpected PVE fixture request".into()),
            }
        };
        let valid = fixture(
            json!([]),
            json!([{"key":"memory","value":"8192"}]),
            status.clone(),
            config.clone(),
        );
        let (state, _) = observe(&guest, Some(uid), Some(owner), false, false, &valid)?;
        assert_eq!(
            state,
            State {
                identity: uid.into(),
                running: false,
                fenced: true,
                isolated: true
            }
        );
        assert_eq!(
            mapped_net(&config, Some("vmbr7"), false)?,
            "virtio=BC:24:11:01:02:03,firewall=1,mtu=1400,bridge=vmbr7,link_down=0"
        );
        assert!(observe(&guest, Some(uid), None, false, false, &valid).is_err());
        assert!(
            observe(
                &guest,
                Some("aaaaaaaaaaaaaaaaaaaa"),
                Some(owner),
                false,
                false,
                &valid
            )
            .is_err()
        );
        for (ha, pending, state) in [
            (
                json!([{"sid":"vm:210","state":"disabled"}]),
                json!([]),
                status.clone(),
            ),
            (
                json!([]),
                json!([{"key":"net0","value":"disconnected","pending":"connected"}]),
                status.clone(),
            ),
            (json!([]), json!([{"key":"net0","delete":1}]), status),
            (
                json!([]),
                json!([]),
                json!({"status":"running","qmpstatus":"paused","uid":uid}),
            ),
            (
                json!([]),
                json!([]),
                json!({"status":"running","qmpstatus":"running","uid":uid}),
            ),
        ] {
            assert!(
                observe(
                    &guest,
                    Some(uid),
                    Some(owner),
                    false,
                    false,
                    &fixture(ha, pending, state, config.clone())
                )
                .is_err()
            );
        }
        Ok(())
    }
}
