//! A read-only FUSE view of one snapshot: a flat directory holding each file of the snapshot
//! (`disk0.raw`, `manifest.json`, the `.vmx` and `.nvram`). Reads decrypt, decompress and
//! re-hash the chunks they touch, the same path a restore takes, through a small chunk cache.
//! Beside each `diskN.raw` the view also serves a made-up `diskN.vmdk` descriptor, so ESXi can
//! use the raw image as the parent of a linked disk (instant recovery).

use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fuser::{
    FileAttr, FileType, Filesystem, KernelConfig, MountOption, ReplyAttr, ReplyData,
    ReplyDirectory, ReplyEntry, ReplyOpen, ReplyStatfs, Request,
};

use crate::hash::Id;
use crate::store::Repo;
use crate::store::snapshot::{FileEntry, Snapshot};
use crate::util::{Res, log};

const TTL: Duration = Duration::from_secs(3600);
const ROOT: u64 = 1;
/// Decrypted chunks kept for sequential and nearby reads (about 64 MiB at 1 MiB chunks).
const CACHE_CHUNKS: usize = 64;

/// Byte-range reads of one file of a snapshot.
pub struct FileReader {
    pub entry: FileEntry,
    /// Start offset of each chunk, plus the file size at the end.
    starts: Vec<u64>,
}

impl FileReader {
    pub fn new(entry: FileEntry) -> Self {
        let mut starts = Vec::with_capacity(entry.chunks.len() + 1);
        let mut o = 0u64;
        for (_, len) in &entry.chunks {
            starts.push(o);
            o += u64::from(*len);
        }
        starts.push(o);
        FileReader { entry, starts }
    }

    pub fn size(&self) -> u64 {
        *self.starts.last().unwrap_or(&0)
    }

    /// Reads up to `size` bytes at `offset` (short at end of file).
    pub fn read(
        &self,
        offset: u64,
        size: usize,
        mut chunk: impl FnMut(&Id) -> Res<std::sync::Arc<Vec<u8>>>,
    ) -> Res<Vec<u8>> {
        let end = (offset + size as u64).min(self.size());
        let mut out = Vec::with_capacity(end.saturating_sub(offset) as usize);
        if offset >= end {
            return Ok(out);
        }
        // The chunk holding `offset`: the last start <= offset.
        let mut i = self.starts.partition_point(|s| *s <= offset) - 1;
        let mut pos = offset;
        while pos < end {
            let (id, len) = &self.entry.chunks[i];
            let data = chunk(id)?;
            if data.len() != *len as usize {
                return Err(format!(
                    "chunk {i} is {} bytes, the manifest says {len}",
                    data.len()
                ));
            }
            let from = (pos - self.starts[i]) as usize;
            let to = ((end - self.starts[i]) as usize).min(data.len());
            out.extend_from_slice(&data[from..to]);
            pos = self.starts[i] + to as u64;
            i += 1;
        }
        Ok(out)
    }
}

/// A file the view makes up instead of reading it from the store.
struct Made {
    name: String,
    data: Vec<u8>,
}

/// The descriptor ESXi needs to open `<part>.raw` as a flat disk. The extent is relative: ESXi
/// will not open an extent on another datastore than its descriptor's. `ddb.deletable` is
/// already false because ESXi writes it into a parent when it links a child to it, and this
/// view is read-only.
pub fn parent_descriptor(part: &str, size: u64, controller: &str) -> String {
    crate::bootcheck::descriptor(&format!("{part}.raw"), size, controller)
        + "ddb.deletable = \"false\"\n"
}

/// A made-up `diskN.vmdk` for every `diskN.raw` the snapshot has no descriptor for.
fn made_files(files: &[FileReader], controller: &str) -> Vec<Made> {
    files
        .iter()
        .filter_map(|f| {
            let part = f.entry.name.strip_suffix(".raw")?;
            let name = format!("{part}.vmdk");
            (!files.iter().any(|g| g.entry.name == name)).then(|| Made {
                data: parent_descriptor(part, f.size(), controller).into_bytes(),
                name,
            })
        })
        .collect()
}

pub struct SnapFs {
    repo: Repo,
    files: Vec<FileReader>,
    made: Vec<Made>,
    time: SystemTime,
    cache: HashMap<Id, std::sync::Arc<Vec<u8>>>,
    order: VecDeque<Id>,
}

impl SnapFs {
    pub fn new(repo: Repo, snap: Snapshot) -> Self {
        let time = UNIX_EPOCH + Duration::from_secs(crate::util::unix_now());
        let controller = crate::bootcheck::hardware(&snap.meta)
            .map(|h| h.controller)
            .unwrap_or_default();
        let files: Vec<FileReader> = snap.files.into_iter().map(FileReader::new).collect();
        SnapFs {
            repo,
            made: made_files(&files, &controller),
            files,
            time,
            cache: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    /// Every file name with its inode: the snapshot's files from 2, then the made-up ones.
    fn names(&self) -> impl Iterator<Item = (u64, &str)> {
        let stored = self.files.iter().map(|f| f.entry.name.as_str());
        let made = self.made.iter().map(|m| m.name.as_str());
        stored
            .chain(made)
            .enumerate()
            .map(|(i, name)| (i as u64 + 2, name))
    }

    fn size_of(&self, ino: u64) -> Option<u64> {
        let i = ino.checked_sub(2)? as usize;
        match self.files.get(i) {
            Some(f) => Some(f.size()),
            None => self
                .made
                .get(i - self.files.len())
                .map(|m| m.data.len() as u64),
        }
    }

    fn attr(&self, ino: u64) -> Option<FileAttr> {
        let (kind, size, perm, nlink) = if ino == ROOT {
            (FileType::Directory, 0, 0o555, 2)
        } else {
            (FileType::RegularFile, self.size_of(ino)?, 0o444, 1)
        };
        Some(FileAttr {
            ino,
            size,
            blocks: size.div_ceil(512),
            atime: self.time,
            mtime: self.time,
            ctime: self.time,
            crtime: self.time,
            kind,
            perm,
            nlink,
            uid: 0,
            gid: 0,
            rdev: 0,
            blksize: 1 << 20,
            flags: 0,
        })
    }

    fn read_range(&mut self, ino: u64, offset: u64, size: usize) -> Res<Vec<u8>> {
        let idx = ino.checked_sub(2).ok_or("no such file")? as usize;
        if let Some(m) = idx
            .checked_sub(self.files.len())
            .and_then(|i| self.made.get(i))
        {
            let from = (offset as usize).min(m.data.len());
            let to = from.saturating_add(size).min(m.data.len());
            return Ok(m.data[from..to].to_vec());
        }
        let SnapFs {
            repo,
            files,
            cache,
            order,
            ..
        } = self;
        let f = files.get(idx).ok_or("no such file")?;
        f.read(offset, size, |id| {
            if let Some(d) = cache.get(id) {
                return Ok(d.clone());
            }
            let d = std::sync::Arc::new(repo.read_chunk(id)?);
            if order.len() >= CACHE_CHUNKS
                && let Some(old) = order.pop_front()
            {
                cache.remove(&old);
            }
            order.push_back(*id);
            cache.insert(*id, d.clone());
            Ok(d)
        })
    }
}

impl Filesystem for SnapFs {
    fn init(&mut self, _req: &Request<'_>, _config: &mut KernelConfig) -> Result<(), libc::c_int> {
        Ok(())
    }

    fn lookup(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        if parent != ROOT {
            return reply.error(libc::ENOENT);
        }
        let found = self
            .names()
            .find(|(_, n)| OsStr::new(n) == name)
            .map(|(ino, _)| ino);
        match found.and_then(|ino| self.attr(ino)) {
            Some(a) => reply.entry(&TTL, &a, 0),
            None => reply.error(libc::ENOENT),
        }
    }

    fn getattr(&mut self, _req: &Request<'_>, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        match self.attr(ino) {
            Some(a) => reply.attr(&TTL, &a),
            None => reply.error(libc::ENOENT),
        }
    }

    fn open(&mut self, _req: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        if ino == ROOT || self.attr(ino).is_none() {
            return reply.error(libc::ENOENT);
        }
        if flags & libc::O_ACCMODE != libc::O_RDONLY {
            return reply.error(libc::EROFS);
        }
        // FOPEN_KEEP_CACHE: the content never changes.
        reply.opened(0, 1 << 1);
    }

    fn read(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        if ino == ROOT || offset < 0 {
            return reply.error(libc::EINVAL);
        }
        match self.read_range(ino, offset as u64, size as usize) {
            Ok(d) => reply.data(&d),
            Err(e) => {
                log(&format!("read refused (ino {ino}, offset {offset}): {e}"));
                reply.error(libc::EIO)
            }
        }
    }

    fn readdir(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        if ino != ROOT {
            return reply.error(libc::ENOTDIR);
        }
        let mut entries: Vec<(u64, FileType, String)> = vec![
            (ROOT, FileType::Directory, ".".into()),
            (ROOT, FileType::Directory, "..".into()),
        ];
        for (ino, name) in self.names() {
            entries.push((ino, FileType::RegularFile, name.to_string()));
        }
        for (i, (ino, kind, name)) in entries.into_iter().enumerate().skip(offset as usize) {
            if reply.add(ino, (i + 1) as i64, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn statfs(&mut self, _req: &Request<'_>, _ino: u64, reply: ReplyStatfs) {
        let total: u64 = self.files.iter().map(FileReader::size).sum();
        reply.statfs(
            total.div_ceil(4096),
            0,
            0,
            (self.files.len() + self.made.len()) as u64 + 1,
            0,
            4096,
            255,
            4096,
        );
    }
}

/// Mount options: read-only, visible to root's other tools (libguestfs, knfsd).
pub fn options(name: &str) -> Vec<MountOption> {
    vec![
        MountOption::RO,
        MountOption::FSName(format!("airgap:{name}")),
        MountOption::Subtype("airgap".into()),
        MountOption::AllowOther,
        MountOption::NoExec,
        MountOption::NoSuid,
        MountOption::NoDev,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::pseudo_random;
    use crate::store::tests::{backup, disk_like, small_repo};
    use crate::testdir::TempDir;

    /// The mount's read path returns the bytes a restore returns, for reads of every alignment.
    #[test]
    fn the_mount_reads_the_same_bytes_as_a_restore() {
        let t = TempDir::new("fuse");
        let mut repo = small_repo(&t);
        let disk = disk_like(40, 3 * 1024 * 1024 + 123);
        let s = backup(&mut repo, "vm", "20261116-070000", &[("disk0.raw", &disk)]);
        let mut restored = Vec::new();
        repo.restore_file(&s.files[0], &mut restored).unwrap();
        assert_eq!(restored, disk);
        let mut fs = SnapFs::new(repo, s);
        assert_eq!(fs.attr(2).unwrap().size, disk.len() as u64);
        // Sequential 128 KiB reads, as the kernel issues them.
        let mut whole = Vec::new();
        let mut off = 0u64;
        loop {
            let d = fs.read_range(2, off, 128 * 1024).unwrap();
            if d.is_empty() {
                break;
            }
            off += d.len() as u64;
            whole.extend_from_slice(&d);
        }
        assert_eq!(whole, restored);
        // Random reads that straddle chunk boundaries.
        let r = pseudo_random(41, 400);
        for w in r.chunks(8).take(50) {
            let o = u64::from_le_bytes(w.try_into().unwrap()) % disk.len() as u64;
            let n = 1 + (o as usize % 70_000);
            let d = fs.read_range(2, o, n).unwrap();
            let e = (o as usize + n).min(disk.len());
            assert_eq!(d, &restored[o as usize..e], "offset {o} len {n}");
        }
        assert!(
            fs.read_range(2, disk.len() as u64 + 5, 10)
                .unwrap()
                .is_empty()
        );
    }

    /// Beside each raw disk the view serves a descriptor ESXi can link a child to: the extent
    /// is relative (ESXi refuses one on another datastore) and `ddb.deletable` is already false
    /// (ESXi writes it into a parent otherwise, and the view is read-only).
    #[test]
    fn each_raw_disk_has_a_parent_descriptor() {
        let t = TempDir::new("fusedesc");
        let mut repo = small_repo(&t);
        let disk = disk_like(42, 2 * 1024 * 1024);
        let s = backup(&mut repo, "vm", "20261116-070000", &[("disk0.raw", &disk)]);
        let fs = SnapFs::new(repo, s);
        let (ino, _) = fs.names().find(|(_, n)| *n == "disk0.vmdk").unwrap();
        let mut fs = fs;
        let size = fs.attr(ino).unwrap().size as usize;
        let text = String::from_utf8(fs.read_range(ino, 0, size + 10).unwrap()).unwrap();
        let sectors = disk.len() / 512;
        assert!(
            text.contains(&format!("RW {sectors} VMFS \"disk0.raw\"")),
            "{text}"
        );
        assert!(!text.contains("/vmfs/"), "{text}");
        assert!(text.contains("ddb.deletable = \"false\""), "{text}");
        assert_eq!(fs.read_range(ino, 5, 3).unwrap(), &text.as_bytes()[5..8]);
        // The raw disk still reads, and nothing past the made-up files exists.
        assert_eq!(fs.attr(2).unwrap().size, disk.len() as u64);
        assert!(fs.attr(ino + 1).is_none());
        assert_eq!(fs.names().count(), 2);
    }
}
