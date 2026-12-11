mod b2;
mod commit_point;
mod key;
mod manifest;
mod progress;
mod restore;
mod staging;
mod txn;
mod xattrs;
mod zfs;

#[cfg(test)]
mod fault {
    use std::cell::RefCell;
    #[derive(Default)]
    struct State {
        target: Option<(&'static str, usize)>,
        counts: std::collections::BTreeMap<&'static str, usize>,
    }
    thread_local! { static STATE: RefCell<State> = RefCell::default(); }

    pub fn arm(target: Option<(&'static str, usize)>) {
        STATE.with(|s| {
            *s.borrow_mut() = State {
                target,
                ..Default::default()
            }
        });
    }
    pub fn counts() -> std::collections::BTreeMap<&'static str, usize> {
        STATE.with(|s| s.borrow().counts.clone())
    }
    pub fn hit(kind: &'static str) -> crate::util::Res<()> {
        STATE.with(|s| {
            let mut s = s.borrow_mut();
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
use std::path::Path;

use crate::util::Res;

const CONFIG: &str = "/etc/airgap-engine/workstation.json";

pub fn backup(jobs: Option<&str>, backend: &str, adapter: Option<&str>) -> Res<()> {
    if unsafe { libc::geteuid() } != 0 {
        return Err("tree-backup requires root".into());
    }
    let cfg = txn::Config::load(Path::new(CONFIG))?;
    let stage = staging::Owner::open(&cfg.staging, &cfg.repository)?;
    let zfs = zfs::Owner::system();
    if let Some(run) = txn::finish_done(&zfs, &stage)? {
        println!("tree backup committed: {run}");
        return Ok(());
    }
    let preparation = txn::Preparation::new(jobs, backend, adapter)?;
    txn::retire_expired(&zfs, &stage)?;
    let plan = txn::planned_config(&stage, &cfg)?;
    let key = plan.store_key()?;
    let publisher = plan.publisher(b2::Access::Backup)?;
    let run = txn::backup(&cfg, &zfs, &publisher, &key, &stage, &preparation)?;
    println!("tree backup committed: {run}");
    Ok(())
}

pub fn restore(run: &str, selected: &std::ffi::OsStr, dest: &Path) -> Res<()> {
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
    let rel = format!("runs/{run}/tree.manifest");
    let manifest = publisher.verify(
        &rel,
        &record.manifest.version,
        record.manifest.size,
        &record.manifest.sha256,
        &record.deadline,
    )?;
    let tree = commit_point::read_manifest(&publisher, &manifest, &keys, &cfg.repository, run)?;
    if tree.packs != record.packs {
        return Err("terminal pack closure differs from tree manifest".into());
    }
    let packs: HashMap<_, _> = record.packs.iter().map(|p| (p.name.clone(), p)).collect();
    let mut checked = std::collections::HashSet::new();
    restore::restore(&tree, selected, dest, &keys, |chunk, _| {
        if checked.insert(chunk.pack.clone()) {
            let p = packs.get(&chunk.pack).ok_or("missing terminal pack")?;
            let rel = format!("packs/{}.pack", p.name);
            publisher.verify_existing(&rel, p, &txn::pack_deadline(&record.deadline)?)?;
        }
        let p = packs.get(&chunk.pack).ok_or("missing terminal pack")?;
        publisher.read_range(
            &format!("packs/{}.pack", p.name),
            &p.version,
            chunk.offset,
            chunk.sealed_len as usize,
        )
    })?;
    println!("tree restore complete: {run} {}", dest.display());
    Ok(())
}

#[cfg(test)]
#[test]
fn staging_and_b2_requests_have_single_call_sites() {
    let sources = [
        include_str!("txn.rs"),
        include_str!("commit_point.rs"),
        include_str!("restore.rs"),
        include_str!("manifest.rs"),
        include_str!("key.rs"),
        include_str!("zfs.rs"),
        include_str!("staging.rs"),
        include_str!("xattrs.rs"),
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
