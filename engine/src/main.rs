//! airgap-engine: deduplicated, encrypted image backups of vSphere VMs (VADP reads with
//! CBT, a full clone download as the fallback), read-only mounts, single-file restores, isolated
//! boot checks and instant recovery. Design: docs/ENGINE.md.

#[path = "../../shared/workstation_progress.rs"]
mod workstation_progress;

mod azure;
mod backup;
mod bootcheck;
mod changed;
mod cleanup;
#[path = "../../shared/cleanup.rs"]
mod cleanup_plan;
#[path = "../../shared/cli.rs"]
mod cli;
#[path = "../../shared/cloud.rs"]
mod cloud;
mod cloud_b2;
#[path = "../../shared/copies.rs"]
mod copies;
#[path = "../../shared/credentials.rs"]
// The Console writes the logins; the engine looks them up and keeps a clean-up's delete key.
#[allow(dead_code)]
mod credentials;
mod destinations;
#[path = "../../shared/enrolled.rs"]
mod enrolled;
mod exec;
mod fusefs;
mod govc;
#[cfg(feature = "gpu")]
mod gpu;
mod guest;
mod hash;
mod hashsel;
mod health;
mod instant;
mod inventory;
mod isolation;
mod journal;
mod kvm;
mod mount;
mod native;
#[path = "../../shared/native_point.rs"]
mod native_point;
mod nfc;
mod oci;
#[path = "../../shared/oci_restore.rs"]
mod oci_restore;
mod offsite;
mod openstack;
#[path = "../../shared/openstack_volume.rs"]
mod openstack_volume;
#[path = "../../shared/operation_lock.rs"]
mod operation_lock;
#[path = "../../shared/ovf.rs"]
mod ovf;
mod paths;
mod primary;
#[path = "../../shared/probe.rs"]
mod probe;
mod proxy;
mod proxyproto;
mod readiness;
mod readyfix;
#[path = "../../shared/reconnect.rs"]
mod reconnect;
mod recovery;
mod remote;
mod repo_setup;
#[path = "../../shared/repository.rs"]
mod repository;
mod restore;
mod site;
mod space;
mod store;
#[cfg(test)]
mod testdir;
#[path = "../../shared/tools.rs"]
mod tools;
mod updates;
mod util;
mod vadp;
#[path = "../../shared/vmware_identity.rs"]
mod vmware_identity;
mod winreg;
#[path = "../../shared/workspace.rs"]
mod workspace;
mod workstation;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::guest::Source;
use crate::util::{Res, gb, log};

const USAGE: &str = "\
airgap-engine init [--mount-id ID]        initialize or check local storage, optionally require the reviewed mount
airgap-engine init --target ID --mount-id ID [--needs BYTES]  create the first store on a reviewed disk, share or shared filesystem
airgap-engine updates <run|status|recover>  maintain enrolled Airgap software and inspect its last result
airgap-engine backup [--vms a,b] [--transport auto|vadp|clone] [--read auto|hotadd|nbdssl|http] [--verify-full]
airgap-engine tree-scrub                    read and check every pack of the latest workstation backup
airgap-engine primary targets | primary <test|activate> <target-id> <current-id>
airgap-engine primary <add|pause|resume|consolidate> <target-id> <capacity-revision> <reserve-GiB>
airgap-engine primary copy-points <destination-id> <set-id> <snapshot>...  copy points to a second disk or share
airgap-engine primary use-copy <destination-id>  keep working with that copy after the first store is lost
airgap-engine repository-setup keygen KEY | inspect WORKSPACE KEY | prepare WORKSPACE KEY REVIEW | verify WORKSPACE KEY
airgap-engine repository-setup inspect-target ID | prepare-target ID REVIEW    console-managed target
airgap-engine archive <test|list|recent> <profile-id>
airgap-engine archive audit <profile-id>               B2 only
airgap-engine archive copy <profile-id> [set-id]      optional set ID on B2 only
airgap-engine archive copy-points <profile-id> <set-id> <snapshot>...  copy only these points, B2 only
airgap-engine archive status <profile-id> <set-id>
airgap-engine archive rehydrate <profile-id> <set-id> Azure only
airgap-engine archive stage <profile-id> <set-id> <new-directory>
airgap-engine b2-setup                    make a locked bucket and a limited key, request on stdin and reply on stdout
airgap-engine b2-delete-keys              make a clean-up's delete keys, request on stdin and reply on stdout
airgap-engine b2-account                  say whose B2 key it is, request on stdin and reply on stdout
airgap-engine b2-remove-keys              delete keys Airgap made, request on stdin and reply on stdout
airgap-engine recovery list <stage-id> <offset>
airgap-engine recovery files <stage-id> <snapshot> <offset>
airgap-engine recovery verify <stage-id> <snapshot>
airgap-engine recovery restore <stage-id> <snapshot> <index> <new-file>
airgap-engine oci targets | oci status TARGET NAME
airgap-engine oci restore SNAPSHOT TARGET NAME REVISION --confirm 'RESTORE NAME TO TARGET'
airgap-engine storage-probe <rbd|cephfs|lvm|zfs> <live-target>
airgap-engine storage-backup <rbd|cephfs|lvm|zfs> <name> <live-target> <expected-identity>
airgap-engine native-backup <descriptor> <bundle>
airgap-engine native-backup -              take a server's files from standard input, as the Console sends them
airgap-engine native-read <snapshot> [<new-file>]
airgap-engine native-list <snapshot> <folder>              one folder of a backed-up server
airgap-engine native-file <snapshot> <file> <max-bytes> <new-file>
airgap-engine native-tree <snapshot> <empty-folder>        restore every file with its owner and rights
airgap-engine native-tar <snapshot> <mount-point>          one filesystem as a tar archive on standard output
airgap-engine cephfs-backup <name> <snapshot-subtree>
airgap-engine image-online <name> <VG/LV>  capture a running LVM thin volume through a temporary snapshot
airgap-engine image-backup <qemu|lvm|rbd> <name> <frozen-source> [previous-snapshot]
airgap-engine openstack-volume backup <registration>
airgap-engine openstack-volume <restore|status> <registration> <point>
airgap-engine list [<vm> ...]             snapshots in the store, also rewrites backups.json
airgap-engine verify                      re-read and re-hash every chunk, check every snapshot
airgap-engine gc                          apply retention and collect garbage
airgap-engine rollup <snapshot> <30|90|365>   extend a stored VMware point's retention from its UTC capture
airgap-engine old-backups                 carry out one reviewed cleanup request from the console, read as JSON on stdin
airgap-engine check-restore <snapshot>    restore every file to a hash and compare
airgap-engine restore <snapshot> <file> <dest>
airgap-engine mount <vm> <run|latest>     mount a snapshot read-only under /run/airgap-engine/mnt
airgap-engine unmount <vm> <run|latest>
airgap-engine mounts                      what is mounted now
airgap-engine mount-serve <name>          internal mount service
airgap-engine mount-stop <name> [--post]  internal mount shutdown
airgap-engine ls <vm> <run|latest> <guest-dir> [--disk diskN] [--keep]
airgap-engine cp <vm> <run|latest> <guest-file> [<dest-dir>] [--disk diskN] [--keep]
airgap-engine ls-image <image> <guest-dir> [--keep]
airgap-engine cp-image <image> <guest-file> [<dest-dir>] [--keep]
airgap-engine bootcheck [--vms a,b]       check each VM’s newest snapshot on airgap-isolated
airgap-engine bootcheck-point <snapshot>  check exactly this snapshot on airgap-isolated
airgap-engine instant <vm> <run|latest> [--host <ip>]   run the VM from the snapshot over NFS, isolated; --host picks the ESXi host
airgap-engine instant-teardown <vm>
airgap-engine instant-finish <vm>         keep the instant VM: move it onto a host datastore while it runs, drop NFS
airgap-engine restore-vm <snapshot>       restore as a new powered-off VM <vm>-restored-<stamp>, NIC isolated
airgap-engine restore-kvm <snapshot> <dir>   raw images and libvirt XML in <dir>/<vm>-kvm-<stamp> for a KVM host;
                          a VM marked for conversion is run through virt-v2v-in-place first
airgap-engine readiness [--vms a,b] [--no-save]   read-only KVM readiness of each newest snapshot; --no-save only prints it
airgap-engine ready-fix <vm> [--confirm <vm>]   fix readiness in the running guest under a vCenter snapshot; a VM in
                                          the site file's confirm_fix_vms needs --confirm <vm>
airgap-engine ready-mark <vm> convert|none   mark the VM for virt-v2v-in-place at restore-kvm, or clear the mark
airgap-engine cleanup                     destroy stale zz- engine VMs, unmount the engine jobs' leftover mounts
airgap-engine bench-hash                  each hash backend's GB/s beside the ingest rate
airgap-engine hash-worker [--gate none|status-command|gpumonitor] [--gate-command PATH --gate-host NAME]
                          [--gpumonitor URL --card N] [--voice URL]
                          [--backend cpu|gpu|auto] [--adapter NAME] [--corrupt-one]
                                          remote hash worker on stdin/stdout (an ssh forced command)
airgap-engine gpu-adapters                the GPU adapters this build can open
airgap-engine worker-test <worker|all>    reference vectors, random chunks, a corrupted answer caught
airgap-engine proxies                     each per-host proxy's state into proxies.json
airgap-engine proxy-ensure <host-ip|all>  deploy, power on, update and health-check proxies
airgap-engine proxy-cleanup               under the engine lock: detach every foreign disk from every proxy, power off
airgap-engine reconcile [--dry-run] [--no-wait] [--sweep]
                                          remove what jobs that died left (journal.jsonl) and end them;
                                          --sweep also what no journal knows; --dry-run only prints
airgap-engine cbt-enable <vm>             turn CBT on for one VM (under the engine lock), then refresh vcenter.json
airgap-engine restore-guard-check <vm>   read-only: whether the restore write guard would refuse each disk of a VM
airgap-engine proxy-serve                 the proxy's side, on stdin and stdout (forced command)
airgap-engine offsite [--prefix airgap-store/] [--creds B2_VMIMAGES] [--test-subset] [--state-dir DIR] [--jobs 1-32]
                                          copy new packs and manifests to B2 (S3 API), verify each,
                                          lock them when the bucket has Object Lock; never deletes
airgap-engine tree-backup [--full-after LAST_RUN] [--jobs 1-12] [--upload-jobs auto|1-4] [--backend cpu|gpu] [--adapter NAME]
                                         back up configured ZFS trees to the workstation B2 prefix
airgap-engine tree-audit <run>           read-only pack identity, retention and shared reference checks
airgap-engine tree-rollup <run> <days>   verify a stored point and keep it for 30, 90 or 365 days from capture
airgap-engine tree-restore <run> [--] <path> <new-dir> [<path> <new-dir> ...]
                                         restore paths using one verified recovery point
<snapshot> is <run>_<vm>, e.g. 20261116-070000_CertStore.";

// Only tree-restore accepts arbitrary file names after a literal separator.
fn option_args(raw: &[OsString]) -> &[OsString] {
    if raw.first().is_some_and(|cmd| cmd == "tree-restore")
        && let Some(i) = raw.iter().position(|arg| arg == "--")
    {
        return &raw[..i];
    }
    raw
}

fn main() -> ExitCode {
    let raw: Vec<OsString> = std::env::args_os().skip(1).collect();
    if let Some(status) = cli::information(option_args(&raw), USAGE) {
        return status;
    }
    let result = if raw.first().is_some_and(|s| s == OsStr::new("tree-restore")) {
        parse_tree_restore(&raw[1..])
            .and_then(|(run, selections)| workstation::restore(&run, &selections).map(|_| true))
    } else {
        raw.into_iter()
            .map(|s| {
                s.into_string()
                    .map_err(|_| "non-UTF-8 option for this command".to_string())
            })
            .collect::<Res<Vec<_>>>()
            .and_then(|args| match args.as_slice() {
                [cmd, rest @ ..] if cmd == "updates" => updates::command(rest),
                _ => dispatch(&args),
            })
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("airgap-engine: {e}");
            ExitCode::from(2)
        }
    }
}

fn parse_tree_restore(raw: &[OsString]) -> Res<(String, Vec<(OsString, PathBuf)>)> {
    let mut parts = Vec::with_capacity(raw.len());
    let mut literal = false;
    for arg in raw {
        if !literal && arg == "--" {
            literal = true;
            continue;
        }
        if !literal && arg.as_encoded_bytes().starts_with(b"--") {
            return Err("tree-restore takes no options. Put -- before literal file names.".into());
        }
        parts.push(arg);
    }
    if parts.len() < 3 || parts.len() % 2 == 0 {
        return Err("tree-restore needs a run and one or more source/destination pairs".into());
    }
    let run = parts[0]
        .to_str()
        .ok_or("run name is not UTF-8")?
        .to_string();
    if run.is_empty() || !run.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Err("unsafe run name".into());
    }
    let selections = parts[1..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[selected, dest]| {
            let dest = PathBuf::from(dest);
            if dest.file_name().is_none() {
                return Err("destination has no final name".into());
            }
            let dest = if dest.is_absolute() {
                dest
            } else {
                std::env::current_dir()
                    .map_err(|e| e.to_string())?
                    .join(dest)
            };
            Ok((selected.to_os_string(), dest))
        })
        .collect::<Res<Vec<_>>>()?;
    Ok((run, selections))
}

#[cfg(test)]
#[test]
fn literal_help_file_does_not_change_a_restore_request() {
    let raw = ["tree-restore", "run", "--", "--help", "new-dir"].map(OsString::from);
    assert!(cli::information(option_args(&raw), USAGE).is_none());
    assert_eq!(parse_tree_restore(&raw[1..]).unwrap().1[0].0, "--help");
}

#[cfg(test)]
#[test]
fn restore_requires_a_separator_for_option_like_paths() {
    for parts in [
        ["run", "--dry-run", "new-dir"],
        ["run", "path", "--bad-option"],
    ] {
        assert!(parse_tree_restore(&parts.map(OsString::from)).is_err());
    }
    let parts = ["run", "--", "--dry-run", "new-dir"].map(OsString::from);
    assert_eq!(parse_tree_restore(&parts).unwrap().1[0].0, "--dry-run");
}

#[cfg(test)]
#[test]
fn native_restore_paths_accept_a_bare_relative_destination_and_raw_source() {
    use std::os::unix::ffi::OsStringExt;
    let selected = OsString::from_vec(b"files/non-utf8-\xff".to_vec());
    let (run, selections) = parse_tree_restore(&[
        "--".into(),
        "run".into(),
        selected.clone(),
        "new-dir".into(),
    ])
    .unwrap();
    assert_eq!(run, "run");
    assert_eq!(selections.len(), 1);
    let (got, dest) = &selections[0];
    assert_eq!(got, &selected);
    assert_eq!(dest, &std::env::current_dir().unwrap().join("new-dir"));
    assert_eq!(
        dest.parent(),
        Some(std::env::current_dir().unwrap().as_path())
    );
}

/// Split options with values and switches from positional arguments.
struct Args<'a> {
    pos: Vec<&'a str>,
    opts: Vec<(&'a str, &'a str)>,
    switches: Vec<&'a str>,
}

fn options(command: &str) -> (&'static [&'static str], &'static [&'static str]) {
    match command {
        "init" => (&["--mount-id", "--target", "--needs"], &[]),
        "backup" => (&["--vms", "--transport", "--read"], &["--verify-full"]),
        "tree-backup" => (
            &[
                "--full-after",
                "--jobs",
                "--upload-jobs",
                "--backend",
                "--adapter",
            ],
            &[],
        ),
        "offsite" => (
            &["--prefix", "--creds", "--state-dir", "--jobs"],
            &["--test-subset"],
        ),
        "mount-stop" => (&[], &["--post"]),
        "ls" | "cp" => (&["--disk"], &["--keep"]),
        "ls-image" | "cp-image" => (&[], &["--keep"]),
        "bootcheck" => (&["--vms"], &[]),
        "instant" => (&["--host"], &[]),
        "readiness" => (&["--vms"], &["--no-save"]),
        "ready-fix" => (&["--confirm"], &[]),
        "hash-worker" => (
            &[
                "--gate",
                "--gate-command",
                "--gate-host",
                "--gpumonitor",
                "--card",
                "--voice",
                "--backend",
                "--adapter",
            ],
            &["--corrupt-one"],
        ),
        "reconcile" => (&[], &["--dry-run", "--no-wait", "--sweep"]),
        _ => (&[], &[]),
    }
}

fn split<'a>(cmd: &str, args: &'a [String]) -> Res<Args<'a>> {
    let (with_value, switches) = options(cmd);
    let mut a = Args {
        pos: vec![],
        opts: vec![],
        switches: vec![],
    };
    let mut it = args.iter();
    while let Some(x) = it.next() {
        if a.has(x) || a.opt(x).is_some() {
            return Err(format!("{cmd}: repeated option {x}"));
        }
        if with_value.contains(&x.as_str()) {
            let v = it
                .next()
                .filter(|s| !s.trim().is_empty() && !s.starts_with("--"))
                .ok_or_else(|| format!("{cmd}: {x} needs a value"))?;
            a.opts.push((x, v));
        } else if switches.contains(&x.as_str()) {
            a.switches.push(x);
        } else if x.starts_with("--") {
            return Err(if x == "--full-after" {
                "--full-after is only valid with tree-backup".into()
            } else {
                format!("{cmd}: unsupported option {x}")
            });
        } else {
            a.pos.push(x);
        }
    }
    Ok(a)
}

impl Args<'_> {
    fn opt(&self, k: &str) -> Option<&str> {
        self.opts.iter().find(|(n, _)| *n == k).map(|(_, v)| *v)
    }
    fn has(&self, k: &str) -> bool {
        self.switches.contains(&k)
    }
}

fn vm_list(a: &Args) -> Result<Vec<String>, String> {
    let names: Vec<String> = match a.opt("--vms") {
        Some(v) => v
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        None => paths::default_vms()?,
    };
    if names.is_empty() {
        return Err("Select at least one VM".into());
    }
    let mut unique = std::collections::HashSet::new();
    if let Some(duplicate) = names.iter().find(|name| !unique.insert(*name)) {
        return Err(format!("VM selected more than once: {duplicate}"));
    }
    Ok(names)
}

fn dispatch(args: &[String]) -> Res<bool> {
    let cmd = args
        .first()
        .ok_or("Run airgap-engine --help for command syntax")?;
    if cmd == "tree-rollup" {
        let [_, run, days] = args else {
            return Err("tree-rollup requires an exact run ID and 30, 90 or 365 days".into());
        };
        return workstation::rollup(run, days).map(|_| true);
    }
    if cmd == "oci" {
        return oci::command(&args[1..]);
    }
    if matches!(
        cmd.as_str(),
        "b2-setup" | "b2-account" | "b2-delete-keys" | "b2-remove-keys"
    ) {
        if args.len() != 1 {
            return Err(format!("{cmd} takes its request on standard input"));
        }
        return match cmd.as_str() {
            "b2-setup" => cloud_b2::setup::command(),
            "b2-account" => cloud_b2::setup::account_command(),
            "b2-delete-keys" => cloud_b2::setup::delete_command(),
            _ => cloud_b2::setup::remove_command(),
        };
    }
    if cmd == "recovery" {
        let args: Vec<_> = args[1..].iter().map(String::as_str).collect();
        println!("{}", recovery::run(&args)?);
        return Ok(true);
    }
    if cmd == "rollup" {
        let [_, snapshot, days] = args else {
            return Err("usage: airgap-engine rollup <snapshot> <30|90|365>".into());
        };
        println!("{}", backup::promote_rollup(snapshot, days)?);
        return Ok(true);
    }
    let parsed = split(cmd, &args[1..])?;
    if cmd == "tree-backup" && !parsed.pos.is_empty() {
        return Err("tree-backup accepts only writer options".into());
    }
    destinations::run(cmd, || execute(cmd, &parsed))
}

fn execute(cmd: &str, a: &Args<'_>) -> Res<bool> {
    let disk = a.opt("--disk").unwrap_or("disk0");
    let keep = a.has("--keep");
    match (cmd, a.pos.as_slice()) {
        ("archive", ["copy-points", id, set, points @ ..]) => {
            println!("{}", destinations::copy_points(id, set, points)?);
            Ok(true)
        }
        ("archive", [op, id, rest @ ..]) if rest.len() <= 2 => {
            let result =
                destinations::command(op, id, rest.first().copied(), rest.get(1).map(Path::new))?;
            println!("{result}");
            Ok(true)
        }
        ("repository-setup", args) => {
            println!("{}", repo_setup::run(args)?);
            Ok(true)
        }
        ("primary", args) => {
            println!("{}", primary::run(args)?);
            Ok(true)
        }
        ("native-backup", ["-"]) => {
            println!(
                "{}",
                serde_json::to_string(&native::capture_stream()?).map_err(|e| e.to_string())?
            );
            Ok(true)
        }
        ("native-list" | "native-file" | "native-tree" | "native-tar", args) => {
            native::server::command(cmd, args)
        }
        ("native-backup", [description, bundle]) => {
            println!(
                "{}",
                serde_json::to_string(&native::capture(Path::new(description), Path::new(bundle))?)
                    .map_err(|e| e.to_string())?
            );
            Ok(true)
        }
        ("native-read", [snapshot, output @ ..]) if output.len() <= 1 => {
            println!(
                "{}",
                serde_json::to_string(&native::restore(snapshot, output.first().map(Path::new))?)
                    .map_err(|e| e.to_string())?
            );
            Ok(true)
        }
        ("storage-probe", [kind @ ("rbd" | "cephfs" | "lvm" | "zfs"), target]) => {
            let identity = if matches!(*kind, "lvm" | "zfs") {
                changed::local::probe(kind, target)?
            } else {
                changed::native::probe(kind, target)?
            };
            println!("{}", serde_json::json!({"identity":identity}));
            Ok(true)
        }
        (
            "storage-backup",
            [
                kind @ ("rbd" | "cephfs" | "lvm" | "zfs"),
                name,
                target,
                expected,
            ],
        ) => {
            if matches!(*kind, "lvm" | "zfs") {
                changed::local::capture(kind, name, target, expected)?
            } else {
                changed::native::capture(kind, name, target, expected)?
            };
            Ok(true)
        }
        ("cephfs-backup", [name, path]) => {
            changed::cephfs::backup(name, Path::new(path)).map(|_| true)
        }
        ("tree-scrub", []) => workstation::scrub().map(|_| true),
        ("tree-audit", [run]) => workstation::audit(run).map(|_| true),
        ("tree-backup", []) => workstation::backup(
            a.opt("--full-after"),
            a.opt("--jobs"),
            a.opt("--upload-jobs"),
            a.opt("--backend").unwrap_or("cpu"),
            a.opt("--adapter"),
        )
        .map(|_| true),
        ("init", []) => match (a.opt("--target"), a.opt("--mount-id"), a.opt("--needs")) {
            (None, reviewed, None) => init(reviewed).map(|_| true),
            (Some(target), Some(mount), needs) => {
                let needs = needs
                    .map_or(Ok(0), str::parse)
                    .map_err(|_| "--needs takes a number of bytes")?;
                println!("{}", primary::create_first(target, mount, needs)?);
                Ok(true)
            }
            _ => Err("init --target needs the reviewed --mount-id".into()),
        },
        ("image-online", [name, lv]) => changed::online(name, lv).map(|_| true),
        ("image-backup", [kind, name, path, rest @ ..]) if rest.len() <= 1 => {
            changed::backup(kind, name, Path::new(path), rest.first().copied()).map(|_| true)
        }
        ("openstack-volume", [op, registration, points @ ..]) if points.len() <= 1 => {
            openstack::run(op, registration, points.first().copied()).map(|_| true)
        }
        ("backup", []) => {
            let transport = match a.opt("--transport").unwrap_or("auto") {
                "auto" => backup::Transport::Auto,
                "vadp" => backup::Transport::Vadp,
                "clone" => backup::Transport::Clone,
                t => return Err(format!("unknown transport {t}")),
            };
            backup::run(
                &vm_list(a)?,
                &backup::Options {
                    transport,
                    verify_full: a.has("--verify-full"),
                    via: match a.opt("--read").unwrap_or("auto") {
                        "auto" => vadp::ReadVia::Auto,
                        "hotadd" => vadp::ReadVia::HotAdd,
                        "nbdssl" => vadp::ReadVia::Nbdssl,
                        "http" => vadp::ReadVia::Http,
                        r => return Err(format!("unknown read transport {r}")),
                    },
                },
            )
        }
        // Store readers hold the GC lock shared, so GC never deletes a pack under them.
        ("list", rest) => {
            let _gc = util::gc_lock(true)?;
            let repo = store::open_default()?;
            backup::write_state(&repo, None)?;
            for n in repo.list_snapshots()? {
                if !rest.is_empty() && !rest.iter().any(|v| n.ends_with(&format!("_{v}"))) {
                    continue;
                }
                let s = repo.load_snapshot(&n)?;
                println!(
                    "{n:<40} {:>9} GB  {}",
                    gb(s.logical_bytes()),
                    s.meta["transport"].as_str().unwrap_or("clone download")
                );
            }
            Ok(true)
        }
        ("verify", []) => {
            let _gc = util::gc_lock(true)?;
            let repo = store::open_default()?;
            let r = repo.verify();
            println!(
                "{} packs, {} chunks, {} GB plain, {} snapshots, {} errors",
                r.packs,
                r.chunks,
                gb(r.plain_bytes),
                r.snapshots,
                r.errors.len()
            );
            for e in &r.errors {
                println!("ERROR {e}");
            }
            Ok(r.errors.is_empty())
        }
        ("gc", []) => {
            // The engine lock, reconcile of what a dead job left, and a journaled job.
            let _job = journal::job("gc", None)?;
            let mut repo = store::open_default()?;
            // backups.json is written either way, so a GC that stopped shows on the console.
            let v = backup::retention_now(&mut repo);
            backup::write_state(&repo, None)?;
            let v = v?;
            println!("{v}");
            Ok(true)
        }
        ("old-backups", []) => cleanup::main(),
        ("check-restore", [name]) => {
            let _gc = util::gc_lock(true)?;
            let repo = store::open_default()?;
            let mut all = true;
            for c in backup::check_restore(&repo, name)? {
                let rate = c.bytes as f64 / c.seconds.max(1e-9) / 1e6;
                if c.compared {
                    println!("{}: {} bytes identical, {rate:.0} MB/s", c.file, c.bytes);
                } else {
                    all = false;
                    println!(
                        "{}: {} bytes restored, every chunk matched its hash; no whole-file hash was recorded, so the comparison could not be made, {rate:.0} MB/s",
                        c.file, c.bytes
                    );
                }
            }
            Ok(all)
        }
        ("restore", [name, file, dest]) => {
            let _gc = util::gc_lock(true)?;
            let repo = store::open_default()?;
            let s = repo.load_snapshot(name)?;
            let f = s
                .file(file)
                .ok_or_else(|| format!("{name} has no {file}"))?;
            let n = recovery::restore_local(&repo, &s, f, std::path::Path::new(dest))?;
            println!("{dest}: {n} bytes");
            Ok(true)
        }
        ("mount", [vm, run]) => {
            println!("{}", mount::mount(vm, run)?.display());
            Ok(true)
        }
        ("unmount", [vm, run]) => mount::unmount(vm, run).map(|_| true),
        ("mounts", []) => {
            mount::write_state();
            for (n, d) in mount::active()? {
                println!("{n} {}", d.display());
            }
            Ok(true)
        }
        ("mount-serve", [name]) => mount::serve(name).map(|_| true),
        ("mount-stop", [name]) => mount::stop(name, a.has("--post")).map(|_| true),
        ("ls", [vm, run, path]) => guest::cmd_ls(
            Source::Snapshot {
                vm,
                run,
                part: disk,
            },
            path,
            keep,
        )
        .map(|_| true),
        ("cp", [vm, run, path, rest @ ..]) if rest.len() <= 1 => guest::cmd_cp(
            Source::Snapshot {
                vm,
                run,
                part: disk,
            },
            path,
            rest.first().map(Path::new),
            keep,
        )
        .map(|_| true),
        ("ls-image", [img, path]) => {
            guest::cmd_ls(Source::Image(Path::new(img)), path, keep).map(|_| true)
        }
        ("cp-image", [img, path, rest @ ..]) if rest.len() <= 1 => guest::cmd_cp(
            Source::Image(Path::new(img)),
            path,
            rest.first().map(Path::new),
            keep,
        )
        .map(|_| true),
        ("bootcheck", []) => bootcheck::run(&vm_list(a)?),
        ("bootcheck-point", [snapshot]) => bootcheck::run_point(snapshot),
        ("instant", [vm, run]) => instant::start(vm, run, a.opt("--host")).map(|_| true),
        ("instant-teardown", [vm]) => instant::teardown(vm).map(|_| true),
        ("instant-finish", [vm]) => instant::finish(vm).map(|_| true),
        ("restore-vm", [snapshot]) => bootcheck::restore_vm(snapshot),
        ("restore-kvm", [snapshot, dest]) => kvm::restore_kvm(snapshot, dest),
        ("readiness", []) => readiness::run(&vm_list(a)?, !a.has("--no-save")),
        ("ready-fix", [vm]) => readyfix::live(vm, a.opt("--confirm")),
        ("ready-mark", [vm, mark]) => readyfix::mark(vm, mark),
        ("cleanup", []) => bootcheck::cleanup().map(|_| true),
        ("bench-hash", []) => hashsel::bench_command().map(|_| true),
        ("hash-worker", []) => {
            let gate = match a.opt("--gate").unwrap_or("none") {
                "none" => remote::Gate::None,
                // No default: the command and the host it reports on are this host's own.
                "status-command" => {
                    let need = |flag: &str, var: &str| {
                        a.opt(flag)
                            .map(str::to_string)
                            .or_else(|| std::env::var(var).ok())
                            .filter(|v| !v.is_empty())
                            .ok_or_else(|| format!("--gate status-command needs {flag} or {var}"))
                    };
                    remote::Gate::Command {
                        command: need("--gate-command", "AIRGAP_GATE_COMMAND")?,
                        host: need("--gate-host", "AIRGAP_GATE_HOST")?,
                    }
                }
                "gpumonitor" => remote::Gate::Rack {
                    gpumonitor: a
                        .opt("--gpumonitor")
                        .unwrap_or("http://127.0.0.1:8790/v1/snapshot")
                        .to_string(),
                    card: a
                        .opt("--card")
                        .unwrap_or("0")
                        .parse()
                        .map_err(|_| "--card takes a number")?,
                    voice: a.opt("--voice").map(str::to_string),
                },
                g => return Err(format!("unknown gate {g}")),
            };
            // Under the forced command the client may name the backend, and nothing else.
            let original = std::env::var("SSH_ORIGINAL_COMMAND").ok();
            let requested = remote::requested_backend(original.as_deref())?;
            let (backend, measured) = hashsel::worker_backend(
                requested.unwrap_or(a.opt("--backend").unwrap_or("cpu")),
                a.opt("--adapter"),
                gate.check().0,
            )?;
            remote::serve(&*backend, &measured, &gate, a.has("--corrupt-one")).map(|_| true)
        }
        ("gpu-adapters", []) => {
            #[cfg(feature = "gpu")]
            for (name, kind, backend) in gpu::adapters() {
                println!("{name} ({kind}, {backend})");
            }
            #[cfg(not(feature = "gpu"))]
            println!("built without the gpu feature");
            Ok(true)
        }
        ("worker-test", [which]) => hashsel::worker_test(which),
        ("proxies", []) => {
            let g = govc::Govc::from_creds()?;
            println!(
                "{}",
                serde_json::to_string_pretty(&proxy::refresh_state(&g)?)
                    .map_err(|e| e.to_string())?
            );
            Ok(true)
        }
        ("proxy-ensure", [which]) => {
            // Journaled: a proxy it powers on and then dies with is powered off by reconcile.
            let _job = journal::job("proxy-ensure", None)?;
            let g = govc::Govc::from_creds()?;
            let inv = inventory::refresh(&g, &paths::default_vms()?)?;
            let mut hosts: Vec<String> = inv["hosts"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(_, h)| h["path"].as_str().map(str::to_string))
                .filter(|p| *which == "all" || p.ends_with(&format!("/{which}")))
                .collect();
            hosts.sort();
            if hosts.is_empty() {
                return Err(format!("no host {which}"));
            }
            let mut ok = true;
            for h in hosts {
                match proxy::ensure(&g, &inv, &h) {
                    Ok(p) => println!("{} ready at {} on [{}]", p.name, p.ip, p.ds),
                    Err(e) => {
                        ok = false;
                        println!("{}: {e}", proxy::name_for(&h));
                    }
                }
            }
            proxy::cleanup_all(&g)?;
            proxy::refresh_state(&g)?;
            Ok(ok)
        }
        ("cbt-enable", [vm]) => vadp::cbt_enable(vm),
        ("offsite", []) => offsite::run(&offsite::Options {
            prefix: a
                .opt("--prefix")
                .unwrap_or(offsite::DEFAULT_PREFIX)
                .to_string(),
            creds: a
                .opt("--creds")
                .unwrap_or(offsite::DEFAULT_CREDS)
                .to_string(),
            test_subset: a.has("--test-subset"),
            state_dir: Path::new(a.opt("--state-dir").unwrap_or(paths::STATE_DIR)).to_path_buf(),
            jobs: match a.opt("--jobs") {
                None => offsite::DEFAULT_JOBS,
                Some(v) => match v.parse::<usize>() {
                    Ok(n) if (1..=32).contains(&n) => n,
                    _ => return Err(format!("--jobs {v:?}: a number from 1 to 32")),
                },
            },
        }),
        ("restore-guard-check", [vm]) => {
            // Read-only: asks the write guard about each disk of a live VM, as if this restore
            // had created it (the worst case), and with an empty list. Nothing is attached.
            let g = govc::Govc::from_creds()?;
            let info = g.vm_info(vm)?.ok_or_else(|| format!("{vm} not found"))?;
            let stamp = util::stamp(util::unix_now());
            let mut all_refused = true;
            for d in govc::disks(&info) {
                for created in [vec![vm.to_string()], Vec::new()] {
                    let r = restore::check_write_target(&created, &stamp, vm, &info, &d.file);
                    all_refused &= r.is_err();
                    println!(
                        "{} (listed as created: {}): {}",
                        d.file,
                        !created.is_empty(),
                        match r {
                            Ok(()) => "WRITABLE".to_string(),
                            Err(e) => e,
                        }
                    );
                }
            }
            Ok(all_refused)
        }
        ("reconcile", []) => {
            journal::command(a.has("--dry-run"), a.has("--no-wait"), a.has("--sweep"))
        }
        ("proxy-cleanup", []) => {
            // Under the lock: a job's restore target may be attached to a proxy right now.
            let _lock = util::engine_lock()?;
            let g = govc::Govc::from_creds()?;
            proxy::cleanup_all(&g)?;
            proxy::refresh_state(&g)?;
            Ok(true)
        }
        ("proxy-serve", []) => {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let bin = proxyproto::proxy_update_path(&exe)?;
            proxyproto::harden();
            proxyproto::serve(
                &proxyproto::SysBlock,
                bin,
                std::io::stdin().lock(),
                std::io::stdout().lock(),
            )
            .map(|_| true)
        }
        _ => Err(format!("unknown command or arguments\n{USAGE}")),
    }
}

/// Creates the store key on first use (hex, root 600, never printed) and the repository.
fn init(reviewed: Option<&str>) -> Res<()> {
    let _lock = journal::try_engine_lock()?.ok_or("another engine job is running")?;
    if repository::selection()?.is_some() {
        if reviewed.is_some() {
            return Err("The primary storage selection changed during setup.".into());
        }
        store::open_default()?;
        log("repository exists and opens with the key");
        return Ok(());
    }
    let mount = repository::find(repository::LOCAL_ID)?.pin_mount()?;
    if let Some(id) = reviewed {
        if Some(id) != mount.mount_id.as_deref() {
            return Err("The disk changed after review. Run setup again.".into());
        }
        return init_reviewed(&mount, Path::new(paths::STORE_KEY));
    }
    init_local(&mount, Path::new(paths::STORE_KEY))
}

// Setup reserves a directory on this exact disk. A stopped attempt can
// leave private staging files, but never a half-created live repository.
fn init_reviewed(mount: &repository::Pinned, key_path: &Path) -> Res<()> {
    use std::os::unix::fs::MetadataExt;
    let stage = mount.directory(repository::SETUP_STAGE)?;
    // SAFETY: geteuid takes no arguments and has no error return.
    let owner = unsafe { libc::geteuid() };
    for directory in [mount, &stage] {
        let metadata = std::fs::metadata(directory.io_path()).map_err(|e| e.to_string())?;
        if metadata.uid() != owner || metadata.mode() & 0o022 != 0 {
            return Err(
                "Check the ownership and write permissions on the backup disk and setup folder."
                    .into(),
            );
        }
    }
    let dest = mount.io_path().join("airgap-store");
    if dest.symlink_metadata().is_ok() {
        let root = mount.directory("airgap-store")?;
        let key = store::crypto::load_key(key_path)?;
        store::Repo::open_manifests(&root.io_path(), &key)?;
        return Ok(());
    }
    let name = format!(
        "setup-{}",
        store::crypto::to_hex(&store::crypto::random::<12>())
    );
    let path = stage.io_path().join(&name);
    std::fs::create_dir(&path).map_err(|e| e.to_string())?;
    let work = stage.directory(&name)?;
    if let Err(e) = init_local(&work, key_path) {
        let _ = std::fs::remove_dir(&path);
        return Err(e);
    }
    let root = work.directory("airgap-store")?;
    let key = store::crypto::load_key(key_path)?;
    store::Repo::open_manifests(&root.io_path(), &key)?;
    let dir = std::fs::File::open(work.io_path()).map_err(|e| e.to_string())?;
    let dest = std::fs::File::open(mount.io_path()).map_err(|e| e.to_string())?;
    let name = Path::new("airgap-store");
    store::rename_new(&dir, name, &dest, name)?;
    let _ = std::fs::remove_dir(path);
    Ok(())
}

fn init_local(mount: &repository::Pinned, key_path: &Path) -> Res<()> {
    let path = mount.io_path().join("airgap-store");
    // Recheck the pinned directory before creating anything inside it. A missing
    // key or config on a populated store calls for recovery, never a new identity.
    match std::fs::create_dir(&path) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(format!("create local repository directory: {e}")),
    }
    let root = mount.directory("airgap-store")?;
    if !repository::unused_store(&path)? {
        let key = store::crypto::load_key(key_path)
            .map_err(|e| format!("store directory in use, recover the original key: {e}"))?;
        store::Repo::open_pinned(vec![root], &key)?;
        log("repository exists and opens with the key");
        return Ok(());
    }
    let key = ensure_key(key_path)?;
    store::Repo::init(
        &root.io_path(),
        &key,
        1 << 20,
        store::pack::default_pack_target(),
    )?;
    log(&format!("repository created at {}", root.path.display()));
    Ok(())
}

/// Loads the store key, creating it first when this server has none.
pub(crate) fn ensure_key(key_path: &Path) -> Res<[u8; 32]> {
    if !key_path.try_exists().map_err(|e| e.to_string())? {
        let dir = key_path.parent().ok_or("key dir")?;
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let key: [u8; 32] = store::crypto::random();
        let dir = std::fs::File::open(dir).map_err(|e| e.to_string())?;
        let name = key_path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or("invalid store key name")?;
        let body = format!("{}\n", store::crypto::to_hex(&key));
        store::publish_new(&dir, &dir, name, body.as_bytes())?;
        log(&format!(
            "store key created at {} (64 hex digits)",
            key_path.display()
        ));
    }
    store::crypto::load_key(key_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_retries_without_replacing_a_key_or_a_live_repository() -> Res<()> {
        use std::fs;
        let d = testdir::TempDir::new("reviewed-init");
        let disk = repository::pin_test(&d)?;
        let key = d.join("store.key");
        let config = d.join("airgap-store/config.json");
        assert!(init_reviewed(&disk, &key).is_err());
        assert!(!key.exists());
        let stage = d.join(repository::SETUP_STAGE);
        fs::create_dir(&stage).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&stage, fs::Permissions::from_mode(0o770)).unwrap();
        assert!(init_reviewed(&disk, &key).is_err());
        assert!(!key.exists());
        fs::set_permissions(&stage, fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir_all(stage.join("setup-interrupted/airgap-store/packs")).unwrap();
        let original = store::crypto::to_hex(&store::crypto::random::<32>());
        fs::write(&key, &original).unwrap();
        init_reviewed(&disk, &key)?;
        let saved = fs::read(&config).unwrap();
        init_reviewed(&disk, &key)?;
        assert_eq!(fs::read(&config).unwrap(), saved);
        assert!(fs::read_to_string(&key).unwrap() == original);
        fs::remove_file(&key).unwrap();
        assert!(init_reviewed(&disk, &key).is_err());
        assert!(!key.exists());
        assert_eq!(fs::read(&config).unwrap(), saved);
        Ok(())
    }

    #[test]
    fn local_init_only_generates_a_key_for_an_empty_store() -> Res<()> {
        use std::fs;
        let dir = testdir::TempDir::new("init");
        let key = dir.join("store.key");
        let root = dir.join("airgap-store");
        let config = root.join("config.json");
        let mount = repository::pin_test(&dir)?;
        assert!(repository::unused_store(&root)?);
        init_local(&mount, &key)?;
        let saved_key = fs::read(&key).unwrap();
        let saved_config = fs::read(&config).unwrap();
        assert!(!repository::unused_store(&root)?);
        init_local(&mount, &key)?;
        assert_eq!(fs::read(&config).unwrap(), saved_config);
        fs::remove_file(&key).unwrap();
        assert!(
            init_local(&mount, &key)
                .unwrap_err()
                .contains("original key")
        );
        assert!(!key.exists());
        assert_eq!(fs::read(&config).unwrap(), saved_config);
        fs::remove_file(&config).unwrap();
        fs::write(root.join("packs/resident"), b"preserve").unwrap();
        assert!(init_local(&mount, &key).is_err());
        assert!(!key.exists());
        fs::write(&key, &saved_key).unwrap();
        assert!(init_local(&mount, &key).is_err());
        assert!(!config.exists());
        assert!(fs::read(&key).unwrap() == saved_key);
        assert_eq!(fs::read(root.join("packs/resident")).unwrap(), b"preserve");
        Ok(())
    }

    #[test]
    fn local_init_requires_a_real_store_directory() -> Res<()> {
        let dir = testdir::TempDir::new("init-link");
        let mount = repository::pin_test(&dir)?;
        let root = dir.join("airgap-store");
        let key = dir.join("store.key");
        let other = dir.join("other");
        std::os::unix::fs::symlink(&other, &root).unwrap();
        assert!(repository::unused_store(&root).is_err());
        assert!(init_local(&mount, &key).is_err());
        std::fs::create_dir(&other).unwrap();
        assert!(repository::unused_store(&root).is_err());
        assert!(init_local(&mount, &key).is_err());
        assert!(!key.exists());
        assert!(repository::unused_store(&other)?);
        Ok(())
    }

    #[test]
    fn documented_options_are_valid_for_their_own_command() {
        let mut cmd = "";
        let mut checked = 0;
        for line in USAGE.lines() {
            if let Some(rest) = line.strip_prefix("airgap-engine ") {
                cmd = rest.split_whitespace().next().unwrap();
            }
            if cmd == "oci" || cmd == "tree-restore" {
                continue; // Dedicated argument parsers.
            }
            let (values, switches) = options(cmd);
            for token in line.split_whitespace().map(|t| t.trim_matches(['[', ']'])) {
                if token.starts_with("--") {
                    assert!(
                        values.contains(&token) || switches.contains(&token),
                        "{cmd} {token}"
                    );
                    checked += 1;
                }
            }
        }
        assert!(checked > 30);
    }

    #[test]
    fn ignored_options_are_rejected_before_the_command_can_start() {
        for command in [
            "gc --dry-run",
            "gc --jobs 1",
            "init --keep",
            "backup --vm app-a",
            "backup --vms",
            "backup --vms --verify-full",
            "backup --transport vadp --transport clone",
            "backup --read http --keep",
            "reconcile --dry-run --dry-run",
            "offsite --jobs",
            "offsite --verify-full",
            "cleanup --dry-run",
            "tree-scrub --jobs 1",
        ] {
            let words: Vec<_> = command.split_whitespace().map(str::to_owned).collect();
            assert!(split(&words[0], &words[1..]).is_err(), "{command}");
        }
    }

    #[test]
    fn malformed_capacity_requests_fail_before_opening_the_repository() {
        for command in [
            "primary add local bad-token 15",
            "primary pause local bad-token 0",
            "primary consolidate local bad-token 0",
            "primary targets --keep",
        ] {
            let args = command
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            assert!(dispatch(&args).is_err(), "{command}");
        }
    }

    #[test]
    fn malformed_full_backup_requests_never_start_a_regular_backup() {
        for args in [
            "tree-backup --full-after",
            "tree-backup --full-after x --full-after y",
            "tree-backup --full-after --jobs 4",
            "tree-backup --full-after=x",
            "tree-backup --jobs --full-after",
            "tree-scrub --full-after x",
        ] {
            let args = args
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            assert!(dispatch(&args).unwrap_err().contains("tree-backup"));
        }
    }

    #[test]
    fn arguments_split() {
        let v: Vec<String> = ["app-a", "latest", "/etc", "--disk", "disk1", "--keep"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let a = split("ls", &v).unwrap();
        assert_eq!(a.pos, ["app-a", "latest", "/etc"]);
        assert_eq!(a.opt("--disk"), Some("disk1"));
        assert!(a.has("--keep"));
        let w: Vec<String> = ["--vms", "app-b, app-c,"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            vm_list(&split("backup", &w).unwrap()).unwrap(),
            ["app-b", "app-c"]
        );
        for bad in [",  ,", "app-b, app-c, app-b"] {
            let args = ["--vms".to_owned(), bad.to_owned()];
            assert!(vm_list(&split("backup", &args).unwrap()).is_err(), "{bad}");
        }
        let site = r#"{"vms": ["app-a", "app-b", "app-c"]}"#;
        let all = crate::site::tests::with_site("vm-list", Some(site), || {
            vm_list(&split("backup", &[]).unwrap())
        });
        assert_eq!(all.unwrap().len(), 3);
    }
}
