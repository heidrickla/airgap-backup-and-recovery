//! Pack files.
//!
//! ```text
//! magic "AGSTPK01"
//! sealed chunk, sealed chunk, ...           each: nonce(24) || ciphertext+tag
//! sealed index                              entries of id(32) offset(u64) sealed_len(u32) plain_len(u32)
//! footer: index_offset(u64) index_len(u32) "AGSTEND1"
//! ```
//!
//! The index is sealed with `airgap-pack-index:<pack name>` as associated data, so an index
//! cannot be moved to another pack. Integers are little-endian.

use std::fs;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use super::PackInfo;
use super::crypto::{Keys, random, to_hex};
use crate::hash::Id;
use crate::util::Res;

pub const MAGIC: &[u8; 8] = b"AGSTPK01";
pub const END: &[u8; 8] = b"AGSTEND1";
const FOOTER: usize = 8 + 4 + 8;
const ENTRY: usize = 32 + 8 + 4 + 4;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PackEntry {
    pub id: Id,
    pub offset: u64,
    pub sealed_len: u32,
    pub plain_len: u32,
}

pub fn index_aad(name: &str) -> Vec<u8> {
    format!("airgap-pack-index:{name}").into_bytes()
}

pub fn pack_path(root: &Path, name: &str) -> PathBuf {
    root.join("packs")
        .join(&name[..2])
        .join(format!("{name}.pack"))
}

pub struct PackWriter {
    name: String,
    tmp: PathBuf,
    out: BufWriter<fs::File>,
    pos: u64,
    entries: Vec<PackEntry>,
}

impl PackWriter {
    /// A new pack in `tmp/`. The caller has checked the space (`Space::require`).
    pub fn create(root: &Path) -> Res<Self> {
        let name = to_hex(&random::<16>());
        let dir = root.join("tmp");
        fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
        let tmp = dir.join(format!("{name}.pack"));
        let f = fs::File::create(&tmp).map_err(|e| format!("create {}: {e}", tmp.display()))?;
        let mut out = BufWriter::with_capacity(1 << 20, f);
        out.write_all(MAGIC).map_err(|e| e.to_string())?;
        Ok(PackWriter {
            name,
            tmp,
            out,
            pos: MAGIC.len() as u64,
            entries: Vec::new(),
        })
    }

    pub fn append(&mut self, id: Id, plain_len: u32, sealed: &[u8]) -> Res<()> {
        self.out
            .write_all(sealed)
            .map_err(|e| format!("write pack {}: {e}", self.name))?;
        self.entries.push(PackEntry {
            id,
            offset: self.pos,
            sealed_len: sealed.len() as u32,
            plain_len,
        });
        self.pos += sealed.len() as u64;
        Ok(())
    }

    pub fn bytes(&self) -> u64 {
        self.pos
    }

    pub fn count(&self) -> usize {
        self.entries.len()
    }

    /// Writes the index and footer, syncs, and renames the pack into `packs/`.
    pub fn finish(mut self, keys: &Keys, root: &Path) -> Res<PackInfo> {
        let mut idx = Vec::with_capacity(self.entries.len() * ENTRY);
        for e in &self.entries {
            idx.extend_from_slice(&e.id);
            idx.extend_from_slice(&e.offset.to_le_bytes());
            idx.extend_from_slice(&e.sealed_len.to_le_bytes());
            idx.extend_from_slice(&e.plain_len.to_le_bytes());
        }
        let sealed = keys.seal(&idx, &index_aad(&self.name));
        let w =
            |out: &mut BufWriter<fs::File>, b: &[u8]| out.write_all(b).map_err(|e| e.to_string());
        w(&mut self.out, &sealed)?;
        w(&mut self.out, &self.pos.to_le_bytes())?;
        w(&mut self.out, &(sealed.len() as u32).to_le_bytes())?;
        w(&mut self.out, END)?;
        let f = self.out.into_inner().map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| format!("sync pack: {e}"))?;
        let bytes = f.metadata().map(|m| m.len()).unwrap_or(0);
        drop(f);
        let dst = pack_path(root, &self.name);
        if let Some(d) = dst.parent() {
            fs::create_dir_all(d).map_err(|e| format!("mkdir {}: {e}", d.display()))?;
        }
        fs::rename(&self.tmp, &dst).map_err(|e| format!("rename pack: {e}"))?;
        if let Some(d) = dst.parent()
            && let Ok(dir) = fs::File::open(d)
        {
            let _ = dir.sync_all();
        }
        Ok(PackInfo {
            name: self.name,
            path: dst,
            entries: self.entries,
            bytes,
        })
    }

    pub fn abandon(self) {
        let tmp = self.tmp.clone();
        drop(self);
        let _ = fs::remove_file(tmp);
    }
}

/// Why a pack's index could not be read: the file could not be read (`Io`, perhaps passing), or
/// what was read is not a whole, authentic pack (`Content`, permanent: the pack is quarantined).
#[derive(Debug, Clone, PartialEq)]
pub enum PackError {
    Io(String),
    Content(String),
}

impl PackError {
    pub fn text(&self) -> &str {
        match self {
            PackError::Io(e) | PackError::Content(e) => e,
        }
    }
}

/// The pack's entries and its size, from its sealed index.
pub fn read_index(path: &Path, name: &str, keys: &Keys) -> Res<(Vec<PackEntry>, u64)> {
    read_index_checked(path, name, keys).map_err(|e| e.text().to_string())
}

/// `read_index`, telling an unreadable file from a damaged one.
pub fn read_index_checked(
    path: &Path,
    name: &str,
    keys: &Keys,
) -> Result<(Vec<PackEntry>, u64), PackError> {
    let io = |e: std::io::Error| PackError::Io(format!("pack {name}: {e}"));
    let bad = |m: String| PackError::Content(m);
    let mut f = fs::File::open(path).map_err(io)?;
    let len = f.metadata().map_err(io)?.len();
    if len < (MAGIC.len() + FOOTER) as u64 {
        return Err(bad(format!("pack {name} is truncated")));
    }
    let mut foot = [0u8; FOOTER];
    f.seek(SeekFrom::Start(len - FOOTER as u64))
        .and_then(|_| f.read_exact(&mut foot))
        .map_err(io)?;
    if &foot[12..20] != END {
        return Err(bad(format!("pack {name} has no footer")));
    }
    let off = u64::from_le_bytes(foot[0..8].try_into().expect("8 bytes"));
    let ilen = u32::from_le_bytes(foot[8..12].try_into().expect("4 bytes")) as u64;
    if off
        .checked_add(ilen)
        .and_then(|x| x.checked_add(FOOTER as u64))
        != Some(len)
    {
        return Err(bad(format!(
            "pack {name}: footer does not match the file size"
        )));
    }
    let sealed = read_at(path, off, ilen as usize).map_err(PackError::Io)?;
    let idx = keys
        .open(&sealed, &index_aad(name))
        .map_err(|e| bad(format!("pack {name} index: {e}")))?;
    if idx.len() % ENTRY != 0 {
        return Err(bad(format!("pack {name}: index has a partial entry")));
    }
    let entries = idx
        .as_chunks::<ENTRY>()
        .0
        .iter()
        .map(|e| PackEntry {
            id: e[0..32].try_into().expect("32 bytes"),
            offset: u64::from_le_bytes(e[32..40].try_into().expect("8 bytes")),
            sealed_len: u32::from_le_bytes(e[40..44].try_into().expect("4 bytes")),
            plain_len: u32::from_le_bytes(e[44..48].try_into().expect("4 bytes")),
        })
        .collect::<Vec<_>>();
    for e in &entries {
        if e.offset < MAGIC.len() as u64 || e.offset + u64::from(e.sealed_len) > off {
            return Err(bad(format!(
                "pack {name}: an entry points outside the data"
            )));
        }
    }
    Ok((entries, len))
}

pub fn read_at(path: &Path, offset: u64, len: usize) -> Res<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let f = fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut buf = vec![0u8; len];
    f.read_exact_at(&mut buf, offset)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(buf)
}
