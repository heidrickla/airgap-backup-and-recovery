//! Automated restore tests. The requested snapshot, or each VM’s newest snapshot, is restored into a new VM
//! `zz-bootcheck-<vm>` whose only NIC is on `airgap-isolated` from creation, the VM is powered on
//! through the isolation guard, it passes when VMware Tools reports a green heartbeat within the
//! limit, and it is powered off and destroyed. One at a time, after a free-memory check.

use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};

use crate::govc::{Govc, Hardware};
use crate::isolation::{guarded_power_on, isolated_on_host, vswitches};
use crate::paths::{BOOTCHECK_PREFIX, ISOLATED_PG, STATE_DIR, valid_vm_name};
use crate::store::Repo;
use crate::store::snapshot::split_name;
use crate::util::{Res, capture, gb, log, rfc3339, unix_now};

/// Memory left free on the host after the restored VM's own allocation.
const RAM_MARGIN_MB: u64 = 8192;
const HEARTBEAT_LIMIT: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub vm: String,
    pub run: Option<String>,
    pub result: String,
    pub reason: Option<String>,
    pub host: Option<String>,
    pub datastore: Option<String>,
    pub started: String,
    pub restore_seconds: Option<u64>,
    pub heartbeat_seconds: Option<u64>,
    pub restored_bytes: u64,
    /// How the disks were written: HotAdd through the host's proxy, or an HTTP upload.
    #[serde(default)]
    pub restore_via: Option<String>,
    /// Bytes actually written (zero chunks are skipped on a new thin disk).
    #[serde(default)]
    pub written_bytes: u64,
    /// Chunks read back from the written disks and found equal to the manifest.
    #[serde(default)]
    pub chunks_verified: u64,
}

/// `vmfs` descriptor for a flat extent uploaded beside it.
pub fn descriptor(flat_name: &str, capacity: u64, controller: &str) -> String {
    let sectors = capacity / 512;
    let cylinders = (sectors / (255 * 63)).max(1);
    let adapter = if controller == "ide" {
        "ide"
    } else {
        "lsilogic"
    };
    format!(
        "# Disk DescriptorFile\nversion=1\nencoding=\"UTF-8\"\nCID=fffffffe\nparentCID=ffffffff\n\
         createType=\"vmfs\"\n\n# Extent description\nRW {sectors} VMFS \"{flat_name}\"\n\n\
         # The Disk Data Base\n#DDB\n\nddb.adapterType = \"{adapter}\"\n\
         ddb.geometry.cylinders = \"{cylinders}\"\nddb.geometry.heads = \"255\"\n\
         ddb.geometry.sectors = \"63\"\nddb.virtualHWVersion = \"14\"\nddb.thinProvisioned = \"0\"\n"
    )
}

/// The `vm.create` arguments: created powered off, its only NIC on the isolated port group.
pub fn create_args(name: &str, hw: &Hardware, host: &str, ds: &str, disk0: &str) -> Vec<String> {
    vec![
        "vm.create".into(),
        "-on=false".into(),
        format!("-host={host}"),
        format!("-ds={ds}"),
        format!("-g={}", hw.guest_id),
        format!("-c={}", hw.cpus),
        format!("-m={}", hw.memory_mb),
        format!("-firmware={}", hw.firmware),
        format!("-disk.controller={}", hw.controller),
        format!("-disk={disk0}"),
        "-link=false".into(),
        format!("-net={ISOLATED_PG}"),
        format!("-net.adapter={}", hw.nic_adapter),
        name.into(),
    ]
}

/// Hosts that carry the isolated port group on an uplink-free vSwitch, with free memory.
pub fn candidate_hosts(g: &Govc) -> Res<Vec<(String, u64)>> {
    let list = g.run(&["find", "/", "-type", "h"], "find hosts")?;
    let mut out = Vec::new();
    for h in list.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let Ok(sw) = g.json(&["host.vswitch.info", "-json", "-host", h], "vswitch") else {
            continue;
        };
        if isolated_on_host(&vswitches(&sw)).is_ok() {
            out.push((h.to_string(), g.host_free_mb(h)?));
        }
    }
    out.sort_by_key(|x| std::cmp::Reverse(x.1));
    Ok(out)
}

/// The host's datastore with the most free space.
pub fn host_datastore(g: &Govc, host: &str) -> Res<(String, u64)> {
    host_datastores(g, host)?
        .into_iter()
        .next()
        .map(|d| (d.name, d.free))
        .ok_or_else(|| format!("{host} has no accessible datastore"))
}

pub struct HostDs {
    pub name: String,
    pub moref: String,
    pub free: u64,
}

/// The host's accessible local VMFS datastores, most free space first.
pub fn host_datastores(g: &Govc, host: &str) -> Res<Vec<HostDs>> {
    let info = g.json(&["host.info", "-json", host], "host.info")?;
    let refs: Vec<String> = info["hostSystems"][0]["datastore"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|d| d["value"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let all = g.json(&["datastore.info", "-json", "*"], "datastore.info")?;
    let mut out = Vec::new();
    for d in all["datastores"].as_array().cloned().unwrap_or_default() {
        let r = d["self"]["value"].as_str().unwrap_or("");
        // Local VMFS only: never an instant-recovery NFS datastore.
        if !refs.iter().any(|x| x == r)
            || d["summary"]["accessible"].as_bool() != Some(true)
            || d["summary"]["type"].as_str() != Some("VMFS")
        {
            continue;
        }
        out.push(HostDs {
            name: d["name"].as_str().unwrap_or("").to_string(),
            moref: r.to_string(),
            free: d["summary"]["freeSpace"].as_u64().unwrap_or(0),
        });
    }
    out.sort_by_key(|d| std::cmp::Reverse(d.free));
    Ok(out)
}

/// The newest snapshot of a VM, by run stamp.
pub fn latest(repo: &Repo, vm: &str) -> Res<String> {
    repo.list_snapshots()?
        .into_iter()
        .filter(|n| split_name(n).is_some_and(|(_, v)| v == vm))
        .max()
        .ok_or_else(|| format!("no snapshot of {vm}"))
}

/// The hardware recorded with a snapshot.
pub fn hardware(meta: &Value) -> Res<Hardware> {
    serde_json::from_value(meta["hardware"].clone()).map_err(|e| format!("snapshot hardware: {e}"))
}

/// Streams one disk image from the snapshot mount straight into a datastore file.
pub fn upload_file(g: &Govc, src: &Path, _host: &str, ds: &str, dst: &str) -> Res<()> {
    let f = fs::File::open(src).map_err(|e| format!("{}: {e}", src.display()))?;
    let up = g
        .cmd()
        .args(["datastore.upload", "-ds", ds, "-", dst])
        .stdin(Stdio::from(f))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("govc upload: {e}"))?;
    let uo = up.wait_with_output().map_err(|e| e.to_string())?;
    if !uo.status.success() {
        return Err(format!(
            "datastore.upload failed: {}",
            String::from_utf8_lossy(&uo.stderr)
                .chars()
                .take(300)
                .collect::<String>()
        ));
    }
    // An upload that read nothing still exits 0; the size on the datastore is the proof.
    let want = fs::metadata(src).map_err(|e| e.to_string())?.len();
    let got = g.ds_file_size(ds, dst)?;
    if got != want {
        return Err(format!(
            "[{ds}] {dst} holds {got} bytes after the upload; {want} were sent"
        ));
    }
    Ok(())
}

pub fn upload_text(g: &Govc, _host: &str, ds: &str, dst: &str, text: &[u8]) -> Res<()> {
    let mut c = g
        .cmd()
        .args(["datastore.upload", "-ds", ds, "-", dst])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("govc upload: {e}"))?;
    {
        use std::io::Write;
        let mut si = c.stdin.take().ok_or("stdin")?;
        si.write_all(text).map_err(|e| e.to_string())?;
    }
    let o = c.wait_with_output().map_err(|e| e.to_string())?;
    if o.status.success() {
        Ok(())
    } else {
        Err(format!(
            "upload {dst}: {}",
            String::from_utf8_lossy(&o.stderr)
                .chars()
                .take(200)
                .collect::<String>()
        ))
    }
}

/// Heartbeat state of a VM: `green`, `yellow`, `red` or `gray`.
fn heartbeat(g: &Govc, vm: &str) -> String {
    g.vm_info(vm)
        .ok()
        .flatten()
        .and_then(|v| v["guestHeartbeatStatus"].as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".into())
}

/// Bind the manifest name before the restore. A point that aged out while the request
/// was queued must fail, even if a newer snapshot exists for the same VM.
fn check_snapshot(
    repo: &Repo,
    vm: &str,
    point: Option<&str>,
) -> Res<crate::store::snapshot::Snapshot> {
    let name = match point {
        Some(s) if split_name(s).is_some_and(|(_, owner)| owner == vm) => s.to_owned(),
        Some(_) => return Err("the selected snapshot does not belong to this VM".into()),
        None => latest(repo, vm)?,
    };
    let snap = repo.load_snapshot(&name)?;
    if snap.name() != name {
        return Err("the manifest does not match the requested snapshot".into());
    }
    Ok(snap)
}

fn check_vm(
    g: &Govc,
    repo: &Repo,
    vm: &str,
    point: Option<&str>,
    c: &mut Check,
    proxies: &mut crate::proxy::Session,
) -> Res<()> {
    let snap = check_snapshot(repo, vm, point)?;
    c.run = Some(snap.run.clone());
    let hw = hardware(&snap.meta)?;
    let need_mb = hw.memory_mb + RAM_MARGIN_MB;
    let hosts = candidate_hosts(g)?;
    let (host, free) = hosts
        .into_iter()
        .next()
        .ok_or_else(|| format!("no host carries {ISOLATED_PG} on an uplink-free vSwitch"))?;
    if free < need_mb {
        return Err(format!(
            "{host} has {free} MB free, {need_mb} MB needed; skipped"
        ));
    }
    let (ds, ds_free) = host_datastore(g, &host)?;
    let need: u64 = hw.disks.iter().map(|d| d.capacity).sum();
    if ds_free < need + need / 10 {
        return Err(format!(
            "{ds} has {} GB free, {} GB needed",
            gb(ds_free),
            gb(need + need / 10)
        ));
    }
    c.host = Some(host.clone());
    c.datastore = Some(ds.clone());
    let target = VSphere {
        g,
        host: host.clone(),
        ds: ds.clone(),
        proxies: std::cell::RefCell::new(proxies),
    };
    restore_and_boot(&target, repo, &snap, vm, &hw, c)
}

/// Where a restore lands. A target builds a new powered-off VM from a snapshot and its neutral
/// hardware record, never over an existing VM. vSphere is the only target now; docs/ENGINE.md
/// notes what another hypervisor's target would need.
pub trait RestoreTarget {
    fn kind(&self) -> &'static str;
    /// Creates `name` from the snapshot and writes its disks; returns what was written.
    fn restore(
        &self,
        name: &str,
        vm: &str,
        hw: &Hardware,
        repo: &Repo,
        snap: &crate::store::snapshot::Snapshot,
    ) -> Res<crate::restore::Written>;
    /// Powers on through the isolation guard.
    fn power_on_isolated(&self, name: &str) -> Res<()>;
    /// `green` once the guest's tools report a heartbeat.
    fn guest_heartbeat(&self, name: &str) -> String;
}

pub struct VSphere<'a, 'b> {
    pub g: &'a Govc,
    pub host: String,
    pub ds: String,
    pub proxies: std::cell::RefCell<&'b mut crate::proxy::Session>,
}

impl VSphere<'_, '_> {
    /// The fallback when the host's proxy cannot run: each image uploaded from the snapshot's
    /// read-only mount as a flat extent with a descriptor, then downloaded again and every chunk
    /// compared with the manifest.
    fn restore_by_upload(
        &self,
        name: &str,
        vm: &str,
        hw: &Hardware,
        snap: &crate::store::snapshot::Snapshot,
    ) -> Res<crate::restore::Written> {
        let (g, host, ds) = (self.g, self.host.clone(), self.ds.clone());
        let already = crate::mount::is_mounted(&crate::mount::dir_of(vm, &snap.run));
        let mnt = crate::mount::mount(vm, &snap.run)?;
        let r = (|| {
            let disk_dir = format!("{name}-disks");
            let _ = capture(g.cmd().args(["datastore.rm", "-ds", &ds, "-f", &disk_dir]));
            g.run(
                &["datastore.mkdir", "-ds", &ds, &disk_dir],
                "datastore.mkdir",
            )?;
            let mut w = crate::restore::Written {
                via: "http upload".into(),
                ..Default::default()
            };
            for d in &hw.disks {
                log(&format!(
                    "{vm}: uploading {} ({} GB) to [{ds}] {disk_dir}",
                    d.part,
                    gb(d.capacity)
                ));
                let flat = format!("{}-flat.vmdk", d.part);
                let t = Instant::now();
                upload_file(
                    g,
                    &mnt.join(format!("{}.raw", d.part)),
                    &host,
                    &ds,
                    &format!("{disk_dir}/{flat}"),
                )?;
                w.write_seconds += t.elapsed().as_secs_f64();
                upload_text(
                    g,
                    &host,
                    &ds,
                    &format!("{disk_dir}/{}.vmdk", d.part),
                    descriptor(&flat, d.capacity, &hw.controller).as_bytes(),
                )?;
                let f = snap
                    .file(&format!("{}.raw", d.part))
                    .ok_or("snapshot file missing")?;
                let t = Instant::now();
                w.chunks_verified += verify_by_download(g, &ds, &format!("{disk_dir}/{flat}"), f)?;
                w.verify_seconds += t.elapsed().as_secs_f64();
                w.bytes += d.capacity;
                w.written_bytes += d.capacity;
            }
            let disk0 = format!("{disk_dir}/disk0.vmdk");
            g.run(
                &create_args(name, hw, &host, &ds, &disk0)
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                "vm.create",
            )?;
            for d in hw.disks.iter().skip(1) {
                g.run(
                    &[
                        "vm.disk.attach",
                        "-vm",
                        name,
                        "-ds",
                        &ds,
                        "-link=false",
                        "-disk",
                        &format!("{disk_dir}/{}.vmdk", d.part),
                    ],
                    "vm.disk.attach",
                )?;
            }
            if hw.firmware == "efi"
                && let Ok(nv) = fs::read(mnt.join(format!("{vm}.nvram")))
            {
                upload_text(g, &host, &ds, &format!("{name}/{name}.nvram"), &nv)?;
            }
            Ok(w)
        })();
        if !already && let Err(e) = crate::mount::unmount(vm, &snap.run) {
            log(&format!("{vm}: unmount after the restore: {e}"));
        }
        r
    }
}

/// Streams a written datastore file back and compares every chunk with the manifest.
pub fn verify_by_download(
    g: &Govc,
    ds: &str,
    path: &str,
    f: &crate::store::snapshot::FileEntry,
) -> Res<u64> {
    use std::io::Read;
    let mut c = g
        .cmd()
        .args(["datastore.download", "-ds", ds, path, "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("govc: {e}"))?;
    let mut out = std::io::BufReader::with_capacity(8 << 20, c.stdout.take().ok_or("stdout")?);
    let chunks = crate::restore::layout(f);
    let mut got = Vec::with_capacity(chunks.len());
    let mut buf = Vec::new();
    for (_, _, n) in &chunks {
        buf.resize(*n as usize, 0);
        out.read_exact(&mut buf)
            .map_err(|e| format!("read back {path}: {e}"))?;
        got.push(crate::hash::cpu_hash(&buf));
    }
    drop(out);
    let _ = c.wait();
    crate::restore::compare(&chunks, &got)?;
    Ok(chunks.len() as u64)
}

impl RestoreTarget for VSphere<'_, '_> {
    fn kind(&self) -> &'static str {
        "vsphere"
    }

    fn restore(
        &self,
        name: &str,
        vm: &str,
        hw: &Hardware,
        repo: &Repo,
        snap: &crate::store::snapshot::Snapshot,
    ) -> Res<crate::restore::Written> {
        if !crate::restore::name_allowed(name, vm) {
            return Err(format!("{name} is not a name a restore may create"));
        }
        if self.g.vm_info(name)?.is_some() {
            return Err(format!("{name} exists; a restore never writes over a VM"));
        }
        let proxy = self.proxies.borrow_mut().get(self.g, &self.host);
        let p = match proxy {
            Ok(p) => p,
            Err(e) => {
                log(&format!(
                    "{vm}: no proxy on {} ({e}); uploading over HTTP",
                    self.host
                ));
                return self.restore_by_upload(name, vm, hw, snap);
            }
        };
        let stamp = crate::util::stamp(unix_now());
        crate::restore::create_vm(self.g, name, hw, &self.host, &self.ds, &stamp)?;
        let made = crate::restore::Made {
            name: name.to_string(),
            created: vec![name.to_string()],
            stamp,
        };
        let w = crate::restore::write_through_proxy(self.g, repo, snap, hw, &made, &p)?;
        if hw.firmware == "efi"
            && let Some(f) = snap.file(&format!("{vm}.nvram"))
        {
            let mut nv = Vec::new();
            repo.restore_file(f, &mut nv)?;
            upload_text(
                self.g,
                &self.host,
                &self.ds,
                &format!("{name}/{name}.nvram"),
                &nv,
            )?;
        }
        Ok(w)
    }

    fn power_on_isolated(&self, name: &str) -> Res<()> {
        guarded_power_on(self.g, name)
    }

    fn guest_heartbeat(&self, name: &str) -> String {
        heartbeat(self.g, name)
    }
}

fn restore_and_boot(
    target: &dyn RestoreTarget,
    repo: &Repo,
    snap: &crate::store::snapshot::Snapshot,
    vm: &str,
    hw: &Hardware,
    c: &mut Check,
) -> Res<()> {
    let name = format!("{BOOTCHECK_PREFIX}{vm}");
    let t0 = Instant::now();
    let w = target.restore(&name, vm, hw, repo, snap)?;
    c.restore_seconds = Some(t0.elapsed().as_secs());
    c.restored_bytes = w.bytes;
    c.written_bytes = w.written_bytes;
    c.chunks_verified = w.chunks_verified;
    c.restore_via = Some(w.via.clone());
    log(&format!(
        "{vm}: restored {} GB ({} GB written) via {} in {} s, {} chunks verified",
        gb(w.bytes),
        gb(w.written_bytes),
        w.via,
        t0.elapsed().as_secs(),
        w.chunks_verified
    ));
    target.power_on_isolated(&name)?;
    let t1 = Instant::now();
    let mut last = String::new();
    while t1.elapsed() < HEARTBEAT_LIMIT {
        last = target.guest_heartbeat(&name);
        if last == "green" {
            c.heartbeat_seconds = Some(t1.elapsed().as_secs());
            log(&format!(
                "{vm}: VMware Tools heartbeat green after {} s on {}",
                t1.elapsed().as_secs(),
                target.kind()
            ));
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(10));
    }
    Err(format!(
        "no green heartbeat within {} s (last {last})",
        HEARTBEAT_LIMIT.as_secs()
    ))
}

fn teardown(g: &Govc, vm: &str, ds: Option<&str>) {
    let name = format!("{BOOTCHECK_PREFIX}{vm}");
    match g.destroy_if_present(&name) {
        Ok(true) => log(&format!("{vm}: {name} powered off and destroyed")),
        Ok(false) => {}
        Err(e) => log(&format!("{vm}: destroying {name} FAILED: {e}")),
    }
    if let Some(ds) = ds {
        let _ = capture(
            g.cmd()
                .args(["datastore.rm", "-ds", ds, "-f", &format!("{name}-disks")]),
        );
        let _ = capture(g.cmd().args(["datastore.rm", "-ds", ds, "-f", &name]));
    }
}

/// The working name of a restore and the name it gets once every disk is written and checked.
/// The working name carries `zz-`, so a failed restore can be destroyed like any engine VM.
pub fn restore_names(vm: &str, stamp: &str) -> (String, String) {
    (
        format!("{}{vm}-{stamp}", crate::paths::RESTORE_WORK_PREFIX),
        format!("{vm}-restored-{stamp}"),
    )
}

/// Restores a snapshot as a new VM `<vm>-restored-<stamp>`: powered off, its NIC on the
/// isolated port group, beside the original, which is not touched. The disks are written through
/// the host's proxy (HTTP upload as the fallback) and read back against the manifest.
pub fn restore_vm(snapshot: &str) -> Res<bool> {
    let (run, vm) =
        split_name(snapshot).ok_or_else(|| format!("bad snapshot name {snapshot:?}"))?;
    let (run, vm) = (run.to_string(), vm.to_string());
    let _job = crate::journal::job("restore-vm", Some(&run))?;
    let g = Govc::from_creds()?;
    let repo = crate::store::open_default()?;
    let snap = repo.load_snapshot(snapshot)?;
    let hw = hardware(&snap.meta)?;
    let (host, _) = candidate_hosts(&g)?
        .into_iter()
        .next()
        .ok_or_else(|| format!("no host carries {ISOLATED_PG} on an uplink-free vSwitch"))?;
    let (ds, ds_free) = host_datastore(&g, &host)?;
    let need: u64 = hw.disks.iter().map(|d| d.capacity).sum();
    if ds_free < need + need / 10 {
        return Err(format!(
            "{ds} has {} GB free, {} GB needed",
            gb(ds_free),
            gb(need + need / 10)
        ));
    }
    let (work, name) = restore_names(&vm, &crate::util::stamp(unix_now()));
    if g.vm_info(&name)?.is_some() {
        return Err(format!("{name} exists; a restore never writes over a VM"));
    }
    log(&format!(
        "{vm}: restoring run {run} as {name} on {host}, {ds}"
    ));
    let inv = crate::inventory::refresh(&g, &crate::paths::default_vms()?).unwrap_or(Value::Null);
    let mut proxies = crate::proxy::Session::start(&g, inv.clone(), !inv.is_null());
    let t0 = Instant::now();
    let r = {
        let target = VSphere {
            g: &g,
            host: host.clone(),
            ds: ds.clone(),
            proxies: std::cell::RefCell::new(&mut proxies),
        };
        target.restore(&work, &vm, &hw, &repo, &snap)
    };
    proxies.finish(&g);
    let w = match r {
        Ok(w) => w,
        Err(e) => {
            match g.destroy_if_present(&work) {
                Ok(_) => {}
                Err(d) => log(&format!("{vm}: destroying {work} FAILED: {d}")),
            }
            let _ =
                capture(
                    g.cmd()
                        .args(["datastore.rm", "-ds", &ds, "-f", &format!("{work}-disks")]),
                );
            let _ = capture(g.cmd().args(["datastore.rm", "-ds", &ds, "-f", &work]));
            return Err(format!("restore of {snapshot} failed and was removed: {e}"));
        }
    };
    // Marked before the rename, so a failed rename leaves a VM cleanup renames, never destroys.
    mark_restore(&work, Some(&name))?;
    rename_restore(&g, &work, &name).map_err(|e| {
        format!("{work} is restored and verified, but the rename to {name} failed ({e}); cleanup renames it")
    })?;
    let msg = format!(
        "restored {name} on {}, {ds}: {} GB via {} in {} s, {} chunks read back equal; powered off, NIC on {ISOLATED_PG}",
        host.rsplit('/').next().unwrap_or(&host),
        gb(w.bytes),
        w.via,
        t0.elapsed().as_secs(),
        w.chunks_verified
    );
    log(&format!("{vm}: {msg}"));
    println!("{msg}");
    Ok(true)
}

pub fn run(vms: &[String]) -> Res<bool> {
    run_checks(vms, None)
}

pub fn run_point(point: &str) -> Res<bool> {
    let (_, vm) = split_name(point).ok_or("choose a valid snapshot")?;
    run_checks(&[vm.to_string()], Some(point))
}

fn run_checks(vms: &[String], point: Option<&str>) -> Res<bool> {
    // A successful check of an old backup must never clear the alert for the latest one.
    let state = if point.is_some() {
        "point-checks.json"
    } else {
        "bootchecks.json"
    };
    for v in vms {
        if !valid_vm_name(v) {
            return Err(format!("bad VM name {v:?}"));
        }
    }
    let _job = crate::journal::job("bootcheck", None)?;
    let g = Govc::from_creds()?;
    let repo = crate::store::open_default()?;
    let inv = crate::inventory::refresh(&g, &crate::paths::default_vms()?).unwrap_or(Value::Null);
    let mut proxies = crate::proxy::Session::start(&g, inv.clone(), !inv.is_null());
    let mut checks = Vec::new();
    let mut unrecorded = None;
    for vm in vms {
        let mut c = Check {
            vm: vm.clone(),
            run: point.and_then(split_name).map(|(run, _)| run.to_owned()),
            result: "fail".into(),
            reason: None,
            host: None,
            datastore: None,
            started: rfc3339(unix_now()),
            restore_seconds: None,
            heartbeat_seconds: None,
            restored_bytes: 0,
            restore_via: None,
            written_bytes: 0,
            chunks_verified: 0,
        };
        log(&format!("{vm}: boot check"));
        match check_vm(&g, &repo, vm, point, &mut c, &mut proxies) {
            Ok(()) => c.result = "pass".into(),
            Err(e) => {
                log(&format!("{vm}: FAILED: {e}"));
                c.result = if e.ends_with("skipped") {
                    "skipped"
                } else {
                    "fail"
                }
                .into();
                c.reason = Some(e);
            }
        }
        teardown(&g, vm, c.datastore.as_deref());
        checks.push(c);
        // A result that cannot be recorded fails the run at its end; the other VMs are still checked.
        if let Err(e) = write_state_at(&Path::new(STATE_DIR).join(state), &checks) {
            log(&format!("{state} not written: {e}"));
            unrecorded = Some(e);
        }
    }
    proxies.finish(&g);
    if let Some(e) = unrecorded {
        return Err(format!("boot check results not recorded: {e}"));
    }
    let ok = checks.iter().all(|c| c.result == "pass");
    log(&format!(
        "boot checks: {} of {} passed",
        checks.iter().filter(|c| c.result == "pass").count(),
        checks.len()
    ));
    Ok(ok)
}

/// Unreadable is an error and the file is left as it is: it holds the other VMs' latest results.
fn write_state_at(path: &Path, checks: &[Check]) -> Res<()> {
    let _l = crate::util::state_lock(path)?;
    let mut history: Vec<Value> =
        crate::util::read_json_shaped(path, "an object with a history array", |v| {
            v["history"].is_array()
        })?
        .and_then(|v| v["history"].as_array().cloned())
        .unwrap_or_default();
    // The newest result per VM replaces that VM's entry for this run; history keeps 200 rows.
    for c in checks {
        let row = serde_json::to_value(c).map_err(|e| e.to_string())?;
        history.retain(|h| {
            !(h["vm"] == row["vm"] && h["run"] == row["run"] && h["started"] == row["started"])
        });
        history.push(row);
    }
    let excess = history.len().saturating_sub(200);
    history.drain(..excess);
    let mut latest = serde_json::Map::new();
    for h in &history {
        if let Some(vm) = h["vm"].as_str() {
            latest.insert(vm.to_string(), h.clone());
        }
    }
    crate::util::write_json_locked(
        path,
        &json!({
            "schema": 1,
            "updated": rfc3339(unix_now()),
            "isolated_port_group": ISOLATED_PG,
            "heartbeat_limit_seconds": HEARTBEAT_LIMIT.as_secs(),
            "latest": latest,
            "history": history,
        }),
    )
}

/// Renames a verified restore, retried, and drops its mark once renamed.
fn rename_restore(g: &Govc, work: &str, name: &str) -> Res<()> {
    let mut last = String::new();
    for i in 0..3 {
        if i > 0 {
            std::thread::sleep(std::time::Duration::from_secs(5));
        }
        match g.run(&["vm.change", "-vm", work, "-name", name], "rename") {
            Ok(_) => return mark_restore(work, None),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn restores_path() -> std::path::PathBuf {
    Path::new(crate::paths::STATE_DIR).join("restores.json")
}

/// Verified restores still under their work name: work name to final name. Missing is none;
/// unreadable is an error naming the file, and then no restore work VM is destroyed.
fn verified_restores() -> Res<Value> {
    Ok(crate::util::read_json(&restores_path())?.unwrap_or_else(|| json!({})))
}

fn mark_restore(work: &str, name: Option<&str>) -> Res<()> {
    crate::util::update_json(&restores_path(), |cur| {
        let mut v = cur.filter(Value::is_object).unwrap_or_else(|| json!({}));
        let m = v.as_object_mut().expect("object");
        match name {
            Some(n) => {
                m.insert(work.to_string(), json!(n));
            }
            None => {
                m.remove(work);
            }
        }
        Ok(v)
    })
    .map(|_| ())
}

/// What `cleanup` acts through: vCenter and the mount units, or a fake in the tests.
pub trait CleanupOps {
    /// The names of every `zz-` VM.
    fn engine_vms(&self) -> Res<Vec<String>>;
    fn destroy(&self, name: &str) -> Res<bool>;
    fn teardown_instant(&self, vm: &str) -> Res<()>;
    fn rename_restore(&self, work: &str, name: &str) -> Res<()>;
    /// The snapshot names of the engine's mounts.
    fn mounts(&self) -> Vec<String>;
    fn unmount(&self, vm: &str, run: &str) -> Res<()>;
}

struct LiveOps<'a>(&'a Govc);

impl CleanupOps for LiveOps<'_> {
    fn engine_vms(&self) -> Res<Vec<String>> {
        let list = self
            .0
            .run(&["find", "/", "-type", "m", "-name", "zz-*"], "find VMs")?;
        Ok(list
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(|p| p.rsplit('/').next().unwrap_or("").to_string())
            .collect())
    }
    fn destroy(&self, name: &str) -> Res<bool> {
        self.0.destroy_if_present(name)
    }
    fn teardown_instant(&self, vm: &str) -> Res<()> {
        crate::instant::teardown_locked(self.0, vm)
    }
    fn rename_restore(&self, work: &str, name: &str) -> Res<()> {
        rename_restore(self.0, work, name)
    }
    fn mounts(&self) -> Vec<String> {
        // Unread mounts are none to remove: cleanup only unmounts what it lists.
        match crate::mount::active() {
            Ok(a) => a.into_iter().map(|(n, _)| n).collect(),
            Err(e) => {
                log(&format!("cleanup: mounts left alone: {e}"));
                Vec::new()
            }
        }
    }
    fn unmount(&self, vm: &str, run: &str) -> Res<()> {
        crate::mount::unmount(vm, run)
    }
}

/// Removes what interrupted runs left, holding the engine lock so no job is mid-step: stale
/// clones, boot-check and restore work VMs, instant VMs no session owns, and the mounts the
/// engine's own jobs left (see `mount::verdict`). An instant VM that instant.json records as
/// starting, running or keeping is a user's and stays, with its mount; a verified restore whose
/// rename failed is renamed, not destroyed. One failure does not stop the rest; every failure is
/// in the error.
pub fn cleanup() -> Res<()> {
    let _lock = crate::util::engine_lock()?;
    let g = Govc::from_creds()?;
    if let Err(e) = crate::proxy::cleanup_all(&g) {
        log(&format!("proxy cleanup: {e}"));
    }
    let errs = cleanup_with(
        &LiveOps(&g),
        &crate::instant::read_state(),
        &verified_restores(),
        &crate::mount::owners(),
        unix_now(),
        &crate::mount::owner_alive,
    );
    crate::mount::write_state();
    if errs.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "cleanup finished with {} problem(s): {}",
            errs.len(),
            errs.join("; ")
        ))
    }
}

/// `cleanup` on given state: returns every failure, after trying every step.
pub fn cleanup_with(
    ops: &dyn CleanupOps,
    instant: &Res<Value>,
    verified: &Res<Value>,
    owners: &Res<Value>,
    now: u64,
    alive: &dyn Fn(&Value) -> bool,
) -> Vec<String> {
    let mut errs = Vec::new();
    if let Err(e) = instant {
        errs.push(format!("{e}; instant VMs and every mount were left"));
    }
    if let Err(e) = verified {
        errs.push(format!("{e}; restore work VMs were left"));
    }
    match ops.engine_vms() {
        Err(e) => errs.push(format!("listing the zz- VMs: {e}")),
        Ok(names) => {
            for name in names {
                if let Some(vm) = name.strip_prefix(crate::paths::INSTANT_PREFIX) {
                    let Ok(st) = instant else {
                        log(&format!("left {name}: instant.json is unreadable"));
                        continue;
                    };
                    if let Some(s) = crate::instant::active_status(st, vm) {
                        log(&format!("left {name}: an instant VM, {s}"));
                        continue;
                    }
                    match ops.teardown_instant(vm) {
                        Ok(()) => log(&format!("removed stale {name}")),
                        Err(e) => errs.push(format!("stale {name}: {e}")),
                    }
                    continue;
                }
                match verified {
                    Ok(v) => {
                        if let Some(to) = v[name.as_str()].as_str() {
                            match ops.rename_restore(&name, to) {
                                Ok(()) => log(&format!("renamed verified restore {name} to {to}")),
                                Err(e) => errs
                                    .push(format!("verified restore {name}: rename failed: {e}")),
                            }
                            continue;
                        }
                    }
                    Err(_) if name.starts_with(crate::paths::RESTORE_WORK_PREFIX) => {
                        log(&format!("left {name}: restores.json is unreadable"));
                        continue;
                    }
                    Err(_) => {}
                }
                let ours = [
                    crate::paths::CLONE_PREFIX,
                    BOOTCHECK_PREFIX,
                    crate::paths::RESTORE_WORK_PREFIX,
                ]
                .iter()
                .any(|p| name.starts_with(p));
                if ours {
                    match ops.destroy(&name) {
                        Ok(true) => log(&format!("destroyed stale {name}")),
                        Ok(false) => {}
                        Err(e) => errs.push(format!("destroying stale {name}: {e}")),
                    }
                }
            }
        }
    }
    let (st, own) = match (instant, owners) {
        (Ok(st), Ok(own)) => (st, own),
        (Err(_), _) => return errs,
        (_, Err(e)) => {
            errs.push(format!("{e}; every mount was left"));
            return errs;
        }
    };
    for name in ops.mounts() {
        let Some((run, vm)) = split_name(&name) else {
            continue;
        };
        if crate::instant::active_status(st, vm).is_some()
            && st["vms"][vm]["run"].as_str() == Some(run)
        {
            log(&format!("left mount {name}: an instant VM runs from it"));
            continue;
        }
        match crate::mount::verdict(own["owners"].get(&name), now, alive) {
            crate::mount::Keep::Leave(why) => log(&format!("left mount {name}: {why}")),
            crate::mount::Keep::Remove(why) => match ops.unmount(vm, run) {
                Ok(()) => log(&format!("unmounted {name}: {why}")),
                Err(e) => errs.push(format!("unmount {name}: {e}")),
            },
        }
    }
    errs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hw() -> Hardware {
        Hardware {
            cpus: 2,
            memory_mb: 4096,
            guest_id: "ubuntu64Guest".into(),
            firmware: "bios".into(),
            controller: "pvscsi".into(),
            nic_adapter: "vmxnet3".into(),
            disks: vec![],
            secure_boot: false,
            nics: vec![],
        }
    }

    /// A fake vCenter and mount table: every action is recorded; listed names fail on purpose.
    struct Fake {
        vms: Vec<String>,
        fail: Vec<String>,
        mounts: Vec<String>,
        done: std::cell::RefCell<Vec<String>>,
    }

    impl CleanupOps for Fake {
        fn engine_vms(&self) -> Res<Vec<String>> {
            Ok(self.vms.clone())
        }
        fn destroy(&self, name: &str) -> Res<bool> {
            if self.fail.iter().any(|f| f == name) {
                return Err("vm.destroy failed: task error".into());
            }
            self.done.borrow_mut().push(format!("destroy {name}"));
            Ok(true)
        }
        fn teardown_instant(&self, vm: &str) -> Res<()> {
            self.done.borrow_mut().push(format!("teardown {vm}"));
            Ok(())
        }
        fn rename_restore(&self, work: &str, name: &str) -> Res<()> {
            self.done.borrow_mut().push(format!("rename {work} {name}"));
            Ok(())
        }
        fn mounts(&self) -> Vec<String> {
            self.mounts.clone()
        }
        fn unmount(&self, vm: &str, run: &str) -> Res<()> {
            self.done.borrow_mut().push(format!("unmount {run}_{vm}"));
            Ok(())
        }
    }

    const NOW: u64 = 1_800_000_000;

    fn fake(vms: &[&str], fail: &[&str], mounts: &[&str]) -> Fake {
        Fake {
            vms: vms.iter().map(|s| s.to_string()).collect(),
            fail: fail.iter().map(|s| s.to_string()).collect(),
            mounts: mounts.iter().map(|s| s.to_string()).collect(),
            done: Default::default(),
        }
    }

    fn owners() -> Res<Value> {
        Ok(json!({"owners": {
            "20261116-070000_secrets": {"owner": "bootcheck", "since_unix": NOW - 60},
            "20261116-070000_Wiki": {"owner": "browse", "since_unix": NOW - 3600},
        }}))
    }

    /// One VM that cannot be destroyed does not stop the others, nor the unmounts after them.
    #[test]
    fn cleanup_continues_past_a_failure() {
        let f = fake(
            &[
                "zz-bootcheck-secrets",
                "zz-airgap-Wiki",
                "zz-bootcheck-monitor",
            ],
            &["zz-bootcheck-secrets"],
            &["20261116-070000_secrets", "20261116-070000_Wiki"],
        );
        let errs = cleanup_with(
            &f,
            &Ok(json!({"vms": {}})),
            &Ok(json!({})),
            &owners(),
            NOW,
            &|_| false,
        );
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].contains("zz-bootcheck-secrets"));
        let done = f.done.borrow();
        assert!(
            done.contains(&"destroy zz-airgap-Wiki".to_string()),
            "{done:?}"
        );
        assert!(done.contains(&"destroy zz-bootcheck-monitor".to_string()));
        // The boot check's leftover mount goes; the browse mount an hour old stays.
        assert!(done.contains(&"unmount 20261116-070000_secrets".to_string()));
        assert!(
            !done
                .iter()
                .any(|d| d.contains("Wiki") && d.starts_with("unmount"))
        );
    }

    #[test]
    fn selected_boot_checks_read_only_the_requested_manifest() -> Res<()> {
        let t = crate::testdir::TempDir::new("bootcheck-points");
        let key = [42; 32];
        Repo::init(&t.0, &key, 16 * 1024, 256 * 1024)?;
        let repo = Repo::open(&t.0, &key)?;
        for run in ["20261116-030000", "20261117-030000"] {
            let point = crate::store::snapshot::Snapshot {
                vm: "Demo_vm".into(),
                run: run.into(),
                time: "2026-11-17T03:00:00Z".into(),
                meta: json!({}),
                files: vec![],
            };
            repo.save_snapshot(&point)?;
        }
        let selected = "20261116-030000_Demo_vm";
        assert_eq!(
            check_snapshot(&repo, "Demo_vm", None)?.run,
            "20261117-030000"
        );
        assert_eq!(
            check_snapshot(&repo, "Demo_vm", Some(selected))?.name(),
            selected
        );
        assert!(check_snapshot(&repo, "Demo", Some(selected)).is_err());
        assert!(check_snapshot(&repo, "Demo_vm", Some("wrong")).is_err());
        repo.delete_snapshot(selected)?;
        assert!(check_snapshot(&repo, "Demo_vm", Some(selected)).is_err());
        assert_eq!(
            check_snapshot(&repo, "Demo_vm", None)?.run,
            "20261117-030000"
        );
        Ok(())
    }

    /// bootchecks.json carries every VM's latest result, which the console's boot-check alerts
    /// read: an unreadable file is never overwritten with this run's VMs alone, which would drop
    /// the others' failures (and clear their alerts) while their causes stand.
    #[test]
    fn an_unreadable_bootchecks_file_is_not_overwritten() {
        let t = crate::testdir::TempDir::new("bootchecks-state");
        let p = t.0.join("bootchecks.json");
        let check = |vm: &str, result: &str| Check {
            vm: vm.into(),
            run: None,
            result: result.into(),
            reason: None,
            host: None,
            datastore: None,
            started: "2026-11-16T03:30:00Z".into(),
            restore_seconds: None,
            heartbeat_seconds: None,
            restored_bytes: 0,
            restore_via: None,
            written_bytes: 0,
            chunks_verified: 0,
        };
        write_state_at(&p, &[check("monitor", "fail")]).unwrap();
        write_state_at(&p, &[check("secrets", "pass")]).unwrap();
        let v: Value = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();
        assert_eq!(v["latest"]["monitor"]["result"], "fail", "kept across runs");
        let torn = b"{\"latest\": {\"monitor\": {\"result\": \"fa";
        fs::write(&p, torn).unwrap();
        assert!(write_state_at(&p, &[check("secrets", "pass")]).is_err());
        assert_eq!(fs::read(&p).unwrap(), torn);
        // JSON of another shape is unreadable too, never an empty history.
        for wrong in [&b"[]"[..], b"{}", b"{\"history\": {}}", b"null"] {
            fs::write(&p, wrong).unwrap();
            let r = write_state_at(&p, &[check("secrets", "pass")]);
            assert!(r.is_err(), "{}: {r:?}", String::from_utf8_lossy(wrong));
            assert_eq!(fs::read(&p).unwrap(), wrong);
        }
    }

    /// Unreadable instant.json: no instant VM is torn down and no mount is removed. Unreadable
    /// restores.json: no restore work VM is destroyed. Other leftovers still go.
    #[test]
    fn unreadable_state_blocks_what_depends_on_it() {
        let f = fake(
            &[
                "zz-instant-secrets",
                "zz-restore-secrets-20261116-070000",
                "zz-bootcheck-monitor",
            ],
            &[],
            &["20261116-070000_secrets"],
        );
        let errs = cleanup_with(
            &f,
            &Err("state file /var/lib/airgap-engine/instant.json is unreadable".into()),
            &Err("state file /var/lib/airgap-engine/restores.json is unreadable".into()),
            &owners(),
            NOW,
            &|_| false,
        );
        assert_eq!(errs.len(), 2, "{errs:?}");
        assert!(errs[0].contains("instant.json") && errs[1].contains("restores.json"));
        assert_eq!(
            *f.done.borrow(),
            vec!["destroy zz-bootcheck-monitor".to_string()]
        );
        // Readable and naming a verified restore: renamed, never destroyed.
        let g = fake(&["zz-restore-secrets-20261116-070000"], &[], &[]);
        let errs = cleanup_with(
            &g,
            &Ok(json!({"vms": {"secrets": {"status": "running", "run": "20261116-070000"}}})),
            &Ok(json!({"zz-restore-secrets-20261116-070000": "secrets-restored-20261116-070000"})),
            &Err("state file mounts.json is unreadable".into()),
            NOW,
            &|_| false,
        );
        assert_eq!(errs.len(), 1);
        assert_eq!(
            *g.done.borrow(),
            vec![
                "rename zz-restore-secrets-20261116-070000 secrets-restored-20261116-070000"
                    .to_string()
            ]
        );
    }

    #[test]
    fn created_off_and_isolated() {
        let a = create_args(
            "zz-bootcheck-secrets",
            &hw(),
            "/H/h",
            "local-ds-4",
            "d/disk0.vmdk",
        );
        assert!(a.contains(&"-on=false".to_string()));
        assert!(a.contains(&format!("-net={ISOLATED_PG}")));
        assert_eq!(a.iter().filter(|x| x.starts_with("-net=")).count(), 1);
        assert_eq!(a.last().map(String::as_str), Some("zz-bootcheck-secrets"));
    }

    #[test]
    fn descriptor_counts_sectors() {
        let d = descriptor("disk0-flat.vmdk", 42_949_672_960, "pvscsi");
        assert!(d.contains("RW 83886080 VMFS \"disk0-flat.vmdk\""));
        assert!(d.contains("ddb.geometry.cylinders = \"5221\""));
        assert!(d.contains("createType=\"vmfs\""));
    }
}
