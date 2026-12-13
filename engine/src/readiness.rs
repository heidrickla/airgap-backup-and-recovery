//! A read-only report of how ready each backed-up VM is to run on a KVM hypervisor (Proxmox):
//! the newest snapshot's disk is opened through the read-only mount with libguestfs
//! (`guestmount --ro -i`) and read; nothing in any guest, live or backed up, is written.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;

use serde::Serialize;
use serde_json::{Value, json};

use crate::guest::{self, Source, with_guest};
use crate::paths::STATE_DIR;
use crate::util::{Res, capture, log, rfc3339, unix_now, update_json};
use crate::winreg::{self, Data, Hive};

pub const MODULES: [&str; 4] = ["virtio_blk", "virtio_scsi", "virtio_net", "virtio_pci"];
/// Kernel config symbols of the modules above.
const SYMBOLS: [&str; 4] = [
    "CONFIG_VIRTIO_BLK",
    "CONFIG_SCSI_VIRTIO",
    "CONFIG_VIRTIO_NET",
    "CONFIG_VIRTIO_PCI",
];

/// A device spec in fstab or `root=` that survives a controller change.
pub fn stable_spec(spec: &str) -> bool {
    let s = spec.trim_matches('"');
    !(s.starts_with("/dev/") && is_kernel_name(s))
}

/// `/dev/sda1`, `/dev/hdb`, `/dev/vda2`, `/dev/nvme0n1p1`: names that change with the bus.
fn is_kernel_name(s: &str) -> bool {
    let n = s.trim_start_matches("/dev/");
    n.starts_with("sd")
        || n.starts_with("hd")
        || n.starts_with("vd")
        || n.starts_with("xvd")
        || n.starts_with("nvme")
}

/// fstab lines whose device would change name: (device, mount point).
pub fn fstab_unstable(text: &str) -> Vec<(String, String)> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            Some((f.next()?.to_string(), f.next()?.to_string()))
        })
        .filter(|(dev, mp)| mp != "none" && dev.starts_with("/dev/") && is_kernel_name(dev))
        .collect()
}

/// The `root=` of GRUB's selected boot entry.
pub fn grub_root(cfg: &str) -> Option<(String, String)> {
    grub_root_selected(cfg, None)
}

fn linux_line(line: &str) -> bool {
    ["linux", "linuxefi", "linux16"].iter().any(|k| {
        line.strip_prefix(k)
            .is_some_and(|r| r.starts_with([' ', '\t']))
    })
}

fn grub_root_selected(cfg: &str, saved: Option<&str>) -> Option<(String, String)> {
    let default = cfg
        .lines()
        .map(str::trim)
        .filter_map(|l| l.strip_prefix("set default="))
        .next_back();
    let choice = default
        .map(|d| d.trim().trim_matches(['\'', '"']))
        .unwrap_or("0");
    let choice = if choice == "saved" || choice.contains("saved_entry") {
        saved.filter(|s| !s.is_empty()).unwrap_or("0")
    } else {
        choice
    };
    #[derive(Clone)]
    struct Segment {
        index: usize,
        title: String,
        id: String,
    }
    struct Entry {
        path: Vec<Segment>,
        linux: Option<String>,
    }
    struct Submenu {
        segment: Segment,
        depth: i32,
        next: usize,
    }
    fn title_id(header: &str) -> (String, String) {
        let mut quoted = Vec::new();
        let mut quote = None;
        let mut start = 0;
        for (i, c) in header.char_indices() {
            match quote {
                Some(q) if c == q => {
                    quoted.push(header[start..i].to_string());
                    quote = None;
                }
                None if c == '\'' || c == '"' => {
                    quote = Some(c);
                    start = i + 1;
                }
                _ => {}
            }
        }
        let title = quoted.first().cloned().unwrap_or_default();
        let id = header
            .split("--id")
            .nth(1)
            .and_then(|s| s.trim_start_matches(['=', ' ']).split_whitespace().next())
            .map(|s| s.trim_matches(['\'', '"']).to_string())
            .or_else(|| {
                (header.contains("$menuentry_id_option") && quoted.len() > 1)
                    .then(|| quoted.last().cloned().unwrap_or_default())
            })
            .unwrap_or_default();
        (title, id)
    }
    let mut entries: Vec<Entry> = Vec::new();
    let mut submenus: Vec<Submenu> = Vec::new();
    let mut root_next = 0;
    let mut depth = 0i32;
    let mut current: Option<(usize, i32)> = None;
    for raw in cfg.lines() {
        let l = raw.trim();
        let opened = l.chars().filter(|c| *c == '{').count() as i32;
        let closed = l.chars().filter(|c| *c == '}').count() as i32;
        if l.starts_with("submenu ") || l.starts_with("menuentry ") {
            let (title, id) = title_id(l);
            let next = if let Some(parent) = submenus.last_mut() {
                let index = parent.next;
                parent.next += 1;
                index
            } else {
                let index = root_next;
                root_next += 1;
                index
            };
            let segment = Segment {
                index: next,
                title,
                id,
            };
            if l.starts_with("submenu ") {
                submenus.push(Submenu {
                    segment,
                    depth: depth + opened - closed,
                    next: 0,
                });
                current = None;
            } else {
                let mut path: Vec<Segment> = submenus.iter().map(|s| s.segment.clone()).collect();
                path.push(segment);
                entries.push(Entry { path, linux: None });
                current = Some((entries.len() - 1, depth + opened - closed));
            }
        } else if linux_line(l)
            && let Some((index, _)) = current
            && entries[index].linux.is_none()
        {
            entries[index].linux = Some(l.to_string());
        }
        depth += opened - closed;
        if current.is_some_and(|(_, entry_depth)| depth < entry_depth) {
            current = None;
        }
        while submenus.last().is_some_and(|s| depth < s.depth) {
            submenus.pop();
        }
    }
    let line = if entries.is_empty() {
        cfg.lines().map(str::trim).find(|l| linux_line(l))?
    } else {
        let wanted: Vec<&str> = choice.split('>').collect();
        entries
            .iter()
            .find(|entry| {
                if wanted.len() == 1 && wanted[0].parse::<usize>().is_err() {
                    return entry
                        .path
                        .last()
                        .is_some_and(|s| s.title == choice || s.id == choice);
                }
                entry.path.len() == wanted.len()
                    && entry
                        .path
                        .iter()
                        .zip(&wanted)
                        .all(|(s, w)| s.index.to_string() == *w || s.title == *w || s.id == *w)
            })?
            .linux
            .as_deref()?
    };
    let mut parts = line.split_whitespace().skip(1);
    let kernel = parts.next()?.rsplit('/').next()?.to_string();
    let root = parts.find_map(|p| p.strip_prefix("root="))?.to_string();
    Some((kernel, root))
}

pub fn efi_stub(cfg: &str) -> bool {
    let active: Vec<&str> = cfg
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    !active.iter().any(|l| linux_line(l))
        && active.iter().any(|l| {
            l.strip_prefix("configfile ")
                .is_some_and(|p| p.contains("grub.cfg"))
        })
}

/// Name prefixes of interfaces no hardware backs: their names do not follow the bus, so a new
/// bus does not rename them, and a `.link` cannot pin them (they have no device, often no MAC).
const VIRTUAL_PREFIXES: &[&str] = &[
    "lo", "bond", "br", "team", "wg", "tun", "tap", "veth", "vlan", "vxlan", "docker", "virbr",
    "dummy", "gre", "sit", "ip6", "macvlan", "ipvlan", "vmnet", "ovs",
];

/// Whether an interface name is a virtual one: a VLAN (`ens192.100`), an alias (`eth0:1`) or a
/// name with a virtual prefix.
pub fn virtual_name(n: &str) -> bool {
    n.contains('.') || n.contains(':') || VIRTUAL_PREFIXES.iter().any(|p| n.starts_with(p))
}

/// ifupdown options that make an `iface` stanza a virtual interface.
const IFUPDOWN_VIRTUAL: &[&str] = &[
    "bond-slaves",
    "bond_slaves",
    "bond-mode",
    "bond_mode",
    "bridge_ports",
    "bridge-ports",
    "vlan-raw-device",
    "vlan_raw_device",
    "ovs_type",
    "tunnel-mode",
    "wireguard",
];

/// Interface matching in network config: (file, physical interface names matched by name only).
/// Virtual interfaces (VLANs, bonds, bridges, tunnels, WireGuard) are left out: the fix pins
/// names to hardware, and they have none.
pub fn net_by_name(files: &[(String, String)]) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    for (path, text) in files {
        let mut names = Vec::new();
        if path.contains("/netplan/") {
            // Under `ethernets:`, an interface block without `macaddress:` is matched by name.
            let mut eth: Option<usize> = None;
            let mut child: Option<usize> = None;
            let mut current: Option<(String, bool)> = None;
            let close = |c: &mut Option<(String, bool)>, names: &mut Vec<String>| {
                if let Some((n, m)) = c.take()
                    && !m
                {
                    names.push(n);
                }
            };
            for l in text.lines() {
                let key = l.trim();
                if key.is_empty() || key.starts_with('#') {
                    continue;
                }
                let indent = l.len() - l.trim_start().len();
                match eth {
                    None => {
                        if key == "ethernets:" {
                            eth = Some(indent);
                        }
                    }
                    Some(e) if indent <= e => {
                        close(&mut current, &mut names);
                        eth = (key == "ethernets:").then_some(indent);
                        child = None;
                    }
                    Some(_) => {
                        let c = *child.get_or_insert(indent);
                        if indent == c {
                            close(&mut current, &mut names);
                            current = Some((key.trim_end_matches(':').to_string(), false));
                        } else if key.starts_with("macaddress:")
                            && let Some(cur) = current.as_mut()
                        {
                            cur.1 = true;
                        }
                    }
                }
            }
            close(&mut current, &mut names);
        } else if path.contains("NetworkManager") {
            let mac = text
                .lines()
                .any(|l| l.trim_start().starts_with("mac-address="));
            // Only an Ethernet profile names hardware; a missing type is read as Ethernet.
            let ethernet = text
                .lines()
                .find_map(|l| l.trim().strip_prefix("type="))
                .is_none_or(|t| t == "ethernet" || t == "802-3-ethernet");
            if !mac
                && ethernet
                && let Some(n) = text
                    .lines()
                    .find_map(|l| l.trim().strip_prefix("interface-name="))
            {
                names.push(n.to_string());
            }
        } else if path.ends_with("/network/interfaces") {
            // Each `iface` stanza with its options, so a bond, bridge or VLAN declared by its
            // options is known as virtual whatever it is called.
            let mut stanzas: Vec<(String, bool)> = Vec::new();
            for l in text.lines() {
                let w: Vec<&str> = l.split_whitespace().collect();
                match w.first() {
                    Some(&"iface") if w.len() >= 2 => {
                        let mode_virtual = w.get(3).is_some_and(|m| *m == "tunnel");
                        stanzas.push((w[1].to_string(), mode_virtual));
                    }
                    Some(
                        &("auto" | "allow-hotplug" | "mapping" | "source" | "source-directory"),
                    ) => {}
                    Some(o) if IFUPDOWN_VIRTUAL.contains(o) => {
                        if let Some(s) = stanzas.last_mut() {
                            s.1 = true;
                        }
                    }
                    _ => {}
                }
            }
            for (n, v) in stanzas {
                if !v && !names.contains(&n) {
                    names.push(n);
                }
            }
        }
        names.retain(|n| !virtual_name(n));
        if !names.is_empty() {
            out.push((path.clone(), names));
        }
    }
    out
}

/// Interface names a systemd `.link` file pins to a MAC present in the snapshot's virtual NICs.
/// A `.link` matching no NIC, or more than one, cannot prove the name survives a new bus.
pub fn link_pins(
    files: &[(String, String)],
    nics: &[String],
) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    for (_, text) in files {
        let mut section = "";
        let (mut mac, mut name, mut original) = (None, None, None);
        for l in text.lines().map(str::trim) {
            if l.starts_with('[') {
                section = l;
            } else if section == "[Match]"
                && let Some(m) = l.strip_prefix("MACAddress=")
            {
                mac = Some(m.trim());
            } else if section == "[Match]"
                && let Some(o) = l.strip_prefix("OriginalName=")
            {
                original = Some(o.trim());
            } else if section == "[Link]"
                && let Some(n) = l.strip_prefix("Name=")
                && !n.is_empty()
            {
                name = Some(n.to_string());
            }
        }
        if let (Some(m), Some(n)) = (mac, name) {
            let original_matches = original.is_none_or(|o| {
                o.split_whitespace()
                    .any(|pattern| pattern == "*" || pattern.starts_with("eth") || pattern == n)
            });
            let matching_nics = nics
                .iter()
                .filter(|actual| {
                    m.split_whitespace()
                        .any(|candidate| actual.eq_ignore_ascii_case(candidate))
                })
                .count();
            if original_matches && matching_nics == 1 {
                out.insert(n);
            }
        }
    }
    out
}

fn read(root: &Path, p: &str) -> Option<String> {
    fs::read_to_string(root.join(p.trim_start_matches('/'))).ok()
}

fn list(root: &Path, dir: &str) -> Vec<String> {
    fs::read_dir(root.join(dir.trim_start_matches('/')))
        .map(|r| {
            r.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// What the default kernel offers for each virtio module: built in, a module in the initramfs,
/// or missing.
fn linux_modules(root: &Path, kernel_file: &str) -> Value {
    let ver = kernel_file.trim_start_matches("vmlinuz-").to_string();
    let config = read(root, &format!("/boot/config-{ver}")).unwrap_or_default();
    let initrd = ["initrd.img-", "initramfs-"]
        .iter()
        .map(|p| {
            format!(
                "boot/{p}{ver}{}",
                if p.starts_with("initramfs") {
                    ".img"
                } else {
                    ""
                }
            )
        })
        .find(|p| root.join(p).exists());
    let listing = initrd
        .as_ref()
        .and_then(|p| {
            capture(Command::new("lsinitramfs").arg(root.join(p)))
                .ok()
                .filter(|o| o.ok())
                .map(|o| o.stdout)
        })
        .unwrap_or_default();
    // modules.builtin lists every module compiled into the kernel, whatever the config says.
    let builtin_list = read(root, &format!("/lib/modules/{ver}/modules.builtin"))
        .or_else(|| read(root, &format!("/usr/lib/modules/{ver}/modules.builtin")))
        .unwrap_or_default();
    let mut m = serde_json::Map::new();
    for (module, sym) in MODULES.iter().zip(SYMBOLS) {
        let builtin = config.lines().any(|l| l == format!("{sym}=y"))
            || builtin_list
                .lines()
                .any(|l| l.ends_with(&format!("/{module}.ko")));
        let in_initrd = listing.lines().any(|l| {
            l.ends_with(&format!("/{module}.ko")) || l.contains(&format!("/{module}.ko."))
        });
        let state = if builtin {
            "built-in"
        } else if in_initrd {
            "initramfs"
        } else if listing.is_empty() {
            "unknown (initramfs unreadable)"
        } else {
            "missing"
        };
        m.insert(module.to_string(), json!(state));
    }
    json!({"kernel": ver, "initramfs": initrd, "modules": m})
}

/// How the guest's boot entry gets its `root=`, and what it is.
#[derive(Debug, PartialEq)]
pub struct BootRoot {
    /// The kernel file the default entry boots, when an entry was read.
    pub kernel: Option<String>,
    /// `root=` of that entry; empty when none could be read.
    pub root: String,
    /// The file it was read from.
    pub from: String,
    /// A layout the live grub step does not rewrite (BLS entries, a UEFI grub.cfg on the ESP),
    /// or None for a grub.cfg that update-grub or grub2-mkconfig writes in place.
    pub layout: Option<&'static str>,
}

/// The default BLS entry's kernel and `root=`: grubenv's `saved_entry`, else the last entry in
/// version order; `$kernelopts` from grubenv.
fn bls_root(root: &Path) -> Option<(String, String, String)> {
    let env = read(root, "/boot/grub2/grubenv").unwrap_or_default();
    let var = |k: &str| {
        env.lines()
            .find_map(|l| l.strip_prefix(&format!("{k}=")))
            .map(str::to_string)
    };
    let mut entries: Vec<String> = list(root, "/boot/loader/entries")
        .into_iter()
        .filter(|f| f.ends_with(".conf"))
        .collect();
    entries.sort();
    let pick = var("saved_entry")
        .map(|e| format!("{e}.conf"))
        .filter(|e| entries.contains(e))
        .or_else(|| entries.pop())?;
    let path = format!("/boot/loader/entries/{pick}");
    let text = read(root, &path)?;
    let field = |k: &str| {
        text.lines()
            .map(str::trim)
            .find_map(|l| l.strip_prefix(k).filter(|r| r.starts_with([' ', '\t'])))
            .map(|r| r.trim().to_string())
    };
    let kernel = field("linux")?.rsplit('/').next()?.to_string();
    let opts = field("options")
        .unwrap_or_default()
        .replace("$kernelopts", &var("kernelopts").unwrap_or_default());
    let r = opts
        .split_whitespace()
        .find_map(|p| p.strip_prefix("root="))
        .unwrap_or("")
        .to_string();
    Some((kernel, r, path))
}

/// Reads the boot entry the guest uses. On UEFI a grub.cfg on the ESP that is not a stub
/// (`configfile` to /boot) is the real one (RHEL 7 and 8), and grub.cfg under /boot is stale.
/// A grub.cfg that loads BLS entries (`blscfg`) has no linux line: the entry is read from
/// /boot/loader/entries instead. Nothing found reads as an empty root, never as stable.
pub fn boot_root(root: &Path, firmware: &str) -> BootRoot {
    let efi_cfg = firmware
        .starts_with("efi")
        .then(|| {
            let mut dirs = list(root, "/boot/efi/EFI");
            dirs.sort();
            dirs.into_iter().find_map(|d| {
                let p = format!("/boot/efi/EFI/{d}/grub.cfg");
                read(root, &p).filter(|t| !efi_stub(t)).map(|t| (p, t))
            })
        })
        .flatten();
    let plain = ["/boot/grub/grub.cfg", "/boot/grub2/grub.cfg"]
        .iter()
        .find_map(|p| read(root, p).map(|t| (p.to_string(), t)));
    let (from, cfg, layout) = match (efi_cfg, plain) {
        (Some((p, t)), _) => (p, t, Some("uefi-grub-cfg")),
        (None, Some((p, t))) => (p, t, None),
        (None, None) => (String::new(), String::new(), None),
    };
    let entries = !list(root, "/boot/loader/entries").is_empty();
    if cfg.contains("blscfg") || (entries && grub_root(&cfg).is_none()) {
        return match bls_root(root) {
            Some((kernel, r, path)) => BootRoot {
                kernel: Some(kernel),
                root: r,
                from: path,
                layout: Some("bls"),
            },
            None => BootRoot {
                kernel: None,
                root: String::new(),
                from: "/boot/loader/entries".into(),
                layout: Some("bls"),
            },
        };
    }
    let mut env_paths = vec![
        "/boot/grub/grubenv".to_string(),
        "/boot/grub2/grubenv".to_string(),
    ];
    for dir in list(root, "/boot/efi/EFI") {
        env_paths.push(format!("/boot/efi/EFI/{dir}/grubenv"));
    }
    let env = env_paths.iter().find_map(|p| read(root, p));
    let saved = env
        .as_deref()
        .and_then(|e| e.lines().find_map(|l| l.strip_prefix("saved_entry=")));
    match grub_root_selected(&cfg, saved) {
        Some((kernel, r)) => BootRoot {
            kernel: Some(kernel),
            root: r,
            from,
            layout,
        },
        None => BootRoot {
            kernel: None,
            root: String::new(),
            from,
            layout,
        },
    }
}

#[cfg(test)]
pub fn inspect_linux(root: &Path, firmware: &str) -> Value {
    inspect_linux_with_nics(root, firmware, &[])
}

pub fn inspect_linux_with_nics(root: &Path, firmware: &str, nics: &[String]) -> Value {
    let mut missing: Vec<Value> = Vec::new();
    let boot = boot_root(root, firmware);
    let kernel = boot.kernel.clone().unwrap_or_else(|| {
        let mut k: Vec<String> = list(root, "/boot")
            .into_iter()
            .filter(|f| f.starts_with("vmlinuz-"))
            .collect();
        k.sort();
        k.pop().unwrap_or_default()
    });
    let root_spec = boot.root.clone();
    let modules = linux_modules(root, &kernel);
    for (m, state) in modules["modules"].as_object().into_iter().flatten() {
        if state == "missing" || state.as_str().is_some_and(|s| s.starts_with("unknown")) {
            missing.push(json!({"item": format!("{m} in the initramfs of {kernel}"), "kind": "initramfs-module", "module": m,
                "fix": format!("add {m} to /etc/initramfs-tools/modules (dracut: add_drivers+=\" {m} \" in /etc/dracut.conf.d/virtio.conf), then update-initramfs -u -k all (dracut -f)")}));
        }
    }
    let fstab = read(root, "/etc/fstab").unwrap_or_default();
    let bad_fstab = fstab_unstable(&fstab);
    for (dev, mp) in &bad_fstab {
        missing.push(json!({"item": format!("/etc/fstab mounts {mp} by {dev}"), "kind": "fstab", "device": dev, "mount": mp,
            "fix": format!("replace {dev} with UUID=<blkid -s UUID -o value {dev}>")}));
    }
    // A root= that could not be read is not stable: it was not checked.
    let root_ok = !root_spec.is_empty() && stable_spec(&root_spec);
    if !root_ok {
        let what = if root_spec.is_empty() {
            format!(
                "the boot entry's root= could not be read ({})",
                if boot.from.is_empty() {
                    "no grub.cfg"
                } else {
                    boot.from.as_str()
                }
            )
        } else {
            format!("the boot entry's root={root_spec} ({})", boot.from)
        };
        match boot.layout {
            None if !root_spec.is_empty() => missing.push(json!({"item": what, "kind": "grub-root",
                "fix": "set GRUB_DISABLE_LINUX_UUID=false (or remove it) in /etc/default/grub and run update-grub"})),
            l => missing.push(json!({"item": what, "kind": "grub-root-layout", "layout": l,
                "fix": "this boot layout is not rewritten live: set root= by UUID by hand (BLS: grubby --update-kernel=ALL --args root=UUID=...; a UEFI grub.cfg: grub2-mkconfig -o that file), or convert at restore"})),
        }
    }
    let mut net_files: Vec<(String, String)> = Vec::new();
    for f in list(root, "/etc/netplan")
        .into_iter()
        .filter(|f| netplan_reads(f))
    {
        if let Some(t) = read(root, &format!("/etc/netplan/{f}")) {
            net_files.push((format!("/etc/netplan/{f}"), t));
        }
    }
    for f in list(root, "/etc/NetworkManager/system-connections") {
        if let Some(t) = read(root, &format!("/etc/NetworkManager/system-connections/{f}")) {
            net_files.push((format!("/etc/NetworkManager/system-connections/{f}"), t));
        }
    }
    if let Some(t) = read(root, "/etc/network/interfaces") {
        net_files.push(("/etc/network/interfaces".into(), t));
    }
    let mut links: Vec<(String, String)> = Vec::new();
    for f in list(root, "/etc/systemd/network")
        .into_iter()
        .filter(|f| f.ends_with(".link"))
    {
        if let Some(t) = read(root, &format!("/etc/systemd/network/{f}")) {
            links.push((format!("/etc/systemd/network/{f}"), t));
        }
    }
    let pinned = link_pins(&links, nics);
    let by_name: Vec<(String, Vec<String>)> = net_by_name(&net_files)
        .into_iter()
        .filter_map(|(f, names)| {
            let left: Vec<String> = names.into_iter().filter(|n| !pinned.contains(n)).collect();
            (!left.is_empty()).then_some((f, left))
        })
        .collect();
    for (f, names) in &by_name {
        missing.push(json!({"item": format!("{f} matches {} by name; the name changes on a new bus (ens192 becomes ens18)", names.join(", ")), "kind": "net-name", "names": names,
            "fix": "match by MAC: netplan `match: {macaddress: <mac>}` with `set-name`, NetworkManager `mac-address=`, or a systemd .link file naming the interface by MAC"}));
    }
    let dpkg = read(root, "/var/lib/dpkg/status").unwrap_or_default();
    let installed = |p: &str| {
        dpkg.split("\n\n").any(|b| {
            b.lines().any(|l| l == format!("Package: {p}"))
                && b.lines()
                    .any(|l| l.starts_with("Status:") && l.contains(" installed"))
        })
    };
    let rpm_hint = root.join("var/lib/rpm").exists();
    let mut vmware = Vec::new();
    if installed("open-vm-tools") {
        vmware.push("open-vm-tools (harmless off VMware; it stays idle)".to_string());
    }
    if root.join("etc/vmware-tools").exists() && !installed("open-vm-tools") {
        vmware.push("legacy VMware Tools in /etc/vmware-tools".to_string());
        missing.push(json!({"item": "legacy VMware Tools installed", "kind": "vmware-tools",
            "fix": "replace with open-vm-tools (or remove it) so nothing waits on VMware services"}));
    }
    let agent = installed("qemu-guest-agent");
    json!({
        "os": "linux",
        "firmware": firmware,
        "kernel": modules,
        "fstab_by_name": bad_fstab,
        "boot_root": root_spec,
        "boot_root_from": boot.from,
        "boot_layout": boot.layout,
        "boot_root_stable": root_ok,
        "network_by_name": by_name,
        "network_files": net_files.iter().map(|(p, _)| p).collect::<Vec<_>>(),
        "vmware_packages": vmware,
        "qemu_guest_agent": if rpm_hint && dpkg.is_empty() { json!("unknown (rpm)") } else { json!(agent) },
        "verdict": if missing.is_empty() { json!("ready") } else { json!("not ready") },
        "missing": missing,
    })
}

/// The virtio-win storage drivers: viostor for a VirtIO Block disk, vioscsi for VirtIO SCSI.
const WIN_STORAGE: [&str; 2] = ["viostor", "vioscsi"];
const WIN_SERVICES: [&str; 3] = ["viostor", "vioscsi", "netkvm"];
const SERVICES_KEY: &str = "HKLM\\SYSTEM\\CurrentControlSet\\Services";
const INSTALL_VIRTIO: &str =
    "install virtio-win-gt-x64.msi from the virtio-win ISO (works on VMware; drivers stay dormant)";

/// One virtio-win driver service as the guest's SYSTEM hive records it.
#[derive(Debug, Serialize)]
pub struct WinService {
    pub present: bool,
    pub start: Option<u32>,
    pub start_override: Option<u32>,
    pub image_path: Option<String>,
    /// The guest path of the driver file ImagePath names (or the default one), when on C:.
    pub driver_file: Option<String>,
    pub driver_file_present: bool,
}

#[derive(Debug, Serialize)]
pub struct CriticalDevice {
    pub device: String,
    pub service: String,
}

#[derive(Debug, Serialize)]
pub struct WinRegistry {
    /// The control set Select\Current names, which is what CurrentControlSet maps to at boot.
    pub control_set: String,
    pub hive_dirty: bool,
    pub services: BTreeMap<String, WinService>,
    /// Control\CriticalDeviceDatabase, which binds a boot device to its driver before Windows 8:
    /// None when absent, else whether any PCI device is bound there and the virtio (VEN_1AF4) ones.
    pub critical_device_database: Option<CriticalDevices>,
    /// The storage drivers the guest could boot through on a virtio disk.
    pub boot_storage: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct CriticalDevices {
    pub in_use: bool,
    pub virtio: Vec<CriticalDevice>,
}

/// `ControlSetNNN` from Select\Current, checked to exist.
pub fn current_control_set(h: &Hive) -> Res<String> {
    let sel = h
        .open("Select")?
        .ok_or("the SYSTEM hive has no Select key")?;
    let n = h
        .value(sel, "Current")?
        .and_then(|d| d.dword())
        .ok_or("Select\\Current is not a DWORD")?;
    if !(1..=999).contains(&n) {
        return Err(format!("Select\\Current is {n}, not a control set number"));
    }
    let name = format!("ControlSet{n:03}");
    h.open(&name)?
        .ok_or_else(|| format!("Select\\Current names {name}, which the hive does not have"))?;
    Ok(name)
}

/// The guest path of a driver's file: ImagePath (relative to SystemRoot, `\SystemRoot\...`,
/// `%SystemRoot%\...` or on `C:`), or `System32\drivers\<svc>.sys` without one. None when the
/// file is on another drive, which the guest mount does not show.
pub fn driver_path(image_path: Option<&str>, svc: &str) -> Option<String> {
    let p = image_path
        .map(|s| s.trim().trim_matches('"').replace('\\', "/"))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("System32/drivers/{svc}.sys"));
    let strip = |pre: &str| {
        p.get(..pre.len())
            .filter(|h| h.eq_ignore_ascii_case(pre))
            .map(|_| p[pre.len()..].to_string())
    };
    let rel = if let Some(r) = strip("/SystemRoot/").or_else(|| strip("%SystemRoot%/")) {
        format!("Windows/{r}")
    } else if let Some(r) = strip("/??/C:/").or_else(|| strip("C:/")) {
        r
    } else if p.contains(':') {
        return None;
    } else if let Some(r) = p.strip_prefix('/') {
        r.to_string()
    } else {
        format!("Windows/{p}")
    };
    Some(format!("/{rel}"))
}

/// The virtio-win services of the current control set, and the storage drivers a virtio boot
/// disk could start through: present, Start = 0 (boot), driver file on disk, and, where the
/// CriticalDeviceDatabase binds PCI devices (before Windows 8), a virtio entry naming it.
pub fn windows_registry(h: &Hive, file_exists: impl Fn(&str) -> bool) -> Res<WinRegistry> {
    let cs = current_control_set(h)?;
    let mut services = BTreeMap::new();
    for svc in WIN_SERVICES {
        let s = match h.open(&format!("{cs}\\Services\\{svc}"))? {
            None => WinService {
                present: false,
                start: None,
                start_override: None,
                image_path: None,
                driver_file: None,
                driver_file_present: false,
            },
            Some(k) => {
                let image_path = h.value(k, "ImagePath")?.and_then(Data::string);
                let driver_file = driver_path(image_path.as_deref(), svc);
                WinService {
                    present: true,
                    start: h.value(k, "Start")?.and_then(|d| d.dword()),
                    start_override: match h.subkey(k, "StartOverride")? {
                        Some(key) => h
                            .value(key, "0")?
                            .map(|v| v.dword().ok_or("StartOverride 0 is not a DWORD"))
                            .transpose()?,
                        None => None,
                    },
                    driver_file_present: driver_file.as_deref().is_some_and(&file_exists),
                    image_path,
                    driver_file,
                }
            }
        };
        services.insert(svc.to_string(), s);
    }
    let cdd = match h.open(&format!("{cs}\\Control\\CriticalDeviceDatabase"))? {
        None => None,
        Some(k) => {
            let mut c = CriticalDevices {
                in_use: false,
                virtio: vec![],
            };
            for s in h.subkeys(k)? {
                let device = h.name(s)?.to_ascii_lowercase();
                c.in_use |= device.starts_with("pci#ven_");
                if device.starts_with("pci#ven_1af4") {
                    let service = h
                        .value(s, "Service")?
                        .and_then(Data::string)
                        .unwrap_or_default();
                    c.virtio.push(CriticalDevice { device, service });
                }
            }
            Some(c)
        }
    };
    let mut r = WinRegistry {
        control_set: cs,
        hive_dirty: h.dirty,
        services,
        critical_device_database: cdd,
        boot_storage: vec![],
    };
    r.boot_storage = WIN_STORAGE
        .into_iter()
        .filter(|d| {
            let s = &r.services[*d];
            s.present
                && s.start == Some(0)
                && s.start_override.unwrap_or(0) == 0
                && s.driver_file_present
                && r.bound(d)
        })
        .map(str::to_string)
        .collect();
    Ok(r)
}

impl WinRegistry {
    /// Whether the CriticalDeviceDatabase lets `svc` drive a virtio boot device: always when the
    /// database binds no PCI device (Windows 8 on), else only with a VEN_1AF4 entry naming it.
    fn bound(&self, svc: &str) -> bool {
        match &self.critical_device_database {
            Some(c) if c.in_use => c.virtio.iter().any(|d| d.service.eq_ignore_ascii_case(svc)),
            _ => true,
        }
    }
}

/// What keeps a Windows guest from booting and reaching the network on virtio, with the fix.
pub fn registry_missing(r: &WinRegistry) -> Vec<Value> {
    let mut missing = Vec::new();
    if r.boot_storage.is_empty() {
        let mut state = Vec::new();
        let mut fixes = Vec::new();
        let installed: Vec<&str> = WIN_STORAGE
            .into_iter()
            .filter(|d| r.services[*d].present)
            .collect();
        for d in WIN_STORAGE {
            let s = &r.services[d];
            state.push(match s.start {
                _ if !s.present => format!("{d} not installed"),
                Some(n) => format!("{d} Start={n}"),
                None => format!("{d} without Start"),
            });
            if let Some(mode) = s.start_override.filter(|m| *m != 0) {
                state.push(format!("{d} StartOverride\\0={mode}"));
                fixes.push(format!("set {SERVICES_KEY}\\{d}\\StartOverride\\0 to DWORD 0 before the migration backup"));
            }
            if s.present && !s.driver_file_present {
                state.push(format!(
                    "{d}'s file {} missing",
                    s.driver_file.as_deref().unwrap_or("(not on C:)")
                ));
                fixes.push(format!(
                    "reinstall the virtio-win drivers so {d}.sys is on disk"
                ));
            }
            if s.present && !r.bound(d) {
                state.push(format!("{d} not in CriticalDeviceDatabase"));
            }
        }
        if installed.is_empty() {
            fixes.push(format!(
                "{INSTALL_VIRTIO}, then set {SERVICES_KEY}\\vioscsi\\Start = 0 (viostor for a VirtIO Block disk)"
            ));
        } else if installed.iter().all(|d| r.services[*d].start != Some(0)) {
            fixes.push(format!(
                "set {SERVICES_KEY}\\{}\\Start = 0 (vioscsi for a VirtIO SCSI disk, viostor for VirtIO Block)",
                installed.join(" and ")
            ));
        }
        if installed.iter().any(|d| !r.bound(d)) {
            fixes.push("add CriticalDeviceDatabase\\pci#ven_1af4&dev_1004&subsys_00081af4&rev_00 (vioscsi; pci#ven_1af4&dev_1001&subsys_00021af4&rev_00 for viostor) with Service = the driver and ClassGUID = {4D36E97B-E325-11CE-BFC1-08002BE10318}, as virt-v2v does".to_string());
        }
        missing.push(json!({
            "item": format!("no virtio storage driver starts at boot ({})", state.join("; ")),
            "kind": "win-storage",
            "fix": fixes.join("; "),
        }));
    }
    let net = &r.services["netkvm"];
    if !net.present {
        missing.push(
            json!({"item": "netkvm (virtio network) is not installed", "kind": "win-drivers", "fix": INSTALL_VIRTIO}),
        );
    } else if net.start == Some(4) {
        missing.push(
            json!({"item": "netkvm is disabled (Start=4)", "kind": "win-netkvm-start",
            "fix": format!("set {SERVICES_KEY}\\netkvm\\Start = 3")}),
        );
    } else if !net.driver_file_present {
        missing.push(
            json!({"item": "netkvm's driver file is missing", "kind": "win-drivers",
            "fix": "reinstall the virtio-win drivers so netkvm.sys is on disk"}),
        );
    }
    missing
}

fn read_system_hive(root: &Path) -> Res<Hive> {
    let path = guest::resolve_in_ci(root, "/Windows/System32/config/SYSTEM")?;
    Hive::parse(guest::read_limited(&path, winreg::MAX_HIVE)?)
}

pub fn inspect_windows(root: &Path, firmware: &str) -> Value {
    let store = list(root, "/Windows/System32/DriverStore/FileRepository");
    let has = |p: &str| store.iter().any(|d| d.to_ascii_lowercase().starts_with(p));
    let mut missing = Vec::new();
    // The SYSTEM hive says whether each driver is installed and how it starts; the driver
    // store, which says less, decides only when the hive cannot be read.
    let registry = read_system_hive(root).and_then(|h| {
        windows_registry(&h, |p| {
            guest::resolve_in_ci(root, p).is_ok_and(|f| f.is_file())
        })
    });
    match &registry {
        Ok(r) => missing.extend(registry_missing(r)),
        Err(e) => {
            for d in WIN_SERVICES {
                if !has(d) {
                    missing.push(json!({"item": format!("{d} not in the driver store"), "kind": "win-drivers", "fix": INSTALL_VIRTIO}));
                }
            }
            missing.push(json!({"item": format!("the SYSTEM hive was not read: {e}"), "kind": "win-hive",
                "fix": format!("check that {SERVICES_KEY}\\vioscsi\\Start (or viostor) is 0 after installing the drivers")}));
        }
    }
    let agent = list(root, "/Program Files")
        .iter()
        .any(|d| d.eq_ignore_ascii_case("qemu-ga"));
    if !agent {
        missing.push(
            json!({"item": "QEMU guest agent not installed", "kind": "win-agent",
            "fix": "install qemu-ga-x86_64.msi from the virtio-win ISO"}),
        );
    }
    json!({
        "os": "windows",
        "firmware": firmware,
        "driver_store": {"viostor": has("viostor"), "vioscsi": has("vioscsi"), "netkvm": has("netkvm")},
        "registry": match registry {
            Ok(r) => serde_json::to_value(r).unwrap_or(Value::Null),
            Err(e) => json!({"error": e}),
        },
        "qemu_guest_agent": agent,
        "verdict": if missing.is_empty() { "ready" } else { "not ready" },
        "missing": missing,
    })
}

/// netplan reads only `*.yaml`; a saved copy such as `01-netcfg.yaml.BeforeVMwareCustomization` is inert.
fn netplan_reads(name: &str) -> bool {
    name.ends_with(".yaml") && !name.starts_with('.')
}

/// Inspects each VM's newest snapshot, prints the reports and, with `save`, writes them into
/// `readiness.json`.
pub fn run(vms: &[String], save: bool) -> Res<bool> {
    let repo = crate::store::open_default()?;
    // Without the site file's guest logins the report offers no live fix; ready-fix names the gap.
    let logins = crate::readyfix::guest_logins().unwrap_or_else(|e| {
        log(&format!("no live fix logins: {e}"));
        Vec::new()
    });
    let mut out = serde_json::Map::new();
    for vm in vms {
        let r = (|| -> Res<Value> {
            let name = crate::bootcheck::latest(&repo, vm)?;
            let snap = repo.load_snapshot(&name)?;
            let hardware = crate::bootcheck::hardware(&snap.meta)?;
            let nics: Vec<String> = hardware.nics.iter().map(|nic| nic.mac.clone()).collect();
            let fw = hardware.firmware;
            let fw = if fw == "efi" {
                let sb = snap.meta["hardware"]["secure_boot"]
                    .as_bool()
                    .unwrap_or(false);
                format!("efi{}", if sb { " (secure boot)" } else { "" })
            } else {
                fw
            };
            let mut v = with_guest(
                Source::Snapshot {
                    vm,
                    run: &snap.run,
                    part: "disk0",
                },
                false,
                |root| {
                    Ok(if root.join("Windows/System32").exists() {
                        inspect_windows(root, &fw)
                    } else {
                        inspect_linux_with_nics(root, &fw, &nics)
                    })
                },
            )?;
            v["snapshot"] = json!(name);
            Ok(v)
        })();
        let mut v = r.unwrap_or_else(|e| json!({"verdict": "not inspected", "error": e}));
        v["inspected"] = json!(rfc3339(unix_now()));
        // Whether a live fix could log in to the guest; only the keys' presence is read.
        v["live_fix_login"] = json!(crate::readyfix::login_present(&logins, vm));
        // The creds.env names that login needs (names only; empty: no login is configured).
        v["live_fix_login_keys"] = json!(crate::readyfix::login_keys(&logins, vm));
        log(&format!("{vm}: {}", v["verdict"]));
        out.insert(vm.clone(), v);
    }
    if save {
        // A call for some VMs keeps the other VMs' reports: the file's lock keeps two calls from
        // losing one, and an unreadable file is an error rather than replaced by this call's VMs.
        let path = Path::new(STATE_DIR).join("readiness.json");
        update_json(&path, |old| {
            Ok(merged(
                &old.unwrap_or(Value::Null),
                &out,
                &rfc3339(unix_now()),
            ))
        })?;
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&Value::Object(out)).unwrap_or_default()
    );
    Ok(true)
}

/// The readiness file with `new`'s VMs replacing their earlier reports and every other VM kept.
pub fn merged(old: &Value, new: &serde_json::Map<String, Value>, now: &str) -> Value {
    let mut vms = old["vms"].as_object().cloned().unwrap_or_default();
    for (vm, v) in new {
        vms.insert(vm.clone(), v.clone());
    }
    json!({"schema": 1, "updated": now, "target": "kvm (Proxmox)", "vms": vms})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn grub_numeric_selection_matches_the_generated_menu() {
        for count in 1usize..8 {
            for selected in 0..count {
                let mut cfg = format!("set default={selected}\n");
                for i in 0..count {
                    cfg.push_str(&format!("menuentry 'entry{i}' $menuentry_id_option 'id{i}' {{\n linux /vmlinuz-{i} root=UUID=root{i}\n}}\n"));
                }
                assert_eq!(
                    grub_root_selected(&cfg, None),
                    Some((
                        format!("vmlinuz-{selected}"),
                        format!("UUID=root{selected}")
                    ))
                );
            }
        }
    }

    #[test]
    fn fstab_and_root_specs() {
        let f = "UUID=abc / ext4 defaults 0 1\n/dev/sda2 /boot ext4 defaults 0 2\n\
                 /dev/mapper/vg-root /srv xfs defaults 0 0\n/swap.img none swap sw 0 0\n# /dev/sdb1 /x\n";
        assert_eq!(
            fstab_unstable(f),
            vec![("/dev/sda2".to_string(), "/boot".to_string())]
        );
        assert!(stable_spec("UUID=1234"));
        assert!(stable_spec("/dev/mapper/ubuntu--vg-ubuntu--lv"));
        assert!(!stable_spec("/dev/sda1"));
        let g = "menuentry 'Ubuntu' {\n\tlinux\t/vmlinuz-6.8.0-88-generic root=/dev/mapper/ubuntu--vg-ubuntu--lv ro\n}";
        assert_eq!(
            grub_root(g),
            Some((
                "vmlinuz-6.8.0-88-generic".into(),
                "/dev/mapper/ubuntu--vg-ubuntu--lv".into()
            ))
        );
    }

    #[test]
    fn grub_uses_the_selected_entry() {
        let cfg = "set default=1\nmenuentry 'stable' {\n linux /vmlinuz-a root=UUID=abc\n}\nmenuentry 'selected' {\n linux /vmlinuz-b root=/dev/sda2\n}\n";
        assert_eq!(
            grub_root(cfg),
            Some(("vmlinuz-b".into(), "/dev/sda2".into()))
        );
    }

    #[test]
    fn grub_resolves_saved_entry_from_grubenv() {
        let root = guest(
            "grub-saved",
            &[
                (
                    "boot/grub/grub.cfg",
                    "set default=saved\nmenuentry 'stable' {\n linux /vmlinuz-a root=UUID=abc\n}\nmenuentry 'selected' {\n linux /vmlinuz-b root=/dev/sda2\n}\n",
                ),
                (
                    "boot/grub/grubenv",
                    "# GRUB Environment Block\nsaved_entry=selected\n",
                ),
            ],
        );
        assert_eq!(boot_root(&root, "bios").root, "/dev/sda2");
    }

    #[test]
    fn grub_resolves_generated_ids_default_zero_and_submenu_paths() {
        let cfg = "set default=\"${saved_entry}\"\n\
menuentry 'Ubuntu' --class ubuntu $menuentry_id_option 'gnulinux-simple-uuid' {\n linux /vmlinuz-main root=UUID=main ro\n}\n\
submenu 'Advanced options for Ubuntu' $menuentry_id_option 'gnulinux-advanced-uuid' {\n\
 menuentry 'Ubuntu, old' $menuentry_id_option 'gnulinux-old-advanced-uuid' {\n  linux /vmlinuz-old root=/dev/sda2 ro\n }\n\
 menuentry 'Ubuntu, new' $menuentry_id_option 'gnulinux-new-advanced-uuid' {\n  linux /vmlinuz-new root=UUID=new ro\n }\n}\n\
menuentry 'Rescue' --id rescue {\n linux /vmlinuz-rescue root=UUID=rescue ro\n}\n";
        assert_eq!(
            grub_root_selected(cfg, None),
            Some(("vmlinuz-main".into(), "UUID=main".into()))
        );
        assert_eq!(
            grub_root_selected(cfg, Some("gnulinux-simple-uuid")),
            Some(("vmlinuz-main".into(), "UUID=main".into()))
        );
        assert_eq!(
            grub_root_selected(
                cfg,
                Some("gnulinux-advanced-uuid>gnulinux-old-advanced-uuid")
            ),
            Some(("vmlinuz-old".into(), "/dev/sda2".into()))
        );
        assert_eq!(
            grub_root_selected(cfg, Some("1>1")),
            Some(("vmlinuz-new".into(), "UUID=new".into()))
        );
        assert_eq!(
            grub_root_selected(cfg, Some("2")),
            Some(("vmlinuz-rescue".into(), "UUID=rescue".into()))
        );
    }

    #[test]
    fn a_comment_does_not_make_full_efi_config_a_stub() {
        let root = guest(
            "efi-comment",
            &[
                (
                    "boot/efi/EFI/redhat/grub.cfg",
                    "# configfile $prefix/grub.cfg\nmenuentry 'real' {\n linuxefi /vmlinuz-real root=/dev/sda2\n}\n",
                ),
                (
                    "boot/grub2/grub.cfg",
                    "menuentry 'stale' {\n linux /vmlinuz-stale root=UUID=abc\n}\n",
                ),
            ],
        );
        let boot = boot_root(&root, "efi");
        assert_eq!(boot.root, "/dev/sda2");
    }

    #[test]
    fn a_call_for_one_vm_keeps_the_others() {
        let old =
            json!({"vms": {"Wiki": {"verdict": "ready"}, "secrets": {"verdict": "not ready"}}});
        let mut new = serde_json::Map::new();
        new.insert("secrets".into(), json!({"verdict": "ready"}));
        new.insert("monitor".into(), json!({"verdict": "not inspected"}));
        let m = merged(&old, &new, "t");
        assert_eq!(m["vms"]["Wiki"]["verdict"], "ready");
        assert_eq!(m["vms"]["secrets"]["verdict"], "ready");
        assert_eq!(m["vms"]["monitor"]["verdict"], "not inspected");
        assert_eq!(m["updated"], "t");
        assert_eq!(
            merged(&Value::Null, &new, "t")["vms"]
                .as_object()
                .map(|o| o.len()),
            Some(2)
        );
    }

    use crate::winreg::build::{K, hive};

    fn svc(name: &str, start: Option<u32>, image: Option<&str>) -> K {
        let mut k = K::new(name);
        if let Some(s) = start {
            k = k.dword("Start", s);
        }
        if let Some(p) = image {
            k = k.sz("ImagePath", p);
        }
        k
    }

    /// A SYSTEM hive whose Select\Current is `current`, with the given services in that control
    /// set and a decoy ControlSet001 where every virtio driver is set to boot.
    fn system(current: u32, services: Vec<K>, control: Option<K>) -> Hive {
        let decoy = K::new("ControlSet001").sub(
            K::new("Services")
                .sub(svc("viostor", Some(0), None))
                .sub(svc("vioscsi", Some(0), None))
                .sub(svc("netkvm", Some(3), None)),
        );
        let mut cs = K::new(&format!("ControlSet{current:03}"));
        let mut s = K::new("Services");
        for k in services {
            s = s.sub(k);
        }
        cs = cs.sub(s);
        if let Some(c) = control {
            cs = cs.sub(c);
        }
        let mut root = K::new("ROOT").sub(K::new("Select").dword("Current", current));
        if current != 1 {
            root = root.sub(decoy);
        }
        Hive::parse(hive(&root.sub(cs))).unwrap()
    }

    #[test]
    fn current_control_set_follows_select_current() {
        let h = system(2, vec![svc("vioscsi", Some(3), None)], None);
        assert_eq!(current_control_set(&h).unwrap(), "ControlSet002");
        let r = windows_registry(&h, |_| true).unwrap();
        assert_eq!(r.control_set, "ControlSet002");
        assert!(!r.services["viostor"].present, "read from ControlSet001");
        assert_eq!(r.services["vioscsi"].start, Some(3));
        assert!(r.boot_storage.is_empty());
        let bad = |current: u32| {
            Hive::parse(hive(
                &K::new("R")
                    .sub(K::new("Select").dword("Current", current))
                    .sub(K::new("ControlSet001")),
            ))
            .unwrap()
        };
        assert!(
            current_control_set(&bad(3))
                .unwrap_err()
                .contains("ControlSet003")
        );
        assert!(current_control_set(&bad(0)).is_err());
        let no_select = Hive::parse(hive(&K::new("R"))).unwrap();
        assert!(
            current_control_set(&no_select)
                .unwrap_err()
                .contains("Select")
        );
    }

    #[test]
    fn storage_override_can_disable_a_boot_driver_after_a_vmware_reboot() {
        for (mode, ready) in [(3, false), (0, true)] {
            let disk = svc(
                "vioscsi",
                Some(0),
                Some(r"System32\DriverStore\FileRepository\vioscsi.inf_amd64_123\vioscsi.sys"),
            )
            .sub(K::new("StartOverride").dword("0", mode));
            let h = system(1, vec![disk, svc("netkvm", Some(3), None)], None);
            let r = windows_registry(&h, |_| true).unwrap();
            assert_eq!(!r.boot_storage.is_empty(), ready);
            assert_eq!(registry_missing(&r).is_empty(), ready);
            if !ready {
                assert!(
                    registry_missing(&r)[0]["fix"]
                        .as_str()
                        .unwrap()
                        .contains("StartOverride")
                );
            }
        }
    }

    #[test]
    fn services_present_absent_and_their_start_values() {
        let h = system(
            1,
            vec![
                svc("viostor", Some(3), Some("system32\\DRIVERS\\viostor.sys")),
                svc(
                    "vioscsi",
                    Some(0),
                    Some("\\SystemRoot\\System32\\drivers\\vioscsi.sys"),
                ),
                svc("netkvm", Some(4), None),
            ],
            None,
        );
        let r = windows_registry(&h, |p| p != "/Windows/System32/drivers/netkvm.sys").unwrap();
        assert_eq!(r.boot_storage, ["vioscsi"]);
        assert_eq!(r.services["viostor"].start, Some(3));
        assert_eq!(
            r.services["viostor"].driver_file.as_deref(),
            Some("/Windows/system32/DRIVERS/viostor.sys")
        );
        assert_eq!(
            r.services["vioscsi"].image_path.as_deref(),
            Some("\\SystemRoot\\System32\\drivers\\vioscsi.sys")
        );
        let m = registry_missing(&r);
        assert_eq!(m.len(), 1, "{m:?}");
        assert_eq!(m[0]["item"], "netkvm is disabled (Start=4)");

        // Nothing at boot start: one item naming each driver's state and the Start fix.
        let h = system(
            1,
            vec![svc("viostor", Some(3), None), svc("netkvm", Some(3), None)],
            None,
        );
        let r = windows_registry(&h, |_| true).unwrap();
        let m = registry_missing(&r);
        assert_eq!(m.len(), 1, "{m:?}");
        let item = m[0]["item"].as_str().unwrap();
        assert!(
            item.contains("viostor Start=3") && item.contains("vioscsi not installed"),
            "{item}"
        );
        assert!(
            m[0]["fix"]
                .as_str()
                .unwrap()
                .contains("Services\\viostor\\Start = 0")
        );

        // Start = 0 but the driver file is gone: not a boot path.
        let h = system(
            1,
            vec![svc("vioscsi", Some(0), None), svc("netkvm", Some(3), None)],
            None,
        );
        let r = windows_registry(&h, |_| false).unwrap();
        assert!(r.boot_storage.is_empty());
        let m = registry_missing(&r);
        assert!(
            m[0]["item"]
                .as_str()
                .unwrap()
                .contains("vioscsi.sys missing"),
            "{m:?}"
        );

        // Nothing installed.
        let h = system(1, vec![], None);
        let m = registry_missing(&windows_registry(&h, |_| true).unwrap());
        assert_eq!(m.len(), 2, "{m:?}");
        assert!(
            m[0]["fix"]
                .as_str()
                .unwrap()
                .starts_with("install virtio-win-gt-x64.msi")
        );
        assert_eq!(m[1]["item"], "netkvm (virtio network) is not installed");
    }

    #[test]
    fn a_critical_device_database_in_use_must_bind_the_driver() {
        let services = || vec![svc("vioscsi", Some(0), None), svc("netkvm", Some(3), None)];
        // The VMware paravirtual SCSI controller bound there, as on a Windows 7 guest.
        let cdd = |extra: Option<K>| {
            let mut c = K::new("CriticalDeviceDatabase")
                .sub(K::new("pci#ven_15ad&dev_07c0").sz("Service", "pvscsi"));
            if let Some(e) = extra {
                c = c.sub(e);
            }
            Some(K::new("Control").sub(c))
        };
        let r = windows_registry(&system(1, services(), cdd(None)), |_| true).unwrap();
        assert!(r.boot_storage.is_empty());
        assert!(r.critical_device_database.as_ref().unwrap().in_use);
        let m = registry_missing(&r);
        assert!(
            m[0]["fix"]
                .as_str()
                .unwrap()
                .contains("CriticalDeviceDatabase"),
            "{m:?}"
        );
        let item = m[0]["item"].as_str().unwrap();
        assert!(
            item.contains("vioscsi not in CriticalDeviceDatabase"),
            "{item}"
        );
        let bound = K::new("PCI#VEN_1AF4&DEV_1004&SUBSYS_00081AF4&REV_00").sz("Service", "vioscsi");
        let r = windows_registry(&system(1, services(), cdd(Some(bound))), |_| true).unwrap();
        assert_eq!(r.boot_storage, ["vioscsi"]);
        assert!(registry_missing(&r).is_empty());
        // Windows 8 and later: no database, the service alone decides.
        let r = windows_registry(&system(1, services(), None), |_| true).unwrap();
        assert_eq!(r.boot_storage, ["vioscsi"]);
    }

    #[test]
    fn driver_paths() {
        assert_eq!(
            driver_path(
                Some(r"\SystemRoot\System32\DriverStore\FileRepository\vioscsi.inf_amd64_123\vioscsi.sys"),
                "vioscsi"
            ).as_deref(),
            Some("/Windows/System32/DriverStore/FileRepository/vioscsi.inf_amd64_123/vioscsi.sys")
        );
        assert_eq!(
            driver_path(None, "viostor").as_deref(),
            Some("/Windows/System32/drivers/viostor.sys")
        );
        assert_eq!(
            driver_path(Some("\\SystemRoot\\System32\\drivers\\x.sys"), "x").as_deref(),
            Some("/Windows/System32/drivers/x.sys")
        );
        assert_eq!(
            driver_path(Some("%SystemRoot%\\System32\\drivers\\x.sys"), "x").as_deref(),
            Some("/Windows/System32/drivers/x.sys")
        );
        assert_eq!(
            driver_path(Some("\\??\\C:\\Drivers\\x.sys"), "x").as_deref(),
            Some("/Drivers/x.sys")
        );
        assert_eq!(driver_path(Some("D:\\x.sys"), "x"), None);
        assert_eq!(
            driver_path(Some("\\Windows\\x.sys"), "x").as_deref(),
            Some("/Windows/x.sys")
        );
    }

    #[test]
    fn a_windows_guest_is_read_from_its_system_hive() {
        let base = crate::testdir::TempDir::new("ready-win");
        let root = base.join("root");
        fs::create_dir_all(root.join("Windows/System32/config")).unwrap();
        fs::create_dir_all(root.join("Windows/System32/drivers")).unwrap();
        fs::create_dir_all(root.join("Program Files/qemu-ga")).unwrap();
        let h = K::new("ROOT")
            .sub(K::new("Select").dword("Current", 1))
            .sub(
                K::new("ControlSet001").sub(
                    K::new("Services")
                        .sub(svc(
                            "vioscsi",
                            Some(0),
                            Some("System32\\drivers\\vioscsi.sys"),
                        ))
                        .sub(svc(
                            "netkvm",
                            Some(3),
                            Some("System32\\drivers\\netkvm.sys"),
                        )),
                ),
            );
        fs::write(root.join("Windows/System32/config/SYSTEM"), hive(&h)).unwrap();
        for f in ["vioscsi.sys", "netkvm.sys"] {
            fs::write(root.join("Windows/System32/drivers").join(f), "").unwrap();
        }
        let v = inspect_windows(&root, "efi");
        assert_eq!(v["verdict"], "ready", "{v}");
        assert_eq!(v["registry"]["boot_storage"], json!(["vioscsi"]));
        assert_eq!(v["registry"]["services"]["vioscsi"]["start"], 0);
        assert_eq!(v["registry"]["services"]["viostor"]["present"], false);

        // A hive that is not one: reported, with the driver store as the fallback.
        fs::write(root.join("Windows/System32/config/SYSTEM"), b"junk").unwrap();
        let v = inspect_windows(&root, "efi");
        assert_eq!(v["verdict"], "not ready");
        assert!(
            v["registry"]["error"].as_str().unwrap().contains("regf"),
            "{v}"
        );
        let items: Vec<&str> = v["missing"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["item"].as_str())
            .collect();
        assert!(
            items.contains(&"viostor not in the driver store"),
            "{items:?}"
        );
        assert!(
            items
                .iter()
                .any(|i| i.starts_with("the SYSTEM hive was not read"))
        );
    }

    #[test]
    fn only_yaml_files_count_as_netplan() {
        assert!(netplan_reads("01-netcfg.yaml"));
        assert!(!netplan_reads("01-netcfg.yaml.BeforeVMwareCustomization"));
        assert!(!netplan_reads("50-cloud-init.yaml.bak"));
        assert!(!netplan_reads("README"));
    }

    #[test]
    fn network_matching() {
        let by_name = "network:\n  ethernets:\n    ens192:\n      dhcp4: true\n  version: 2\n";
        let by_mac = "network:\n  ethernets:\n    lan:\n      match:\n        macaddress: 02:00:5e:00:53:01\n      set-name: lan\n  version: 2\n";
        let r = net_by_name(&[
            ("/etc/netplan/50.yaml".into(), by_name.into()),
            ("/etc/netplan/60.yaml".into(), by_mac.into()),
            (
                "/etc/network/interfaces".into(),
                "auto lo\niface lo inet loopback\niface ens160 inet dhcp\n".into(),
            ),
        ]);
        assert_eq!(r.len(), 2, "{r:?}");
        assert_eq!(r[0].1, vec!["ens192".to_string()]);
        assert_eq!(r[1].1, vec!["ens160".to_string()]);
    }

    /// VLANs, aliases, bonds, bridges, tunnels and WireGuard have no hardware to pin, so config
    /// that names them is not read as matching by name, whatever the file format.
    #[test]
    fn virtual_interfaces_are_not_read_as_matching_by_name() {
        assert!(virtual_name("ens192.100") && virtual_name("eth0:1") && virtual_name("bond0"));
        assert!(virtual_name("wg0") && virtual_name("br-lan") && virtual_name("lo"));
        assert!(!virtual_name("ens192") && !virtual_name("eth0") && !virtual_name("enp0s3"));
        let ifupdown = "auto lo\niface lo inet loopback\n\
            iface ens192 inet manual\n\
            iface uplink inet static\n    bond-slaves ens192 ens224\n    bond-mode 802.3ad\n\
            iface lan inet static\n    bridge_ports ens256\n\
            iface ens192.100 inet static\n\
            iface eth0:1 inet static\n\
            iface wg0 inet manual\n\
            iface tun6 inet6 tunnel\n\
            iface ens256 inet manual\n";
        let r = net_by_name(&[
            ("/etc/network/interfaces".into(), ifupdown.into()),
            (
                "/etc/NetworkManager/system-connections/wg.nmconnection".into(),
                "[connection]\nid=wg\ntype=wireguard\ninterface-name=office\n".into(),
            ),
            (
                "/etc/NetworkManager/system-connections/eth.nmconnection".into(),
                "[connection]\nid=eth\ntype=ethernet\ninterface-name=ens224\n".into(),
            ),
            (
                "/etc/NetworkManager/system-connections/old.nmconnection".into(),
                "[connection]\nid=old\ninterface-name=ens161\n".into(),
            ),
        ]);
        assert_eq!(
            r,
            vec![
                (
                    "/etc/network/interfaces".to_string(),
                    vec!["ens192".to_string(), "ens256".to_string()]
                ),
                (
                    "/etc/NetworkManager/system-connections/eth.nmconnection".to_string(),
                    vec!["ens224".to_string()]
                ),
                (
                    "/etc/NetworkManager/system-connections/old.nmconnection".to_string(),
                    vec!["ens161".to_string()]
                ),
            ]
        );
    }

    fn guest(tag: &str, files: &[(&str, &str)]) -> crate::testdir::TempDir {
        let root = crate::testdir::TempDir::new(&format!("ready-{tag}"));
        for (f, body) in files {
            let p = root.join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        }
        root
    }

    fn kinds(v: &Value) -> Vec<(String, String)> {
        v["missing"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                (
                    m["kind"].as_str().unwrap().to_string(),
                    m["layout"].as_str().unwrap_or("").to_string(),
                )
            })
            .filter(|(k, _)| k.starts_with("grub"))
            .collect()
    }

    /// A module compiled into the kernel is listed in modules.builtin, not in the initramfs and
    /// not always as `=y` in the config: it is present.
    #[test]
    fn a_module_built_into_the_kernel_is_present() {
        let builtin: String = MODULES
            .iter()
            .map(|m| format!("kernel/drivers/virtio/{m}.ko\n"))
            .collect();
        let root = guest(
            "builtin",
            &[
                ("boot/vmlinuz-6.1.0-9-amd64", ""),
                ("lib/modules/6.1.0-9-amd64/modules.builtin", &builtin),
            ],
        );
        let m = linux_modules(&root, "vmlinuz-6.1.0-9-amd64");
        for module in MODULES {
            assert_eq!(m["modules"][module], "built-in", "{m}");
        }
        fs::remove_file(root.join("lib/modules/6.1.0-9-amd64/modules.builtin")).unwrap();
        let m = linux_modules(&root, "vmlinuz-6.1.0-9-amd64");
        assert_eq!(
            m["modules"]["virtio_scsi"],
            "unknown (initramfs unreadable)"
        );
    }

    /// The boot entry is read where the guest boots from: a full grub.cfg on the ESP of a UEFI
    /// guest (RHEL 7) over a stale one under /boot, BLS entries with `$kernelopts` from grubenv
    /// (RHEL 8), and an ESP stub that hands over to /boot ignored. A layout the live step does not
    /// rewrite is its own kind, and a root= that was not read is never stable.
    #[test]
    fn the_boot_entry_is_read_from_the_layout_the_guest_boots() {
        let stale = "menuentry 'old' {\n\tlinux16 /vmlinuz-3.10.0 root=UUID=abcd ro\n}\n";
        let esp =
            "menuentry 'RHEL' {\n\tlinuxefi /vmlinuz-3.10.0-1160.el7.x86_64 root=/dev/sda3 ro\n}\n";
        let root = guest(
            "rhel7",
            &[
                ("boot/grub2/grub.cfg", stale),
                ("boot/efi/EFI/redhat/grub.cfg", esp),
            ],
        );
        let b = boot_root(&root, "efi");
        assert_eq!(
            (
                b.kernel.as_deref(),
                b.root.as_str(),
                b.from.as_str(),
                b.layout
            ),
            (
                Some("vmlinuz-3.10.0-1160.el7.x86_64"),
                "/dev/sda3",
                "/boot/efi/EFI/redhat/grub.cfg",
                Some("uefi-grub-cfg")
            )
        );
        let v = inspect_linux(&root, "efi (secure boot)");
        assert_eq!(v["boot_root_stable"], false, "{v}");
        assert_eq!(
            kinds(&v),
            [("grub-root-layout".to_string(), "uefi-grub-cfg".to_string())]
        );
        // The same disk booted by BIOS reads /boot/grub2.
        let v = inspect_linux(&root, "bios");
        assert_eq!(
            (v["boot_root"].as_str(), v["boot_root_stable"].as_bool()),
            (Some("UUID=abcd"), Some(true))
        );
        assert!(kinds(&v).is_empty());

        // Ubuntu on UEFI: the ESP grub.cfg is a stub, /boot/grub/grub.cfg is the real one.
        let root = guest(
            "ubuntu-efi",
            &[
                (
                    "boot/efi/EFI/ubuntu/grub.cfg",
                    "search.fs_uuid abcd root\nset prefix=($root)'/boot/grub'\nconfigfile $prefix/grub.cfg\n",
                ),
                (
                    "boot/grub/grub.cfg",
                    "menuentry 'Ubuntu' {\n\tlinux /vmlinuz-6.8.0 root=/dev/sda2 ro\n}\n",
                ),
            ],
        );
        let v = inspect_linux(&root, "efi");
        assert_eq!(v["boot_root_from"], "/boot/grub/grub.cfg");
        assert_eq!(kinds(&v), [("grub-root".to_string(), String::new())]);

        // RHEL 8: blscfg, and the entry's options come from grubenv.
        let entry = "title RHEL\nversion 4.18.0-553.el8_10.x86_64\nlinux /vmlinuz-4.18.0-553.el8_10.x86_64\noptions $kernelopts $tuned_params\n";
        let bls = |kernelopts: &str| {
            guest(
                "rhel8",
                &[
                    ("boot/grub2/grub.cfg", "insmod blscfg\nblscfg\n"),
                    (
                        "boot/grub2/grubenv",
                        &format!(
                            "# GRUB Environment Block\nsaved_entry=abc-4.18.0-553.el8_10.x86_64\nkernelopts={kernelopts}\n"
                        ),
                    ),
                    (
                        "boot/loader/entries/abc-4.18.0-553.el8_10.x86_64.conf",
                        entry,
                    ),
                    (
                        "boot/loader/entries/abc-0-rescue.conf",
                        "title rescue\nlinux /vmlinuz-0-rescue-abc\noptions root=/dev/sda9\n",
                    ),
                ],
            )
        };
        let root = bls("root=/dev/mapper/rhel-root ro crashkernel=auto");
        let v = inspect_linux_with_nics(&root, "bios", &["02:00:5e:00:53:01".into()]);
        assert_eq!(v["boot_root"], "/dev/mapper/rhel-root", "{v}");
        assert_eq!(v["boot_root_stable"], true);
        assert_eq!(v["boot_layout"], "bls");
        assert_eq!(v["kernel"]["kernel"], "4.18.0-553.el8_10.x86_64");
        let root = bls("root=/dev/sda2 ro");
        let v = inspect_linux(&root, "bios");
        assert_eq!(
            v["boot_root_from"],
            "/boot/loader/entries/abc-4.18.0-553.el8_10.x86_64.conf"
        );
        assert_eq!(
            kinds(&v),
            [("grub-root-layout".to_string(), "bls".to_string())]
        );

        // No grub.cfg at all: nothing was read, so nothing is called stable.
        let root = guest("nogrub", &[("boot/vmlinuz-6.8.0", "")]);
        let v = inspect_linux(&root, "bios");
        assert_eq!(v["boot_root_stable"], false);
        assert_eq!(kinds(&v), [("grub-root-layout".to_string(), String::new())]);
        assert!(v["missing"].as_array().unwrap().iter().any(|m| {
            m["item"]
                .as_str()
                .unwrap()
                .contains("could not be read (no grub.cfg)")
        }));
    }

    /// A systemd .link naming an interface by its MAC (what a live fix writes) keeps that name on
    /// a new bus, so config matching the name is ready; a .link with a name and no MAC pins
    /// nothing. Every missing item carries the kind a live fix plans from.
    #[test]
    fn a_link_file_pinning_the_name_to_a_mac_makes_name_matching_ready() {
        let base = crate::testdir::TempDir::new("ready-link");
        let root = base.join("root");
        for d in ["etc/netplan", "etc/systemd/network", "boot"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        fs::write(
            root.join("etc/netplan/50.yaml"),
            "network:\n  ethernets:\n    ens192:\n      dhcp4: true\n    ens224:\n      dhcp4: true\n  version: 2\n",
        )
        .unwrap();
        fs::write(
            root.join("etc/systemd/network/10-airgap-ens192.link"),
            "[Match]\nMACAddress=02:00:5e:00:53:01\n\n[Link]\nName=ens192\n",
        )
        .unwrap();
        fs::write(
            root.join("etc/systemd/network/20-noname.link"),
            "[Match]\nOriginalName=ens*\n\n[Link]\nName=ens224\n",
        )
        .unwrap();
        fs::write(
            root.join("etc/fstab"),
            "/dev/sda2 /boot ext4 defaults 0 2\n",
        )
        .unwrap();
        let v = inspect_linux_with_nics(&root, "bios", &["02:00:5e:00:53:01".into()]);
        assert_eq!(
            v["network_by_name"],
            json!([["/etc/netplan/50.yaml", ["ens224"]]]),
            "{v}"
        );
        let missing = v["missing"].as_array().unwrap();
        assert!(missing.iter().all(|m| m["kind"].is_string()), "{v}");
        let net = missing.iter().find(|m| m["kind"] == "net-name").unwrap();
        assert_eq!(net["names"], json!(["ens224"]));
        let fstab = missing.iter().find(|m| m["kind"] == "fstab").unwrap();
        assert_eq!(
            (fstab["device"].as_str(), fstab["mount"].as_str()),
            (Some("/dev/sda2"), Some("/boot"))
        );
    }

    #[test]
    fn an_admin_link_pins_a_real_nic_without_engine_evidence() {
        let files = vec![(
            "/etc/systemd/network/20-admin.link".into(),
            "[Match]\nMACAddress=02:00:5e:00:53:01\nOriginalName=*\n[Link]\nName=ens192\n".into(),
        )];
        assert!(link_pins(&files, &["02:00:5e:00:53:01".into()]).contains("ens192"));
        assert!(!link_pins(&files, &["02:00:5e:00:53:02".into()]).contains("ens192"));
        let multi = vec![("/etc/systemd/network/20-admin.link".into(),
            "[Match]\nMACAddress=02:00:5e:00:53:01 02:00:5e:00:53:02\nOriginalName=*\n[Link]\nName=ens192\n".into())];
        assert!(
            !link_pins(
                &multi,
                &["02:00:5e:00:53:01".into(), "02:00:5e:00:53:02".into()]
            )
            .contains("ens192")
        );
    }

    #[test]
    fn another_interfaces_mac_does_not_pin_a_name() {
        let root = guest(
            "link-wrong-mac",
            &[
                (
                    "etc/netplan/50.yaml",
                    "network:\n  ethernets:\n    ens192:\n      dhcp4: true\n",
                ),
                (
                    "etc/systemd/network/10-wrong.link",
                    "[Match]\nMACAddress=02:00:5e:00:53:02\nOriginalName=eth[0-9]\n[Link]\nName=ens192\n",
                ),
            ],
        );
        let report = inspect_linux_with_nics(&root, "bios", &["02:00:5e:00:53:01".into()]);
        assert_eq!(
            report["network_by_name"],
            json!([["/etc/netplan/50.yaml", ["ens192"]]])
        );
    }

    #[test]
    fn an_original_name_for_another_interface_does_not_pin() {
        let root = guest(
            "link-wrong-original",
            &[
                (
                    "etc/netplan/50.yaml",
                    "network:\n  ethernets:\n    ens192:\n      dhcp4: true\n",
                ),
                (
                    "etc/systemd/network/10-wrong.link",
                    "[Match]\nMACAddress=02:00:5e:00:53:01\nOriginalName=ens224\n[Link]\nName=ens192\n",
                ),
            ],
        );
        assert_eq!(
            inspect_linux_with_nics(&root, "bios", &["02:00:5e:00:53:01".into()])["network_by_name"],
            json!([["/etc/netplan/50.yaml", ["ens192"]]])
        );
    }
}
