use std::collections::BTreeMap;
use std::io::{self, Read};

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use super::b2::{Publisher, Retained, Verified};
use super::manifest::{Chunk, Kind, Manifest, PackRef};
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
    publisher.ensure_retention(&rel, &object.version, &record.deadline)?;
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

pub struct Evidence<'a> {
    pub descriptor: &'a Verified,
    pub manifest: &'a Verified,
    pub packs: &'a BTreeMap<String, PackRef>,
}

pub fn build(
    publisher: &Publisher,
    m: &Manifest,
    keys: &Keys,
    deadline: &str,
    evidence: Evidence<'_>,
    workers: &rayon::ThreadPool,
    mut pack_verified: impl FnMut(),
) -> Res<Success> {
    let Evidence {
        descriptor,
        manifest,
        packs,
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
    let mut needed: BTreeMap<&str, Vec<&Chunk>> = BTreeMap::new();
    for e in &m.entries {
        if let Kind::File { chunks, .. } = &e.kind {
            for chunk in chunks {
                needed.entry(&chunk.pack).or_default().push(chunk);
            }
        }
    }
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
    let verify = |(p, chunks): &(&PackRef, Vec<&Chunk>)| -> Res<(PackRef, Retained)> {
        let rel = format!("packs/{}.pack", p.name);
        let verified = publisher.verify_existing(&rel, p, &pack_deadline)?;
        let entries = publisher.read_index(p, keys)?;
        let index: BTreeMap<_, _> = entries.into_iter().map(|e| (e.id, e)).collect();
        for c in chunks {
            let entry = index
                .get(&c.id)
                .ok_or("chunk absent from authenticated pack index")?;
            if entry.offset != c.offset
                || entry.sealed_len != c.sealed_len
                || entry.plain_len != c.len
            {
                return Err("manifest extent differs from authenticated pack index".into());
            }
        }
        Ok((verified.pack_ref(p.name.clone()), verified.retained()))
    };

    let mut actual_refs = Vec::with_capacity(checks.len());
    let mut retained = Vec::with_capacity(checks.len());
    // Exact-version checks are independent. Only the ordered results reach the commit record.
    for batch in checks.chunks(32) {
        let verified: Res<Vec<_>> = if batch.len() == 1 || workers.current_num_threads() == 1 {
            batch.iter().map(verify).collect()
        } else {
            workers.install(|| batch.par_iter().map(verify).collect())
        };
        for (pack, retention) in verified? {
            actual_refs.push(pack);
            retained.push(retention);
            pack_verified();
        }
    }
    Ok(Success {
        record: Record {
            schema: 1,
            repository: m.repository.clone(),
            run: m.run.clone(),
            deadline: deadline.to_string(),
            descriptor: descriptor.into(),
            manifest: manifest.into(),
            packs: actual_refs,
            retained,
        },
    })
}

pub fn read(publisher: &Publisher, repo: &str, run: &str) -> Res<(Record, String)> {
    let rel = format!("runs/{run}/success.json");
    let versions = publisher.list_versions(&rel)?;
    let version = versions.first().ok_or("run has no terminal version")?;
    let data = publisher.read(&rel, version)?;
    for other in versions.iter().skip(1) {
        if publisher.read(&rel, other)? != data {
            return Err("conflicting terminal versions".into());
        }
    }
    let r: Record = serde_json::from_slice(&data).map_err(|e| format!("terminal record: {e}"))?;
    if r.schema != 1 || r.repository != repo || r.run != run {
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
    let actual = publisher.retention(&rel, version)?;
    if crate::offsite::parse_rfc3339(&actual).ok_or("invalid terminal retention")?
        < crate::offsite::parse_rfc3339(&r.deadline).ok_or("invalid terminal deadline")?
    {
        return Err("terminal version retention is short".into());
    }
    Ok((r, version.clone()))
}
