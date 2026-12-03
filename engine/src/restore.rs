//! The restore write path: a snapshot written into the disks of a new VM, through the target
//! host's proxy (HotAdd read-write), and every block read back and checked against the manifest
//! before the restore counts.
//!
//! The write guard: a disk is written only when vCenter shows it belongs to a VM this restore
//! created (its name in the restore's list and `airgap.restore=<stamp>` in its extraConfig), it
//! sits in that VM's own folder, and it has no parent. Any other disk, a production VM's above
//! all, is refused before it is attached.

use std::collections::HashMap;
use std::time::Instant;

use rayon::prelude::*;
use serde_json::Value;

use crate::govc::{Govc, Hardware, ds_relative};
use crate::hash::{Id, cpu_hash};
use crate::proxyproto::WBlock;
use crate::store::Repo;
use crate::store::snapshot::{FileEntry, Snapshot};
use crate::util::{Res, gb, log};

pub const RESTORE_KEY: &str = "airgap.restore";
/// Plain bytes per write request.
const BATCH_BYTES: u64 = 32 << 20;

/// A name a restore may create: `zz-*` or `<vm>-restored-<stamp>`.
pub fn name_allowed(name: &str, vm: &str) -> bool {
    crate::govc::require_own(name).is_ok()
        || name
            .strip_prefix(&format!("{vm}-restored-"))
            .is_some_and(crate::util::valid_stamp)
}

fn extra(info: &Value, key: &str) -> Option<String> {
    info["config"]["extraConfig"]
        .as_array()?
        .iter()
        .find(|e| e["key"].as_str() == Some(key))
        .and_then(|e| e["value"].as_str().map(str::to_string))
}

/// The write guard, pure so it is tested without vCenter. `owner` is the VM vCenter says the disk
/// belongs to, `owner_info` its fresh `vm.info`.
pub fn check_write_target(
    created: &[String],
    stamp: &str,
    owner: &str,
    owner_info: &Value,
    disk_file: &str,
) -> Res<()> {
    let refuse = |why: String| Err(format!("refusing to write {disk_file}: {why}"));
    if !created.iter().any(|c| c == owner) {
        return refuse(format!("{owner} was not created by this restore"));
    }
    if owner_info["name"].as_str() != Some(owner) {
        return refuse(format!("vCenter's record is not {owner}'s"));
    }
    if extra(owner_info, RESTORE_KEY).as_deref() != Some(stamp) {
        return refuse(format!("{owner} does not carry {RESTORE_KEY}={stamp}"));
    }
    let home = ds_relative(
        owner_info["config"]["files"]["vmPathName"]
            .as_str()
            .unwrap_or(""),
    );
    let folder = home.rsplit_once('/').map(|x| x.0).unwrap_or("");
    let disk = crate::govc::devices(owner_info)
        .into_iter()
        .find(|d| d["backing"]["fileName"].as_str() == Some(disk_file));
    let Some(disk) = disk else {
        return refuse(format!("it is not a disk of {owner}"));
    };
    if !disk["backing"]["parent"].is_null() {
        return refuse("it has a parent disk".into());
    }
    if folder.is_empty() || !ds_relative(disk_file).starts_with(&format!("{folder}/")) {
        return refuse(format!("it is outside {owner}'s folder"));
    }
    if crate::govc::datastore_of(disk_file)
        != crate::govc::datastore_of(
            owner_info["config"]["files"]["vmPathName"]
                .as_str()
                .unwrap_or(""),
        )
    {
        return refuse(format!("it is on another datastore than {owner}"));
    }
    Ok(())
}

/// Runs `write` only when the guard passes for that disk.
pub fn guarded_write<T>(
    created: &[String],
    stamp: &str,
    owner: &str,
    owner_info: &Value,
    disk_file: &str,
    write: impl FnOnce() -> Res<T>,
) -> Res<T> {
    check_write_target(created, stamp, owner, owner_info, disk_file)?;
    write()
}

/// Where each chunk of a file sits: (offset, id, length).
pub fn layout(f: &FileEntry) -> Vec<(u64, Id, u32)> {
    let mut off = 0u64;
    f.chunks
        .iter()
        .map(|(id, n)| {
            let x = (off, *id, *n);
            off += u64::from(*n);
            x
        })
        .collect()
}

/// The id of an all-zero chunk of each length, so zero chunks are skipped on a fresh thin disk.
pub struct Zeros(HashMap<u32, Id>);

impl Zeros {
    pub fn new() -> Self {
        Zeros(HashMap::new())
    }
    pub fn is_zero(&mut self, id: &Id, len: u32) -> bool {
        *self
            .0
            .entry(len)
            .or_insert_with(|| cpu_hash(&vec![0u8; len as usize]))
            == *id
    }
}

/// Batches of write frames for the non-zero chunks, each frame read from the store
/// authenticated and still compressed; the proxy decompresses and checks it against its id.
pub fn batches<'a>(
    repo: &'a Repo,
    chunks: &'a [(u64, Id, u32)],
) -> impl Iterator<Item = Res<Vec<WBlock>>> + Send + 'a {
    let mut zeros = Zeros::new();
    let todo: Vec<(u64, Id, u32)> = chunks
        .iter()
        .filter(|(_, id, n)| !zeros.is_zero(id, *n))
        .copied()
        .collect();
    let mut groups: Vec<Vec<(u64, Id, u32)>> = Vec::new();
    let mut size = 0u64;
    for c in todo {
        if groups.is_empty() || size + u64::from(c.2) > BATCH_BYTES {
            groups.push(Vec::new());
            size = 0;
        }
        size += u64::from(c.2);
        groups.last_mut().expect("group").push(c);
    }
    groups.into_iter().map(move |g| {
        g.par_iter()
            .map(|(off, id, n)| {
                let (z, plain) = repo.read_frame(id)?;
                if plain != *n {
                    return Err(format!(
                        "chunk at {off} has length {plain}, the manifest {n}"
                    ));
                }
                Ok(WBlock {
                    offset: *off,
                    plain_len: *n,
                    id: *id,
                    z,
                })
            })
            .collect()
    })
}

/// Compares hashes read back from the disk with the manifest; every chunk must match.
pub fn compare(chunks: &[(u64, Id, u32)], got: &[Id]) -> Res<()> {
    if got.len() != chunks.len() {
        return Err(format!(
            "read back {} hashes for {} chunks",
            got.len(),
            chunks.len()
        ));
    }
    let bad: Vec<u64> = chunks
        .iter()
        .zip(got)
        .filter(|((_, id, _), g)| id != *g)
        .map(|((o, _, _), _)| *o)
        .collect();
    if bad.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{} of {} chunks differ after writing, first at offset {}",
            bad.len(),
            chunks.len(),
            bad[0]
        ))
    }
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct Written {
    pub via: String,
    pub bytes: u64,
    pub written_bytes: u64,
    pub chunks_verified: u64,
    pub write_seconds: f64,
    pub verify_seconds: f64,
}

/// Creates `name` powered off on `host`/`ds` with empty thin disks of the snapshot's sizes and
/// its only NIC on the isolated port group, marked as this restore's.
pub fn create_vm(
    g: &Govc,
    name: &str,
    hw: &Hardware,
    host: &str,
    ds: &str,
    stamp: &str,
) -> Res<()> {
    if g.vm_info(name)?.is_some() {
        return Err(format!("{name} exists; a restore never writes over a VM"));
    }
    let d0 = hw.disks.first().ok_or("the snapshot has no disks")?;
    if d0.capacity % 1024 != 0 {
        return Err(format!("disk0 is {} bytes, not whole KiB", d0.capacity));
    }
    // Journaled before it exists: a restore that dies leaves reconcile a zz- VM to destroy, unless
    // restores.json lists it as verified (then cleanup renames it).
    let res = crate::journal::Resource::Vm {
        name: name.to_string(),
    };
    crate::journal::acquire(res.clone())?;
    let created = g.run(
        &[
            "vm.create",
            "-on=false",
            &format!("-host={host}"),
            &format!("-ds={ds}"),
            &format!("-g={}", hw.guest_id),
            &format!("-c={}", hw.cpus),
            &format!("-m={}", hw.memory_mb),
            &format!("-firmware={}", hw.firmware),
            &format!("-disk.controller={}", hw.controller),
            &format!("-disk={}KB", d0.capacity / 1024),
            &format!("-net={}", crate::paths::ISOLATED_PG),
            &format!("-net.adapter={}", hw.nic_adapter),
            name,
        ],
        "vm.create",
    );
    if let Err(e) = created {
        if !crate::exec::has(&e, crate::exec::UNKNOWN) {
            crate::journal::release(&res, "never created");
        }
        return Err(e);
    }
    g.run(
        &[
            "vm.change",
            "-vm",
            name,
            "-e",
            &format!("{RESTORE_KEY}={stamp}"),
            "-e",
            "svga.vramSize=33554432",
        ],
        "mark the restore",
    )?;
    for d in hw.disks.iter().skip(1) {
        if d.capacity % 1024 != 0 {
            return Err(format!("{} is {} bytes, not whole KiB", d.part, d.capacity));
        }
        g.run(
            &[
                "vm.disk.create",
                "-vm",
                name,
                "-ds",
                ds,
                "-name",
                &format!("{name}/{}", d.part),
                "-size",
                &format!("{}KB", d.capacity / 1024),
            ],
            "vm.disk.create",
        )?;
    }
    Ok(())
}

/// The VMs one restore created and its stamp; `name` is the one being written.
pub struct Made {
    pub name: String,
    pub created: Vec<String>,
    pub stamp: String,
}

/// Writes every disk of `snap` into `made.name` (created by this restore) through the host's proxy and
/// verifies each chunk read back. The proxy is cleaned up on any error.
pub fn write_through_proxy(
    g: &Govc,
    repo: &Repo,
    snap: &Snapshot,
    hw: &Hardware,
    made: &Made,
    p: &crate::proxy::Ready,
) -> Res<Written> {
    let (name, created, stamp) = (
        made.name.as_str(),
        made.created.as_slice(),
        made.stamp.as_str(),
    );
    let ops = crate::proxy::GovcOps(g);
    crate::proxy::guarded(&ops, &p.name, || {
        let info = g.vm_info(name)?.ok_or_else(|| format!("{name} vanished"))?;
        let targets = crate::govc::disks(&info);
        if targets.len() != hw.disks.len() {
            return Err(format!(
                "{name} has {} disks, the snapshot {}",
                targets.len(),
                hw.disks.len()
            ));
        }
        let mut w = Written {
            via: format!("hotadd through {}", p.name),
            ..Default::default()
        };
        for (d, t) in hw.disks.iter().zip(&targets) {
            let f = snap
                .file(&format!("{}.raw", d.part))
                .ok_or_else(|| format!("the snapshot has no {}.raw", d.part))?;
            if t.capacity != f.size {
                return Err(format!(
                    "{}: {} bytes, the image {}",
                    t.file, t.capacity, f.size
                ));
            }
            // Read fresh: the guard judges what vCenter says now, not what was planned.
            let owner_info = g.vm_info(name)?.ok_or_else(|| format!("{name} vanished"))?;
            let chunks = layout(f);
            guarded_write(created, stamp, name, &owner_info, &t.file, || {
                let a = crate::proxy::attach(g, p, &t.file, false)?;
                log(&format!(
                    "{name}: {} hot-added read-write to {}",
                    d.part, p.name
                ));
                let r = (|| -> Res<()> {
                    let mut c = p.connect()?;
                    let dev = crate::proxy::find_device(&mut c, &a)?;
                    let t0 = Instant::now();
                    let mut it = batches(repo, &chunks);
                    let n = c.c.write_batches(&dev, &mut it)?;
                    c.c.flush_dev(&dev)?;
                    w.write_seconds += t0.elapsed().as_secs_f64();
                    let written: u64 = {
                        let mut z = Zeros::new();
                        chunks
                            .iter()
                            .filter(|(_, id, n)| !z.is_zero(id, *n))
                            .map(|(_, _, n)| u64::from(*n))
                            .sum()
                    };
                    log(&format!(
                        "{name}: {}: {n} chunks, {} GB written (the rest is zero), {:.0} s",
                        d.part,
                        gb(written),
                        t0.elapsed().as_secs_f64()
                    ));
                    let t1 = Instant::now();
                    let ranges: Vec<(u64, u32)> = chunks.iter().map(|(o, _, n)| (*o, *n)).collect();
                    let got = c.c.hash_ranges(&dev, &ranges)?;
                    compare(&chunks, &got)?;
                    w.verify_seconds += t1.elapsed().as_secs_f64();
                    log(&format!(
                        "{name}: {}: all {} chunks read back equal to the manifest, {:.0} s",
                        d.part,
                        chunks.len(),
                        t1.elapsed().as_secs_f64()
                    ));
                    w.bytes += f.size;
                    w.written_bytes += written;
                    w.chunks_verified += chunks.len() as u64;
                    c.close();
                    Ok(())
                })();
                crate::proxy::detach(g, p, &a)?;
                r
            })?;
        }
        Ok(w)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const STAMP: &str = "20261116-030000";

    fn vm_info(name: &str, ds: &str, extra: Value) -> Value {
        json!({
            "name": name,
            "config": {
                "files": {"vmPathName": format!("[{ds}] {name}/{name}.vmx")},
                "extraConfig": extra,
                "hardware": {"device": [
                    {"key": 2000, "capacityInBytes": 42949672960u64,
                     "backing": {"fileName": format!("[{ds}] {name}/{name}.vmdk")}}
                ]}
            }
        })
    }

    fn restored() -> Value {
        vm_info(
            "zz-bootcheck-Wiki",
            "local-ds-4",
            json!([{"key": RESTORE_KEY, "value": STAMP}]),
        )
    }

    /// The guard test: a production VM's disk as the target is refused and nothing is written;
    /// the disk of the VM this restore created is written.
    #[test]
    fn a_production_disk_is_never_written() {
        let created = vec!["zz-bootcheck-Wiki".to_string()];
        let wiki = vm_info("Wiki", "local-ds-2", json!([]));
        let mut wrote = false;
        let r = guarded_write(
            &created,
            STAMP,
            "Wiki",
            &wiki,
            "[local-ds-2] Wiki/Wiki.vmdk",
            || {
                wrote = true;
                Ok(())
            },
        );
        assert!(r.is_err());
        assert!(!wrote, "a production disk was written");
        // Even named in the list by mistake, it lacks this restore's marker.
        let named = vec!["Wiki".to_string()];
        assert!(
            check_write_target(&named, STAMP, "Wiki", &wiki, "[local-ds-2] Wiki/Wiki.vmdk")
                .is_err()
        );
        let ok = guarded_write(
            &created,
            STAMP,
            "zz-bootcheck-Wiki",
            &restored(),
            "[local-ds-4] zz-bootcheck-Wiki/zz-bootcheck-Wiki.vmdk",
            || {
                wrote = true;
                Ok(())
            },
        );
        assert!(ok.is_ok() && wrote);
    }

    #[test]
    fn a_borrowed_or_linked_disk_is_refused() {
        let created = vec!["zz-bootcheck-Wiki".to_string()];
        // The new VM pointing at a production disk file.
        let mut borrowed = restored();
        borrowed["config"]["hardware"]["device"][0]["backing"]["fileName"] =
            json!("[local-ds-2] Wiki/Wiki.vmdk");
        assert!(
            check_write_target(
                &created,
                STAMP,
                "zz-bootcheck-Wiki",
                &borrowed,
                "[local-ds-2] Wiki/Wiki.vmdk"
            )
            .is_err()
        );
        let mut linked = restored();
        linked["config"]["hardware"]["device"][0]["backing"]["parent"] =
            json!({"fileName": "[local-ds-4] Wiki/Wiki.vmdk"});
        let f = "[local-ds-4] zz-bootcheck-Wiki/zz-bootcheck-Wiki.vmdk";
        assert!(check_write_target(&created, STAMP, "zz-bootcheck-Wiki", &linked, f).is_err());
        assert!(
            check_write_target(
                &created,
                "20261116-040000",
                "zz-bootcheck-Wiki",
                &restored(),
                f
            )
            .is_err()
        );
    }

    #[test]
    fn names_a_restore_may_create() {
        assert!(name_allowed("Wiki-restored-20261116-030000", "Wiki"));
        assert!(name_allowed("zz-bootcheck-Wiki", "Wiki"));
        assert!(!name_allowed("Wiki", "Wiki"));
        assert!(!name_allowed("Wiki-restored-latest", "Wiki"));
        assert!(!name_allowed("secrets-restored-20261116-030000", "Wiki"));
    }

    #[test]
    fn layout_zeros_and_compare() {
        let a = [1u8; 100];
        let f = FileEntry {
            name: "disk0.raw".into(),
            size: 300,
            chunks: vec![(cpu_hash(&[0u8; 200]), 200), (cpu_hash(&a), 100)],
        };
        let l = layout(&f);
        assert_eq!(l[1].0, 200);
        let mut z = Zeros::new();
        assert!(z.is_zero(&l[0].1, 200));
        assert!(!z.is_zero(&l[1].1, 100));
        assert!(compare(&l, &[l[0].1, l[1].1]).is_ok());
        assert!(
            compare(&l, &[l[0].1, [0; 32]])
                .unwrap_err()
                .contains("offset 200")
        );
    }
}
