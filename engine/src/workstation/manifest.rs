use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Cursor, Read, Write};

use serde::{Deserialize, Serialize};

use crate::hash::Id;
use crate::store::ZSTD_LEVEL;
use crate::store::crypto::Keys;
use crate::util::Res;

const MAGIC: [u8; 8] = *b"AGTREE02";
const FRAME_SIZE: usize = 4 << 20;
const LEGACY_LIMIT: usize = 16 << 20;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackRef {
    pub name: String,
    pub version: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chunk {
    pub id: Id,
    pub len: u32,
    pub pack: String,
    pub offset: u64,
    pub sealed_len: u32,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub xattrs: Vec<super::xattrs::Attribute>,
    pub kind: Kind,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema: u32,
    pub repository: String,
    pub run: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) sources: Option<super::zfs::Sources>,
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
        let mut types = HashMap::with_capacity(self.entries.len());
        let mut used_packs = HashSet::new();
        for e in &self.entries {
            let path = (e.dataset.as_str(), e.path.as_slice());
            if e.dataset.is_empty()
                || !safe_path(&e.path)
                || types.contains_key(&path)
                || !(0..1_000_000_000).contains(&e.atime_nsec)
                || !(0..1_000_000_000).contains(&e.mtime_nsec)
                || !super::xattrs::valid(&e.xattrs)
            {
                return Err("unsafe or duplicate tree path or timestamp".into());
            }
            if !e.path.is_empty() {
                let parent = e.path.rsplitn(2, |b| *b == b'/').nth(1).unwrap_or(b"");
                if types.get(&(path.0, parent)) != Some(&0u8) {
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
                    if !safe_path(first) || types.get(&(path.0, first.as_slice())) != Some(&1u8) {
                        return Err("hard link has no earlier regular file".into());
                    }
                    1
                }
            };
            types.insert(path, t);
        }
        if used_packs.len() != packs.len() {
            return Err("manifest has unreferenced packs".into());
        }
        Ok(())
    }

    pub fn write(&self, keys: &Keys, mut out: impl Write) -> Res<()> {
        self.validate()?;
        out.write_all(&MAGIC).map_err(|e| e.to_string())?;
        let mut writer = FrameWriter {
            out,
            keys,
            binding: binding(&self.repository, &self.run),
            index: 0,
            pending: Vec::with_capacity(FRAME_SIZE),
        };
        serde_json::to_writer(&mut writer, self).map_err(|e| e.to_string())?;
        writer.finish().map_err(|e| e.to_string())
    }

    pub fn read(mut input: impl Read, keys: &Keys, repository: &str, run: &str) -> Res<Self> {
        let mut header = [0; MAGIC.len()];
        input.read_exact(&mut header).map_err(|e| e.to_string())?;
        let m: Self = if header == MAGIC {
            let reader = FrameReader {
                input,
                keys,
                binding: binding(repository, run),
                index: 0,
                pending: Cursor::new(Vec::new()),
                done: false,
            };
            // The parser asks for one byte at a time.
            serde_json::from_reader(io::BufReader::with_capacity(64 << 10, reader))
                .map_err(|e| e.to_string())?
        } else {
            let mut sealed = header.to_vec();
            input
                .take((LEGACY_LIMIT + 1 - header.len()) as u64)
                .read_to_end(&mut sealed)
                .map_err(|e| e.to_string())?;
            if sealed.len() > LEGACY_LIMIT {
                return Err("legacy tree manifest exceeds 16 MiB".into());
            }
            let plain = keys.open_compressed(
                &sealed,
                format!("airgap-tree:{repository}:{run}").as_bytes(),
                64 << 20,
            )?;
            serde_json::from_slice(&plain).map_err(|e| e.to_string())?
        };
        if m.repository != repository || m.run != run {
            return Err("tree manifest identity mismatch".into());
        }
        m.validate()?;
        Ok(m)
    }
}

fn binding(repository: &str, run: &str) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    for part in [repository, run] {
        hash.update(&(part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    *hash.finalize().as_bytes()
}

fn frame_aad(binding: &[u8; 32], index: u64) -> [u8; 48] {
    let mut aad = [0; 48];
    aad[..8].copy_from_slice(&MAGIC);
    aad[8..40].copy_from_slice(binding);
    aad[40..].copy_from_slice(&index.to_be_bytes());
    aad
}

struct FrameWriter<'a, W> {
    out: W,
    keys: &'a Keys,
    binding: [u8; 32],
    index: u64,
    pending: Vec<u8>,
}

impl<W: Write> FrameWriter<'_, W> {
    fn write_frame(&mut self) -> io::Result<()> {
        let data = self
            .keys
            .seal_compressed(
                &self.pending,
                &frame_aad(&self.binding, self.index),
                ZSTD_LEVEL,
            )
            .map_err(io::Error::other)?;
        self.out.write_all(&(data.len() as u32).to_be_bytes())?;
        self.out.write_all(&data)?;
        self.index += 1;
        self.pending.clear();
        Ok(())
    }

    fn finish(mut self) -> io::Result<()> {
        if !self.pending.is_empty() {
            self.write_frame()?;
        }
        // An authenticated empty frame establishes the end of this manifest.
        self.write_frame()?;
        self.out.flush()
    }
}

impl<W: Write> Write for FrameWriter<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.pending.len() == FRAME_SIZE {
            self.write_frame()?;
        }
        let take = bytes.len().min(FRAME_SIZE - self.pending.len());
        self.pending.extend_from_slice(&bytes[..take]);
        Ok(take)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

struct FrameReader<'a, R> {
    input: R,
    keys: &'a Keys,
    binding: [u8; 32],
    index: u64,
    pending: Cursor<Vec<u8>>,
    done: bool,
}

impl<R: Read> Read for FrameReader<'_, R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.done || out.is_empty() {
            return Ok(0);
        }
        if self.pending.position() == self.pending.get_ref().len() as u64 {
            let mut len = [0; 4];
            self.input.read_exact(&mut len)?;
            let len = u32::from_be_bytes(len) as usize;
            if !(40..=zstd::zstd_safe::compress_bound(FRAME_SIZE) + 40).contains(&len) {
                return Err(io::Error::other("invalid tree manifest frame length"));
            }
            let mut data = vec![0; len];
            self.input.read_exact(&mut data)?;
            let plain = self
                .keys
                .open_compressed(&data, &frame_aad(&self.binding, self.index), FRAME_SIZE)
                .map_err(io::Error::other)?;
            self.index += 1;
            if plain.is_empty() {
                if self.input.read(&mut [0])? != 0 {
                    return Err(io::Error::other("trailing bytes after tree manifest"));
                }
                self.done = true;
                return Ok(0);
            }
            self.pending = Cursor::new(plain);
        }
        self.pending.read(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(count: u64) -> Manifest {
        fixture_in(count, "af".repeat(16))
    }

    fn fixture_in(count: u64, pack: String) -> Manifest {
        let len = 4_u32 << 20;
        let sealed_len = len + 40;
        let root = Entry {
            dataset: "fixture".into(),
            path: Vec::new(),
            uid: 0,
            gid: 0,
            mode: 0o755,
            atime_sec: 0,
            atime_nsec: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
            xattrs: vec![],
            kind: Kind::Directory,
        };
        let chunks = (0..count)
            .map(|index| Chunk {
                id: *blake3::hash(&index.to_le_bytes()).as_bytes(),
                len,
                pack: pack.clone(),
                offset: index * u64::from(sealed_len),
                sealed_len,
            })
            .collect();
        let file = Entry {
            path: b"synthetic-volume".to_vec(),
            kind: Kind::File {
                size: count * u64::from(len),
                hash: [0; 32],
                chunks,
            },
            ..root.clone()
        };
        Manifest {
            schema: 1,
            repository: "fixture".into(),
            run: "scale".into(),
            sources: None,
            packs: vec![PackRef {
                name: pack,
                version: "version".into(),
                sha256: "0".repeat(64),
                size: count * u64::from(sealed_len),
            }],
            entries: vec![root, file],
        }
    }

    #[test]
    fn manifests_larger_than_the_single_object_limit_round_trip() {
        // Long pack names reach the size of a 1.3 TB workstation's manifest with fewer chunks.
        let manifest = fixture_in(70_000, "af".repeat(512));
        let keys = Keys::new(&[42; 32]);
        let scratch = crate::testdir::TempDir::new("workstation-manifest");
        let mut object = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(scratch.join("manifest"))
            .unwrap();
        manifest.write(&keys, &mut object).unwrap();
        use std::io::Seek;
        object.rewind().unwrap();
        let opened = Manifest::read(object, &keys, "fixture", "scale").unwrap();
        assert!(opened == manifest);
        let plain_bytes = serde_json::to_vec(&opened).unwrap().len();
        assert!(plain_bytes > 64 << 20);
    }

    #[test]
    fn frames_refuse_wrong_identity_truncation_and_trailing_data() {
        let manifest = fixture(1);
        let keys = Keys::new(&[42; 32]);
        let mut object = Vec::new();
        manifest.write(&keys, &mut object).unwrap();
        assert!(Manifest::read(object.as_slice(), &keys, "fixture", "other").is_err());
        assert!(Manifest::read(&object[..object.len() - 1], &keys, "fixture", "scale").is_err());
        object.push(0);
        assert!(Manifest::read(object.as_slice(), &keys, "fixture", "scale").is_err());
    }

    #[test]
    fn legacy_sealed_manifests_still_open() {
        let manifest = fixture(1);
        let keys = Keys::new(&[42; 32]);
        let bytes = serde_json::to_vec(&manifest).unwrap();
        let object = keys
            .seal_compressed(&bytes, b"airgap-tree:fixture:scale", ZSTD_LEVEL)
            .unwrap();
        assert!(Manifest::read(object.as_slice(), &keys, "fixture", "scale").unwrap() == manifest);
    }
}
