mod audit;
mod b2;
mod collect;
mod commit_point;
mod key;
mod manifest;
mod pack_storage;
mod progress;
mod restore;
mod rollup;
mod staging;
mod tuning;
mod txn;
mod xattrs;
mod zfs;

#[cfg(test)]
mod fault {
    use std::cell::RefCell;
    use std::sync::{Arc, Mutex};
    #[derive(Default)]
    pub(super) struct State {
        target: Option<(&'static str, usize)>,
        counts: std::collections::BTreeMap<&'static str, usize>,
    }
    thread_local! { static STATE: RefCell<Arc<Mutex<State>>> = RefCell::default(); }

    pub fn context() -> Arc<Mutex<State>> {
        STATE.with(|state| state.borrow().clone())
    }

    pub fn attach(state: Arc<Mutex<State>>) {
        STATE.with(|slot| *slot.borrow_mut() = state);
    }

    pub fn arm(target: Option<(&'static str, usize)>) {
        STATE.with(|s| {
            *s.borrow_mut() = Arc::new(Mutex::new(State {
                target,
                ..Default::default()
            }));
        });
    }
    pub fn counts() -> std::collections::BTreeMap<&'static str, usize> {
        context().lock().unwrap().counts.clone()
    }
    pub fn hit(kind: &'static str) -> crate::util::Res<()> {
        STATE.with(|s| {
            let state = s.borrow();
            let mut s = state.lock().unwrap();
            let n = {
                let n = s.counts.entry(kind).or_default();
                *n += 1;
                *n
            };
            if s.target == Some((kind, n)) {
                if kind == "create" || kind == "checkpoint_write" {
                    Err(std::io::Error::from_raw_os_error(libc::ENOSPC).to_string())
                } else {
                    Err(format!("injected {kind} {n}"))
                }
            } else {
                Ok(())
            }
        })
    }
}

#[cfg(not(test))]
mod fault {
    pub fn hit(_: &'static str) -> crate::util::Res<()> {
        Ok(())
    }
}

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::util::Res;
pub(crate) use commit_point::parse_record;
pub(crate) use txn::{PACK_GRACE_SECS, descriptor_check};

const CONFIG: &str = "/etc/airgap-engine/workstation.json";

pub fn audit(run: &str) -> Res<()> {
    if !txn::valid_run(run) {
        return Err("tree-audit requires an exact workstation run ID".into());
    }
    if unsafe { libc::geteuid() } != 0 {
        return Err("tree-audit requires root".into());
    }
    let cfg = txn::Config::load(Path::new(CONFIG))?;
    let key = cfg.store_key()?;
    let publisher = cfg.publisher(b2::Access::Restore)?;
    println!(
        "{}",
        audit::inspect(&publisher, &key.keys(), &cfg.repository, run)?
    );
    Ok(())
}

pub fn rollup(run: &str, days: &str) -> Res<()> {
    let until = rollup::target(run, days, crate::util::unix_now())?;
    if unsafe { libc::geteuid() } != 0 {
        return Err("tree-rollup requires root".into());
    }
    let cfg = txn::Config::load(Path::new(CONFIG))?;
    let key = cfg.store_key()?;
    let publisher = cfg.publisher(b2::Access::Backup)?;
    rollup::protect(&publisher, &key.keys(), &cfg.repository, run, until)
}

pub fn scrub() -> Res<()> {
    if unsafe { libc::geteuid() } != 0 {
        return Err("tree-scrub requires root".into());
    }
    let cfg = txn::Config::load(Path::new(CONFIG))?;
    let key = cfg.store_key()?;
    let publisher = cfg.publisher(b2::Access::Restore)?;
    commit_point::scrub(&publisher, &key.keys(), &cfg.repository)
}

pub fn backup(
    full_after: Option<&str>,
    jobs: Option<&str>,
    uploads: Option<&str>,
    backend: &str,
    adapter: Option<&str>,
) -> Res<()> {
    if unsafe { libc::geteuid() } != 0 {
        return Err("tree-backup requires root".into());
    }
    let cfg = txn::Config::load(Path::new(CONFIG))?;
    let stage = staging::Owner::open(&cfg.staging, &cfg.repository)?;
    let zfs = zfs::Owner::system();
    txn::check_request(&stage, full_after)?;
    if let Some(run) = txn::finish_done(&zfs, &stage)? {
        println!("tree backup committed: {run}");
        return Ok(());
    }
    let mut preparation = txn::Preparation::new(jobs, backend, adapter)?;
    preparation.full_after = full_after.map(str::to_owned);
    if let Some(uploads) = uploads {
        preparation.set_upload_jobs(uploads)?;
    }
    txn::retire_expired(&zfs, &stage)?;
    let plan = txn::planned_config(&stage, &cfg)?;
    let key = plan.store_key()?;
    let publisher = plan.publisher(b2::Access::Backup)?;
    let (run, terminal) = txn::backup(&cfg, &zfs, &publisher, &key, &stage, &preparation)?;
    println!("tree backup committed: {run}");
    if std::env::var("AIRGAP_WORKSTATION_RECEIPTS").as_deref() == Ok("1")
        && let Some(sha256) = terminal
    {
        println!(
            "tree backup receipt: {}",
            serde_json::json!({"run":run,"sha256":sha256})
        );
    }
    Ok(())
}

pub fn restore(run: &str, selections: &[(std::ffi::OsString, PathBuf)]) -> Res<()> {
    if unsafe { libc::geteuid() } != 0 {
        return Err("tree-restore requires root".into());
    }
    let cfg = txn::Config::load(Path::new(CONFIG))?;
    let key = cfg.store_key()?;
    let keys = key.keys();
    let publisher = cfg.publisher(b2::Access::Restore)?;
    let (record, _) = commit_point::read(&publisher, &cfg.repository, run)?;
    let descriptor = publisher.verify(
        "repository.json",
        &record.descriptor.version,
        record.descriptor.size,
        &record.descriptor.sha256,
        &record.deadline,
    )?;
    let data = publisher.read("repository.json", descriptor.version())?;
    txn::check_descriptor(&data, &keys, &cfg.repository)?;
    let tree = commit_point::read_restore_manifest(&publisher, &record, &keys)?;
    if tree.packs != record.packs {
        return Err("terminal pack closure differs from tree manifest".into());
    }
    let packs: HashMap<_, _> = record.packs.iter().map(|p| (p.name.as_str(), p)).collect();
    let until = txn::pack_deadline(&record.deadline)?;
    let mut checked = std::collections::HashSet::new();
    let mut fetch = |chunk: &manifest::Chunk, _: &manifest::PackRef| {
        let p = packs
            .get(chunk.pack.as_str())
            .ok_or("missing terminal pack")?;
        let rel = format!("packs/{}.pack", p.name);
        if checked.insert(p.name.as_str()) {
            publisher.verify_existing(&rel, p, &until)?;
        }
        publisher.read_range(&rel, &p.version, chunk.offset, chunk.sealed_len as usize)
    };
    for (selected, dest) in selections {
        restore::restore_validated(&tree, selected, dest, &keys, &mut fetch)?;
        println!("tree restore complete: {run} {}", dest.display());
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn staging_and_b2_requests_have_single_call_sites() {
    let sources = [
        include_str!("txn.rs"),
        include_str!("commit_point.rs"),
        include_str!("restore.rs"),
        include_str!("rollup.rs"),
        include_str!("audit.rs"),
        include_str!("manifest.rs"),
        include_str!("key.rs"),
        include_str!("zfs.rs"),
        include_str!("staging.rs"),
        include_str!("xattrs.rs"),
        include_str!("collect.rs"),
    ];
    for source in sources {
        let production = source.split("#[cfg(test)]").next().unwrap();
        for forbidden in [
            "sealed.path()",
            "stage.path()",
            "offsite::s3",
            "Client::",
            ".send(",
        ] {
            assert!(!production.contains(forbidden), "owner bypass: {forbidden}");
        }
    }
    let owner = include_str!("staging.rs");
    assert!(!owner.contains("fn path("));
    assert!(!owner.contains("path: PathBuf"));
    let entry = include_str!("mod.rs")
        .split("#[cfg(test)]\n#[test]")
        .next()
        .unwrap();
    assert_eq!(entry.matches("&cfg.staging").count(), 1);
    for forbidden in [
        "offsite::s3",
        "Client::",
        ".send(",
        "sealed.path()",
        "stage.path()",
    ] {
        assert!(!entry.contains(forbidden), "entry bypass: {forbidden}");
    }
    let b2 = include_str!("b2.rs").split("#[cfg(test)]").next().unwrap();
    assert!(!b2.contains("sealed.path()"));
}

#[cfg(test)]
#[test]
fn service_has_bounded_resume_attempt() {
    let unit = include_str!("../../../etc/systemd/system/airgap-engine-tree-backup.service");
    assert!(unit.lines().any(|line| line == "TimeoutStartSec=12h"));
    for name in [key::APP_CREDENTIAL, key::STORE_CREDENTIAL] {
        let setting = format!(
            "LoadCredentialEncrypted={name}:/etc/airgap-engine/workstation-credentials/{name}"
        );
        assert!(unit.lines().any(|line| line == setting));
    }
}
