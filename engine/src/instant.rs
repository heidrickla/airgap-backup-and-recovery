//! Instant recovery: a VM runs straight from a mounted snapshot. The snapshot's mount is
//! exported read-only over NFS to one ESXi host, which mounts it as datastore
//! `airgap-instant-<vm>`. A second export, read-write, is `<SCRATCH_DIR>/<vm>` on the backups
//! VM's own scratch disk, mounted as `airgap-scratch-<vm>`: the new VM `zz-instant-<vm>` lives
//! there, and each raw image is the parent of a linked child disk there, so every write lands
//! on scratch and the backup stays untouched. The host's datastores hold nothing until the VM
//! is kept, and `finish` can move it onto any of them, a host's only one included. The parent
//! is the `diskN.vmdk` descriptor the mount serves beside `diskN.raw` (ESXi will not open an
//! extent named from another datastore), and the child is added by ReconfigVM with its file on
//! scratch (govc's `-link` would put it beside the parent, on the read-only datastore). The
//! VM's NIC is on `airgap-isolated` and it powers on only through the isolation guard.
//! `instant-teardown` undoes every step.

use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::json;

use crate::bootcheck::{HostDs, candidate_hosts, hardware, host_datastores, latest};
use crate::govc::Govc;
use crate::isolation::guarded_power_on;
use crate::mount::mount;
use crate::paths::{INSTANT_PREFIX, ISOLATED_PG, SCRATCH_DIR, STATE_DIR, valid_vm_name};
use crate::util::{Res, capture, checked, log, rfc3339, unix_now, update_json};

pub fn ds_name(vm: &str) -> String {
    format!("airgap-instant-{vm}")
}

/// The ESXi host's management address from its inventory path (`.../192.0.2.14`).
pub fn host_ip(host_path: &str) -> Res<String> {
    let last = host_path.rsplit('/').next().unwrap_or("");
    let ok = last.split('.').count() == 4 && last.split('.').all(|o| o.parse::<u8>().is_ok());
    if ok {
        Ok(last.to_string())
    } else {
        Err(format!("cannot read an IPv4 address from host {host_path}"))
    }
}

/// `exportfs` options: read-only, root kept as root so the root-only FUSE mount answers, and a
/// fixed fsid per export since a FUSE file system has no device number knfsd can use.
pub fn export_opts(fsid: u32) -> String {
    format!("ro,no_root_squash,no_subtree_check,sync,fsid={fsid}")
}

pub fn scratch_ds_name(vm: &str) -> String {
    format!("airgap-scratch-{vm}")
}

/// `exportfs` options for a VM's scratch folder: read-write, root kept as root since ESXi
/// writes as root over NFS v3; a real ext4 file system, so no fsid.
pub const SCRATCH_OPTS: &str = "rw,no_root_squash,no_subtree_check,sync";

pub fn scratch_dir(vm: &str) -> String {
    format!("{SCRATCH_DIR}/{vm}")
}

/// Free space a VM's scratch folder needs before its children are created there.
const SCRATCH_ROOM: u64 = 20 << 30;

/// The scratch file system is its own disk, never the root file system, and has room; the VM's
/// folder starts empty.
fn scratch_ready(vm: &str) -> Res<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = |p: &str| fs::metadata(p).map_err(|e| format!("{p}: {e}"));
    if meta(SCRATCH_DIR)?.dev() == meta("/")?.dev() {
        return Err(format!(
            "{SCRATCH_DIR} is not mounted; instant recovery writes only to the scratch disk"
        ));
    }
    let free = free_bytes(SCRATCH_DIR)?;
    if free < SCRATCH_ROOM {
        return Err(format!(
            "{SCRATCH_DIR} has {} GB free; {} GB needed",
            crate::util::gb(free),
            crate::util::gb(SCRATCH_ROOM)
        ));
    }
    let dir = scratch_dir(vm);
    if Path::new(&dir).exists() {
        fs::remove_dir_all(&dir).map_err(|e| format!("{dir}: {e}"))?;
    }
    fs::create_dir(&dir).map_err(|e| format!("{dir}: {e}"))?;
    Ok(dir)
}

fn free_bytes(path: &str) -> Res<u64> {
    let c = std::ffi::CString::new(path).map_err(|e| e.to_string())?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: a valid C string and a zeroed statvfs the call fills.
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return Err(format!(
            "statvfs {path}: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(s.f_bavail as u64 * s.f_frsize as u64)
}

/// A stable fsid for an export path, kept clear of small numbers.
pub fn fsid_of(path: &str) -> u32 {
    let mut h: u32 = 2_166_136_261;
    for b in path.bytes() {
        h = (h ^ u32::from(b)).wrapping_mul(16_777_619);
    }
    100_000 + h % 1_000_000_000
}

/// Statuses in which an instant VM is in hand: no second one starts and `cleanup` leaves it.
const ACTIVE: [&str; 3] = ["starting", "running", "keeping"];

pub fn active_status(st: &serde_json::Value, vm: &str) -> Option<String> {
    let s = st["vms"][vm]["status"].as_str()?;
    ACTIVE.contains(&s).then(|| s.to_string())
}

pub fn start(vm: &str, which: &str, host: Option<&str>) -> Res<()> {
    if !valid_vm_name(vm) {
        return Err(format!("bad VM name {vm:?}"));
    }
    // A journaled job: what a dead job left is reconciled first. Instant start journals nothing
    // itself, so the job's end removes nothing of the instant VM.
    let _job = crate::journal::job("instant", None)?;
    if let Some(s) = active_status(&read_state()?, vm) {
        return Err(format!(
            "the instant VM of {vm} is {s}; keep it or stop it first"
        ));
    }
    let g = Govc::from_creds()?;
    let name = format!("{INSTANT_PREFIX}{vm}");
    if g.vm_info(&name)?.is_some() {
        return Err(format!("{name} exists; stop it first"));
    }
    match start_locked(&g, vm, which, host) {
        Ok(()) => Ok(()),
        // Undone only when this start recorded what it made.
        // An unreadable instant.json undoes nothing: the record of what was made cannot be read.
        Err(e)
            if read_state()
                .ok()
                .and_then(|st| active_status(&st, vm))
                .as_deref()
                == Some("starting") =>
        {
            log(&format!("{vm}: instant start failed, undoing it: {e}"));
            match teardown_locked(&g, vm) {
                Ok(()) => Err(format!("{e}; every step was undone")),
                Err(u) => Err(format!("{e}; undoing it also failed: {u}")),
            }
        }
        Err(e) => Err(e),
    }
}

fn start_locked(g: &Govc, vm: &str, which: &str, want: Option<&str>) -> Res<()> {
    // The NFS server of the instant VM's datastores: the backups VM as the ESXi hosts reach it.
    let nfs = crate::site::backups_vm_address()?;
    let repo = crate::store::open_default()?;
    let snap_name = if which == "latest" {
        latest(&repo, vm)?
    } else {
        crate::mount::resolve(&repo, vm, which)?
    };
    let snap = repo.load_snapshot(&snap_name)?;
    drop(repo);
    let run = snap.run.clone();
    let hw = hardware(&snap.meta)?;
    let (host, free) = pick_host(candidate_hosts(g)?, want)?;
    if free < hw.memory_mb + 8192 {
        return Err(format!(
            "{host} has {free} MB free; {} MB needed",
            hw.memory_mb + 8192
        ));
    }
    let client = host_ip(&host)?;
    let name = format!("{INSTANT_PREFIX}{vm}");
    let (ds, sds, scratch) = (ds_name(vm), scratch_ds_name(vm), scratch_dir(vm));
    let dir = crate::mount::dir_of(vm, &run)
        .to_string_lossy()
        .into_owned();
    let was_mounted = crate::mount::is_mounted(Path::new(&dir));
    let exports = vec![format!("{client}:{dir}"), format!("{client}:{scratch}")];
    // Recorded before anything is made, so a failure at any step can be undone from the record.
    set_state(
        vm,
        json!({"status": "starting", "run": run, "host": host, "datastore": sds, "vm": name,
               "since": rfc3339(unix_now()), "exports": exports,
               "datastores": [ds, sds], "mounted_here": !was_mounted}),
    )?;
    let mounted = mount(vm, &run)?.to_string_lossy().into_owned();
    if mounted != dir {
        return Err(format!("the snapshot mounted at {mounted}, not {dir}"));
    }
    for d in &hw.disks {
        let p = Path::new(&dir).join(format!("{}.vmdk", d.part));
        if !p.exists() {
            return Err(format!(
                "{} is missing; the mount serves a descriptor beside each raw disk",
                p.display()
            ));
        }
    }
    scratch_ready(vm)?;
    checked(
        Command::new("exportfs").args(["-o", &export_opts(fsid_of(&dir)), &exports[0]]),
        "exportfs",
    )?;
    checked(
        Command::new("exportfs").args(["-o", SCRATCH_OPTS, &exports[1]]),
        "exportfs scratch",
    )?;
    log(&format!(
        "{vm}: NFS datastores {ds} <- {nfs}:{dir} and {sds} <- {nfs}:{scratch} on {host}"
    ));
    nfs_datastore(g, &nfs, &host, &ds, &dir, "readOnly")?;
    nfs_datastore(g, &nfs, &host, &sds, &scratch, "readWrite")?;
    let mut args = vec![
        "vm.create".to_string(),
        "-on=false".into(),
        format!("-host={host}"),
        format!("-ds={sds}"),
        format!("-g={}", hw.guest_id),
        format!("-c={}", hw.cpus),
        format!("-m={}", hw.memory_mb),
        format!("-firmware={}", hw.firmware),
        format!("-disk.controller={}", hw.controller),
        format!("-net={ISOLATED_PG}"),
        format!("-net.adapter={}", hw.nic_adapter),
        name.clone(),
    ];
    args.retain(|a| !a.is_empty());
    g.run(
        &args.iter().map(String::as_str).collect::<Vec<_>>(),
        "vm.create",
    )?;
    // Each disk a linked child on scratch, its parent the descriptor on the read-only datastore.
    let info = g.vm_info(&name)?.ok_or("the new VM is not listed")?;
    let moref = info["self"]["value"]
        .as_str()
        .ok_or("the new VM has no reference")?
        .to_string();
    let ctrl = controller_key(&info, &hw.controller)?;
    let vc = crate::vadp::Vc::login()?;
    for (i, d) in hw.disks.iter().enumerate() {
        let task = vc.add_child_disk(
            &moref,
            &crate::vadp::ChildDisk {
                child_ds: sds.clone(),
                parent: format!("[{ds}] {}.vmdk", d.part),
                controller_key: ctrl,
                unit: unit_number(&hw.controller, i)?,
                capacity_kb: d.capacity / 1024,
            },
        )?;
        wait_task(g, &task, &format!("adding {} as a linked disk", d.part))?;
    }
    guarded_power_on(g, &name)?;
    patch_state(vm, |r| r["status"] = json!("running"))?;
    log(&format!(
        "{vm}: {name} running from run {run} on {host}, isolated"
    ));
    Ok(())
}

/// The host with the most free memory among those that carry the isolated port group, or the
/// one asked for by its address, which must be among them.
pub fn pick_host(hosts: Vec<(String, u64)>, want: Option<&str>) -> Res<(String, u64)> {
    match want {
        None => hosts
            .into_iter()
            .next()
            .ok_or_else(|| format!("no host carries {ISOLATED_PG} on an uplink-free vSwitch")),
        Some(ip) => hosts
            .into_iter()
            .find(|(h, _)| h.rsplit('/').next() == Some(ip))
            .ok_or_else(|| {
                format!("{ip} is not a host that carries {ISOLATED_PG} on an uplink-free vSwitch")
            }),
    }
}

fn nfs_datastore(g: &Govc, nfs: &str, host: &str, name: &str, path: &str, mode: &str) -> Res<()> {
    g.run(
        &[
            "datastore.create",
            "-type",
            "nfs",
            "-mode",
            mode,
            "-name",
            name,
            "-remote-host",
            nfs,
            "-remote-path",
            path,
            host,
        ],
        "datastore.create nfs",
    )
    .map(|_| ())
}

pub fn teardown(vm: &str) -> Res<()> {
    if !valid_vm_name(vm) {
        return Err(format!("bad VM name {vm:?}"));
    }
    let _lock = crate::util::engine_lock()?;
    let g = Govc::from_creds()?;
    teardown_locked(&g, vm)
}

/// `teardown` for a caller that holds the engine lock.
pub fn teardown_locked(g: &Govc, vm: &str) -> Res<()> {
    let name = format!("{INSTANT_PREFIX}{vm}");
    let rec = read_state()?["vms"][vm].clone();
    // A Stop queued behind a Keep that finished finds the VM kept: nothing is left to stop.
    if rec["status"].as_str() == Some("kept") && g.vm_info(&name)?.is_none() {
        return Err(format!(
            "the instant VM of {vm} was kept as {}; there is nothing to stop",
            rec["vm"].as_str().unwrap_or("?")
        ));
    }
    if rec["status"].as_str() == Some("keeping")
        && let Some(t) = rec["task"].as_str()
        && task_busy(g, t)?
    {
        return Err(format!(
            "{name} is being moved to keep it ({t}); stop it after Keep finishes or fails"
        ));
    }
    // The disks first, files kept: their parents sit on the read-only NFS datastore, and a
    // destroy that tries to delete them fails with "Read-only file system". The children go
    // with the scratch folder below.
    let mut failed = Vec::new();
    // The folder of the VM being destroyed, from its own .vmx path: a VM kept by `finish` may
    // still live in a folder named `zz-instant-<vm>`, so no folder is removed by name.
    let mut folder: Option<(String, String)> = None;
    if let Some(info) = g.vm_info(&name)? {
        crate::govc::require_own(&name)?;
        folder = info["config"]["files"]["vmPathName"]
            .as_str()
            .and_then(vmx_folder);
        let _ = capture(g.cmd().args(["vm.power", "-off", "-force", &name]));
        let ls = g.run(&["device.ls", "-vm", &name], "device.ls")?;
        for (dev, kind) in crate::govc::parse_device_ls(&ls) {
            if kind == "VirtualDisk" {
                let o = capture(g.cmd().args(["device.remove", "-vm", &name, "-keep", &dev]))?;
                if !o.ok() {
                    failed.push(format!("detach {dev}: {}", o.why()));
                }
            }
        }
        match g.destroy_if_present(&name) {
            Ok(_) => log(&format!("{vm}: {name} destroyed")),
            Err(e) => failed.push(e),
        }
    }
    if g.vm_info(&name)?.is_some() {
        return Err(format!(
            "{name} is still there ({}); its datastores and exports are left in place",
            failed.join("; ")
        ));
    }
    detach_nfs(g, vm, &rec)?;
    let local_ds = rec["datastore"].as_str().unwrap_or("").to_string();
    if !local_ds.is_empty() && !local_ds.starts_with("airgap-") {
        // Left by the first design, which kept descriptors on the host's datastore.
        let _ = capture(g.cmd().args([
            "datastore.rm",
            "-ds",
            &local_ds,
            "-f",
            &format!("{name}-desc"),
        ]));
    }
    // A folder on a host datastore, from a VM started before scratch existed.
    if let Some((ds, dir)) = folder
        && !ds.starts_with("airgap-")
        && dir.starts_with(crate::paths::OWN_PREFIX)
    {
        let _ = capture(g.cmd().args(["datastore.rm", "-ds", &ds, "-f", &dir]));
    }
    if !failed.is_empty() {
        return Err(format!("{name}: {}", failed.join("; ")));
    }
    set_state(
        vm,
        json!({"status": "removed", "run": "", "host": "", "datastore": "", "vm": name,
               "since": rfc3339(unix_now()), "exports": [], "datastores": []}),
    )
}

/// Keeps the instant VM: while it runs, Storage vMotion consolidates each linked child and its
/// NFS parent into one disk on the host's roomiest VMFS datastore; then the NFS datastores, the
/// exports, the scratch folder and the mount go, and the VM is renamed `<vm>-restored-<stamp>`,
/// which takes it out of the engine's `zz-` VMs. It stays on the isolated port group. Status
/// `keeping` and the move's task are recorded first, so a Keep that was cut off resumes: it
/// waits for a move still running, and skips the move once nothing is left on NFS.
pub fn finish(vm: &str) -> Res<()> {
    if !valid_vm_name(vm) {
        return Err(format!("bad VM name {vm:?}"));
    }
    let _lock = crate::util::engine_lock()?;
    let g = Govc::from_creds()?;
    let name = format!("{INSTANT_PREFIX}{vm}");
    let mut rec = read_state()?["vms"][vm].clone();
    let status = rec["status"].as_str().unwrap_or("").to_string();
    if status != "running" && status != "keeping" {
        return Err(format!(
            "no instant VM of {vm} is running (status {status:?}); start it with `instant`"
        ));
    }
    let info = g
        .vm_info(&name)?
        .ok_or_else(|| format!("{name} is not there; start it with `instant`"))?;
    let vm_ref = info["self"]["value"]
        .as_str()
        .ok_or("no VM reference")?
        .to_string();
    let t0 = std::time::Instant::now();
    if nfs_left(&info).is_empty() {
        log(&format!(
            "{vm}: {name} has nothing left on NFS; finishing the keep"
        ));
    } else {
        let busy = match rec["task"].as_str() {
            Some(t) if status == "keeping" && task_busy(&g, t)? => Some(t.to_string()),
            _ => None,
        };
        let task = match busy {
            Some(t) => {
                log(&format!(
                    "{vm}: the move {t} is still running; waiting for it"
                ));
                t
            }
            None => {
                let host_ref = info["runtime"]["host"]["value"]
                    .as_str()
                    .ok_or("the VM has no host")?;
                let host = g
                    .run(
                        &["ls", "-L", &format!("HostSystem:{host_ref}")],
                        "host path",
                    )?
                    .trim()
                    .to_string();
                let now_on = info["config"]["files"]["vmPathName"]
                    .as_str()
                    .and_then(vmx_folder)
                    .map(|(ds, _)| ds)
                    .ok_or("cannot read the VM's datastore")?;
                let need = keep_need(&info);
                let dss = host_datastores(&g, &host)?;
                let target = move_target(&dss, &now_on, need).ok_or_else(|| {
                    format!(
                        "no VMFS datastore on {host} has {} GB free for the consolidated disks \
                         and the swap file",
                        crate::util::gb(need + need / 10)
                    )
                })?;
                let vc = crate::vadp::Vc::login()?;
                let task = vc.relocate_consolidate(&vm_ref, &target.moref)?;
                rec["status"] = json!("keeping");
                // Kept from the first attempt, so a resumed keep still reads as stuck.
                if !rec["keeping_since"].is_string() {
                    rec["keeping_since"] = json!(rfc3339(unix_now()));
                }
                rec["task"] = json!(task);
                rec["target"] = json!(target.name);
                set_state(vm, rec.clone())?;
                log(&format!(
                    "{vm}: consolidating {name} from {now_on} onto {} while it runs ({task})",
                    target.name
                ));
                task
            }
        };
        match wait_task_end(&g, &task, std::time::Duration::from_secs(4 * 3600)) {
            TaskEnd::Done => {}
            TaskEnd::Failed(m) => {
                rec["status"] = json!("running");
                rec["task"] = serde_json::Value::Null;
                rec["keeping_since"] = serde_json::Value::Null;
                set_state(vm, rec)?;
                return Err(format!(
                    "the move failed: {m}; {name} still runs from the backup"
                ));
            }
            TaskEnd::Unknown(m) => {
                return Err(format!(
                    "{m}; the move may still be running in vCenter, so Keep again waits for it"
                ));
            }
        }
        let after = g.vm_info(&name)?.ok_or("the VM vanished during the move")?;
        let left = nfs_left(&after);
        if !left.is_empty() {
            rec["status"] = json!("running");
            rec["task"] = serde_json::Value::Null;
            rec["keeping_since"] = serde_json::Value::Null;
            set_state(vm, rec)?;
            return Err(format!(
                "the move finished but disks still depend on NFS: {}",
                left.join(", ")
            ));
        }
    }
    let after = g.vm_info(&name)?.ok_or("the VM vanished during the move")?;
    let local_ds = after["config"]["files"]["vmPathName"]
        .as_str()
        .and_then(vmx_folder)
        .map(|(ds, _)| ds)
        .ok_or("cannot read the VM's datastore")?;
    log(&format!(
        "{vm}: every disk is on {local_ds}, no parent left, in {} s",
        t0.elapsed().as_secs()
    ));
    detach_nfs(&g, vm, &rec)?;
    let new = format!("{vm}-restored-{}", crate::util::stamp(unix_now()));
    g.run(&["vm.change", "-vm", &name, "-name", &new], "rename")?;
    let since = rfc3339(unix_now());
    update_json(&state_path(), |cur| {
        let mut v = cur.unwrap_or_else(empty_state);
        v["updated"] = json!(since);
        v["vms"][vm] = json!({"status": "kept", "run": rec["run"], "host": rec["host"],
                              "datastore": local_ds, "vm": new, "since": since,
                              "exports": [], "datastores": []});
        // Every kept VM stays listed even after a later instant VM of the same VM.
        v["kept"][&new] =
            json!({"vm": vm, "run": rec["run"], "datastore": local_ds, "since": since});
        Ok(v)
    })?;
    let msg = format!("kept as {new} on {local_ds}, running, NIC on {ISOLATED_PG}; NFS released");
    log(&format!("{vm}: {msg}"));
    println!("{msg}");
    Ok(())
}

/// Bytes a keep writes to the target: every disk at full size plus the swap file, which
/// moves with the VM and is the size of its memory.
pub fn keep_need(info: &serde_json::Value) -> u64 {
    let disks: u64 = info["config"]["hardware"]["device"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| d["capacityInBytes"].as_u64())
        .sum();
    let mem = info["config"]["hardware"]["memoryMB"].as_u64().unwrap_or(0) << 20;
    disks + mem
}

/// The roomiest VMFS datastore other than `now_on` that holds `need` bytes with a tenth spare.
pub fn move_target<'a>(dss: &'a [HostDs], now_on: &str, need: u64) -> Option<&'a HostDs> {
    dss.iter()
        .find(|d| d.name != now_on && d.free >= need + need / 10)
}

/// `[ds] folder/x.vmx` as (ds, folder).
pub fn vmx_folder(path: &str) -> Option<(String, String)> {
    let rest = path.strip_prefix('[')?;
    let (ds, file) = rest.split_once("] ")?;
    let (dir, _) = file.rsplit_once('/')?;
    (!ds.is_empty() && !dir.is_empty() && !dir.contains("..")).then(|| (ds.into(), dir.into()))
}

/// Disks that still depend on the engine's NFS datastores: a file on one, or a parent.
pub fn nfs_left(info: &serde_json::Value) -> Vec<String> {
    info["config"]["hardware"]["device"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| {
            let b = &d["backing"];
            let f = b["fileName"].as_str()?;
            if !f.ends_with(".vmdk") {
                return None;
            }
            let on_nfs = f.starts_with("[airgap-");
            let parent = b["parent"].is_object();
            (on_nfs || parent).then(|| f.to_string())
        })
        .collect()
}

/// The NFS datastores, then the exports, the scratch folder, and the snapshot mount when this
/// instant VM made it. Errors name what is left.
fn detach_nfs(g: &Govc, vm: &str, rec: &serde_json::Value) -> Res<()> {
    let host = rec["host"].as_str().unwrap_or("").to_string();
    let list = |k: &str| -> Vec<String> {
        rec[k]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut left = Vec::new();
    for ds in list("datastores") {
        let ours = ds.starts_with("airgap-instant-") || ds.starts_with("airgap-scratch-");
        if !ours || host.is_empty() {
            continue;
        }
        if !capture(g.cmd().args(["datastore.info", &ds]))?.ok() {
            continue;
        }
        let o = capture(g.cmd().args(["datastore.remove", "-ds", &ds, &host]))?;
        if o.ok() {
            log(&format!("{vm}: NFS datastore {ds} removed"));
        } else {
            log(&format!(
                "{vm}: NFS datastore {ds} not removed: {}",
                o.why()
            ));
            left.push(format!("datastore {ds}"));
        }
    }
    for target in list("exports") {
        let path = target.split_once(':').map(|(_, p)| p).unwrap_or("");
        if path.starts_with(crate::paths::MNT_DIR) || path.starts_with(SCRATCH_DIR) {
            let _ = capture(Command::new("exportfs").args(["-u", &target]));
            log(&format!("{vm}: unexported {target}"));
        }
    }
    // The scratch folder only once no host has it mounted.
    let sds = scratch_ds_name(vm);
    if !left.contains(&format!("datastore {sds}")) {
        let dir = scratch_dir(vm);
        if Path::new(&dir).exists() {
            match fs::remove_dir_all(&dir) {
                Ok(()) => {
                    log(&format!("{vm}: removed {dir}"));
                    let _ = capture(Command::new("fstrim").arg(SCRATCH_DIR));
                }
                Err(e) => left.push(format!("{dir}: {e}")),
            }
        }
    }
    let run = rec["run"].as_str().unwrap_or("").to_string();
    let ours = rec["mounted_here"].as_bool().unwrap_or(false);
    if ours
        && !run.is_empty()
        && crate::mount::is_mounted(&crate::mount::dir_of(vm, &run))
        && let Err(e) = crate::mount::unmount(vm, &run)
    {
        left.push(format!("mount {run}: {e}"));
    }
    if left.is_empty() {
        Ok(())
    } else {
        Err(format!("left in place: {}", left.join(", ")))
    }
}

/// The key of the VM's first controller of the boot disk's kind.
fn controller_key(info: &serde_json::Value, controller: &str) -> Res<i64> {
    let label = match controller {
        "ide" => "IDE 0",
        "nvme" => "NVME controller 0",
        _ => "SCSI controller 0",
    };
    info["config"]["hardware"]["device"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|d| d["deviceInfo"]["label"].as_str() == Some(label))
        .and_then(|d| d["key"].as_i64())
        .ok_or_else(|| format!("the new VM has no {label}"))
}

/// The unit number of disk `i`: SCSI skips 7 (the controller's own), IDE has two per channel.
fn unit_number(controller: &str, i: usize) -> Res<i64> {
    let u = match controller {
        "ide" if i < 2 => i,
        "ide" => return Err("more than two disks on an IDE controller".into()),
        "nvme" => i,
        _ if i < 7 => i,
        _ => i + 1,
    };
    if u > 14 {
        return Err(format!(
            "disk {i} does not fit on one {controller} controller"
        ));
    }
    Ok(u as i64)
}

/// Waits for a vCenter task; its error message if it fails.
fn wait_task(g: &Govc, task: &str, what: &str) -> Res<()> {
    match wait_task_end(g, task, std::time::Duration::from_secs(120)) {
        TaskEnd::Done => Ok(()),
        TaskEnd::Failed(m) | TaskEnd::Unknown(m) => Err(format!("{what}: {m}")),
    }
}

/// How a wait for a task ended: done, failed in vCenter, or not known (no reading, or the
/// limit passed while it still ran).
pub enum TaskEnd {
    Done,
    Failed(String),
    Unknown(String),
}

fn wait_task_end(g: &Govc, task: &str, limit: std::time::Duration) -> TaskEnd {
    let t0 = std::time::Instant::now();
    let mut misses = 0;
    while t0.elapsed() < limit {
        match task_state(g, task) {
            Ok((s, err)) => {
                misses = 0;
                match s.as_str() {
                    "success" => return TaskEnd::Done,
                    "error" => return TaskEnd::Failed(err),
                    _ => {}
                }
            }
            // A missed reading is retried; ten in a row end the wait without a verdict.
            Err(e) => {
                misses += 1;
                if misses >= 10 {
                    return TaskEnd::Unknown(format!("{task} could not be read: {e}"));
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    TaskEnd::Unknown(format!("{task} did not finish in {} s", limit.as_secs()))
}

/// The task's state and its error message.
fn task_state(g: &Govc, task: &str) -> Res<(String, String)> {
    let v = g.json(
        &["object.collect", "-json", &format!("Task:{task}"), "info"],
        "task info",
    )?;
    let info = &v[0]["val"];
    Ok((
        info["state"].as_str().unwrap_or("").to_string(),
        info["error"]["localizedMessage"]
            .as_str()
            .unwrap_or("the task failed")
            .to_string(),
    ))
}

/// Whether a task is queued or running. vCenter forgets finished tasks after a while, and a
/// forgotten task is not running; any other failed reading is an error, never a "no".
fn task_busy(g: &Govc, task: &str) -> Res<bool> {
    match task_state(g, task) {
        Ok((s, _)) => Ok(s == "queued" || s == "running"),
        Err(e) if e.contains("has already been deleted") => Ok(false),
        Err(e) => Err(e),
    }
}

fn state_path() -> std::path::PathBuf {
    Path::new(STATE_DIR).join("instant.json")
}

fn empty_state() -> serde_json::Value {
    json!({"schema": 1, "vms": {}})
}

/// instant.json; a missing file is the empty state. An unreadable one is an error naming it, so
/// nothing that tears down or skips an instant VM acts on a guess.
pub fn read_state() -> Res<serde_json::Value> {
    read_state_at(&state_path())
}

pub fn read_state_at(path: &Path) -> Res<serde_json::Value> {
    Ok(
        crate::util::read_json_shaped(path, "an object with a vms object", |v| {
            v["vms"].is_object()
        })?
        .unwrap_or_else(empty_state),
    )
}

fn set_state(vm: &str, rec: serde_json::Value) -> Res<()> {
    patch_state(vm, |r| *r = rec)
}

/// Changes one VM's record under instant.json's lock; an unreadable file is left as it is.
fn patch_state(vm: &str, f: impl FnOnce(&mut serde_json::Value)) -> Res<()> {
    update_json(&state_path(), |cur| {
        let mut v = cur.unwrap_or_else(empty_state);
        v["updated"] = json!(rfc3339(unix_now()));
        f(&mut v["vms"][vm]);
        Ok(v)
    })
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// instant.json of another shape is unreadable, never "no instant VM": cleanup would tear
    /// down a user's running VM.
    #[test]
    fn instant_state_of_another_shape_is_unreadable() {
        let t = crate::testdir::TempDir::new("instant-shape");
        let p = t.0.join("instant.json");
        assert!(read_state_at(&p).is_ok(), "missing is the empty state");
        for wrong in ["[]", "{}", "{\"vms\": []}", "null"] {
            std::fs::write(&p, wrong).unwrap();
            assert!(read_state_at(&p).is_err(), "{wrong} read as a state");
        }
        std::fs::write(&p, "{\"schema\": 1, \"vms\": {}}").unwrap();
        assert!(read_state_at(&p).is_ok());
    }

    #[test]
    fn a_host_is_picked_by_address_only_among_isolated_ones() {
        let hs = || {
            vec![
                ("/H/Rack 2/192.0.2.14".to_string(), 90_000u64),
                ("/H/Rack 2/192.0.2.13".to_string(), 50_000),
            ]
        };
        assert_eq!(pick_host(hs(), None).unwrap().0, "/H/Rack 2/192.0.2.14");
        assert_eq!(
            pick_host(hs(), Some("192.0.2.13")).unwrap().0,
            "/H/Rack 2/192.0.2.13"
        );
        assert!(pick_host(hs(), Some("192.0.2.1")).is_err());
        assert!(pick_host(hs(), Some("192.0.2.11")).is_err());
        assert!(pick_host(vec![], None).is_err());
    }

    #[test]
    fn host_ips() {
        assert_eq!(
            host_ip("/DC/host/Cluster 2/192.0.2.14").unwrap(),
            "192.0.2.14"
        );
        assert!(host_ip("/DC/host/esx-a").is_err());
    }

    #[test]
    fn disks_go_to_free_units_of_the_boot_controller() {
        assert_eq!(unit_number("pvscsi", 0).unwrap(), 0);
        assert_eq!(unit_number("lsilogic", 6).unwrap(), 6);
        assert_eq!(unit_number("pvscsi", 7).unwrap(), 8);
        assert_eq!(unit_number("nvme", 3).unwrap(), 3);
        assert!(unit_number("ide", 2).is_err());
        let info = json!({"config": {"hardware": {"device": [
            {"key": 200, "deviceInfo": {"label": "IDE 0"}},
            {"key": 1000, "deviceInfo": {"label": "SCSI controller 0"}},
            {"key": 31000, "deviceInfo": {"label": "NVME controller 0"}}]}}});
        assert_eq!(controller_key(&info, "pvscsi").unwrap(), 1000);
        assert_eq!(controller_key(&info, "nvme").unwrap(), 31000);
        assert_eq!(controller_key(&info, "ide").unwrap(), 200);
        assert!(controller_key(&json!({}), "pvscsi").is_err());
    }

    /// The child is created on the local datastore by name alone, never beside its parent on
    /// the read-only NFS datastore, and the parent is the descriptor there, not the raw file.
    #[test]
    fn the_child_disk_goes_to_local_vmfs() {
        let spec = crate::vadp::child_disk_spec(&crate::vadp::ChildDisk {
            child_ds: "local-ds-4".into(),
            parent: "[airgap-instant-CertStore] disk0.vmdk".into(),
            controller_key: 1000,
            unit: 0,
            capacity_kb: 41_943_040,
        });
        assert!(
            spec.contains("<urn:fileName>[local-ds-4]</urn:fileName>"),
            "{spec}"
        );
        assert!(spec.contains(
            "<urn:parent><urn:fileName>[airgap-instant-CertStore] disk0.vmdk</urn:fileName>"
        ));
        assert!(spec.contains("<urn:fileOperation>create</urn:fileOperation>"));
        assert!(!spec.contains(".raw"));
    }

    /// A kept VM counts as off NFS only when no disk is on an engine NFS datastore or has a parent.
    #[test]
    fn a_kept_vm_has_no_disk_left_on_nfs() {
        let disk = |f: &str, parent: bool| {
            let mut b = json!({"fileName": f});
            if parent {
                b["parent"] = json!({"fileName": "[airgap-instant-x] disk0.vmdk"});
            }
            json!({"backing": b})
        };
        let info = |d: Vec<serde_json::Value>| json!({"config": {"hardware": {"device": d}}});
        let cd = json!({"backing": {"fileName": "[iso] x.iso"}});
        assert!(nfs_left(&info(vec![disk("[local-ds-4] x/x.vmdk", false), cd])).is_empty());
        assert_eq!(
            nfs_left(&info(vec![disk("[local-ds-4] x/x.vmdk", true)])).len(),
            1
        );
        assert_eq!(
            nfs_left(&info(vec![disk("[airgap-instant-x] disk0.vmdk", false)])).len(),
            1
        );
        assert_eq!(
            nfs_left(&info(vec![disk("[airgap-scratch-x] zz/disk0.vmdk", false)])).len(),
            1
        );
    }

    /// The VM lives on scratch, so a host's only datastore is a move target; the swap file
    /// counts toward the room needed.
    #[test]
    fn the_move_goes_to_the_roomiest_datastore_even_a_hosts_only_one() {
        let d = |n: &str, gb: u64| HostDs {
            name: n.into(),
            moref: format!("ref-{n}"),
            free: gb << 30,
        };
        let only = vec![d("local-ds-1", 1372)];
        assert_eq!(
            move_target(&only, "airgap-scratch-x", 43 << 30)
                .unwrap()
                .name,
            "local-ds-1"
        );
        let two = vec![d("big", 1400), d("small", 109)];
        assert_eq!(
            move_target(&two, "airgap-scratch-x", 43 << 30)
                .unwrap()
                .name,
            "big"
        );
        assert!(move_target(&two, "airgap-scratch-x", 1300 << 30).is_none());
        let info = json!({"config": {"hardware": {"memoryMB": 4096, "device": [
            {"capacityInBytes": 10u64 << 30}, {"capacityInBytes": 5u64 << 30}]}}});
        assert_eq!(keep_need(&info), (15u64 << 30) + (4096u64 << 20));
    }

    /// Only starting, running and keeping instant VMs are in hand; kept and removed ones are not.
    #[test]
    fn active_instant_vms() {
        let st = json!({"vms": {"a": {"status": "running"}, "b": {"status": "keeping"},
                                "c": {"status": "kept"}, "d": {"status": "removed"},
                                "e": {"status": "starting"}}});
        assert_eq!(active_status(&st, "a").as_deref(), Some("running"));
        assert_eq!(active_status(&st, "b").as_deref(), Some("keeping"));
        assert_eq!(active_status(&st, "e").as_deref(), Some("starting"));
        assert_eq!(active_status(&st, "c"), None);
        assert_eq!(active_status(&st, "d"), None);
        assert_eq!(active_status(&st, "z"), None);
    }

    #[test]
    fn scratch_is_one_folder_per_vm_exported_read_write() {
        assert_eq!(scratch_dir("CertStore"), "/srv/airgap-scratch/CertStore");
        assert_eq!(scratch_ds_name("CertStore"), "airgap-scratch-CertStore");
        assert!(SCRATCH_OPTS.starts_with("rw,"));
        assert!(!SCRATCH_OPTS.contains("fsid"));
    }

    #[test]
    fn the_folder_comes_from_the_vmx_path() {
        assert_eq!(
            vmx_folder("[local-ds-4] zz-instant-CertStore/zz-instant-CertStore.vmx"),
            Some(("local-ds-4".into(), "zz-instant-CertStore".into()))
        );
        assert_eq!(vmx_folder("[ds] x.vmx"), None);
        assert_eq!(vmx_folder("[ds] ../x/y.vmx"), None);
    }

    #[test]
    fn exports_are_read_only() {
        let s = export_opts(7);
        assert!(s.starts_with("ro,"));
        assert!(s.contains("fsid=7"));
        assert!(!s.contains("rw"));
        assert_ne!(fsid_of("/a"), fsid_of("/b"));
        assert!(fsid_of("/a") >= 100_000);
    }
}
