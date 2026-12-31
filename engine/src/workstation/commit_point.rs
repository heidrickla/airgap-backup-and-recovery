use std::collections::BTreeMap;
use std::io::{self, Read};

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use super::b2::{Publisher, Retained, Verified};
use super::manifest::{Chunk, Kind, Manifest, PackRef};
use super::txn::VerificationJournal;
use crate::offsite::parse_rfc3339;
use crate::store::crypto::{Keys, to_hex};
use crate::util::Res;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Object {
    pub version: String,
    pub size: u64,
    pub sha256: String,
}

impl From<&Verified> for Object {
    fn from(v: &Verified) -> Self {
        Self {
            version: v.version().to_string(),
            size: v.size(),
            sha256: v.digest().to_string(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub schema: u32,
    pub repository: String,
    pub run: String,
    pub deadline: String,
    pub descriptor: Object,
    pub manifest: Object,
    pub packs: Vec<PackRef>,
    pub retained: Vec<Retained>,
}

pub struct Success {
    record: Record,
}

impl Success {
    pub(super) fn bytes(&self) -> Res<Vec<u8>> {
        serde_json::to_vec(&self.record).map_err(|e| e.to_string())
    }
}

pub fn read_manifest(
    publisher: &Publisher,
    manifest: &Verified,
    keys: &Keys,
    repository: &str,
    run: &str,
) -> Res<Manifest> {
    let rel = format!("runs/{run}/tree.manifest");
    publisher.check_receipt(&rel, manifest)?;
    Manifest::read(
        publisher.object_reader(rel, manifest.version(), manifest.size()),
        keys,
        repository,
        run,
    )
}

pub(super) fn read_restore_manifest(
    publisher: &Publisher,
    record: &Record,
    keys: &Keys,
) -> Res<Manifest> {
    let object = &record.manifest;
    let rel = format!("runs/{}/tree.manifest", record.run);
    let actual = publisher.retention(&rel, &object.version)?;
    if parse_rfc3339(&actual).ok_or("invalid manifest retention")?
        < parse_rfc3339(&record.deadline).ok_or("invalid manifest deadline")?
    {
        return Err("manifest version retention is short".into());
    }
    open_manifest(publisher, record, keys)
}

/// The roll-up can repair short locks, but only after it has checked the data.
pub(super) fn open_manifest(publisher: &Publisher, record: &Record, keys: &Keys) -> Res<Manifest> {
    let object = &record.manifest;
    let rel = format!("runs/{}/tree.manifest", record.run);
    let input = publisher.object_reader(rel, &object.version, object.size);
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    let mut size = 0;
    let reader = HashRead {
        input,
        digest: &mut digest,
        size: &mut size,
    };
    let manifest = Manifest::read(reader, keys, &record.repository, &record.run)?;
    if size != object.size || to_hex(digest.finish().as_ref()) != object.sha256 {
        return Err("exact object version failed full digest check".into());
    }
    Ok(manifest)
}

struct HashRead<'a, T> {
    input: T,
    digest: &'a mut ring::digest::Context,
    size: &'a mut u64,
}

impl<T: Read> Read for HashRead<'_, T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.input.read(buf)?;
        self.digest.update(&buf[..n]);
        *self.size += n as u64;
        Ok(n)
    }
}

// Bind the exact immutable version and every referenced extent to the
// authenticated previous tree. Keep only one digest per pack between scans.
fn proof(p: &PackRef, chunks: &[&Chunk]) -> Res<[u8; 32]> {
    let mut h = blake3::Hasher::new_derive_key("airgap pack extents v1");
    h.update(&serde_json::to_vec(p).map_err(|e| e.to_string())?);
    for c in chunks {
        h.update(&c.id);
        h.update(&c.offset.to_le_bytes());
        h.update(&c.sealed_len.to_le_bytes());
        h.update(&c.len.to_le_bytes());
    }
    Ok(*h.finalize().as_bytes())
}
pub(super) fn proofs(m: &Manifest) -> Res<BTreeMap<String, [u8; 32]>> {
    if std::env::var_os("AIRGAP_REUSE_INDEX").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return Ok(BTreeMap::new());
    }
    extent_proofs(m)
}
pub(super) fn extent_proofs(m: &Manifest) -> Res<BTreeMap<String, [u8; 32]>> {
    let mut needed = extents(m);
    let mut result = BTreeMap::new();
    for p in &m.packs {
        if let Some(chunks) = needed.remove(p.name.as_str()) {
            result.insert(p.name.clone(), proof(p, &chunks)?);
        }
    }
    Ok(result)
}

pub(super) fn extents(m: &Manifest) -> BTreeMap<&str, Vec<&Chunk>> {
    let mut needed: BTreeMap<&str, Vec<&Chunk>> = BTreeMap::new();
    for e in &m.entries {
        if let Kind::File { chunks, .. } = &e.kind {
            for c in chunks {
                needed.entry(&c.pack).or_default().push(c);
            }
        }
    }
    needed
}

pub(super) fn check_extents(
    publisher: &Publisher,
    keys: &Keys,
    p: &PackRef,
    chunks: &[&Chunk],
) -> Res<usize> {
    let entries = publisher.read_index(p, keys)?;
    let bytes = crate::store::pack::index_bytes(entries.len());
    let index: BTreeMap<_, _> = entries.into_iter().map(|e| (e.id, e)).collect();
    for c in chunks {
        let entry = index
            .get(&c.id)
            .ok_or("chunk absent from authenticated pack index")?;
        if entry.offset != c.offset || entry.sealed_len != c.sealed_len || entry.plain_len != c.len
        {
            return Err("manifest extent differs from authenticated pack index".into());
        }
    }
    Ok(bytes)
}

pub struct Evidence<'a> {
    pub descriptor: &'a Verified,
    pub manifest: &'a Verified,
    pub packs: &'a BTreeMap<String, PackRef>,
    pub prior_checks: &'a BTreeMap<String, [u8; 32]>,
    pub verification: Option<VerificationJournal<'a>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct VerificationBatch {
    manifest: Object,
    packs: Vec<(usize, Retained)>,
}

impl VerificationBatch {
    fn restore(
        self,
        manifest: &Verified,
        packs: &[PackRef],
        deadline: u64,
        retained: &mut [Option<Retained>],
    ) -> Res<()> {
        if self.manifest.version != manifest.version()
            || self.manifest.size != manifest.size()
            || self.manifest.sha256 != manifest.digest()
        {
            return Err("verification journal names another manifest version".into());
        }
        for (index, proof) in self.packs {
            let pack = packs
                .get(index)
                .ok_or("verification journal pack is outside the manifest")?;
            if proof.version != pack.version
                || parse_rfc3339(&proof.until).is_none_or(|until| until < deadline)
                || retained[index].is_some()
            {
                return Err("invalid or duplicate pack verification record".into());
            }
            retained[index] = Some(proof);
        }
        Ok(())
    }
}

pub fn build(
    publisher: &Publisher,
    m: &Manifest,
    keys: &Keys,
    deadline: &str,
    evidence: Evidence<'_>,
    workers: &rayon::ThreadPool,
    mut report_verified: impl FnMut(usize),
) -> Res<Success> {
    let Evidence {
        descriptor,
        manifest,
        packs,
        prior_checks,
        mut verification,
    } = evidence;
    m.validate()?;
    publisher.check_receipt("repository.json", descriptor)?;
    let desc_data = publisher.read("repository.json", descriptor.version())?;
    descriptor.check_bytes(&desc_data)?;
    super::txn::check_descriptor(&desc_data, keys, &m.repository)?;
    let opened = read_manifest(publisher, manifest, keys, &m.repository, &m.run)?;
    if &opened != m {
        return Err("commit manifest differs from verified exact version".into());
    }
    drop(opened);
    let mut needed = extents(m);
    let mut checks = Vec::with_capacity(m.packs.len());
    for p in &m.packs {
        let admitted = packs
            .get(&p.name)
            .ok_or("pack has no upload or prior-point proof")?;
        if admitted != p {
            return Err("pack identity differs from verified set".into());
        }
        let chunks = needed
            .remove(p.name.as_str())
            .ok_or("pack has no named chunks")?;
        checks.push((p, chunks));
    }
    if !needed.is_empty() {
        return Err("manifest names an unverified pack".into());
    }

    let pack_deadline = super::txn::pack_deadline(deadline)?;
    let verify = |(p, chunks): &(&PackRef, Vec<&Chunk>)| -> Res<(Retained, Option<usize>)> {
        let rel = format!("packs/{}.pack", p.name);
        let verified = publisher.verify_existing(&rel, p, &pack_deadline)?;
        if let Some(previous) = prior_checks.get(&p.name)
            && *previous == proof(p, chunks)?
        {
            return Ok((verified.retained(), None));
        }
        let bytes = check_extents(publisher, keys, p, chunks)?;
        Ok((verified.retained(), Some(bytes)))
    };

    let mut retained = vec![None; checks.len()];
    let required_until = parse_rfc3339(&pack_deadline).ok_or("invalid pack deadline")?;
    if let Some(journal) = &verification {
        journal.load(|batch| batch.restore(manifest, &m.packs, required_until, &mut retained))?;
    }
    let resumed = retained.iter().flatten().count();
    let mut completed = resumed;
    let mut index_reused = 0usize;
    let mut largest_index = 0usize;
    report_verified(completed);
    // Persist successful siblings even when a different read in the same batch fails.
    const BATCH: usize = 32;
    for (batch_index, batch) in checks.chunks(BATCH).enumerate() {
        let pending = batch
            .iter()
            .enumerate()
            .filter_map(|(offset, check)| {
                let index = batch_index * BATCH + offset;
                retained[index].is_none().then_some((index, check))
            })
            .collect::<Vec<_>>();
        let run = |&(index, check)| (index, verify(check));
        let results: Vec<_> = if pending.len() <= 1 || workers.current_num_threads() == 1 {
            pending.iter().map(run).collect()
        } else {
            workers.install(|| pending.par_iter().map(run).collect())
        };
        let mut saved = VerificationBatch {
            manifest: manifest.into(),
            packs: Vec::new(),
        };
        let mut failure = None;
        for (index, result) in results {
            match result {
                Ok((proof, read)) => {
                    if let Some(bytes) = read {
                        largest_index = largest_index.max(bytes);
                    } else {
                        index_reused += 1;
                    }
                    saved.packs.push((index, proof));
                }
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        if !saved.packs.is_empty() {
            if let Some(journal) = &mut verification {
                journal.save(&saved)?;
            }
            completed += saved.packs.len();
            for (index, proof) in saved.packs {
                retained[index] = Some(proof);
            }
            report_verified(completed);
        }
        if let Some(error) = failure {
            return Err(error);
        }
    }
    let retained = retained
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .ok_or("pack verification is incomplete")?;
    super::txn::progress(
        &m.run,
        format_args!(
            "verified packs={} journal={} prior indexes={} indexes read={} max index bytes={} max pack bytes={}",
            retained.len(),
            resumed,
            index_reused,
            completed - resumed - index_reused,
            largest_index,
            m.packs.iter().map(|p| p.size).max().unwrap_or_default()
        ),
    );
    Ok(Success {
        record: Record {
            schema: 1,
            repository: m.repository.clone(),
            run: m.run.clone(),
            deadline: deadline.to_string(),
            descriptor: descriptor.into(),
            manifest: manifest.into(),
            packs: m.packs.clone(),
            retained,
        },
    })
}

/// Cleanup has no workstation key. It still needs the same record and retention
/// checks as a restore before it can count a recovery point as complete.
pub(crate) fn parse_record(data: &[u8], run: &str) -> Res<Record> {
    let r: Record = serde_json::from_slice(data).map_err(|e| format!("terminal record: {e}"))?;
    if r.schema != 1 || r.repository.is_empty() || r.run != run {
        return Err("terminal identity mismatch".into());
    }
    let pack_deadline = crate::offsite::parse_rfc3339(&super::txn::pack_deadline(&r.deadline)?)
        .ok_or("invalid pack deadline")?;
    if r.packs.len() != r.retained.len()
        || r.packs.iter().zip(&r.retained).any(|(pack, proof)| {
            pack.version != proof.version
                || crate::offsite::parse_rfc3339(&proof.until)
                    .is_none_or(|until| until < pack_deadline)
        })
    {
        return Err("terminal pack retention proof is incomplete".into());
    }
    Ok(r)
}

pub fn read(publisher: &Publisher, repo: &str, run: &str) -> Res<(Record, String)> {
    read_with_lock(publisher, repo, run).map(|(record, version, _)| (record, version))
}

pub(super) fn read_with_lock(
    publisher: &Publisher,
    repo: &str,
    run: &str,
) -> Res<(Record, String, u64)> {
    let rel = format!("runs/{run}/success.json");
    let versions = publisher.list_versions(&rel)?;
    let version = versions.first().ok_or("run has no terminal version")?;
    let data = publisher.read(&rel, version)?;
    for other in versions.iter().skip(1) {
        if publisher.read(&rel, other)? != data {
            return Err("conflicting terminal versions".into());
        }
    }
    let r = parse_record(&data, run)?;
    if r.repository != repo {
        return Err("terminal identity mismatch".into());
    }
    // Ambiguous retries can produce identical versions. Prefer the longest
    // verified retention even when a newer identical version is listed first.
    let mut best = None;
    for id in versions {
        let until =
            parse_rfc3339(&publisher.retention(&rel, &id)?).ok_or("invalid terminal retention")?;
        if best.as_ref().is_none_or(|(_, t)| *t < until) {
            best = Some((id, until));
        }
    }
    let (version, actual) = best.ok_or("run has no terminal version")?;
    if actual < parse_rfc3339(&r.deadline).ok_or("invalid terminal deadline")? {
        return Err("terminal version retention is short".into());
    }
    Ok((r, version, actual))
}

pub(super) fn scrub(publisher: &Publisher, keys: &Keys, repository: &str) -> Res<()> {
    let tree =
        super::txn::previous(publisher, keys, repository)?.ok_or("no committed recovery point")?;
    let mut total = 0u64;
    for p in &tree.packs {
        let rel = format!("packs/{}.pack", p.name);
        if !publisher.matches_digest(&rel, &p.version, p.size, &p.sha256)? {
            return Err(format!("pack {} failed exact-version digest check", p.name));
        }
        publisher.read_index(p, keys)?;
        total = total
            .checked_add(p.size)
            .ok_or("scrub byte count overflow")?;
    }
    println!(
        "scrubbed {} packs, {total} bytes for {}",
        tree.packs.len(),
        tree.run
    );
    Ok(())
}

#[test]
fn prior_proof_binds_exact_version_and_extent() -> Res<()> {
    let mut p = PackRef {
        name: "p".into(),
        version: "1".into(),
        size: 100,
        sha256: "digest".into(),
    };
    let mut c = Chunk {
        id: [1; 32],
        len: 4,
        pack: "p".into(),
        offset: 10,
        sealed_len: 20,
    };
    let original = proof(&p, &[&c])?;
    assert_eq!(original, proof(&p, &[&c])?);
    p.version = "2".into();
    assert_ne!(original, proof(&p, &[&c])?);
    p.version = "1".into();
    c.offset += 1;
    assert_ne!(original, proof(&p, &[&c])?);
    Ok(())
}
