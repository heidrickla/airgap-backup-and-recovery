//! `airgap-console inventory`, as root: lists every recovery point and writes inventory.json.

use crate::alertmail;
use crate::model::*;
use crate::parse;
use crate::paths::*;
use crate::ratio;
use crate::sys::{self, cmd, output};
use crate::timefmt::{self, now};
use crate::workspace::Workspace;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::process::ExitCode;

/// Disk figures are paired with an export only when vCenter was read within this long of the
/// export; a later reading describes a different disk.
pub const MEASURE_WINDOW_S: i64 = 86_400;

/// What the inventory remembers about a point between runs.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct PointState {
    pub first_seen: i64,
    pub complete: Option<bool>,
    #[serde(default)]
    pub listing_sha256: Option<[u8; 32]>,
    pub used_bytes: Option<u64>,
    pub provisioned_bytes: Option<u64>,
    pub measured_at: Option<i64>,
}

pub type PointsState = BTreeMap<String, PointState>;

pub fn main(args: &[String]) -> ExitCode {
    let opts = match alertmail::Options::parse(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("inventory: {e}");
            return ExitCode::from(2);
        }
    };
    let code = listing();
    if let Err(e) = crate::sources::refresh() {
        eprintln!("infrastructure refresh: {e}")
    }
    // Actions whose unit died without a result are written back as failed before the alerts.
    crate::reconcile::pass(now());
    // The alerts come from the inventory just written, or the last one if this run failed (its
    // age then becomes an alert of its own).
    let record = !opts.test_alert && opts.state == ALERT_STATE;
    let mailed = crate::serve::inventory_view(record).and_then(|(mut g, audit)| {
        let captured = record
            && match crate::reports::collect(&g, audit) {
                Ok(()) => true,
                Err(e) => {
                    eprintln!("reports: {e}");
                    false
                }
            };
        let mailed = alertmail::pass(std::mem::take(&mut g.alerts), &g.resolved, &opts, now());
        if captured && let Err(e) = crate::reports::archive_due(g.t) {
            eprintln!("reports: {e}");
        }
        mailed
    });
    match mailed {
        Ok(m) => println!("alert mail: {m}"),
        Err(e) => {
            eprintln!("alert mail: {e}");
            return ExitCode::FAILURE;
        }
    }
    code
}

fn listing() -> ExitCode {
    match run() {
        Ok(inv) => {
            println!(
                "inventory: {} VM points ({} VMs), {} vCenter archives, {} mirrors, {} HA versions, {} CA backups; B2 {} bytes{}",
                inv.b2.vms.iter().map(|v| v.points.len()).sum::<usize>(),
                inv.b2.vms.len(),
                inv.b2.vcenter.len(),
                inv.mirrors
                    .groups
                    .iter()
                    .map(|g| g.repos.len())
                    .sum::<usize>(),
                inv.ha.count,
                inv.ca.len(),
                inv.b2.total_bytes,
                if inv.errors.is_empty() {
                    String::new()
                } else {
                    format!("; {} source(s) unreadable", inv.errors.len())
                }
            );
            for e in &inv.errors {
                println!("unreadable: {e}");
            }
            for v in &inv.b2.vms {
                for p in &v.points {
                    println!(
                        "  {} {} {} bytes complete={:?} ratio={} {}",
                        v.name,
                        p.stamp,
                        p.bytes,
                        p.complete,
                        ratio::label(p.ratio),
                        p.ratio_note
                    );
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("inventory failed: {e}");
            ExitCode::FAILURE
        }
    }
}

pub(crate) fn uid_of(user: &str) -> Option<u32> {
    let text = std::fs::read_to_string("/etc/passwd").ok()?;
    text.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.first() == Some(&user))
            .then(|| f.get(2)?.parse().ok())
            .flatten()
    })
}

pub fn ensure_layout() -> Result<Option<u32>, String> {
    let gid = sys::gid_of(GROUP);
    let uid = uid_of(GROUP).ok_or("user airgap does not exist")?;
    sys::ensure_dir(STATE_DIR, 0o750, 0, gid)?;
    sys::ensure_dir(REQUESTS, 0o750, uid, gid)?;
    sys::ensure_dir(RESULTS, 0o750, 0, gid)?;
    sys::ensure_dir(DOWNLOADS, 0o750, 0, gid)?;
    sys::ensure_dir(WORK, 0o700, 0, None)?;
    // Staging makes the folder on storage that the Console connected, once it is the right one.
    if Workspace::current().map_or(true, |place| place.is_standard())
        && (!crate::site::auto_inventory()
            || crate::repository::find(crate::repository::LOCAL_ID).is_ok())
    {
        let restore = Workspace::standard().restore();
        sys::ensure_dir(&restore.to_string_lossy(), 0o700, 0, Some(0))?;
    }
    Ok(gid)
}

fn detected(path: &str) -> bool {
    !matches!(fs::symlink_metadata(path),Err(e) if e.kind()==std::io::ErrorKind::NotFound)
}

/// Whether somebody set this server up for instant VMs: the site file has the address ESXi hosts
/// reach their datastores at, or the disk is listed. One that did not come up at boot counts.
fn instant_vms_set_up(fstab: &str) -> bool {
    crate::site::string("backups_vm_address").is_ok() || in_fstab(fstab, ENGINE_SCRATCH)
}

fn in_fstab(table: &str, mount: &str) -> bool {
    table
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .any(|line| line.split_whitespace().nth(1) == Some(mount))
}

impl Monitored {
    /// Remember a source once configured. Losing a mount, a unit or all its
    /// credentials later must still produce an error.
    fn discover(last: &Inventory, path: impl Fn(&str) -> bool, has: impl Fn(&str) -> bool) -> Self {
        let unit = |name: &str| {
            ["/etc", "/usr/lib", "/run"]
                .iter()
                .any(|base| path(&format!("{base}/systemd/system/{name}.service")))
        };
        let mut known = last.monitored.unwrap_or_default();
        known.vcenter |= unit("vcsa-offsite") || path(VCSA_OFFSITE) || !last.b2.vcenter.is_empty();
        known.exports |= known.vcenter
            || unit("vm-image-backup")
            || path(VM_IMAGE_BACKUP)
            || last.b2.listed_at.is_some()
            || !last.b2.vms.is_empty()
            || [
                "B2_VMIMAGES_KEY_ID",
                "B2_VMIMAGES_APP_KEY",
                "B2_VMIMAGES_BUCKET",
                "B2_VMIMAGES_CRYPT_PASS",
            ]
            .iter()
            .any(|k| has(k));
        known.mirrors |= unit("git-mirror-backup")
            || path(MIRRORS)
            || last.mirrors.listed_at.is_some()
            || !last.mirrors.groups.is_empty();
        known.ha |=
            unit("ha-config-sync") || path(HA_REPO) || last.ha.at.is_some() || last.ha.count > 0;
        known.ca |= unit("ucm-backup-pull")
            || path(CA_DIR)
            || last.ca_listed_at.is_some()
            || !last.ca.is_empty();
        known.history |=
            unit("backup-history") || path(RUNS) || last.runs.iter().any(|r| r.source == "history");
        known.store |= path(crate::repository::DEFAULT_ROOT)
            || path(crate::repository::SELECTION_PATH)
            || path("/etc/airgap-engine/store.key")
            || last.engine.listed
            || !last.engine.snapshots.is_empty();
        let mounted = |p: &str| {
            last.disk
                .filesystems
                .iter()
                .any(|disk| disk.mount == p && disk.mounted == Some(true))
        };
        known.local_disk |= mounted(BACKUP_DISK)
            || path(crate::repository::DEFAULT_ROOT)
            || (path("/etc/airgap-engine/store.key") && !path(crate::repository::SELECTION_PATH));
        known.scratch |= mounted(ENGINE_SCRATCH);
        known
    }

    pub(crate) fn installed(last: &Inventory) -> Option<Self> {
        crate::site::auto_inventory().then(|| {
            let mut known = Self::discover(last, detected, |name| {
                std::env::var_os(name).is_some() || matches!(sys::credential(name), Ok(Some(_)))
            });
            known.scratch |=
                instant_vms_set_up(&fs::read_to_string("/etc/fstab").unwrap_or_default());
            known
        })
    }
}

pub fn run() -> Result<Inventory, String> {
    let gid = ensure_layout()?;
    let mut inv = Inventory {
        generated: now(),
        ..Default::default()
    };
    // The files of a share whose server is away would make every reader below wait for it.
    let connected = crate::reconnect::store();
    if let Err(e) = crate::reconnect::rest() {
        inv.errors.push(e);
    }
    if connected.is_ok()
        && let Err(e) = crate::staging::sweep()
    {
        inv.errors.push(e);
    }
    let last: Inventory = match fs::read(INVENTORY) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|_| "Cannot read the prior inventory. Kept it for recovery.")?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Inventory::default(),
        Err(e) => return Err(format!("Cannot read the prior inventory: {e}")),
    };
    let sources = Monitored::installed(&last);
    inv.monitored = sources;
    let mut state: PointsState = std::fs::read_to_string(POINTS_STATE)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();

    // A source that cannot be read keeps the last list it gave, with the time it was read.
    if sources.is_none_or(|s| s.exports) {
        match b2(&mut state) {
            Ok(b) => {
                inv.b2 = b;
                inv.b2.listed_at = Some(inv.generated);
            }
            Err(e) => {
                inv.errors.push(format!("B2: {e}"));
                inv.b2 = last.b2;
                inv.b2.listed = false;
            }
        }
        if !inv.b2.vcenter.is_empty()
            && let Some(s) = &mut inv.monitored
        {
            s.vcenter = true;
        }
        sys::write_atomic(
            POINTS_STATE,
            &serde_json::to_vec_pretty(&state).unwrap_or_default(),
            0o600,
            None,
        )?;
    }
    let t = inv.generated;
    if sources.is_none_or(|s| s.mirrors) {
        inv.mirrors = mirrors(&mut inv.errors, t).unwrap_or(last.mirrors);
    }
    if sources.is_none_or(|s| s.ha) {
        inv.ha = ha_config(&mut inv.errors, t).unwrap_or(last.ha);
    }
    if sources.is_none_or(|s| s.ca) {
        match ca_backups(&mut inv.errors) {
            Some(c) => (inv.ca, inv.ca_listed_at) = (c, Some(t)),
            None => (inv.ca, inv.ca_listed_at) = (last.ca, last.ca_listed_at),
        }
    }
    inv.disk = disk(&mut inv.errors, sources, &connected);
    let (runs, vm_runs) = runs(&mut inv.errors, sources.is_none_or(|s| s.history));
    inv.runs = runs;
    inv.vm_runs = vm_runs;
    inv.run_logs = run_logs();
    inv.failed_tail = failed_tails(&inv.run_logs);
    inv.engine = engine_inv(&mut inv.errors, sources.is_none_or(|s| s.store), &connected);
    inv.forge_write_token = std::env::var("FORGE_TOKEN_RW").is_ok_and(|v| !v.trim().is_empty());
    let logins = crate::credentials::Store::system().load();
    inv.errors.extend(logins.problems().iter().cloned());
    prune(connected.is_ok());

    let body = serde_json::to_vec(&inv).map_err(|e| e.to_string())?;
    sys::write_atomic(INVENTORY, &body, 0o640, gid)?;
    Ok(inv)
}

fn lsjson(env: &[(String, String)], args: &[&str]) -> Result<Vec<parse::LsEntry>, String> {
    let out = output(
        cmd("rclone")?
            .envs(env.iter().map(|(a, b)| (a, b)))
            .arg("lsjson")
            .args(args),
    )?;
    parse::lsjson(&out)
}

// Use the listing we already paid for. Keep unknown files out of point totals and
// never publish the paths or filenames inside a device or recovery folder.
fn additional_files<'a>(b: &mut B2, name: &str, entries: impl Iterator<Item = &'a parse::LsEntry>) {
    let mut f = ArchiveFolder {
        name: name.into(),
        bytes: Some(0),
        ..Default::default()
    };
    let mut dated = 0;
    for entry in entries.filter(|e| !e.is_dir) {
        f.files += 1;
        f.bytes = f
            .bytes
            .and_then(|sum| sum.checked_add(entry.size.try_into().ok()?));
        if let Some(at) = entry
            .modified
            .as_deref()
            .filter(|s| s.is_ascii() && s.ends_with('Z'))
            .and_then(timefmt::parse_iso)
        {
            dated += 1;
            f.oldest = Some(f.oldest.map_or(at, |old| old.min(at)));
            f.newest = Some(f.newest.map_or(at, |old| old.max(at)));
        }
    }
    if f.files > 0 {
        if dated != f.files {
            f.oldest = None;
            f.newest = None;
        }
        b.folders.push(f);
    }
}

fn inventory_folder<'a>(
    b: &mut B2,
    name: &str,
    entries: &'a [parse::LsEntry],
) -> BTreeMap<String, Vec<&'a parse::LsEntry>> {
    let pts = parse::vm_points(entries);
    additional_files(
        b,
        name,
        entries.iter().filter(|e| {
            !e.path
                .split_once('/')
                .is_some_and(|(stamp, _)| pts.contains_key(stamp))
        }),
    );
    if pts.is_empty() {
        b.other.push(name.into());
    }
    pts
}

fn b2(state: &mut PointsState) -> Result<B2, String> {
    let env = sys::rclone_env()?;
    let mut b = B2 {
        listed: true,
        bucket: sys::credential("B2_VMIMAGES_BUCKET").ok().flatten(),
        ..Default::default()
    };
    let top = lsjson(&env, &["vmcrypt:"])?;
    additional_files(&mut b, "Bucket root", top.iter());
    let mut new_vms = Vec::new();
    for dir in top.iter().filter(|e| e.is_dir) {
        let name = dir.path.clone();
        if name == "vcenter-dr" {
            let archives = lsjson(&env, &["vmcrypt:vcenter-dr"])?;
            additional_files(
                &mut b,
                &name,
                archives
                    .iter()
                    .filter(|e| parse::vcsa_archive(&e.path).is_none()),
            );
            for f in archives {
                if f.is_dir {
                    continue;
                }
                if let Some((version, time)) = parse::vcsa_archive(&f.path) {
                    let bytes = f.size.max(0) as u64;
                    b.total_bytes += bytes;
                    b.vcenter.push(VcArchive {
                        name: f.path.clone(),
                        version,
                        time,
                        bytes,
                    });
                }
            }
            continue;
        }
        let entries = lsjson(&env, &["-R", &format!("vmcrypt:{name}")])?;
        let pts = inventory_folder(&mut b, &name, &entries);
        if pts.is_empty() {
            continue;
        }
        let mut asset = VmAsset {
            name: name.clone(),
            points: Vec::new(),
        };
        for (stamp, files) in pts {
            let key = format!("{name}/{stamp}");
            let st = state.entry(key).or_insert_with(|| PointState {
                first_seen: now(),
                ..Default::default()
            });
            check_export(st, b.bucket.as_deref(), &files, |ovf| {
                output(
                    cmd("rclone")
                        .ok()?
                        .envs(env.iter().map(|(a, b)| (a, b)))
                        .arg("cat")
                        .arg(format!("vmcrypt:{name}/{stamp}/{ovf}")),
                )
                .ok()
            });
            let bytes: u64 = files.iter().map(|f| f.size.max(0) as u64).sum();
            b.total_bytes += bytes;
            let time = timefmt::parse_stamp(&stamp).unwrap_or(0);
            if st.measured_at.is_none()
                && now() - time <= MEASURE_WINDOW_S
                && !new_vms.contains(&name)
            {
                new_vms.push(name.clone());
            }
            asset.points.push(VmPoint {
                stamp,
                time,
                bytes,
                files: files.len(),
                complete: st.complete,
                ..Default::default()
            });
        }
        b.vms.push(asset);
    }
    measure(state, &new_vms);
    // A point no longer in B2 (pruned by the imager) is forgotten with its figures.
    let seen: std::collections::HashSet<String> = b
        .vms
        .iter()
        .flat_map(|v| {
            v.points
                .iter()
                .map(move |p| format!("{}/{}", v.name, p.stamp))
        })
        .collect();
    state.retain(|k, _| seen.contains(k));
    for v in &mut b.vms {
        for p in &mut v.points {
            let st = &state[&format!("{}/{}", v.name, p.stamp)];
            pair(p, st);
        }
    }
    b.points = b.vms.iter().map(|v| v.points.len()).sum::<usize>() + b.vcenter.len();
    let (raw, stored, r) = ratio::total(b.vms.iter().flat_map(|v| &v.points).map(|p| {
        if p.ratio.is_some() {
            (p.used_bytes, Some(p.bytes))
        } else {
            (None, None)
        }
    }));
    b.ratio_raw_bytes = raw;
    b.ratio_stored_bytes = stored;
    b.ratio = r;
    Ok(b)
}

/// Fills a point's ratio from its stored disk figures, or says why there is none.
pub fn pair(p: &mut VmPoint, st: &PointState) {
    p.used_bytes = st.used_bytes;
    p.provisioned_bytes = st.provisioned_bytes;
    p.measured_at = st.measured_at;
    match st.measured_at {
        Some(m) if (m - p.time).abs() <= MEASURE_WINDOW_S && st.used_bytes.is_some() => {
            p.ratio = ratio::ratio(st.used_bytes, Some(p.bytes));
            p.saved_bytes = ratio::saved(st.used_bytes, Some(p.bytes));
            p.ratio_note = format!(
                "vCenter committed (used) {} bytes of {} provisioned, read {}; the export is a streamOptimized VMDK",
                st.used_bytes.unwrap_or(0),
                st.provisioned_bytes.unwrap_or(0),
                timefmt::iso(m)
            );
        }
        Some(m) => {
            p.ratio_note = format!(
                "n/a: disk usage was read {}, not within a day of this point",
                timefmt::iso(m)
            );
        }
        None => p.ratio_note = "n/a: disk usage was not read on the day of this point".into(),
    }
}

/// Hash the source and sorted file metadata. A size alone cannot identify a replacement.
fn listing_signature(bucket: Option<&str>, entries: &[&parse::LsEntry]) -> Option<[u8; 32]> {
    let bucket = bucket.filter(|s| !s.trim().is_empty())?;
    let mut files = Vec::with_capacity(entries.len());
    for e in entries {
        let modified = e
            .modified
            .as_deref()
            .filter(|s| s.is_ascii() && timefmt::parse_iso(s).is_some_and(|t| t > 0));
        let id = e.id.as_deref().filter(|s| !s.trim().is_empty());
        let original = e.original_id.as_deref().filter(|s| !s.trim().is_empty());
        modified.or(id).or(original)?;
        files.push((&e.path, u64::try_from(e.size).ok()?, modified, id, original));
    }
    files.sort_unstable();
    let data = serde_json::to_vec(&(bucket, files)).ok()?;
    ring::digest::digest(&ring::digest::SHA256, &data)
        .as_ref()
        .try_into()
        .ok()
}

fn check_export(
    state: &mut PointState,
    bucket: Option<&str>,
    entries: &[&parse::LsEntry],
    read_ovf: impl FnOnce(&str) -> Option<String>,
) {
    let signature = listing_signature(bucket, entries);
    if state.complete == Some(true) && signature.is_some() && state.listing_sha256 == signature {
        return;
    }
    let files = parse::point_files(entries);
    state.complete = match parse::single_ovf(&files) {
        Some(ovf) => read_ovf(ovf).map(|text| parse::export_complete(&files, &text)),
        None => Some(false),
    };
    state.listing_sha256 = signature;
}

/// Reads committed and provisioned bytes for VMs with a point not yet measured.
fn measure(state: &mut PointsState, vms: &[String]) {
    if vms.is_empty() {
        return;
    }
    let Ok(env) = sys::govc_env() else { return };
    let Ok(out) = cmd("govc").and_then(|mut c| {
        output(
            c.envs(env.iter().map(|(a, b)| (a, b)))
                .args(["vm.info", "-json"])
                .args(vms),
        )
    }) else {
        return;
    };
    let sizes = parse::vm_storage(&out);
    let t = now();
    for (key, st) in state.iter_mut() {
        let Some((vm, stamp)) = key.split_once('/') else {
            continue;
        };
        let Some(time) = timefmt::parse_stamp(stamp) else {
            continue;
        };
        if st.measured_at.is_none()
            && t - time <= MEASURE_WINDOW_S
            && let Some((used, prov)) = sizes.get(vm)
        {
            st.used_bytes = Some(*used);
            st.provisioned_bytes = Some(*prov);
            st.measured_at = Some(t);
        }
    }
}

fn mtime(path: &str) -> Option<i64> {
    let m = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(m.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64)
}

fn git_dirs(base: &str, rel: &str, depth: usize, out: &mut Vec<String>) {
    let Ok(rd) = std::fs::read_dir(format!("{base}/{rel}")) else {
        return;
    };
    let mut names: Vec<String> = rd
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    for n in names {
        let r = if rel.is_empty() {
            n.clone()
        } else {
            format!("{rel}/{n}")
        };
        if n.ends_with(".git") {
            out.push(r);
        } else if depth > 0 && !n.starts_with('.') {
            git_dirs(base, &r, depth - 1, out);
        }
    }
}

pub fn mirror_source(group: &str) -> &'static str {
    if group.starts_with("gitea/") {
        "forge"
    } else if group.starts_with("platform-forge-") {
        "archive"
    } else {
        "github"
    }
}

/// The `.last-change.json` key for a mirror path: `gitea:owner/name` or `owner/name`.
pub fn last_change_key(path: &str) -> Option<String> {
    let p = path.strip_suffix(".git")?;
    match p.strip_prefix("gitea/") {
        Some(rest) => Some(format!("gitea:{rest}")),
        None if p.split('/').count() == 2 => Some(p.to_string()),
        None => None,
    }
}

/// The mirrors; None when none could be found, so the last list stays with its time.
fn mirrors(errors: &mut Vec<String>, t: i64) -> Option<Mirrors> {
    let mut paths = Vec::new();
    git_dirs(MIRRORS, "", 3, &mut paths);
    if paths.is_empty() {
        errors.push(format!("no mirrors under {MIRRORS}"));
        return None;
    }
    let last: BTreeMap<String, String> =
        std::fs::read_to_string(format!("{MIRRORS}/.last-change.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
    let mut groups: BTreeMap<String, MirrorGroup> = BTreeMap::new();
    for path in paths {
        let (group, name) = path.rsplit_once('/').unwrap_or(("", path.as_str()));
        let full = format!("{MIRRORS}/{path}");
        let stored = cmd("git")
            .and_then(|mut c| output(c.args(["-C", &full, "count-objects", "-v"])))
            .ok()
            .and_then(|t| parse::count_objects(&t))
            .map(|(pack, loose)| pack + loose);
        if stored.is_none() {
            errors.push(format!("{path}: size unreadable (git count-objects)"));
        }
        let raw = cmd("git")
            .and_then(|mut c| {
                output(c.args([
                    "-C",
                    &full,
                    "cat-file",
                    "--batch-all-objects",
                    "--batch-check=%(objectsize)",
                ]))
            })
            .ok()
            .and_then(|t| parse::sum_sizes(&t));
        let m = Mirror {
            path: path.clone(),
            name: name.trim_end_matches(".git").to_string(),
            last_change: last_change_key(&path).and_then(|k| last.get(&k).cloned()),
            fetched: mtime(&format!("{full}/FETCH_HEAD")),
            stored_bytes: stored,
            raw_bytes: raw,
            ratio: ratio::ratio(raw, stored),
        };
        let g = groups
            .entry(group.to_string())
            .or_insert_with(|| MirrorGroup {
                key: group.to_string(),
                source: mirror_source(group).into(),
                ..Default::default()
            });
        g.newest_fetch = g.newest_fetch.max(m.fetched);
        g.repos.push(m);
    }
    let groups: Vec<MirrorGroup> = groups.into_values().collect();
    let all = groups.iter().flat_map(|g| &g.repos);
    let (raw, stored, r) = ratio::total(all.clone().map(|m| (m.raw_bytes, m.stored_bytes)));
    Some(Mirrors {
        listed_at: Some(t),
        pack_bytes: all.map(|m| m.stored_bytes).sum(),
        raw_bytes: raw,
        ratio: r.filter(|_| stored > 0),
        groups,
    })
}

/// The HA config history; None when git log fails, so the last one stays with its time.
fn ha_config(errors: &mut Vec<String>, t: i64) -> Option<HaConfig> {
    let mut h = HaConfig::default();
    let mut log = |args: &[&str]| {
        cmd("git")
            .and_then(|mut c| output(c.args(["-C", HA_REPO, "log"]).args(args)))
            .map_err(|e| errors.push(format!("HA config history: {e}")))
            .ok()
    };
    for line in log(&["--format=%H%x09%ct%x09%s", "-n", "400"])?.lines() {
        let mut f = line.splitn(3, '\t');
        if let (Some(rev), Some(t), Some(s)) = (f.next(), f.next(), f.next()) {
            h.commits.push(HaCommit {
                rev: rev.into(),
                time: t.parse().unwrap_or(0),
                subject: s.into(),
            });
        }
    }
    // Every version's time: the count and span, and the last 31 days for any 30-day window.
    let times: Vec<i64> = log(&["--format=%ct"])?
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect();
    h.at = Some(t);
    h.count = times.len();
    h.oldest = times.iter().min().copied();
    h.newest = times.iter().max().copied();
    h.recent = times.into_iter().filter(|x| t - x <= 31 * 86_400).collect();
    h.tree_bytes = sys::du(HA_REPO, true);
    h.git_bytes = sys::du(&format!("{HA_REPO}/.git"), false);
    h.ratio = ratio::ratio(h.tree_bytes, h.git_bytes);
    Some(h)
}

/// The CA backups; None when the folder cannot be read, so the last list stays with its time.
fn ca_backups(errors: &mut Vec<String>) -> Option<Vec<CaBackup>> {
    let rd = std::fs::read_dir(CA_DIR)
        .map_err(|e| errors.push(format!("{CA_DIR}: {e}")))
        .ok()?;
    let mut out = Vec::new();
    for e in rd {
        let Ok(e) = e.map_err(|err| errors.push(format!("{CA_DIR}: {err}"))) else {
            return None;
        };
        let name = e.file_name().to_string_lossy().to_string();
        if let Some(time) = parse::ucm_backup_time(&name) {
            let bytes = e.metadata().map(|m| m.len());
            if let Err(err) = &bytes {
                errors.push(format!("{CA_DIR}/{name}: size unreadable ({err})"));
            }
            out.push(CaBackup {
                file: name,
                time,
                bytes: bytes.ok(),
            });
        }
    }
    out.sort_by_key(|c| c.time);
    Some(out)
}

/// Free space where the working store is, once it left the backup disk at the standard path.
fn store_space(connected: &Result<(), String>) -> Option<StoreSpace> {
    let entry = crate::repository::selection().ok().flatten()?;
    if entry.id == crate::repository::LOCAL_ID {
        return None;
    }
    let path = entry.location.join(&entry.generation);
    let read = connected.clone().and_then(|()| {
        let root = crate::repository::pin_active()?;
        let (avail, total) = crate::repository::capacity::space(&root)?;
        Ok((total, avail, root.reserve_bytes))
    });
    let (total, avail, reserve) = *read.as_ref().unwrap_or(&(0, 0, 0));
    Some(StoreSpace {
        label: crate::reconnect::label(&path),
        path: path.display().to_string(),
        total,
        avail,
        reserve,
        error: read.err(),
    })
}

fn disk(
    errors: &mut Vec<String>,
    sources: Option<Monitored>,
    connected: &Result<(), String>,
) -> Disk {
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let mut filesystems = Vec::new();
    for m in ["/", BACKUP_DISK, ENGINE_SCRATCH] {
        // Without its own mount the store or scratch path is a folder on /, whose df would mislead.
        if m != "/" && !mountinfo.is_empty() && !crate::engine::is_mount_point(&mountinfo, m) {
            if sources.is_some_and(|s| match m {
                BACKUP_DISK => !s.local_disk,
                ENGINE_SCRATCH => !s.scratch,
                _ => false,
            }) {
                continue;
            }
            filesystems.push(Filesystem {
                mount: m.into(),
                mounted: Some(false),
                ..Default::default()
            });
            continue;
        }
        match sys::df(m) {
            Some((total, avail)) => filesystems.push(Filesystem {
                mount: m.into(),
                total,
                avail,
                mounted: Some(true),
            }),
            None => errors.push(format!("{m}: free space unreadable (df)")),
        }
    }
    let mut stages = Vec::new();
    let restore = match Workspace::current() {
        Ok(place) => place.restore(),
        Err(e) => {
            errors.push(e);
            Workspace::standard().restore()
        }
    };
    if connected.is_ok()
        && let Ok(rd) = std::fs::read_dir(&restore)
    {
        for e in rd.flatten() {
            let id = e.file_name().to_string_lossy().to_string();
            if e.file_type().is_ok_and(|typ| typ.is_dir()) && crate::act::stage_finished(&id) {
                let p = format!("{}/{id}", restore.display());
                stages.push(Stage {
                    archive: crate::destinations::recovery::receipt(&id).ok(),
                    vm_image: crate::staged_vm::inspect(&id),
                    bytes: sys::du(&p, false).unwrap_or(0),
                    time: mtime(&p).unwrap_or(0),
                    id,
                });
            }
        }
    }
    Disk {
        restore: if restore == Workspace::standard().restore() {
            String::new()
        } else {
            restore.display().to_string()
        },
        filesystems,
        store: store_space(connected),
        mirrors_bytes: sys::du(MIRRORS, false).unwrap_or(0),
        ca_bytes: sys::du(CA_DIR, false).unwrap_or(0),
        restore_bytes: stages.iter().map(|s| s.bytes).sum(),
        stages,
    }
}

const KEEP_RUNS: usize = 40;

fn runs(errors: &mut Vec<String>, history: bool) -> (Vec<JobRuns>, Vec<VmRun>) {
    let text = if history {
        std::fs::read_to_string(RUNS).unwrap_or_else(|e| {
            errors.push(format!("{RUNS}: {e}"));
            String::new()
        })
    } else {
        String::new()
    };
    let (rows, vm_rows) = parse::runs_jsonl(&text);
    let mut out = Vec::new();
    for job in crate::validate::RUNNABLE_JOBS {
        let hist = parse::history_runs(&rows, job);
        let (source, mut runs) = if hist.is_empty() {
            let j = cmd("journalctl")
                .and_then(|mut c| {
                    output(c.args([
                        "-u",
                        &format!("{job}.service"),
                        "_PID=1",
                        "-o",
                        "json",
                        "--output-fields=MESSAGE_ID,JOB_RESULT,EXIT_STATUS,__REALTIME_TIMESTAMP",
                        "--since",
                        "-90 days",
                        "--no-pager",
                    ]))
                })
                .unwrap_or_default();
            ("journal", parse::journal_runs(&j))
        } else {
            ("history", hist)
        };
        if runs.len() > KEEP_RUNS {
            runs.drain(..runs.len() - KEEP_RUNS);
        }
        out.push(JobRuns {
            job: job.to_string(),
            source: source.into(),
            runs,
        });
    }
    (out, parse::latest_vm_runs(&vm_rows))
}

/// Lines kept per job's newest invocation in the run history's detail box.
const RUN_LOG_LINES: &str = "80";

/// For each job, its newest invocation's state and the last lines it logged.
fn run_logs() -> BTreeMap<String, crate::model::RunLog> {
    let mut out = BTreeMap::new();
    let secrets = match crate::sys::cred_values() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("inventory: run logs not read: {e}");
            return out;
        }
    };
    let jobs = crate::validate::RUNNABLE_JOBS.iter();
    for job in jobs.chain(crate::engine::ENGINE_UNITS) {
        let unit = format!("{job}.service");
        let Ok(show) = cmd("systemctl").and_then(|mut c| {
            output(c.args(["show", &unit, "-p", "ActiveState", "-p", "InvocationID"]))
        }) else {
            continue;
        };
        let props = parse::systemctl_show(&show)
            .into_iter()
            .next()
            .unwrap_or_default();
        let inv_id = props.get("InvocationID").cloned().unwrap_or_default();
        if inv_id.len() != 32 || !inv_id.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let j = cmd("journalctl")
            .and_then(|mut c| {
                output(c.args([
                    &format!("_SYSTEMD_INVOCATION_ID={inv_id}"),
                    "-o",
                    "short-iso",
                    "--no-pager",
                    "-n",
                    RUN_LOG_LINES,
                ]))
            })
            .unwrap_or_default();
        out.insert(
            job.to_string(),
            crate::model::RunLog {
                active: props.get("ActiveState").cloned().unwrap_or_default(),
                lines: log_lines(&j, &secrets),
            },
        );
    }
    out
}

/// Journal text as display lines: blank and `-- ... --` marker lines dropped, each redacted as
/// the alert mail is (credential values, URL userinfo) and only then cut at 300, so a cut never
/// leaves part of a value the redaction would have caught whole.
fn log_lines(j: &str, secrets: &[String]) -> Vec<String> {
    j.lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty() && !l.starts_with("-- "))
        .map(|l| {
            crate::alertmail::redact(l, secrets)
                .chars()
                .take(300)
                .collect()
        })
        .collect()
}

/// For each failed job, the last lines its newest invocation logged.
fn failed_tails(logs: &BTreeMap<String, crate::model::RunLog>) -> BTreeMap<String, Vec<String>> {
    logs.iter()
        .filter(|(_, l)| l.active == "failed")
        .map(|(job, l)| {
            // The message alone, as before: time, host and `unit[pid]:` come first.
            let msgs: Vec<String> = l
                .lines
                .iter()
                .map(|x| {
                    x.splitn(4, ' ')
                        .nth(3)
                        .map_or_else(|| x.clone(), str::to_string)
                })
                .filter(|m| !m.starts_with("==="))
                .map(|m| m.chars().take(200).collect())
                .collect();
            (job.clone(), msgs[msgs.len().saturating_sub(3)..].to_vec())
        })
        .collect()
}

/// A scheduled backup may commit and prune points between full inventory runs.
/// Both the web and privileged action workers must validate the same current names.
/// Re-list only the pinned engine store, leaving other sources and their ages intact.
pub(crate) fn current() -> Option<Inventory> {
    let mut inv: Inventory = serde_json::from_slice(&std::fs::read(INVENTORY).ok()?).ok()?;
    if mtime(&format!("{ENGINE_STATE}/backups.json")).is_some_and(|time| time >= inv.generated) {
        refresh_points(&mut inv, snapshot_dir());
    }
    crate::jobs::annotate_exports(&mut inv.b2, now());
    Some(inv)
}

fn refresh_points(inv: &mut Inventory, entries: std::io::Result<std::fs::ReadDir>) {
    match entries.and_then(snapshot_names) {
        Ok(names) => {
            inv.engine.snapshots = names;
            inv.engine.listed = true;
        }
        Err(e) => inv.errors.push(format!("engine repository refresh: {e}")),
    }
}

fn snapshot_names(rd: std::fs::ReadDir) -> std::io::Result<Vec<String>> {
    let mut names = vec![];
    for entry in rd {
        let entry = entry?;
        if let Some(name) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.strip_suffix(".snap"))
            && crate::validate::snapshot_ok(name)
            && entry.file_type()?.is_file()
        {
            names.push(name.to_string());
        }
    }
    names.sort();
    Ok(names)
}

/// The engine's snapshots as the store holds them (the file names are plain; the contents are
/// sealed), with each snapshot's disks, the remote workers and the mounts from its state files.
fn engine_inv(errors: &mut Vec<String>, store: bool, connected: &Result<(), String>) -> EngineInv {
    let mut e = EngineInv::default();
    if store {
        match connected
            .clone()
            .map_err(std::io::Error::other)
            .and_then(|()| snapshot_dir())
            .and_then(snapshot_names)
        {
            Ok(names) => {
                e.listed = true;
                e.snapshots = names;
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::NotFound
                    && !std::path::Path::new(ENGINE_BIN).exists() => {}
            Err(err) => errors.push(format!("engine repository: {err}")),
        }
    }
    let files = crate::engine::load(std::path::Path::new(ENGINE_STATE));
    let v = crate::engine::view(&files, &Inventory::default(), "", vec![]);
    for p in v.points {
        if !p.disks.is_empty() {
            e.disks.insert(p.snapshot, p.disks);
        }
    }
    e.workers = v.workers;
    e.mounted = v.mounts.into_iter().map(|m| m.snapshot).collect();
    e
}

const B2_WORK_EXPIRY: i64 = 24 * 60 * 60;
const B2_WORK_MARKER: &str = ".airgap-stage-work";
const B2_WORK_CONTENTS: &[u8] = b"airgap-b2-stage-work-v1\n";

fn marked_b2_work(path: &Path, device: u64) -> bool {
    use std::io::Read;
    let Ok(mut file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path.join(B2_WORK_MARKER))
    else {
        return false;
    };
    if !file.metadata().is_ok_and(|m| {
        m.is_file()
            && m.uid() == 0
            && m.mode() & 0o777 == 0o600
            && m.dev() == device
            && m.nlink() == 1
            && m.len() == B2_WORK_CONTENTS.len() as u64
    }) {
        return false;
    }
    let mut bytes = [0; B2_WORK_CONTENTS.len()];
    file.read_exact(&mut bytes).is_ok() && bytes == B2_WORK_CONTENTS
}

fn b2_work_name(name: &str) -> bool {
    name.strip_prefix(".airgap-b2-work-v1-")
        .and_then(|name| name.strip_suffix(".partial"))
        .is_some_and(|token| {
            token.len() == 16
                && token
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

pub(crate) fn mount_below(mountinfo: &str, root: &Path) -> bool {
    mountinfo.lines().any(|line| {
        line.split_ascii_whitespace()
            .nth(4)
            .is_some_and(|mount| Path::new(mount).starts_with(root))
    })
}

fn prune_b2_work(parent: &Path, closed: u32, mountinfo: &str, t: i64) {
    let open_dir = |path: &Path| {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
    };
    let Ok(root) = open_dir(parent) else { return };
    let Ok(root_meta) = root.metadata() else {
        return;
    };
    if root_meta.uid() != 0 || root_meta.mode() & closed != 0 {
        return;
    }
    let pinned = format!("/proc/self/fd/{}", root.as_raw_fd());
    let Ok(entries) = fs::read_dir(&pinned) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_str().is_some_and(b2_work_name) || mount_below(mountinfo, &parent.join(&name)) {
            continue;
        }
        let path = entry.path();
        let old_work = |m: &fs::Metadata| {
            m.is_dir()
                && m.uid() == 0
                && m.mode() & closed == 0
                && m.dev() == root_meta.dev()
                && t.saturating_sub(m.ctime().max(m.mtime())) >= B2_WORK_EXPIRY
        };
        if !fs::symlink_metadata(&path).is_ok_and(|m| old_work(&m)) {
            continue;
        }
        let Ok(work) = open_dir(&path) else { continue };
        let work = crate::operation_lock::OperationLock::of(work);
        if work.try_lock().is_err() {
            continue;
        }
        let Ok(opened) = work.metadata() else {
            continue;
        };
        if old_work(&opened)
            && marked_b2_work(&path, root_meta.dev())
            && fs::symlink_metadata(&path)
                .is_ok_and(|named| (opened.dev(), opened.ino()) == (named.dev(), named.ino()))
        {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

/// Whether the staged copy an action made can still be there. While a share is away nobody can
/// tell.
fn stage_kept(restore: &Path, id: &str, away: bool) -> bool {
    crate::validate::id_ok(id) && (away || restore.join(id).try_exists().unwrap_or(true))
}

/// Downloads live two hours; action results sixty days.
fn prune(connected: bool) {
    let t = now();
    crate::application::cleanup();
    let ready = connected && Workspace::ready().is_ok();
    let place = Workspace::current();
    let away = !ready && !place.as_ref().is_ok_and(Workspace::is_standard);
    let place = place.unwrap_or_else(|_| Workspace::standard());
    let restore = place.restore();
    let downloads = place.downloads();
    if let Ok(mountinfo) = fs::read_to_string("/proc/self/mountinfo")
        && ready
    {
        prune_b2_work(&restore, place.closed, &mountinfo, t);
    }
    for (dir, age) in [
        (Path::new(DOWNLOADS), 7200),
        (&downloads, 7200),
        (Path::new(RESULTS), 60 * 86400),
    ] {
        if dir == downloads && !connected {
            continue;
        }
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                let old = mtime(&p.to_string_lossy())
                    .map(|m| t - m > age)
                    .unwrap_or(false);
                // Keep the proof of a completed stage until its owner discards it.
                let name = e.file_name();
                let name = name.to_string_lossy();
                if dir == Path::new(RESULTS)
                    && name
                        .strip_suffix(".json")
                        .is_some_and(|id| stage_kept(&restore, id, away))
                {
                    continue;
                }
                if dir == downloads
                    && !name
                        .strip_suffix(".archive")
                        .is_some_and(crate::validate::id_ok)
                {
                    continue;
                }
                if old && e.file_type().map(|x| x.is_file()).unwrap_or(false) {
                    let _ = std::fs::remove_file(&p);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_receipt_of_a_staged_copy_stays_while_its_share_is_away() {
        let id = "20261225T122417-35d132";
        let restore = Path::new("/nonexistent/restore");
        assert!(stage_kept(restore, id, true));
        assert!(!stage_kept(restore, id, false));
        assert!(!stage_kept(restore, "notes", true));
    }

    #[test]
    fn instant_vms_are_set_up_by_the_site_file_or_the_disk() {
        let table = "UUID=1 / ext4 defaults 0 1\n# UUID=2 /srv/airgap-scratch ext4 nofail 0 2\n";
        for (site, listed, wanted) in [
            (r#"{"vms":[]}"#, table, false),
            (r#"{"backups_vm_address":"192.0.2.10"}"#, table, true),
            (
                r#"{"vms":[]}"#,
                "UUID=2 /srv/airgap-scratch ext4 nofail 0 2",
                true,
            ),
        ] {
            let _site = crate::site::TestSite::new(Some(site));
            assert_eq!(instant_vms_set_up(listed), wanted, "{site} {listed}");
        }
        assert!(!in_fstab(table, ENGINE_SCRATCH));
        assert!(in_fstab(
            "UUID=2\t/srv/airgap-scratch  ext4 nofail 0 2",
            ENGINE_SCRATCH
        ));
        assert!(!in_fstab(
            "/srv/airgap-scratch /mnt none bind",
            ENGINE_SCRATCH
        ));
    }

    #[test]
    fn discovery_does_not_forget_a_disconnected_source() {
        let mut last = Inventory::default();
        let missing = |_: &str| false;
        assert_eq!(
            Monitored::discover(&last, missing, missing),
            Monitored::default()
        );
        let known = Monitored::discover(
            &last,
            |p| p == CA_DIR || p == HA_REPO || p == crate::repository::SELECTION_PATH,
            |k| k == "B2_VMIMAGES_BUCKET",
        );
        assert!(known.exports && known.ca && known.ha && known.store);
        assert!(!known.mirrors && !known.vcenter && !known.history);
        last.monitored = Some(known);
        let recovered: Inventory =
            serde_json::from_slice(&serde_json::to_vec(&last).unwrap()).unwrap();
        assert_eq!(Monitored::discover(&recovered, missing, missing), known);
        let discovered = Monitored::discover(
            &Inventory::default(),
            |p| p.ends_with("/vcsa-offsite.service"),
            missing,
        );
        assert!(discovered.vcenter && discovered.exports);
    }

    #[test]
    fn dated_archives_stay_visible_outside_vm_points() {
        let entries = parse::lsjson(
            r#"[
            {"Path":"20261201-000000","IsDir":true,"Size":-1},
            {"Path":"20261202-000000/private.tgz","IsDir":false,"Size":9},
            {"Path":"20261203-000000/disk.vmdk","IsDir":false,"Size":33}
        ]"#,
        )
        .unwrap();
        let mut b = B2::default();
        assert!(inventory_folder(&mut b, "archives", &entries[..2]).is_empty());
        let points = inventory_folder(&mut b, "mixed", &entries);
        assert_eq!(b.other, ["archives"]);
        assert_eq!(b.folders.len(), 2);
        for folder in &b.folders {
            assert_eq!((folder.files, folder.bytes), (1, Some(9)));
        }
        assert!(!serde_json::to_string(&b).unwrap().contains("private.tgz"));
        let mut st = PointState::default();
        check_export(
            &mut st,
            Some("one"),
            &points["20261203-000000"],
            |_| panic!(),
        );
        assert_eq!(st.complete, Some(false));
    }

    #[test]
    fn cached_export_needs_the_same_source_and_listing() {
        let entries = parse::lsjson(r#"[
            {"Path":"20261201-000000/vm.ovf","Size":20,"IsDir":false,"ModTime":"2026-12-01T00:00:00.123Z"},
            {"Path":"20261201-000000/disk.vmdk","Size":40,"IsDir":false,"ID":"object-id"}
        ]"#).unwrap();
        let (ovf, disk) = (&entries[0], &entries[1]);
        let mut st: PointState = serde_json::from_str(
            r#"{
            "first_seen":7,"complete":true,"used_bytes":100,"measured_at":6,"provisioned_bytes":500
        }"#,
        )
        .unwrap();
        let source = Some("one");
        let read = |name: &str| {
            assert_eq!(name, "vm.ovf");
            Some(r#"<File ovf:href="disk.vmdk"/>"#.to_string())
        };
        check_export(&mut st, source, &[ovf, disk], |_| None);
        assert_eq!(st.complete, None, "legacy true requires a fresh descriptor");
        check_export(&mut st, source, &[ovf, disk], read);
        assert_eq!(st.complete, Some(true));
        assert_eq!((st.first_seen, st.measured_at), (7, Some(6)));
        assert_eq!(
            (st.used_bytes, st.provisioned_bytes),
            (Some(100), Some(500))
        );
        let json = serde_json::to_string(&st).unwrap();
        assert!(!json.contains("disk.vmdk") && !json.contains("object-id"));
        let mut st: PointState = serde_json::from_str(&json).unwrap();
        check_export(&mut st, source, &[disk, ovf], |_| panic!("unchanged"));

        let mut replaced = ovf.clone();
        replaced.modified = Some("2026-12-01T00:00:00.124Z".into());
        let mut resized = disk.clone();
        resized.size = 10;
        let mut renamed = disk.clone();
        renamed.path = "20261201-000000/other.vmdk".into();
        let mut new_id = disk.clone();
        new_id.id = Some("replacement".into());
        for (bucket, descriptor, file) in [
            (Some("two"), ovf, disk),
            (None, ovf, disk),
            (source, &replaced, disk),
            (source, ovf, &resized),
            (source, ovf, &renamed),
            (source, ovf, &new_id),
        ] {
            let mut changed = st.clone();
            check_export(&mut changed, bucket, &[descriptor, file], |_| None);
            assert_eq!(changed.complete, None);
        }
        let mut unknown = disk.clone();
        unknown.id = None;
        let mut uncached = st.clone();
        check_export(&mut uncached, source, &[ovf, &unknown], read);
        assert_eq!(uncached.complete, Some(true));
        check_export(&mut uncached, source, &[ovf, &unknown], |_| None);
        assert_eq!(uncached.complete, None);
        check_export(&mut st, source, &[ovf], read);
        assert_eq!(st.complete, Some(false));
    }

    #[test]
    fn extra_files_are_aggregated_without_names_or_invented_sizes() {
        let mut b = B2::default();
        let files = parse::lsjson(
            r#"[
            {"Path":"subfolder","IsDir":true,"Size":-1},
            {"Path":"hidden-file","IsDir":false,"Size":1024,"ModTime":"2026-11-01T01:02:03Z"},
            {"Path":"later","IsDir":false,"Size":32,"ModTime":"2026-11-04T01:02:03.000Z"},
            {"Path":"unmeasured","IsDir":false,"Size":-1}
        ]"#,
        )
        .unwrap();
        additional_files(&mut b, "settings", files[..3].iter());
        additional_files(&mut b, "unknown", files.iter());
        assert_eq!(b.folders.len(), 2);
        let f = &b.folders[0];
        assert_eq!((f.files, f.bytes), (2, Some(1056)));
        assert_eq!(f.oldest, timefmt::parse_stamp("20261101-010203"));
        assert_eq!(f.newest, timefmt::parse_stamp("20261104-010203"));
        assert_eq!((b.folders[1].newest, b.folders[1].bytes), (None, None));
        assert!(!serde_json::to_string(&b).unwrap().contains("hidden-file"));
        assert_eq!((b.points, b.total_bytes), (0, 0));
    }

    #[test]
    fn only_reserved_work_names_are_eligible_and_nested_mounts_are_excluded() {
        assert!(b2_work_name(".airgap-b2-work-v1-0123456789abcdef.partial"));
        for retained in [
            ".airgap-b2-0123456789abcdef.partial",
            ".airgap-b2-verified-0123456789abcdef",
            ".airgap-b2-work-v1-0123456789abcdef.partial.more",
            ".airgap-azure-stage-0123456789abcdef0123456789abcdef",
            "20261213T073500-a1b2c3",
        ] {
            assert!(!b2_work_name(retained), "{retained}");
        }
        let mounts = "31 29 8:1 / /fixture/work/pack rw - ext4 /dev/test rw";
        assert!(mount_below(mounts, Path::new("/fixture/work")));
        assert!(!mount_below(mounts, Path::new("/fixture/other")));
    }

    #[test]
    fn old_stage_cleanup_requires_a_private_unlocked_owned_directory() {
        if unsafe { libc::geteuid() } != 0 {
            // Run this fixture in a root-mapped user namespace.
            return;
        }
        use std::os::unix::fs::DirBuilderExt;
        let temp = crate::testdir::TempDir::new("retired-b2-work");
        let root = temp.join("root");
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let create = |name: &str| {
            let path = root.join(name);
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            fs::write(path.join("config.json"), b"fixture").unwrap();
            std::io::Write::write_all(
                &mut OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(path.join(B2_WORK_MARKER))
                    .unwrap(),
                B2_WORK_CONTENTS,
            )
            .unwrap();
            path
        };
        let dead = create(".airgap-b2-work-v1-0123456789abcdef.partial");
        let busy = create(".airgap-b2-work-v1-1123456789abcdef.partial");
        let mounted = create(".airgap-b2-work-v1-2123456789abcdef.partial");
        let old_style = create(".airgap-b2-3123456789abcdef.partial");
        let parked = create(".airgap-b2-verified-4123456789abcdef");
        let unproven = create(".airgap-b2-work-v1-7123456789abcdef.partial");
        fs::remove_file(unproven.join(B2_WORK_MARKER)).unwrap();
        let azure = create(".airgap-azure-stage-5123456789abcdef0123456789abcdef");
        let named_link = root.join(".airgap-b2-work-v1-6123456789abcdef.partial");
        std::os::unix::fs::symlink(&old_style, &named_link).unwrap();
        let lease = crate::operation_lock::OperationLock::of(fs::File::open(&busy).unwrap());
        lease.lock_shared().unwrap();
        let mounts = format!(
            "31 29 8:1 / {}/packs rw - ext4 /dev/test rw",
            mounted.display()
        );
        let created = fs::metadata(&dead).unwrap().ctime();
        prune_b2_work(&root, 0o077, &mounts, created);
        assert!(dead.exists());
        prune_b2_work(&root, 0o077, &mounts, created + B2_WORK_EXPIRY + 10);
        assert!(!dead.exists());
        for retained in [&busy, &mounted, &old_style, &parked, &azure, &unproven] {
            assert_eq!(fs::read(retained.join("config.json")).unwrap(), b"fixture");
        }
        assert!(fs::symlink_metadata(named_link).unwrap().is_symlink());
        drop(lease);
        prune_b2_work(&root, 0o077, &mounts, created + B2_WORK_EXPIRY + 10);
        assert!(!busy.exists());
    }

    #[test]
    fn completed_backup_refreshes_points_between_full_inventory_runs() {
        let tmp = crate::testdir::TempDir::new("current-points");
        let good = "20261213-070000_androiddev";
        std::fs::write(tmp.join(format!("{good}.snap")), b"fixture").unwrap();
        std::fs::create_dir(tmp.join("20261213-070000_directory.snap")).unwrap();
        std::os::unix::fs::symlink("missing", tmp.join("20261213-070000_link.snap")).unwrap();
        std::fs::write(tmp.join("bad.snap"), b"fixture").unwrap();
        let mut inv = Inventory {
            generated: 101,
            ..Default::default()
        };
        inv.engine
            .snapshots
            .push("20261213-035109_androiddev".into());
        refresh_points(&mut inv, std::fs::read_dir(&tmp));
        assert!(inv.engine.listed);
        assert_eq!(inv.engine.snapshots, [good]);
        assert_eq!(inv.generated, 101);
        refresh_points(&mut inv, std::fs::read_dir(tmp.join("absent")));
        assert_eq!(inv.engine.snapshots, [good]);
        assert_eq!(inv.errors.len(), 1);
    }

    /// The detail box gets each job's newest invocation, failed or not; the alert's tail keeps
    /// the last three messages of a failed one, without the time, host and unit prefix.
    #[test]
    fn run_logs_feed_the_detail_box_and_the_failed_tail() {
        let j = "-- Boot 1 --\n2026-11-16T07:00:01-0600 backups airgap-engine[42]: run 20261116-070000: starting\n\n2026-11-16T07:00:09-0600 backups airgap-engine[42]: vault: FAILED: snapshot: busy\n";
        let lines = log_lines(j, &[]);
        assert_eq!(lines.len(), 2, "{lines:?}");
        let mut logs = BTreeMap::new();
        logs.insert(
            "airgap-engine-backup".to_string(),
            crate::model::RunLog {
                active: "failed".into(),
                lines,
            },
        );
        logs.insert(
            "vm-image-backup".to_string(),
            crate::model::RunLog {
                active: "inactive".into(),
                lines: vec!["x".into()],
            },
        );
        let t = failed_tails(&logs);
        assert_eq!(t.len(), 1);
        assert_eq!(
            t["airgap-engine-backup"],
            [
                "run 20261116-070000: starting",
                "vault: FAILED: snapshot: busy"
            ]
        );
    }

    /// A job's log reaches the page redacted: a minted token in a remote URL (never in the
    /// credentials list) by its URL shape, a known value wherever it is, even across the cut.
    #[test]
    fn run_log_lines_carry_no_credential() {
        let secret = "known-secret-value".to_string();
        let j = format!(
            "2026-11-16T07:00:01-0600 backups git-mirror-backup.sh[7]: fatal: unable to access 'https://x-access-token:{}@github.com/example/x.git/': 403\n\
             2026-11-16T07:00:02-0600 backups run.sh[8]: {}{secret} trailing\n\
             2026-11-16T07:00:03-0600 backups run.sh[8]: push ssh://git@forge.example/x and https://forge.example/x\n",
            "ghs_MintedNotListed123",
            "a".repeat(251)
        );
        let lines = log_lines(&j, std::slice::from_ref(&secret));
        let all = lines.join("\n");
        assert!(!all.contains("ghs_MintedNotListed123"), "{all}");
        assert!(!all.contains("x-access-token"), "{all}");
        assert!(
            all.contains("https://[redacted]@github.com/example/x.git/"),
            "{all}"
        );
        // The value straddles character 300: redacted before the cut, so none of it shows.
        assert!(!lines[1].contains("known"), "{}", lines[1]);
        assert!(lines[1].ends_with("[reda"), "{}", lines[1]);
        assert_eq!(lines[1].chars().count(), 300);
        // A URL without userinfo is left as it was.
        assert!(all.contains("https://forge.example/x"), "{all}");
    }

    #[test]
    fn mirror_keys() {
        assert_eq!(
            last_change_key("gitea/example/tool-pxe.git").as_deref(),
            Some("gitea:example/tool-pxe")
        );
        assert_eq!(
            last_change_key("example/CredVault.git").as_deref(),
            Some("example/CredVault")
        );
        assert_eq!(
            last_change_key("platform-forge-20260927/retired-org/legacy.git"),
            None
        );
        assert_eq!(mirror_source("gitea/example"), "forge");
        assert_eq!(mirror_source("example"), "github");
        assert_eq!(
            mirror_source("platform-forge-20260927/retired-org"),
            "archive"
        );
    }

    #[test]
    fn ratio_only_for_same_day_measurement() {
        let t = timefmt::parse_stamp("20261115-110005").unwrap();
        let mut p = VmPoint {
            time: t,
            bytes: 3_254_307_804,
            ..Default::default()
        };
        let st = PointState {
            used_bytes: Some(11_371_742_736),
            provisioned_bytes: Some(47_331_608_080),
            measured_at: Some(t + 3600),
            ..Default::default()
        };
        pair(&mut p, &st);
        assert_eq!(ratio::label(p.ratio), "3.5:1");
        assert_eq!(p.saved_bytes, Some(11_371_742_736 - 3_254_307_804));

        let mut old = VmPoint {
            time: t - 7 * 86400,
            bytes: 3_227_461_084,
            ..Default::default()
        };
        pair(&mut old, &st);
        assert_eq!(old.ratio, None);
        assert!(old.ratio_note.starts_with("n/a"));

        let mut none = VmPoint {
            time: t,
            bytes: 0,
            ..Default::default()
        };
        pair(&mut none, &st);
        assert_eq!(none.ratio, None, "a zero-byte export gives no ratio");
        let mut unmeasured = VmPoint {
            time: t,
            bytes: 5,
            ..Default::default()
        };
        pair(&mut unmeasured, &PointState::default());
        assert_eq!(unmeasured.ratio, None);
    }
}
