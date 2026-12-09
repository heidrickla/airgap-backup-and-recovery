use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::hash::Id;
use crate::store::ZSTD_LEVEL;
use crate::store::crypto::Keys;
use crate::util::Res;

#[derive(Clone, Serialize, Deserialize)]
pub struct PackRef {
    pub name: String,
    pub version: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Chunk {
    pub id: Id,
    pub len: u32,
    pub pack: String,
    pub offset: u64,
    pub sealed_len: u32,
}

#[derive(Clone, Serialize, Deserialize)]
pub enum Kind {
    Directory,
    File {
        size: u64,
        hash: Id,
        chunks: Vec<Chunk>,
    },
    Symlink {
        target: Vec<u8>,
    },
    Hardlink {
        first: Vec<u8>,
    },
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Entry {
    pub dataset: String,
    pub path: Vec<u8>,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub atime_sec: i64,
    pub atime_nsec: i64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub kind: Kind,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub schema: u32,
    pub repository: String,
    pub run: String,
    pub packs: Vec<PackRef>,
    pub entries: Vec<Entry>,
}

pub fn safe_path(p: &[u8]) -> bool {
    !p.contains(&0)
        && (p.is_empty()
            || p.split(|b| *b == b'/')
                .all(|c| !c.is_empty() && c != b"." && c != b".."))
}

impl Manifest {
    pub fn validate(&self) -> Res<()> {
        if self.schema != 1 || self.repository.is_empty() || self.run.is_empty() {
            return Err("unsupported tree manifest".into());
        }
        if self.entries.is_empty() {
            return Err("tree manifest is empty".into());
        }
        let packs: BTreeMap<_, _> = self.packs.iter().map(|p| (p.name.as_str(), p)).collect();
        if packs.len() != self.packs.len()
            || self
                .packs
                .iter()
                .any(|p| p.version.is_empty() || p.sha256.len() != 64 || p.size == 0)
        {
            return Err("duplicate or incomplete pack reference".into());
        }
        let mut seen = HashSet::new();
        let mut types = BTreeMap::new();
        let mut used_packs = HashSet::new();
        for e in &self.entries {
            if e.dataset.is_empty()
                || !safe_path(&e.path)
                || !seen.insert((e.dataset.clone(), e.path.clone()))
                || !(0..1_000_000_000).contains(&e.atime_nsec)
                || !(0..1_000_000_000).contains(&e.mtime_nsec)
            {
                return Err("unsafe or duplicate tree path or timestamp".into());
            }
            if !e.path.is_empty() {
                let parent = e.path.rsplitn(2, |b| *b == b'/').nth(1).unwrap_or(b"");
                if types.get(&(e.dataset.clone(), parent.to_vec())) != Some(&0u8) {
                    return Err("tree entry has no preceding directory parent".into());
                }
            }
            if e.path.is_empty() && !matches!(e.kind, Kind::Directory) {
                return Err("dataset root is not a directory".into());
            }
            let t = match &e.kind {
                Kind::Directory => 0,
                Kind::File { size, chunks, .. } => {
                    if chunks
                        .iter()
                        .try_fold(0u64, |n, c| n.checked_add(u64::from(c.len)))
                        != Some(*size)
                    {
                        return Err("file extents do not cover size".into());
                    }
                    for c in chunks {
                        used_packs.insert(c.pack.as_str());
                        let p = packs
                            .get(c.pack.as_str())
                            .ok_or("missing pack dependency")?;
                        if c.len == 0
                            || c.sealed_len < 40
                            || c.offset
                                .checked_add(u64::from(c.sealed_len))
                                .is_none_or(|end| end > p.size)
                        {
                            return Err("unsafe chunk extent".into());
                        }
                    }
                    1
                }
                Kind::Symlink { target } => {
                    if target.contains(&0) {
                        return Err("NUL in symlink".into());
                    }
                    2
                }
                Kind::Hardlink { first } => {
                    if !safe_path(first)
                        || types.get(&(e.dataset.clone(), first.clone())) != Some(&1u8)
                    {
                        return Err("hard link has no earlier regular file".into());
                    }
                    1
                }
            };
            types.insert((e.dataset.clone(), e.path.clone()), t);
        }
        if used_packs.len() != packs.len() {
            return Err("manifest has unreferenced packs".into());
        }
        Ok(())
    }

    pub fn seal(&self, keys: &Keys) -> Res<Vec<u8>> {
        self.validate()?;
        let bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        if bytes.len() > 64 << 20 {
            return Err("tree manifest exceeds 64 MiB".into());
        }
        keys.seal_compressed(
            &bytes,
            format!("airgap-tree:{}:{}", self.repository, self.run).as_bytes(),
            ZSTD_LEVEL,
        )
    }

    pub fn open(bytes: &[u8], keys: &Keys, repository: &str, run: &str) -> Res<Self> {
        let plain = keys.open_compressed(
            bytes,
            format!("airgap-tree:{repository}:{run}").as_bytes(),
            64 << 20,
        )?;
        let m: Self = serde_json::from_slice(&plain).map_err(|e| e.to_string())?;
        if m.repository != repository || m.run != run {
            return Err("tree manifest identity mismatch".into());
        }
        m.validate()?;
        Ok(m)
    }
}
