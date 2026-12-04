//! A read-only FUSE view of one snapshot: a flat directory holding each file of the snapshot
//! (`disk0.raw`, `manifest.json`, the `.vmx` and `.nvram`). Reads decrypt, decompress and
//! re-hash the chunks they touch, the same path a restore takes, through a small chunk cache.
//! Beside each `diskN.raw` the view also serves a made-up `diskN.vmdk` descriptor, so ESXi can
//! use the raw image as the parent of a linked disk (instant recovery).

use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fuser::{
    Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo,
    KernelConfig, LockOwner, MountOption, OpenAccMode, OpenFlags, ReplyAttr, ReplyData,
    ReplyDirectory, ReplyEntry, ReplyOpen, ReplyStatfs, Request, SessionACL,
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

/// Decrypted chunks with their insertion order, evicted oldest first.
#[derive(Default)]
struct Cache {
    chunks: HashMap<Id, std::sync::Arc<Vec<u8>>>,
    order: VecDeque<Id>,
}

pub struct SnapFs {
    repo: Repo,
    files: Vec<FileReader>,
    made: Vec<Made>,
    time: SystemTime,
    /// Behind a lock because the file system trait takes `&self`.
    cache: Mutex<Cache>,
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
            cache: Mutex::new(Cache::default()),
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
            ino: INodeNo(ino),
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

    fn read_range(&self, ino: u64, offset: u64, size: usize) -> Res<Vec<u8>> {
        let idx = ino.checked_sub(2).ok_or("no such file")? as usize;
        if let Some(m) = idx
            .checked_sub(self.files.len())
            .and_then(|i| self.made.get(i))
        {
            let from = (offset as usize).min(m.data.len());
            let to = from.saturating_add(size).min(m.data.len());
            return Ok(m.data[from..to].to_vec());
        }
        let f = self.files.get(idx).ok_or("no such file")?;
        // Held for the whole read, so concurrent reads never fetch one chunk twice.
        let mut guard = self.cache.lock().map_err(|_| "chunk cache lock poisoned")?;
        let Cache { chunks, order } = &mut *guard;
        f.read(offset, size, |id| {
            if let Some(d) = chunks.get(id) {
                return Ok(d.clone());
            }
            let d = std::sync::Arc::new(self.repo.read_chunk(id)?);
            if order.len() >= CACHE_CHUNKS
                && let Some(old) = order.pop_front()
            {
                chunks.remove(&old);
            }
            order.push_back(*id);
            chunks.insert(*id, d.clone());
            Ok(d)
        })
    }
}

impl Filesystem for SnapFs {
    fn init(&mut self, _req: &Request, _config: &mut KernelConfig) -> std::io::Result<()> {
        Ok(())
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        if parent.0 != ROOT {
            return reply.error(Errno::ENOENT);
        }
        let found = self
            .names()
            .find(|(_, n)| OsStr::new(n) == name)
            .map(|(ino, _)| ino);
        match found.and_then(|ino| self.attr(ino)) {
            Some(a) => reply.entry(&TTL, &a, Generation(0)),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.attr(ino.0) {
            Some(a) => reply.attr(&TTL, &a),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn open(
        &self,
        _req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        if ino.0 == ROOT || self.attr(ino.0).is_none() {
            return reply.error(Errno::ENOENT);
        }
        if flags.acc_mode() != OpenAccMode::O_RDONLY {
            return reply.error(Errno::EROFS);
        }
        // The content never changes, so the kernel keeps its cache across opens.
        reply.opened(FileHandle(0), FopenFlags::FOPEN_KEEP_CACHE);
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        if ino.0 == ROOT {
            return reply.error(Errno::EINVAL);
        }
        match self.read_range(ino.0, offset, size as usize) {
            Ok(d) => reply.data(&d),
            Err(e) => {
                log(&format!(
                    "read refused (ino {}, offset {offset}): {e}",
                    ino.0
                ));
                reply.error(Errno::EIO)
            }
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        if ino.0 != ROOT {
            return reply.error(Errno::ENOTDIR);
        }
        let mut entries: Vec<(u64, FileType, String)> = vec![
            (ROOT, FileType::Directory, ".".into()),
            (ROOT, FileType::Directory, "..".into()),
        ];
        for (ino, name) in self.names() {
            entries.push((ino, FileType::RegularFile, name.to_string()));
        }
        for (i, (ino, kind, name)) in entries.into_iter().enumerate().skip(offset as usize) {
            if reply.add(INodeNo(ino), (i + 1) as u64, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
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
pub fn options(name: &str) -> Config {
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::RO,
        MountOption::FSName(format!("airgap:{name}")),
        MountOption::Subtype("airgap".into()),
        MountOption::NoExec,
        MountOption::NoSuid,
        MountOption::NoDev,
    ];
    // allow_other: libguestfs and knfsd run as other users.
    config.acl = SessionACL::All;
    config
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
        let fs = SnapFs::new(repo, s);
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

    /// The callbacks answer a real kernel mount: lookup, getattr, open (read-only), read,
    /// readdir and statfs, through `fuser`'s session. Skipped where `/dev/fuse` is unusable.
    #[test]
    fn a_real_mount_serves_the_snapshot_read_only() {
        use std::io::{Read, Seek, SeekFrom};
        use std::os::unix::fs::MetadataExt;

        if std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/fuse")
            .is_err()
        {
            eprintln!("skipped: /dev/fuse is not usable here");
            return;
        }
        let t = TempDir::new("fusemount");
        let mut repo = small_repo(&t);
        let disk = disk_like(43, 2 * 1024 * 1024 + 77);
        let s = backup(&mut repo, "vm", "20261116-070000", &[("disk0.raw", &disk)]);
        let at = t.0.join("mnt");
        std::fs::create_dir(&at).unwrap();
        let mut config = options("test");
        config.acl = SessionACL::Owner;
        let session = match fuser::Session::new(SnapFs::new(repo, s), &at, &config) {
            Ok(s) => s.spawn().unwrap(),
            Err(e) => {
                eprintln!("skipped: cannot mount here: {e}");
                return;
            }
        };

        let mut names: Vec<String> = std::fs::read_dir(&at)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["disk0.raw", "disk0.vmdk"]);

        let raw = at.join("disk0.raw");
        let md = std::fs::metadata(&raw).unwrap();
        assert_eq!(md.len(), disk.len() as u64);
        assert_eq!(md.mode() & 0o777, 0o444);
        assert!(std::fs::metadata(at.join("absent")).is_err());

        let mut f = std::fs::File::open(&raw).unwrap();
        let mut whole = Vec::new();
        f.read_to_end(&mut whole).unwrap();
        assert_eq!(whole, disk);
        f.seek(SeekFrom::Start(1_000_003)).unwrap();
        let mut some = vec![0u8; 70_000];
        f.read_exact(&mut some).unwrap();
        assert_eq!(some, &disk[1_000_003..1_070_003]);
        drop(f);

        let rw = std::fs::OpenOptions::new().write(true).open(&raw);
        assert_eq!(rw.unwrap_err().raw_os_error(), Some(libc::EROFS));

        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        let c = std::ffi::CString::new(at.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::statvfs(c.as_ptr(), &mut st) }, 0);
        assert_eq!(st.f_blocks as usize, disk.len().div_ceil(4096) + 1);
        assert_eq!(st.f_files, 3);

        // Dropping the session unmounts and waits for the serving thread.
        drop(session);
        assert!(std::fs::read_dir(&at).unwrap().next().is_none());
    }
}
