//! Managed per-host proxies, `airgap-proxy-<host IP>`: one small VM on each ESXi host's local
//! datastore that hot-adds disks there, so a VM on any host is read (and a restore written)
//! locally instead of through vCenter.
//!
//! The engine deploys each proxy from the site file's `engine.proxy_template` (an Ubuntu cloud-init
//! template in vCenter) with a NoCloud seed that carries the
//! engine binary, an ssh host key and a client key whose `authorized_keys` line forces
//! `proxy-serve`. It powers a proxy on only for a run on its host, when vcenter.json shows the
//! host has room, updates the binary when its BLAKE3 differs from the engine's, seeds one that
//! does not answer again (then clones it anew if that fails), and powers it off afterwards. Every run starts, and every error path
//! ends, with `cleanup`: every disk but the proxy's own detached, then power off.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::govc::{Govc, ds_relative};
use crate::journal::{self, Resource};
use crate::proxyproto::{ProxyConn, norm_id, self_version};
use crate::util::{Res, log, rfc3339, unix_now};

pub const PROXY_PREFIX: &str = "airgap-proxy-";
pub const KEYS_DIR: &str = "/etc/airgap-engine/proxies";
/// extraConfig marking a VM as a proxy the engine deployed; proxy calls refuse a VM without it.
pub const ROLE_KEY: &str = "airgap.role";
pub const ROLE: &str = "proxy";
const CPUS: u32 = 2;
const MEMORY_MB: u64 = 2048;
/// Free memory a host keeps after a proxy powers on.
const HOST_MARGIN_MB: u64 = 4096;
/// A host above this share of its CPU is under pressure.
const HOST_CPU_LIMIT: f64 = 0.8;
const BOOT_LIMIT: Duration = Duration::from_secs(420);

/// `/DC/host/Cluster 2/192.0.2.13` -> `airgap-proxy-192.0.2.13`.
pub fn name_for(host_path: &str) -> String {
    format!(
        "{PROXY_PREFIX}{}",
        host_path.rsplit('/').next().unwrap_or(host_path)
    )
}

pub fn is_proxy_name(name: &str) -> bool {
    name.strip_prefix(PROXY_PREFIX)
        .is_some_and(|ip| ip.parse::<std::net::Ipv4Addr>().is_ok())
}

pub fn keys_of(name: &str) -> PathBuf {
    Path::new(KEYS_DIR).join(name)
}

/// Written once a proxy has answered with the keys its seed carried; a proxy without it never
/// took a seed, so `ensure` seeds it again rather than waiting on it.
fn seeded_marker(name: &str) -> PathBuf {
    keys_of(name).join("seeded")
}

/// The proxy's extraConfig carries the role marker.
pub fn has_role(info: &Value) -> bool {
    info["config"]["extraConfig"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|e| e["key"].as_str() == Some(ROLE_KEY) && e["value"].as_str() == Some(ROLE))
}

/// A disk on a proxy, from `vm.info -json`.
#[derive(Debug, Clone, PartialEq)]
pub struct Attached {
    pub key: i64,
    pub file: String,
    pub parent: Option<String>,
    pub uuid: String,
    pub capacity: u64,
}

pub fn attached(info: &Value) -> Vec<Attached> {
    crate::govc::devices(info)
        .iter()
        .filter(|d| d["backing"]["fileName"].is_string() && d["capacityInBytes"].is_u64())
        .map(|d| Attached {
            key: d["key"].as_i64().unwrap_or(0),
            file: d["backing"]["fileName"].as_str().unwrap_or("").to_string(),
            parent: d["backing"]["parent"]["fileName"]
                .as_str()
                .map(str::to_string),
            uuid: d["backing"]["uuid"].as_str().unwrap_or("").to_string(),
            capacity: d["capacityInBytes"].as_u64().unwrap_or(0),
        })
        .collect()
}

/// The proxy's own system disk: `[ds] <name>/<name>.vmdk`, with no parent. Every other disk is
/// one the engine attached and is detached by `cleanup`.
pub fn is_own_disk(name: &str, d: &Attached) -> bool {
    d.parent.is_none() && ds_relative(&d.file) == format!("{name}/{name}.vmdk")
}

/// A child delta the engine created on the proxy (a read-only HotAdd): in the proxy's folder,
/// with a parent. Its files are deleted after detach; any other disk's files are always kept.
pub fn is_own_delta(name: &str, d: &Attached) -> bool {
    d.parent.is_some() && ds_relative(&d.file).starts_with(&format!("{name}/"))
}

/// The vCenter calls proxy cleanup needs: govc in production, a fake in the guard test.
pub trait Ops {
    fn disks(&self, proxy: &str) -> Res<Vec<Attached>>;
    /// Removes the device from the VM, keeping every file.
    fn detach_keep(&self, proxy: &str, key: i64) -> Res<()>;
    /// Deletes a child delta's own files from the proxy's folder.
    fn delete_delta(&self, proxy: &str, file: &str) -> Res<()>;
    fn powered_on(&self, proxy: &str) -> Res<bool>;
    fn power_off(&self, proxy: &str) -> Res<()>;
}

/// Detaches every disk but the proxy's own, deletes the deltas the engine made, and powers the
/// proxy off. Returns the disks detached. Each step runs even when an earlier one failed.
pub fn cleanup(ops: &dyn Ops, proxy: &str) -> Res<usize> {
    let mut errors = Vec::new();
    let mut n = 0;
    match ops.disks(proxy) {
        Ok(disks) => {
            for d in disks.iter().filter(|d| !is_own_disk(proxy, d)) {
                match ops.detach_keep(proxy, d.key) {
                    Ok(()) => {
                        n += 1;
                        if is_own_delta(proxy, d)
                            && let Err(e) = ops.delete_delta(proxy, &d.file)
                        {
                            errors.push(e);
                        }
                    }
                    Err(e) => errors.push(e),
                }
            }
        }
        Err(e) => errors.push(e),
    }
    match ops.powered_on(proxy) {
        Ok(true) => {
            if let Err(e) = ops.power_off(proxy) {
                errors.push(e);
            }
        }
        Ok(false) => {}
        Err(e) => errors.push(e),
    }
    if errors.is_empty() {
        // Nothing of the job's is left on it: its journaled disks and power-on are released.
        journal::release_proxy(proxy, "proxy cleaned up and powered off");
        Ok(n)
    } else {
        Err(format!("{proxy} cleanup: {}", errors.join("; ")))
    }
}

/// Powers a proxy on through the isolation check, journaled first so a job that dies leaves
/// reconcile a proxy to clean up and power off.
fn power_on(g: &Govc, name: &str) -> Res<()> {
    journal::acquire(Resource::ProxyOn {
        proxy: name.to_string(),
    })?;
    crate::isolation::proxy_power_on(g, name)
}

/// Runs `f` with a proxy in use; on any error, and on a panic, the proxy is cleaned up before
/// this returns.
pub fn guarded<T>(ops: &dyn Ops, proxy: &str, f: impl FnOnce() -> Res<T>) -> Res<T> {
    struct OnUnwind<'a>(&'a dyn Ops, &'a str, bool);
    impl Drop for OnUnwind<'_> {
        fn drop(&mut self) {
            if !self.2 {
                let _ = cleanup(self.0, self.1);
            }
        }
    }
    let mut g = OnUnwind(ops, proxy, false);
    let r = f();
    g.2 = true;
    if r.is_err()
        && let Err(e) = cleanup(ops, proxy)
    {
        journal::cleanup_error(&e);
    }
    r
}

/// The govc implementation of `Ops`.
pub struct GovcOps<'a>(pub &'a Govc);

impl GovcOps<'_> {
    fn info(&self, proxy: &str) -> Res<Value> {
        if !is_proxy_name(proxy) {
            return Err(format!("{proxy} is not a proxy name"));
        }
        let i = self
            .0
            .vm_info(proxy)?
            .ok_or_else(|| format!("{proxy} not found"))?;
        if !has_role(&i) {
            return Err(format!("{proxy} lacks {ROLE_KEY}={ROLE}; refused"));
        }
        Ok(i)
    }
}

impl Ops for GovcOps<'_> {
    fn disks(&self, proxy: &str) -> Res<Vec<Attached>> {
        Ok(attached(&self.info(proxy)?))
    }

    fn detach_keep(&self, proxy: &str, key: i64) -> Res<()> {
        let i = self.info(proxy)?;
        let ls = self.0.run(&["device.ls", "-vm", proxy], "device.ls")?;
        // govc names disks disk-<controller>-<unit>; find the one with this key.
        let dev = crate::govc::devices(&i)
            .into_iter()
            .find(|d| d["key"].as_i64() == Some(key))
            .ok_or_else(|| format!("{proxy}: no device {key}"))?;
        let want = format!(
            "disk-{}-{}",
            dev["controllerKey"].as_i64().unwrap_or(-1),
            dev["unitNumber"].as_i64().unwrap_or(-1)
        );
        if !crate::govc::parse_device_ls(&ls)
            .iter()
            .any(|(n, _)| *n == want)
        {
            return Err(format!("{proxy}: {want} not in device.ls"));
        }
        self.0
            .run(&["device.remove", "-vm", proxy, "-keep", &want], "detach")?;
        log(&format!("{proxy}: detached {want}, files kept"));
        Ok(())
    }

    fn delete_delta(&self, proxy: &str, file: &str) -> Res<()> {
        let ds = crate::govc::datastore_of(file);
        let rel = ds_relative(file);
        let (dir, base) = rel
            .rsplit_once('/')
            .ok_or_else(|| format!("{file}: no folder"))?;
        if dir != proxy {
            return Err(format!("{file} is outside {proxy}'s folder; kept"));
        }
        let stem = base
            .strip_suffix(".vmdk")
            .ok_or_else(|| format!("{file}: not a vmdk"))?;
        if stem == proxy {
            return Err(format!("{file} is the proxy's own disk; kept"));
        }
        // Each file of this delta by name, through the file manager: never a whole-disk delete
        // that could reach a parent.
        let ls = self
            .0
            .run(&["datastore.ls", "-ds", &ds, &format!("{proxy}/")], "ls")?;
        for f in ls.lines().map(str::trim) {
            if f == base || f.starts_with(&format!("{stem}-")) {
                self.0.run(
                    &[
                        "datastore.rm",
                        "-ds",
                        &ds,
                        "-t=false",
                        "-f",
                        &format!("{proxy}/{f}"),
                    ],
                    "delete delta",
                )?;
            }
        }
        log(&format!("{proxy}: deleted delta {base}"));
        Ok(())
    }

    fn powered_on(&self, proxy: &str) -> Res<bool> {
        Ok(self.info(proxy)?["runtime"]["powerState"].as_str() == Some("poweredOn"))
    }

    fn power_off(&self, proxy: &str) -> Res<()> {
        self.info(proxy)?;
        // A guest shutdown first; a hard power-off when it does not finish in a minute.
        let _ = self.0.run(&["vm.power", "-s", proxy], "vm.power -s");
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(60) {
            if !self.powered_on(proxy)? {
                log(&format!("{proxy}: powered off"));
                return Ok(());
            }
            std::thread::sleep(Duration::from_secs(3));
        }
        self.0
            .run(&["vm.power", "-off", "-force", proxy], "power off")?;
        log(&format!("{proxy}: powered off (forced)"));
        Ok(())
    }
}

/// Every proxy in vCenter.
pub fn list(g: &Govc) -> Res<Vec<String>> {
    let s = g.run(
        &[
            "find",
            "/",
            "-type",
            "m",
            "-name",
            &format!("{PROXY_PREFIX}*"),
        ],
        "find proxies",
    )?;
    Ok(s.lines()
        .filter_map(|p| p.trim().rsplit('/').next())
        .filter(|n| is_proxy_name(n))
        .map(str::to_string)
        .collect())
}

/// Start of a run, end of a run, and `airgap-engine proxy-cleanup`: every proxy cleaned up.
pub fn cleanup_all(g: &Govc) -> Res<()> {
    let ops = GovcOps(g);
    let mut errors = Vec::new();
    for p in list(g)? {
        match cleanup(&ops, &p) {
            Ok(0) => {}
            Ok(n) => log(&format!("{p}: {n} disk(s) left attached were detached")),
            Err(e) => {
                journal::cleanup_error(&e);
                errors.push(e);
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

// ---------------------------------------------------------------- placement and load

/// Whether the host has room for a proxy, from vcenter.json's host entry.
pub fn host_has_room(host: &Value) -> Res<()> {
    let total = host["memory_mb"].as_u64().unwrap_or(0);
    let used = host["memory_used_mb"].as_u64().unwrap_or(u64::MAX);
    let free = total.saturating_sub(used);
    if free < MEMORY_MB + HOST_MARGIN_MB {
        return Err(format!(
            "host has {free} MB free, a proxy needs {} MB",
            MEMORY_MB + HOST_MARGIN_MB
        ));
    }
    if let (Some(cpu), Some(cap)) = (host["cpu_used_mhz"].as_f64(), host["cpu_mhz"].as_f64())
        && cap > 0.0
        && cpu / cap > HOST_CPU_LIMIT
    {
        return Err(format!(
            "host CPU at {:.0} percent, the limit is {:.0}",
            cpu / cap * 100.0,
            HOST_CPU_LIMIT * 100.0
        ));
    }
    Ok(())
}

/// The host's local VMFS datastore with the most free space, from vcenter.json.
pub fn local_datastore(inv: &Value, host_ref: &str) -> Res<String> {
    inv["datastores"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, d)| {
            d["type"].as_str() == Some("VMFS")
                && d["hosts"]
                    .as_array()
                    .is_some_and(|h| h.len() == 1 && h[0] == host_ref)
        })
        .max_by_key(|(_, d)| d["free"].as_u64().unwrap_or(0))
        .map(|(n, _)| n.clone())
        .ok_or_else(|| format!("{host_ref} has no local VMFS datastore in vcenter.json"))
}

/// The host's entry in vcenter.json by its inventory path.
pub fn host_entry<'a>(inv: &'a Value, host_path: &str) -> Option<(&'a str, &'a Value)> {
    inv["hosts"]
        .as_object()?
        .iter()
        .find(|(_, h)| h["path"].as_str() == Some(host_path))
        .map(|(k, h)| (k.as_str(), h))
}

// ---------------------------------------------------------------- deploy and ready

/// The cloud-init user-data: root's only key forces `proxy-serve`, the host key is the one the
/// engine generated (so it is pinned before first contact), and the binary comes off the seed.
pub fn user_data(name: &str, client_pub: &str, host_priv: &str, host_pub: &str) -> String {
    let indent = |s: &str| {
        s.trim_end()
            .lines()
            .map(|l| format!("    {l}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "#cloud-config\n\
         hostname: {host}\n\
         disable_root: false\n\
         ssh_pwauth: false\n\
         ssh_deletekeys: true\n\
         ssh_genkeytypes: []\n\
         ssh_keys:\n  ed25519_private: |\n{priv_}\n  ed25519_public: {pub_}\n\
         write_files:\n\
         - path: /root/.ssh/authorized_keys\n  permissions: '0600'\n  content: |\n    command=\"{bin} proxy-serve\",no-pty,no-port-forwarding,no-agent-forwarding,no-X11-forwarding {client}\n\
         runcmd:\n\
         - [sh, -c, 'mkdir -p /mnt/airgap-seed && mount -o ro LABEL=CIDATA /mnt/airgap-seed && install -m 0755 /mnt/airgap-seed/airgap-engine {bin} && umount /mnt/airgap-seed']\n\
         - [sh, -c, 'rm -f /etc/netplan/00-installer-config.yaml']\n\
         - [systemctl, enable, --now, ssh]\n",
        host = name.replace('.', "-"),
        priv_ = indent(host_priv),
        pub_ = host_pub.trim(),
        client = client_pub.trim(),
        bin = crate::proxyproto::PROXY_BIN,
    )
}

pub const NETWORK_CONFIG: &str =
    "version: 2\nethernets:\n  lan:\n    match:\n      name: \"e*\"\n    dhcp4: true\n";

fn ssh_keygen(path: &Path, comment: &str) -> Res<()> {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(path.with_extension("pub"));
    crate::util::checked(
        std::process::Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-C", comment, "-f"])
            .arg(path),
        "ssh-keygen",
    )
    .map(|_| ())
}

/// Builds the seed ISO for a proxy (keys made fresh), returning its local path.
fn build_seed(name: &str) -> Res<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let kd = keys_of(name);
    std::fs::create_dir_all(&kd).map_err(|e| format!("{}: {e}", kd.display()))?;
    let _ = std::fs::remove_file(seeded_marker(name));
    std::fs::set_permissions(&kd, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| e.to_string())?;
    ssh_keygen(&kd.join("client"), "airgap-engine@backups")?;
    ssh_keygen(&kd.join("host"), name)?;
    let read = |f: &str| std::fs::read_to_string(kd.join(f)).map_err(|e| format!("{f}: {e}"));
    let host_pub = read("host.pub")?;
    std::fs::write(kd.join("known_hosts"), format!("* {}", host_pub.trim()))
        .map_err(|e| e.to_string())?;
    let seed = Path::new("/run/airgap-engine").join(format!("seed-{name}"));
    let _ = std::fs::remove_dir_all(&seed);
    let root = seed.join("root");
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    std::fs::set_permissions(&seed, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| e.to_string())?;
    std::fs::write(
        root.join("user-data"),
        user_data(name, &read("client.pub")?, &read("host")?, &host_pub),
    )
    .map_err(|e| e.to_string())?;
    std::fs::write(
        root.join("meta-data"),
        format!(
            "instance-id: {name}-{}\nlocal-hostname: {}\n",
            unix_now(),
            name.replace('.', "-")
        ),
    )
    .map_err(|e| e.to_string())?;
    std::fs::write(root.join("network-config"), NETWORK_CONFIG).map_err(|e| e.to_string())?;
    std::fs::copy("/proc/self/exe", root.join("airgap-engine")).map_err(|e| e.to_string())?;
    let iso = seed.join("seed.iso");
    crate::util::checked(
        std::process::Command::new("genisoimage")
            .args(["-quiet", "-J", "-r", "-V", "CIDATA", "-o"])
            .arg(&iso)
            .arg(&root),
        "genisoimage",
    )?;
    Ok(iso)
}

/// Clones, configures and first-boots a proxy on a host. The seed (which carried the host's
/// private key) is ejected and deleted once the proxy answers.
pub fn deploy(g: &Govc, host_path: &str, ds: &str) -> Res<()> {
    let name = name_for(host_path);
    if g.vm_info(&name)?.is_some() {
        return Err(format!("{name} exists"));
    }
    let template = crate::site::string("engine.proxy_template")?;
    log(&format!("{name}: deploying on {host_path} [{ds}]"));
    g.run(
        &[
            "vm.clone",
            "-vm",
            &template,
            "-host",
            host_path,
            "-ds",
            ds,
            "-on=false",
            &format!("-c={CPUS}"),
            &format!("-m={MEMORY_MB}"),
            &name,
        ],
        "clone the template",
    )?;
    g.run(
        &[
            "vm.change",
            "-vm",
            &name,
            "-e",
            &format!("{ROLE_KEY}={ROLE}"),
            "-e",
            "disk.EnableUUID=TRUE",
            "-e",
            "svga.vramSize=33554432",
            "-annotation",
            "airgap-engine proxy: powered on only for a backup or restore on this host",
        ],
        "configure the proxy",
    )?;
    seed_and_boot(g, &name, ds)
}

/// Seeds a powered-off proxy (fresh keys and instance-id) and boots it until it answers. Also the
/// cheap remedy for a proxy that never took its seed: no new clone is needed.
fn seed_and_boot(g: &Govc, name: &str, ds: &str) -> Res<()> {
    let name = name.to_string();
    // Both copies of the seed carry the proxy's ssh host key: journaled before they exist.
    let local = Resource::LocalPath {
        path: format!("/run/airgap-engine/seed-{name}"),
    };
    journal::acquire(local.clone())?;
    let iso = match build_seed(&name) {
        Ok(i) => i,
        Err(e) => {
            remove_local_seed(&local);
            return Err(format!("{name}: seed: {e}"));
        }
    };
    let seed = format!("{name}/seed.iso");
    let remote = Resource::DatastoreFile {
        ds: ds.to_string(),
        path: seed.clone(),
    };
    let r = (|| {
        journal::acquire(remote.clone())?;
        crate::bootcheck::upload_file(g, &iso, "", ds, &seed)
            .map_err(|e| format!("seed upload: {e}"))?;
        let cd = cdrom_of(g, &name)?;
        g.run(
            &[
                "device.cdrom.insert",
                "-vm",
                &name,
                "-device",
                &cd,
                "-ds",
                ds,
                &seed,
            ],
            "insert the seed",
        )?;
        g.run(&["device.connect", "-vm", &name, &cd], "connect the seed")?;
        power_on(g, &name)?;
        let ip = wait_ready(g, &name)?;
        std::fs::write(seeded_marker(&name), rfc3339(unix_now())).map_err(|e| e.to_string())?;
        Ok(ip)
    })();
    // The seed carries the proxy's host key, so it leaves the datastore on every outcome. The
    // guest holds the CD-ROM while it runs, so the proxy is powered off first.
    let ops = GovcOps(g);
    let off = cleanup(&ops, &name);
    let ejected = cdrom_of(g, &name).and_then(|cd| {
        g.run(
            &["device.cdrom.eject", "-vm", &name, "-device", &cd],
            "eject the seed",
        )
    });
    let removed = g.run(&["datastore.rm", "-ds", ds, "-f", &seed], "remove the seed");
    match &removed {
        Ok(_) => journal::release(&remote, "removed"),
        Err(e) => journal::failed(&remote, e),
    }
    let r = r.and_then(|ip| {
        off?;
        ejected?;
        log(&format!(
            "{name}: deployed, answered at {ip}; seed ejected and removed, powered off"
        ));
        Ok(())
    });
    if removed.is_err() {
        log(&format!(
            "{name}: [{ds}] {seed} may remain; it is journaled and reconcile removes it"
        ));
    }
    remove_local_seed(&local);
    r
}

fn remove_local_seed(local: &Resource) {
    if let Resource::LocalPath { path } = local {
        match std::fs::remove_dir_all(path) {
            Ok(()) => journal::release(local, "removed"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                journal::release(local, "already gone")
            }
            Err(e) => journal::failed(local, &e.to_string()),
        }
    }
}

fn cdrom_of(g: &Govc, name: &str) -> Res<String> {
    let ls = g.run(&["device.ls", "-vm", name], "device.ls")?;
    crate::govc::parse_device_ls(&ls)
        .into_iter()
        .find(|(_, t)| t == "VirtualCdrom")
        .map(|(n, _)| n)
        .ok_or_else(|| format!("{name} has no CD-ROM"))
}

/// The proxy's IPv4 address as VMware Tools reports it.
fn ip_of(g: &Govc, name: &str) -> Option<String> {
    let i = g.vm_info(name).ok()??;
    let ip = i["guest"]["ipAddress"].as_str()?.to_string();
    ip.parse::<std::net::Ipv4Addr>().ok().map(|_| ip)
}

/// Waits for an address and a proxy that answers `S`; returns the address.
fn wait_ready(g: &Govc, name: &str) -> Res<String> {
    let t = Instant::now();
    let mut last = String::from("no address yet");
    while t.elapsed() < BOOT_LIMIT {
        if let Some(ip) = ip_of(g, name) {
            match connect(name, &ip).and_then(|mut c| c.c.status().map(|_| ())) {
                Ok(()) => return Ok(ip),
                Err(e) => last = e,
            }
        }
        std::thread::sleep(Duration::from_secs(5));
    }
    Err(format!(
        "{name} did not answer within {} s: {last}",
        BOOT_LIMIT.as_secs()
    ))
}

fn connect(name: &str, ip: &str) -> Res<ProxyConn> {
    let k = keys_of(name);
    ProxyConn::connect(ip, &k.join("client"), &k.join("known_hosts"))
}

/// A proxy that is on, current and answering.
pub struct Ready {
    pub name: String,
    pub ip: String,
    pub ds: String,
}

impl Ready {
    pub fn connect(&self) -> Res<ProxyConn> {
        connect(&self.name, &self.ip)
    }
}

/// Makes the host's proxy ready: deployed if absent, powered on if the host has room, its
/// binary updated if it differs, redeployed once if it does not answer.
pub fn ensure(g: &Govc, inv: &Value, host_path: &str) -> Res<Ready> {
    let name = name_for(host_path);
    let (host_ref, host) =
        host_entry(inv, host_path).ok_or_else(|| format!("{host_path} not in vcenter.json"))?;
    host_has_room(host).map_err(|e| format!("{name}: {e}"))?;
    let ds = local_datastore(inv, host_ref)?;
    for attempt in 0..2 {
        let info = g.vm_info(&name)?;
        let r = match info {
            None => deploy(g, host_path, &ds).and_then(|_| bring_up(g, &name)),
            Some(i) if !has_role(&i) => {
                return Err(format!("{name} exists without {ROLE_KEY}={ROLE}; refused"));
            }
            Some(_) if !seeded_marker(&name).exists() => {
                log(&format!(
                    "{name}: never answered after a seed; seeding again"
                ));
                cleanup(&GovcOps(g), &name)
                    .and_then(|_| seed_and_boot(g, &name, &ds))
                    .and_then(|_| bring_up(g, &name))
            }
            Some(_) => bring_up(g, &name),
        };
        match r {
            Ok(ip) => {
                let ready = Ready {
                    name: name.clone(),
                    ip,
                    ds: ds.clone(),
                };
                record(
                    &name,
                    json!({"state": "on", "ip": ready.ip, "host": host_path,
                                     "datastore": ds, "version": self_version(), "error": null}),
                );
                return Ok(ready);
            }
            Err(e) if attempt == 0 => {
                // First a fresh seed on the same clone; only if that fails, a new clone.
                log(&format!("{name}: not ready ({e}); seeding again"));
                record(&name, json!({"error": e}));
                let ops = GovcOps(g);
                let reseeded = (|| {
                    if g.vm_info(&name)?.is_none() {
                        return Err("absent".to_string());
                    }
                    cleanup(&ops, &name)?;
                    seed_and_boot(g, &name, &ds)?;
                    bring_up(g, &name)
                })();
                if let Ok(ip) = reseeded {
                    record(&name, json!({"reseeded": rfc3339(unix_now())}));
                    let ready = Ready {
                        name: name.clone(),
                        ip,
                        ds: ds.clone(),
                    };
                    record(
                        &name,
                        json!({"state": "on", "ip": ready.ip, "host": host_path,
                               "datastore": ds, "version": self_version(), "error": null}),
                    );
                    return Ok(ready);
                }
                log(&format!("{name}: seeding again failed; redeploying"));
                record(&name, json!({"redeployed": rfc3339(unix_now())}));
                destroy(g, &name)?;
            }
            Err(e) => {
                record(&name, json!({"state": "failed", "error": e}));
                return Err(e);
            }
        }
    }
    Err(format!("{name}: not ready"))
}

/// Powers the proxy on (cleaned first), waits for it, and brings its binary to the engine's.
fn bring_up(g: &Govc, name: &str) -> Res<String> {
    let ops = GovcOps(g);
    if !ops.powered_on(name)? {
        // Nothing foreign may be attached when it starts.
        cleanup(&ops, name)?;
        power_on(g, name)?;
    }
    let ip = wait_ready(g, name)?;
    let mut c = connect(name, &ip)?;
    let st = c.c.status()?;
    let want = self_version();
    if st["version"].as_str() != Some(want.as_str()) {
        log(&format!(
            "{name}: binary {} differs from the engine's {}; updating",
            st["version"]
                .as_str()
                .unwrap_or("?")
                .get(..12)
                .unwrap_or("?"),
            want.get(..12).unwrap_or("?")
        ));
        let bin = std::fs::read("/proc/self/exe").map_err(|e| e.to_string())?;
        c.c.update(&bin)?;
        c.close();
        let mut c = connect(name, &ip)?;
        let v = c.c.status()?["version"].as_str().unwrap_or("").to_string();
        c.close();
        if v != want {
            return Err(format!("{name}: still at {v} after the update"));
        }
    } else {
        c.close();
    }
    Ok(ip)
}

/// Destroys a proxy (role checked) and its keys; the next `ensure` deploys it again.
pub fn destroy(g: &Govc, name: &str) -> Res<()> {
    let ops = GovcOps(g);
    let Some(i) = g.vm_info(name)? else {
        return Ok(());
    };
    if !is_proxy_name(name) || !has_role(&i) {
        return Err(format!("{name} is not an engine proxy; refused"));
    }
    let _ = cleanup(&ops, name);
    if ops.powered_on(name)? {
        g.run(&["vm.power", "-off", "-force", name], "power off")?;
    }
    g.run(&["vm.destroy", name], "destroy proxy")?;
    let _ = std::fs::remove_dir_all(keys_of(name));
    log(&format!("{name}: destroyed"));
    Ok(())
}

/// The proxies of one run: cleaned up when it starts and when it ends, made ready lazily per
/// host. A host whose proxy failed is not tried again in the same run.
pub struct Session {
    pub inv: Value,
    allowed: bool,
    failed: std::collections::BTreeMap<String, String>,
    used: std::collections::BTreeSet<String>,
}

impl Session {
    pub fn start(g: &Govc, inv: Value, allowed: bool) -> Self {
        if allowed && let Err(e) = cleanup_all(g) {
            log(&format!("proxy cleanup at the start of the run: {e}"));
        }
        Session {
            inv,
            allowed,
            failed: Default::default(),
            used: Default::default(),
        }
    }

    pub fn get(&mut self, g: &Govc, host_path: &str) -> Res<Ready> {
        if !self.allowed {
            return Err("proxies are not used in this run".into());
        }
        if let Some(e) = self.failed.get(host_path) {
            return Err(format!(
                "{} failed earlier in this run: {e}",
                name_for(host_path)
            ));
        }
        let t = Instant::now();
        match ensure(g, &self.inv, host_path) {
            Ok(r) => {
                self.used.insert(r.name.clone());
                record(
                    &r.name,
                    json!({"last_ready_seconds": t.elapsed().as_secs()}),
                );
                Ok(r)
            }
            Err(e) => {
                self.failed.insert(host_path.to_string(), e.clone());
                Err(e)
            }
        }
    }

    pub fn finish(self, g: &Govc) {
        if !self.allowed {
            return;
        }
        if let Err(e) = cleanup_all(g) {
            log(&format!("proxy cleanup at the end of the run: {e}"));
        }
        let _ = refresh_state(g);
    }
}

// ---------------------------------------------------------------- HotAdd

/// Attaches a disk to the proxy and returns the WWN the proxy will see it under. `link` makes a
/// child delta on the proxy (read-only access to a snapshot's disk); without it the disk itself
/// is attached read-write (a restore target, checked by the caller's guard first).
pub fn attach(g: &Govc, p: &Ready, file: &str, link: bool) -> Res<Attached> {
    let ds = crate::govc::datastore_of(file);
    let res = Resource::ProxyDisk {
        proxy: p.name.clone(),
        file: file.to_string(),
        link,
    };
    journal::acquire(res.clone())?;
    if let Err(e) = g.run(
        &[
            "vm.disk.attach",
            "-vm",
            &p.name,
            "-ds",
            &ds,
            &format!("-link={link}"),
            "-disk",
            &ds_relative(file),
        ],
        "hot-add",
    ) {
        if !crate::exec::has(&e, crate::exec::UNKNOWN) {
            journal::release(&res, "never attached");
        }
        return Err(e);
    }
    let info = g
        .vm_info(&p.name)?
        .ok_or_else(|| format!("{} vanished", p.name))?;
    let found = attached(&info).into_iter().find(|d| {
        if link {
            d.parent.as_deref() == Some(file) && is_own_delta(&p.name, d)
        } else {
            d.file == file
        }
    });
    found.ok_or_else(|| format!("{}: {file} not attached after hot-add", p.name))
}

/// Waits until the proxy sees the hot-added disk; returns its device id.
pub fn find_device(c: &mut ProxyConn, d: &Attached) -> Res<String> {
    let want = norm_id(&d.uuid);
    if want.is_empty() {
        return Err("the attached disk has no uuid".into());
    }
    let t = Instant::now();
    loop {
        c.c.rescan()?;
        let st = c.c.status()?;
        let devs = st["devices"].as_array().cloned().unwrap_or_default();
        if let Some(x) = devs
            .iter()
            .find(|x| x["id"].as_str() == Some(want.as_str()))
        {
            if x["size"].as_u64() != Some(d.capacity) {
                return Err(format!(
                    "device {want} has {} bytes, the disk {}",
                    x["size"], d.capacity
                ));
            }
            if x["in_use"].as_bool() == Some(true) {
                return Err(format!(
                    "device {want} is in use on the proxy: {}",
                    x["held_by"]
                ));
            }
            return Ok(want);
        }
        if t.elapsed() > Duration::from_secs(60) {
            let seen: Vec<String> = devs
                .iter()
                .map(|x| format!("{}={}", x["name"], x["id"]))
                .collect();
            return Err(format!(
                "the proxy does not see disk {want}; it sees {}",
                seen.join(", ")
            ));
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// Detaches one disk the engine attached (keeping its files; deleting a delta it made).
pub fn detach(g: &Govc, p: &Ready, d: &Attached) -> Res<()> {
    let ops = GovcOps(g);
    ops.detach_keep(&p.name, d.key)?;
    if is_own_delta(&p.name, d) {
        ops.delete_delta(&p.name, &d.file)?;
    }
    let (file, link) = match &d.parent {
        Some(parent) if is_own_delta(&p.name, d) => (parent.clone(), true),
        _ => (d.file.clone(), false),
    };
    journal::release(
        &Resource::ProxyDisk {
            proxy: p.name.clone(),
            file,
            link,
        },
        "detached",
    );
    Ok(())
}

// ---------------------------------------------------------------- state

/// Merges fields into a proxy's entry in `proxies.json`:
/// `{schema, updated, engine_version, proxies: [{host, vm, state, version, last_run: {run, time,
/// read_mb_per_s}, errors: [text], ...}]}`. An `error` field adds to `errors` (the last five);
/// `error: null` clears them, after a proxy came up healthy.
pub fn record(name: &str, fields: Value) {
    let path = Path::new(crate::paths::STATE_DIR).join("proxies.json");
    // Under the file's lock. An unreadable file is rebuilt: `proxies` rereads every proxy.
    let r = crate::util::update_json_with(&path, |cur| {
        if let Err(e) = &cur {
            log(&format!("proxies.json rebuilt: {e}"));
        }
        Ok(record_into(
            cur.ok().flatten().unwrap_or(Value::Null),
            name,
            &fields,
        ))
    });
    if let Err(e) = r {
        log(&format!("proxies.json: {e}"));
    }
}

fn record_into(mut v: Value, name: &str, fields: &Value) -> Value {
    if !v["proxies"].is_array() {
        v = json!({"proxies": []});
    }
    let list = v["proxies"].as_array_mut().expect("array");
    let i = match list.iter().position(|e| e["vm"].as_str() == Some(name)) {
        Some(i) => i,
        None => {
            list.push(json!({
                "vm": name,
                "host": name.strip_prefix(PROXY_PREFIX).unwrap_or(""),
                "state": "not deployed",
                "version": null,
                "last_run": null,
                "errors": [],
            }));
            list.len() - 1
        }
    };
    let e = &mut list[i];
    for (k, x) in fields.as_object().into_iter().flatten() {
        if k == "error" {
            if x.is_null() {
                e["errors"] = json!([]);
            } else {
                let mut errs = e["errors"].as_array().cloned().unwrap_or_default();
                errs.push(json!(format!(
                    "{}: {}",
                    rfc3339(unix_now()),
                    x.as_str().unwrap_or("")
                )));
                let excess = errs.len().saturating_sub(5);
                errs.drain(..excess);
                e["errors"] = json!(errs);
            }
        } else {
            e[k] = x.clone();
        }
    }
    e["checked"] = json!(rfc3339(unix_now()));
    list.sort_by(|a, b| a["host"].as_str().cmp(&b["host"].as_str()));
    v["schema"] = json!(1);
    v["updated"] = json!(rfc3339(unix_now()));
    v["engine_version"] = json!(self_version());
    v
}

/// `airgap-engine proxies`: each proxy's VM state from vCenter into proxies.json.
pub fn refresh_state(g: &Govc) -> Res<Value> {
    for p in list(g)? {
        let i = g.vm_info(&p)?;
        let (power, host) = match &i {
            Some(i) => (
                i["runtime"]["powerState"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
                i["runtime"]["host"]["value"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
            ),
            None => ("missing".into(), String::new()),
        };
        let foreign = i
            .as_ref()
            .map(|i| attached(i).iter().filter(|d| !is_own_disk(&p, d)).count())
            .unwrap_or(0);
        // The console matches the "broken" prefix.
        let state = match (power.as_str(), foreign) {
            (_, n) if n > 0 => "broken: disks left attached",
            ("poweredOn", _) => "on",
            ("missing", _) => "not deployed",
            _ => "off",
        };
        record(
            &p,
            json!({"power": power, "host_ref": host, "foreign_disks": foreign, "state": state}),
        );
    }
    Ok(
        std::fs::read(Path::new(crate::paths::STATE_DIR).join("proxies.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(Value::Null),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A proxy in memory: its disks and power state.
    struct Fake {
        disks: RefCell<Vec<Attached>>,
        on: RefCell<bool>,
        deleted: RefCell<Vec<String>>,
    }

    const P: &str = "airgap-proxy-192.0.2.13";

    fn own() -> Attached {
        Attached {
            key: 2000,
            file: format!("[local-ds-3] {P}/{P}.vmdk"),
            parent: None,
            uuid: "6000C291".into(),
            capacity: 1,
        }
    }

    fn fake() -> Fake {
        Fake {
            disks: RefCell::new(vec![own()]),
            on: RefCell::new(true),
            deleted: RefCell::new(vec![]),
        }
    }

    impl Fake {
        fn hot_add_snapshot_disk(&self) {
            self.disks.borrow_mut().push(Attached {
                key: 2001,
                file: format!("[local-ds-3] {P}/{P}_1.vmdk"),
                parent: Some("[local-ds-3] CertStore/CertStore.vmdk".into()),
                uuid: "6000C292".into(),
                capacity: 1,
            });
        }
        fn hot_add_restore_disk(&self) {
            self.disks.borrow_mut().push(Attached {
                key: 2002,
                file: "[local-ds-4] zz-bootcheck-secrets/zz-bootcheck-secrets.vmdk".into(),
                parent: None,
                uuid: "6000C293".into(),
                capacity: 1,
            });
        }
        fn clean(&self) -> bool {
            let d = self.disks.borrow();
            d.len() == 1 && d[0] == own() && !*self.on.borrow()
        }
    }

    impl Ops for Fake {
        fn disks(&self, _: &str) -> Res<Vec<Attached>> {
            Ok(self.disks.borrow().clone())
        }
        fn detach_keep(&self, _: &str, key: i64) -> Res<()> {
            self.disks.borrow_mut().retain(|d| d.key != key);
            Ok(())
        }
        fn delete_delta(&self, _: &str, file: &str) -> Res<()> {
            self.deleted.borrow_mut().push(file.to_string());
            Ok(())
        }
        fn powered_on(&self, _: &str) -> Res<bool> {
            Ok(*self.on.borrow())
        }
        fn power_off(&self, _: &str) -> Res<()> {
            *self.on.borrow_mut() = false;
            Ok(())
        }
    }

    /// The guard test: a run that fails with disks hot-added leaves the proxy with only its own
    /// disk and powered off; only the engine's delta is deleted, the restore disk's files kept.
    #[test]
    fn an_error_path_detaches_every_disk_and_powers_off() {
        let f = fake();
        let r: Res<()> = guarded(&f, P, || {
            f.hot_add_snapshot_disk();
            f.hot_add_restore_disk();
            Err("the read failed".into())
        });
        assert!(r.is_err());
        assert!(f.clean(), "left: {:?}", f.disks.borrow());
        assert_eq!(
            *f.deleted.borrow(),
            vec![format!("[local-ds-3] {P}/{P}_1.vmdk")]
        );
    }

    /// A panic inside the work cleans up too.
    #[test]
    fn a_panic_detaches_every_disk_and_powers_off() {
        let f = fake();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _: Res<()> = guarded(&f, P, || {
                f.hot_add_snapshot_disk();
                panic!("boom")
            });
        }));
        assert!(r.is_err());
        assert!(f.clean(), "left: {:?}", f.disks.borrow());
    }

    /// The start of a run: disks left by a crashed run are detached and the proxy powered off.
    #[test]
    fn cleanup_at_start_clears_leftovers() {
        let f = fake();
        f.hot_add_snapshot_disk();
        assert_eq!(cleanup(&f, P).unwrap(), 1);
        assert!(f.clean());
        assert_eq!(cleanup(&f, P).unwrap(), 0);
    }

    #[test]
    fn a_success_keeps_the_proxy_on_for_the_next_vm() {
        let f = fake();
        guarded(&f, P, || Ok(())).unwrap();
        assert!(*f.on.borrow());
    }

    #[test]
    fn names_and_disks() {
        assert_eq!(name_for("/DC/host/Cluster 2/192.0.2.13"), P);
        assert_eq!(
            name_for("/DC/host/192.0.2.15/192.0.2.15"),
            "airgap-proxy-192.0.2.15"
        );
        assert!(is_proxy_name(P));
        assert!(!is_proxy_name("airgap-proxy-OtherVm"));
        assert!(!is_proxy_name("OtherVm"));
        assert!(is_own_disk(P, &own()));
        let mut stray = own();
        stray.file = "[local-ds-3] CertStore/CertStore.vmdk".into();
        assert!(!is_own_disk(P, &stray));
        assert!(!is_own_delta(P, &stray));
    }

    #[test]
    fn placement_and_load_from_vcenter_json() {
        let inv = json!({
            "hosts": {"host-1017": {"path": "/DC/host/Cluster 2/192.0.2.13", "memory_mb": 65306,
                                    "memory_used_mb": 17350, "cpu_used_mhz": 2502, "cpu_mhz": 40000}},
            "datastores": {
                "local-ds-3": {"type": "VMFS", "free": 100, "hosts": ["host-1017"]},
                "shared": {"type": "VMFS", "free": 900, "hosts": ["host-1017", "host-10"]},
                "airgap-instant-x": {"type": "NFS", "free": 999, "hosts": ["host-1017"]}
            }
        });
        let (r, h) = host_entry(&inv, "/DC/host/Cluster 2/192.0.2.13").unwrap();
        assert_eq!(r, "host-1017");
        assert!(host_has_room(h).is_ok());
        assert_eq!(local_datastore(&inv, r).unwrap(), "local-ds-3");
        let full = json!({"memory_mb": 65306, "memory_used_mb": 62000});
        assert!(host_has_room(&full).is_err());
        let busy = json!({"memory_mb": 65306, "memory_used_mb": 100, "cpu_used_mhz": 39000, "cpu_mhz": 40000});
        assert!(host_has_room(&busy).is_err());
    }

    #[test]
    fn seed_forces_the_command() {
        let u = user_data(
            P,
            "ssh-ed25519 AAAAC c",
            "-----BEGIN-----\nx\n-----END-----",
            "ssh-ed25519 AAAAH h",
        );
        assert!(u.starts_with("#cloud-config\n"));
        assert!(
            u.contains("install -m 0755 /mnt/airgap-seed/airgap-engine /usr/bin/airgap-engine ")
        );
        assert!(u.contains("command=\"/usr/bin/airgap-engine proxy-serve\",no-pty,no-port-forwarding,no-agent-forwarding,no-X11-forwarding ssh-ed25519 AAAAC c"));
        assert!(u.contains("    -----BEGIN-----\n    x\n"));
        assert!(u.contains("hostname: airgap-proxy-192-0-2-13"));
    }
}
