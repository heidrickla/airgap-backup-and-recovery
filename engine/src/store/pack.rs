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
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use super::PackInfo;
use super::crypto::{Keys, random, to_hex};
use crate::hash::Id;
use crate::util::Res;

pub const MAGIC: &[u8; 8] = b"AGSTPK01";
pub const END: &[u8; 8] = b"AGSTEND1";
const FOOTER: usize = 8 + 4 + 8;
const ENTRY: usize = 32 + 8 + 4 + 4;
const MAX_INDEX_BYTES: usize = 16 << 20;
const MAX_ENTRIES: usize = (MAX_INDEX_BYTES - super::crypto::NONCE - super::crypto::TAG) / ENTRY;

pub const fn index_bytes(entries: usize) -> usize {
    entries * ENTRY + super::crypto::NONCE + super::crypto::TAG
}

/// New repositories and workstation plans share a target. Existing plans keep their value.
pub const fn default_pack_target() -> u64 {
    crate::repository::DEFAULT_PACK_BYTES
}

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
    local: Option<LocalWrite>,
    out: BufWriter<fs::File>,
    pos: u64,
    entries: Vec<PackEntry>,
    limit: u64,
}

struct LocalWrite {
    path: PathBuf,
    root: fs::File,
    tmp: fs::File,
}

impl PackWriter {
    pub fn on_file(name: String, file: fs::File) -> Res<Self> {
        let mut out = BufWriter::with_capacity(1 << 20, file);
        out.write_all(MAGIC).map_err(|e| e.to_string())?;
        Ok(Self {
            name,
            local: None,
            out,
            pos: MAGIC.len() as u64,
            entries: Vec::new(),
            limit: u64::MAX,
        })
    }

    /// A new pack in `tmp/`, limited to the measured usable bytes on its volume.
    pub fn create(root: &Path, limit: u64) -> Res<Self> {
        let name = to_hex(&random::<16>());
        let directory = super::pool::directory(root)?;
        let tmp = super::pool::child_directory(&directory, Path::new("tmp"))?;
        let path = super::pool::fd_path(&tmp).join(format!("{name}.pack"));
        let f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| format!("create {}: {e}", path.display()))?;
        let mut writer = Self::on_file(name, f)?;
        writer.limit = limit;
        writer.local = Some(LocalWrite {
            path: root.into(),
            root: directory,
            tmp,
        });
        Ok(writer)
    }

    pub fn append(&mut self, id: Id, plain_len: u32, sealed: &[u8]) -> Res<()> {
        if !self.has_room_for(1) {
            return Err("pack index would exceed 16 MiB".into());
        }
        let sealed_len = u32::try_from(sealed.len()).map_err(|_| "sealed chunk exceeds 4 GiB")?;
        if !self.fits(u64::from(sealed_len), 1) {
            return Err("sealed pack would exceed its volume budget".into());
        }
        self.out
            .write_all(sealed)
            .map_err(|e| format!("write pack {}: {e}", self.name))?;
        let entry = PackEntry {
            id,
            offset: self.pos,
            sealed_len,
            plain_len,
        };
        self.entries.push(entry);
        self.pos += u64::from(sealed_len);
        Ok(())
    }

    /// Tiny chunks can exhaust the reader's index limit before reaching the byte target.
    pub fn full(&self, target: u64) -> bool {
        self.pos >= target || !self.has_room_for(1)
    }

    pub(super) fn has_room_for(&self, entries: usize) -> bool {
        entries <= MAX_ENTRIES.saturating_sub(self.count())
    }

    fn sealed_size(data_end: u64, payload: u64, entries: usize) -> Option<u64> {
        if entries > MAX_ENTRIES {
            return None;
        }
        data_end
            .checked_add(payload)?
            .checked_add(index_bytes(entries) as u64 + FOOTER as u64)
    }

    pub(super) fn initial_size(payload: u64, entries: usize) -> Res<u64> {
        Self::sealed_size(MAGIC.len() as u64, payload, entries)
            .ok_or_else(|| "sealed pack size exceeds the format limit".into())
    }

    pub(super) fn fits(&self, payload: u64, entries: usize) -> bool {
        self.count()
            .checked_add(entries)
            .and_then(|count| Self::sealed_size(self.pos, payload, count))
            .is_some_and(|size| size <= self.limit)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn last_entry(&self) -> Option<PackEntry> {
        self.entries.last().copied()
    }

    pub fn count(&self) -> usize {
        self.entries.len()
    }

    /// Writes the shared wire format into the provided file and syncs it.
    pub fn seal(mut self, keys: &Keys) -> Res<(String, fs::File, Vec<PackEntry>, u64)> {
        let expected = Self::sealed_size(self.pos, 0, self.count())
            .filter(|bytes| *bytes <= self.limit)
            .ok_or("sealed pack would exceed its volume budget")?;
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
        let bytes = f.metadata().map_err(|e| e.to_string())?.len();
        if bytes != expected {
            return Err(format!(
                "pack {} wrote {bytes} bytes, expected {expected}",
                self.name
            ));
        }
        Ok((self.name, f, self.entries, bytes))
    }

    /// Writes the index and footer, syncs, and renames the pack into `packs/`.
    pub fn finish(mut self, keys: &Keys) -> Res<PackInfo> {
        let local = self.local.take().ok_or("pack has no local path")?;
        let (name, file, entries, bytes) = self.seal(keys)?;
        drop(file);
        let packs = super::pool::child_directory(&local.root, Path::new("packs"))?;
        let shard = super::pool::ensure_directory(&packs, Path::new(&name[..2]))?;
        let leaf = format!("{name}.pack");
        super::pool::rename_new(&local.tmp, Path::new(&leaf), &shard, Path::new(&leaf))?;
        packs
            .sync_all()
            .map_err(|e| format!("sync packs directory: {e}"))?;
        Ok(PackInfo {
            path: pack_path(&local.path, &name),
            name,
            entries,
            bytes,
        })
    }

    pub fn abandon(mut self) {
        if let Some(local) = self.local.take() {
            let name = format!("{}.pack", self.name);
            drop(self);
            let _ = fs::remove_file(super::pool::fd_path(&local.tmp).join(name));
        }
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
#[cfg(test)]
pub fn read_index(path: &Path, name: &str, keys: &Keys) -> Res<(Vec<PackEntry>, u64)> {
    read_index_checked(path, name, keys).map_err(|e| e.text().to_string())
}

/// `read_index`, telling an unreadable file from a damaged one.
#[cfg(test)]
fn read_index_checked(
    path: &Path,
    name: &str,
    keys: &Keys,
) -> Result<(Vec<PackEntry>, u64), PackError> {
    let io = |e: std::io::Error| PackError::Io(format!("pack {name}: {e}"));
    let mut f = open_regular(path).map_err(io)?;
    read_index_from(&mut f, name, keys)
}

pub fn read_index_from(
    f: &mut (impl Read + Seek),
    name: &str,
    keys: &Keys,
) -> Result<(Vec<PackEntry>, u64), PackError> {
    let io = |e: std::io::Error| PackError::Io(format!("pack {name}: {e}"));
    let bad = |m: String| PackError::Content(m);
    let len = f.seek(SeekFrom::End(0)).map_err(io)?;
    if len < (MAGIC.len() + FOOTER) as u64 {
        return Err(bad(format!("pack {name} is truncated")));
    }
    f.seek(SeekFrom::Start(0)).map_err(io)?;
    let mut magic = [0; 8];
    f.read_exact(&mut magic).map_err(io)?;
    if &magic != MAGIC {
        return Err(bad(format!("pack {name} has wrong magic")));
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
    if ilen > MAX_INDEX_BYTES as u64 {
        return Err(bad(format!("pack {name}: index exceeds 16 MiB")));
    }
    if off
        .checked_add(ilen)
        .and_then(|x| x.checked_add(FOOTER as u64))
        != Some(len)
    {
        return Err(bad(format!(
            "pack {name}: footer does not match the file size"
        )));
    }
    f.seek(SeekFrom::Start(off)).map_err(io)?;
    let mut sealed = vec![0; ilen as usize];
    f.read_exact(&mut sealed).map_err(io)?;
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
        if e.offset < MAGIC.len() as u64
            || e.offset
                .checked_add(u64::from(e.sealed_len))
                .is_none_or(|end| end > off)
        {
            return Err(bad(format!(
                "pack {name}: an entry points outside the data"
            )));
        }
    }
    Ok((entries, len))
}

fn open_regular(path: &Path) -> std::io::Result<fs::File> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular pack"));
    }
    Ok(file)
}

pub fn read_at(path: &Path, offset: u64, len: usize) -> Res<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let f = open_regular(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut buf = vec![0u8; len];
    f.read_exact_at(&mut buf, offset)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(buf)
}
