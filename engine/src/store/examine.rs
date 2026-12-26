//! Reads packs whole to learn which of their chunks can be restored from.

use super::{Id, Repo, authenticate_chunk, crypto::Keys, pack::PackEntry};
use crate::util::Res;
use std::{
    collections::HashSet,
    fs::File,
    io::{self, Read},
    os::unix::fs::MetadataExt,
};

const GAP: u64 = 64 << 10;

/// The bytes of a pack, front to back. Each chunk is checked as it passes, so the checked bytes
/// are the very ones that a copy sends or hashes.
pub(crate) struct Reading<'a> {
    keys: &'a Keys,
    file: File,
    entries: Vec<PackEntry>,
    next: usize,
    at: u64,
    buffer: Vec<u8>,
    used: usize,
    damaged: Vec<Id>,
}

impl Reading<'_> {
    fn fill(&mut self) -> io::Result<()> {
        self.used = 0;
        self.buffer.clear();
        match self.entries.get(self.next) {
            Some(entry) if entry.offset == self.at => {
                self.buffer.resize(entry.sealed_len as usize, 0);
                self.file.read_exact(&mut self.buffer)?;
                if authenticate_chunk(self.keys, &entry.id, entry.plain_len, &self.buffer).is_err()
                {
                    self.damaged.push(entry.id);
                }
                self.next += 1;
            }
            next => {
                // What is not a chunk: the start, the index and the end of the file.
                let gap = next.map_or(GAP, |entry| entry.offset.saturating_sub(self.at).min(GAP));
                (&self.file).take(gap).read_to_end(&mut self.buffer)?;
            }
        }
        self.at += self.buffer.len() as u64;
        Ok(())
    }

    /// The chunks that cannot be restored from, once everything was read.
    pub fn damaged(mut self) -> Vec<Id> {
        let unread = self.entries.drain(..).skip(self.next);
        self.damaged.extend(unread.map(|entry| entry.id));
        self.damaged
    }
}

impl Read for Reading<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.used == self.buffer.len() {
            self.fill()?;
        }
        let count = out.len().min(self.buffer.len() - self.used);
        out[..count].copy_from_slice(&self.buffer[self.used..self.used + count]);
        self.used += count;
        Ok(count)
    }
}

impl Repo {
    pub(crate) fn reading(&self, pack: usize, file: File) -> Reading<'_> {
        let mut entries = self.packs[pack].entries.clone();
        entries.sort_unstable_by_key(|entry| entry.offset);
        Reading {
            keys: &self.keys,
            file,
            entries,
            next: 0,
            at: 0,
            buffer: Vec::new(),
            used: 0,
            damaged: Vec::new(),
        }
    }

    /// Reads a pack from its disk and names the chunks that cannot be restored from.
    pub(crate) fn damaged(&self, pack: usize) -> Res<Vec<Id>> {
        let path = &self.packs[pack].path;
        let failed = |e: io::Error| format!("read {}: {e}", path.display());
        let file = self.open_pack(path)?;
        crate::proxyproto::drop_cache(&file);
        let mut reading = self.reading(pack, file);
        io::copy(&mut reading, &mut io::sink()).map_err(failed)?;
        Ok(reading.damaged())
    }

    /// The size and the time of the last change of a pack.
    pub(crate) fn stamp(&self, pack: usize) -> Res<(u64, i64, i64)> {
        let file = self.open_pack(&self.packs[pack].path)?;
        let meta = file.metadata().map_err(|e| e.to_string())?;
        Ok((meta.len(), meta.mtime(), meta.mtime_nsec()))
    }

    /// Stops using these chunks of a pack. Another pack that has one takes its place.
    pub(crate) fn forget(&mut self, pack: usize, chunks: &[Id]) {
        let chunks: HashSet<&Id> = chunks.iter().collect();
        for id in chunks {
            if let Some(others) = self.copies.get_mut(id) {
                others.retain(|loc| loc.pack != pack);
            }
            if self.index.get(id).is_some_and(|loc| loc.pack == pack) {
                let other = self.copies.get_mut(id).and_then(Vec::pop);
                match other {
                    Some(loc) => self.index.insert(*id, loc),
                    None => self.index.remove(id),
                };
            }
        }
    }
}
