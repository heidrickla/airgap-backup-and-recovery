//! The files of a backed-up server: the list kept beside its bundle, and what a person gets
//! back out of it. A bundle holds one tar archive per filesystem, in the order its descriptor
//! names them, and the list says where in the bundle every file starts.

use super::{
    HashInput,
    members::{Archive, Kind, Member, Members},
};
use crate::{
    native_point::{BUNDLE, INDEX, ServerCapture},
    store::{
        self, Repo,
        snapshot::{FileEntry, Snapshot},
    },
    util::{self, Res},
};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs::{DirBuilder, File, OpenOptions},
    io::{self, BufRead, BufReader, BufWriter, Read, Seek, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, OpenOptionsExt},
    },
    path::{Component, Path, PathBuf},
    process::{Child, Command, Stdio},
};

const MAGIC: &[u8] = b"AIRGAP-FILES-1\n";
const END: u8 = 0xff;
/// Names and link targets longer than this do not exist on Linux.
const TEXT: u32 = 1 << 20;
const ENTRIES: usize = 5000;
const TAR: &str = "/usr/bin/tar";

fn io_text(e: io::Error) -> String {
    e.to_string()
}

/// Passes a bundle through while hashing it and writing down its files.
pub(super) struct Indexing<R> {
    input: HashInput<R>,
    members: Members,
    list: zstd::Encoder<'static, BufWriter<File>>,
}

impl<R: Read> Indexing<R> {
    /// The list of a large server does not fit in memory, so it waits in a nameless file.
    pub(super) fn new(input: R, scratch: &Path) -> Res<Self> {
        // On a new backup server this backup can be the first thing the engine ever writes.
        let file = std::fs::create_dir_all(scratch)
            .and_then(|()| {
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .mode(0o600)
                    .custom_flags(libc::O_TMPFILE)
                    .open(scratch)
            })
            .map_err(|e| format!("make a working file in {}: {e}", scratch.display()))?;
        let mut list = zstd::Encoder::new(BufWriter::new(file), 3).map_err(io_text)?;
        list.write_all(MAGIC).map_err(io_text)?;
        Ok(Self {
            input: HashInput {
                input,
                hash: blake3::Hasher::new(),
            },
            members: Members::default(),
            list,
        })
    }

    /// The bundle's hash, its list ready to read, and how many archives it holds.
    pub(super) fn finish(mut self) -> Res<(String, File, usize)> {
        let archives = self.members.finish()?;
        let mut end = vec![END];
        end.extend((archives.len() as u32).to_le_bytes());
        for a in &archives {
            for n in [a.offset, a.length, a.members] {
                end.extend(n.to_le_bytes());
            }
        }
        self.list.write_all(&end).map_err(io_text)?;
        let mut file = self
            .list
            .finish()
            .and_then(|out| out.into_inner().map_err(io::IntoInnerError::into_error))
            .map_err(io_text)?;
        file.rewind().map_err(io_text)?;
        Ok((
            self.input.hash.finalize().to_hex().to_string(),
            file,
            archives.len(),
        ))
    }
}

impl<R: Read> Read for Indexing<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.input.read(buf)?;
        let list = &mut self.list;
        self.members
            .feed(&buf[..n], &mut |member| {
                put(list, &member)
                    .map_err(|e| crate::space::explain(Path::new("the list of files"), "write", &e))
            })
            .map_err(io::Error::other)?;
        Ok(n)
    }
}

fn put(out: &mut impl Write, m: &Member) -> io::Result<()> {
    let mut record = vec![match m.kind {
        Kind::File => 0,
        Kind::Hard => 1,
        Kind::Symbolic => 2,
        Kind::Folder => 3,
        Kind::Other => 4,
    }];
    record.extend((m.archive as u32).to_le_bytes());
    for n in [m.offset, m.length, m.size, m.modified as u64] {
        record.extend(n.to_le_bytes());
    }
    for text in [&m.path, &m.link] {
        record.extend((text.len() as u32).to_le_bytes());
        record.extend(text);
    }
    out.write_all(&record)
}

/// Part of a stored file, every chunk authenticated as it is read.
struct Part<'a> {
    repo: &'a Repo,
    file: &'a FileEntry,
    next: usize,
    chunk: io::Cursor<Vec<u8>>,
    left: u64,
}

impl<'a> Part<'a> {
    fn new(repo: &'a Repo, file: &'a FileEntry, offset: u64, length: u64) -> Res<Self> {
        if offset.checked_add(length).is_none_or(|end| end > file.size) {
            return Err("The list of files does not match its backup".into());
        }
        let mut start = 0;
        let mut next = 0;
        while let Some((_, len)) = file.chunks.get(next)
            && start + u64::from(*len) <= offset
        {
            start += u64::from(*len);
            next += 1;
        }
        let mut part = Self {
            repo,
            file,
            next,
            chunk: io::Cursor::default(),
            left: length,
        };
        if length != 0 {
            part.load()?;
            part.chunk.set_position(offset - start);
        }
        Ok(part)
    }

    fn load(&mut self) -> Res<()> {
        let (id, len) = self
            .file
            .chunks
            .get(self.next)
            .ok_or("The stored data ends too early")?;
        let data = self.repo.read_chunk(id)?;
        if data.len() != *len as usize {
            return Err("A stored piece has the wrong length".into());
        }
        self.next += 1;
        self.chunk = io::Cursor::new(data);
        Ok(())
    }
}

impl Read for Part<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 || buf.is_empty() {
            return Ok(0);
        }
        let mut n = 0;
        while n == 0 {
            if self.chunk.position() == self.chunk.get_ref().len() as u64 {
                self.load().map_err(io::Error::other)?;
            }
            let want = buf.len().min(self.left.min(usize::MAX as u64) as usize);
            n = self.chunk.read(&mut buf[..want])?;
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// A server's recovery point, opened.
struct Opened<'a> {
    repo: &'a Repo,
    server: ServerCapture,
    snapshot: Snapshot,
}

impl<'a> Opened<'a> {
    fn new(repo: &'a Repo, name: &str) -> Res<Self> {
        if store::snapshot::split_name(name).is_none() {
            return Err("Invalid recovery point".into());
        }
        let snapshot = repo.load_snapshot(name)?;
        let point = super::point(&snapshot).filter(|p| p.snapshot == name);
        let server = point
            .and_then(|p| p.workload.server)
            .ok_or("This recovery point is not a backup of a Linux server's files")?;
        Ok(Self {
            repo,
            server,
            snapshot,
        })
    }

    fn file(&self, name: &str) -> &FileEntry {
        self.snapshot
            .file(name)
            .expect("point() checked both files")
    }

    /// Calls `each` for every file in the backup, then returns where the archives are.
    fn members(&self, mut each: impl FnMut(Member)) -> Res<Vec<Archive>> {
        const BAD: &str = "The list of files in this backup is damaged";
        let index = self.file(INDEX);
        let part = Part::new(self.repo, index, 0, index.size)?;
        let mut input =
            BufReader::with_capacity(1 << 20, zstd::Decoder::new(part).map_err(io_text)?);
        let mut magic = [0; MAGIC.len()];
        input.read_exact(&mut magic).map_err(io_text)?;
        if magic != MAGIC {
            return Err(BAD.into());
        }
        let number = |input: &mut dyn Read| -> Res<u64> {
            let mut n = [0; 8];
            input.read_exact(&mut n).map_err(io_text)?;
            Ok(u64::from_le_bytes(n))
        };
        let short = |input: &mut dyn Read| -> Res<u32> {
            let mut n = [0; 4];
            input.read_exact(&mut n).map_err(io_text)?;
            Ok(u32::from_le_bytes(n))
        };
        let archives = self.server.filesystems.len();
        loop {
            let mut kind = [0];
            input.read_exact(&mut kind).map_err(io_text)?;
            let kind = match kind[0] {
                0 => Kind::File,
                1 => Kind::Hard,
                2 => Kind::Symbolic,
                3 => Kind::Folder,
                4 => Kind::Other,
                END => break,
                _ => return Err(BAD.into()),
            };
            let archive = short(&mut input)? as usize;
            let (offset, length) = (number(&mut input)?, number(&mut input)?);
            let (size, modified) = (number(&mut input)?, number(&mut input)? as i64);
            let mut text = || -> Res<Vec<u8>> {
                let length = short(&mut input)?;
                if length > TEXT {
                    return Err(BAD.into());
                }
                let mut text = vec![0; length as usize];
                input.read_exact(&mut text).map_err(io_text)?;
                Ok(text)
            };
            let (path, link) = (text()?, text()?);
            if archive >= archives {
                return Err(BAD.into());
            }
            each(Member {
                archive,
                kind,
                path,
                link,
                size,
                modified,
                offset,
                length,
            });
        }
        if short(&mut input)? as usize != archives {
            return Err(BAD.into());
        }
        (0..archives)
            .map(|_| {
                Ok(Archive {
                    offset: number(&mut input)?,
                    length: number(&mut input)?,
                    members: number(&mut input)?,
                })
            })
            .collect()
    }

    /// The filesystem a path on the server was on, and the path inside it.
    fn owner(&self, path: &str) -> (usize, String) {
        let (archive, mount) = self
            .server
            .filesystems
            .iter()
            .enumerate()
            .map(|(i, f)| (i, f.mount.as_str()))
            .filter(|(_, mount)| inside(path, mount))
            .max_by_key(|(_, mount)| mount.len())
            .expect("the first filesystem is always /");
        (
            archive,
            path[mount.trim_end_matches('/').len()..]
                .trim_start_matches('/')
                .to_owned(),
        )
    }
}

fn inside(path: &str, folder: &str) -> bool {
    folder == "/"
        || path
            .strip_prefix(folder)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// An absolute path as a person types it, with nothing in it that could climb.
fn absolute(path: &str) -> Res<String> {
    let trimmed = path.trim_end_matches('/');
    if !path.starts_with('/')
        || trimmed
            .split('/')
            .skip(1)
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err("Give the full path as it was on the server, starting with /".into());
    }
    Ok(if trimmed.is_empty() { "/" } else { trimmed }.to_owned())
}

/// The same fields the Console's file browser reads for the disk of a virtual machine.
#[derive(Debug, PartialEq, Serialize)]
pub struct Entry {
    pub name: String,
    /// d folder, f file, l symbolic link, o anything else.
    pub kind: char,
    pub size: u64,
    pub mtime: i64,
    pub target: Option<String>,
    /// The name has bytes that are not text, so it cannot be asked for by name.
    pub lossy: bool,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct Listing {
    pub path: String,
    pub entries: Vec<Entry>,
    pub truncated: bool,
}

fn entry(name: &[u8], m: &Member) -> Entry {
    Entry {
        lossy: std::str::from_utf8(name).is_err(),
        name: String::from_utf8_lossy(name).into_owned(),
        kind: match m.kind {
            Kind::File | Kind::Hard => 'f',
            Kind::Symbolic => 'l',
            Kind::Folder => 'd',
            Kind::Other => 'o',
        },
        size: m.size,
        mtime: m.modified,
        target: (m.kind == Kind::Symbolic).then(|| String::from_utf8_lossy(&m.link).into_owned()),
    }
}

fn list(repo: &Repo, name: &str, folder: &str) -> Res<Listing> {
    let opened = Opened::new(repo, name)?;
    let folder = absolute(folder)?;
    let (archive, within) = opened.owner(&folder);
    // Filesystems mounted below this folder: right in it, or further down in a folder that the
    // backup may not hold, such as one on a temporary filesystem.
    let mut mounts = BTreeMap::new();
    for (i, f) in opened.server.filesystems.iter().enumerate() {
        if f.mount == folder || !inside(&f.mount, &folder) {
            continue;
        }
        let rest = f.mount[folder.trim_end_matches('/').len()..].trim_start_matches('/');
        let (first, more) = rest
            .split_once('/')
            .map_or((rest, false), |(a, _)| (a, true));
        let direct = mounts.entry(first.as_bytes().to_vec()).or_insert(None);
        if !more {
            *direct = Some(i);
        }
    }
    let mut found = within.is_empty() || !mounts.is_empty();
    let mut entries: BTreeMap<Vec<u8>, Entry> = BTreeMap::new();
    let mut truncated = false;
    let mut links = BTreeMap::new();
    opened.members(|m| {
        if m.archive == archive && m.path == within.as_bytes() {
            found |= m.kind == Kind::Folder;
        }
        let parent = m.path.iter().rposition(|b| *b == b'/');
        let base = &m.path[parent.map_or(0, |i| i + 1)..];
        let here = m.archive == archive
            && !m.path.is_empty()
            && &m.path[..parent.unwrap_or(0)] == within.as_bytes()
            && !matches!(mounts.get(base), Some(Some(_)));
        let mounted = (m.path.is_empty() && m.archive != archive)
            .then(|| mounts.iter().find(|(_, i)| **i == Some(m.archive)))
            .flatten()
            .map(|(name, _)| name.clone());
        let name = match (here, mounted) {
            (true, _) => base.to_vec(),
            (_, Some(name)) => name,
            _ => return,
        };
        if m.kind == Kind::Hard {
            links.insert(name.clone(), m.link.clone());
        }
        entries.insert(name.clone(), entry(&name, &m));
        if entries.len() > ENTRIES {
            truncated = true;
            if let Some((last, _)) = entries.pop_last() {
                links.remove(&last);
            }
        }
    })?;
    if !found {
        return Err("That folder is not in this backup".into());
    }
    for name in mounts.keys() {
        entries.entry(name.clone()).or_insert_with(|| Entry {
            name: String::from_utf8_lossy(name).into_owned(),
            kind: 'd',
            size: 0,
            mtime: 0,
            target: None,
            lossy: false,
        });
    }
    // A further name of a file is stored without the file's size.
    if !links.is_empty() {
        let mut sizes: BTreeMap<Vec<u8>, u64> =
            links.values().map(|target| (target.clone(), 0)).collect();
        opened.members(|m| {
            if m.archive == archive
                && m.kind == Kind::File
                && let Some(size) = sizes.get_mut(&m.path)
            {
                *size = m.size;
            }
        })?;
        for (name, target) in &links {
            if let Some(entry) = entries.get_mut(name) {
                entry.size = sizes[target];
            }
        }
    }
    let mut entries: Vec<_> = entries.into_values().collect();
    entries.sort_by(|a, b| (a.kind != 'd', &a.name).cmp(&(b.kind != 'd', &b.name)));
    Ok(Listing {
        path: folder,
        entries,
        truncated,
    })
}

/// What GNU tar complained about.
#[derive(Default)]
struct Complaints {
    first: Vec<String>,
    /// Attributes that the disk or this system would not take. tar calls that a success.
    lost: u64,
}

/// Reads tar's complaints to the end, so tar never blocks on them, and keeps a few.
fn complaints(child: &mut Child) -> std::thread::JoinHandle<Complaints> {
    let errors = child.stderr.take().expect("piped");
    std::thread::spawn(move || {
        let mut said = Complaints::default();
        let mut errors = BufReader::new(errors);
        loop {
            let mut line = Vec::new();
            match errors.by_ref().take(8192).read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => return said,
                Ok(_) => {}
            }
            let line = String::from_utf8_lossy(&line);
            said.lost += u64::from(line.contains(": Cannot set '"));
            if said.first.len() < 3 {
                said.first
                    .push(line.trim_end().replace(char::is_control, " "));
            }
        }
    })
}

/// Runs tar on part of the bundle.
fn extract(input: &mut dyn Read, command: &mut Command, stdout: Stdio) -> Res<Complaints> {
    let mut child = command
        .env_clear()
        .env("LC_ALL", "C")
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::piped())
        .stdout(stdout)
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("start {TAR}: {e}"))?;
    let errors = complaints(&mut child);
    let mut pipe = child.stdin.take().expect("piped");
    let mut buf = vec![0; 1 << 20];
    let sent = loop {
        match input.read(&mut buf) {
            Ok(0) => break Ok(()),
            // tar stops reading only when it has failed, and then it says why itself.
            Ok(n) => {
                if pipe.write_all(&buf[..n]).is_err() {
                    break Ok(());
                }
            }
            Err(e) => break Err(format!("read the backup: {e}")),
        }
    };
    if sent.is_err() {
        let _ = child.kill();
    }
    drop(pipe);
    let status = child.wait().map_err(io_text)?;
    let errors = errors.join().unwrap_or_default();
    sent?;
    if status.success() {
        Ok(errors)
    } else {
        Err(format!(
            "tar could not write everything: {}",
            errors.first.join("; ")
        ))
    }
}

#[derive(Debug, PartialEq, Serialize)]
pub struct Fetched {
    pub name: String,
    pub size: u64,
}

fn fetch(repo: &Repo, name: &str, path: &str, limit: u64, output: &Path) -> Res<Fetched> {
    let opened = Opened::new(repo, name)?;
    let path = absolute(path)?;
    let (archive, within) = opened.owner(&path);
    let find = |wanted: &[u8]| -> Res<Option<Member>> {
        let mut found = None;
        opened.members(|m| {
            if m.archive == archive && m.path == wanted {
                found = Some(m);
            }
        })?;
        Ok(found)
    };
    let mut member = find(within.as_bytes())?.ok_or("That file is not in this backup")?;
    if member.kind == Kind::Hard {
        member = find(&member.link)?.ok_or("That file is not in this backup")?;
    }
    match member.kind {
        Kind::File => {}
        Kind::Folder => return Err("That is a folder. Open it and choose a file in it.".into()),
        Kind::Symbolic => {
            return Err(format!(
                "That is a link to {}. Choose that file instead.",
                String::from_utf8_lossy(&member.link)
            ));
        }
        _ => {
            return Err("That is not a file with contents, so there is nothing to download".into());
        }
    }
    if member.size > limit {
        return Err(format!(
            "That file is {} GB, too large to download here. Restore the whole backup to a folder instead.",
            util::gb(member.size)
        ));
    }
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(output)
        .map_err(|e| format!("{}: {e}", output.display()))?;
    let result = (|| {
        // One member and the two empty blocks that end an archive are an archive of their own.
        let mut input = Part::new(repo, opened.file(BUNDLE), member.offset, member.length)?
            .chain(&[0; 1024][..]);
        let out = file.try_clone().map_err(io_text)?;
        extract(
            &mut input,
            Command::new(TAR).args(["--extract", "--to-stdout", "--file=-"]),
            out.into(),
        )?;
        file.sync_all().map_err(io_text)?;
        if file.metadata().map_err(io_text)?.len() != member.size {
            return Err("The file came back with the wrong size".into());
        }
        Ok(())
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(output);
        return Err(e);
    }
    Ok(Fetched {
        name: path.rsplit('/').next().unwrap_or_default().to_owned(),
        size: member.size,
    })
}

/// A folder opened without following a link in any part of its path.
fn folder(path: &Path) -> Res<File> {
    let mut dir = open_dir(Path::new("/"))?;
    for part in path.components().skip(1) {
        let Component::Normal(name) = part else {
            return Err("Give the full path of a folder, starting with /".into());
        };
        dir = open_dir(&at(&dir, name))
            .map_err(|_| format!("{} is not a folder, or is a link", path.display()))?;
    }
    Ok(dir)
}

fn open_dir(path: &Path) -> Res<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(io_text)
}

fn at(dir: &File, name: impl AsRef<Path>) -> PathBuf {
    use std::os::fd::AsRawFd;
    PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(name)
}

fn make_dir(path: &Path, mode: u32) -> io::Result<()> {
    DirBuilder::new().mode(mode).create(path)
}

/// Whether `dir` is one of `stores` or below one. The same folder can have several paths, and an
/// open store goes by the number of its descriptor, so the folders themselves are compared.
fn in_a_store(dir: &File, stores: &[PathBuf]) -> Res<bool> {
    use std::os::unix::fs::MetadataExt;
    let identity = |m: std::fs::Metadata| (m.dev(), m.ino());
    let stores = stores
        .iter()
        .map(|store| std::fs::metadata(store).map(identity))
        .collect::<io::Result<Vec<_>>>()
        .map_err(|e| format!("Cannot check where the backups are: {e}"))?;
    let mut dir = dir.try_clone().map_err(io_text)?;
    let mut here = identity(dir.metadata().map_err(io_text)?);
    loop {
        if stores.contains(&here) {
            return Ok(true);
        }
        let above = open_dir(&at(&dir, ".."))?;
        let next = identity(above.metadata().map_err(io_text)?);
        // Only the top folder is its own parent.
        if next == here {
            return Ok(false);
        }
        (dir, here) = (above, next);
    }
}

/// Checks the chosen folder and opens it, making it when it is not there yet.
fn destination(path: &Path, stores: &[PathBuf]) -> Res<File> {
    const SYSTEM: &[&str] = &[
        "/bin",
        "/boot",
        "/dev",
        "/etc",
        "/lib",
        "/lib32",
        "/lib64",
        "/proc",
        "/run",
        "/sbin",
        "/sys",
        "/usr",
        "/var/cache",
        "/var/lib",
        "/var/log",
        "/var/spool",
    ];
    let shape = "Give the full path of a new or empty folder on the backup server, starting with /";
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(shape.into());
    };
    if !path.is_absolute()
        || path.as_os_str().as_bytes().iter().any(u8::is_ascii_control)
        || path
            .components()
            .skip(1)
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(shape.into());
    }
    if SYSTEM.iter().any(|dir| path.starts_with(dir)) {
        return Err("Choose a folder outside the backup server's own system folders, for example /srv/restore".into());
    }
    let parent = folder(parent).map_err(|_| {
        format!(
            "{} does not exist, or is a link. Choose a folder inside one that exists.",
            parent.display()
        )
    })?;
    let apart = |dir: &File| match in_a_store(dir, stores)? {
        true => Err("Choose a folder outside the one that holds the backups".to_owned()),
        false => Ok(()),
    };
    apart(&parent)?;
    let made = match make_dir(&at(&parent, name), 0o700) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
        Err(e) => return Err(format!("make {}: {e}", path.display())),
    };
    let dir = open_dir(&at(&parent, name)).map_err(|_| shape.to_owned())?;
    // A folder that was there already can be the store itself.
    apart(&dir)?;
    let empty = || match std::fs::read_dir(at(&dir, "")).map_err(io_text)?.next() {
        None => Ok(()),
        Some(_) => Err(format!(
            "{} is not empty. Choose a new or empty folder.",
            path.display()
        )),
    };
    empty()?;
    if !make_private(&dir).unwrap_or(false) {
        if made {
            let _ = std::fs::remove_dir(at(&parent, name));
        }
        return Err(format!(
            "Airgap cannot keep other users out of {}: its disk does not let Airgap set who may open a folder. Choose a folder on one of the backup server's own disks.",
            path.display()
        ));
    }
    // Whoever could write to it until now may have been quicker.
    empty()?;
    Ok(dir)
}

/// What comes back keeps its owners and rights, set-user-ID programs included. So only the user
/// that restores, root, may reach it until someone decides otherwise. False if the filesystem
/// took the change without keeping it.
fn make_private(dir: &File) -> io::Result<bool> {
    use std::os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, PermissionsExt, fchown},
    };
    // SAFETY: neither call takes arguments or can fail.
    let (user, group) = unsafe { (libc::geteuid(), libc::getegid()) };
    fchown(dir, Some(user), Some(group))?;
    // The default list would also be passed on to every restored file.
    for list in [c"system.posix_acl_access", c"system.posix_acl_default"] {
        // SAFETY: an open descriptor and a C string.
        if unsafe { libc::fremovexattr(dir.as_raw_fd(), list.as_ptr()) } != 0 {
            let e = io::Error::last_os_error();
            if !matches!(e.raw_os_error(), Some(libc::ENODATA | libc::ENOTSUP)) {
                return Err(e);
            }
        }
    }
    dir.set_permissions(PermissionsExt::from_mode(0o700))?;
    let now = dir.metadata()?;
    Ok(now.uid() == user && now.mode() & 0o777 == 0o700)
}

/// Moves a finished filesystem to where it was mounted, inside the restored tree. The names on
/// the way were chosen by the server, so each is one step down: never up, never through a link.
fn mount_into(tree: &File, mount: &str, part: &Path) -> Res<()> {
    let names = Path::new(mount)
        .components()
        .skip(1)
        .map(|step| match step {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>();
    let Some((name, parents)) = names.as_deref().and_then(<[_]>::split_last) else {
        return Err("it was mounted at an impossible place".into());
    };
    let mut dir = tree.try_clone().map_err(io_text)?;
    for part in parents {
        let next = at(&dir, part);
        match make_dir(&next, 0o755) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.to_string()),
        }
        dir = open_dir(&next)?;
    }
    let place = at(&dir, name);
    match std::fs::remove_dir(&place) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        // Files the server had underneath the mount were hidden there and stay apart here.
        Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => {
            let aside = at(&dir, format!("{name}.under-mount"));
            if aside.symlink_metadata().is_ok() {
                return Err(format!("{name}.under-mount is already there"));
            }
            std::fs::rename(&place, aside).map_err(io_text)?;
        }
        Err(e) => return Err(e.to_string()),
    }
    std::fs::rename(part, &place).map_err(io_text)
}

#[derive(Debug, Serialize)]
pub struct Restored {
    pub files: u64,
    pub bytes: u64,
    /// What is not where or as it was on the server, a sentence each.
    pub apart: Vec<String>,
}

fn restore_tree(repo: &Repo, name: &str, path: &Path) -> Res<Restored> {
    let opened = Opened::new(repo, name)?;
    let archives = opened.members(|_| {})?;
    let bytes: u64 = archives.iter().map(|a| a.length).sum();
    let dir = destination(path, &repo.roots())?;
    let free = crate::space::free_bytes(&at(&dir, ""))?;
    let need = bytes + bytes / 20 + (256 << 20);
    if free < need {
        return Err(format!(
            "Not enough room in {}: it has {} GB free and this backup needs about {} GB. Choose a folder on a larger disk.",
            path.display(),
            util::gb(free),
            util::gb(need)
        ));
    }
    let mut apart = Vec::new();
    for (i, (filesystem, archive)) in opened.server.filesystems.iter().zip(&archives).enumerate() {
        // Each filesystem is unpacked into a folder nobody has written to, then moved into
        // place. A link that one of them carries can therefore never redirect the next.
        let part = at(
            &dir,
            if i == 0 {
                "files".into()
            } else {
                format!("part-{i}")
            },
        );
        make_dir(&part, 0o700).map_err(io_text)?;
        let mut input = Part::new(repo, opened.file(BUNDLE), archive.offset, archive.length)?;
        let said = extract(
            &mut input,
            Command::new(TAR)
                .args([
                    "--extract",
                    "--file=-",
                    "--numeric-owner",
                    "--same-owner",
                    "--same-permissions",
                    "--acls",
                    "--xattrs",
                    "--xattrs-include=*",
                    "--delay-directory-restore",
                    "--warning=no-timestamp",
                    "--directory",
                ])
                .arg(inherited(&part)),
            Stdio::null(),
        )
        .map_err(|e| {
            format!(
                "{}: {e}. What was restored so far is in {}.",
                filesystem.mount,
                path.display()
            )
        })?;
        if said.lost > 0 {
            apart.push(format!(
                "{} extended attributes of {} could not be set in this folder: {}",
                said.lost,
                filesystem.mount,
                said.first.join("; ")
            ));
        }
        if i > 0 {
            let tree = open_dir(&at(&dir, "files"))?;
            if let Err(e) = mount_into(&tree, &filesystem.mount, &part) {
                util::log(&format!("{} stays in part-{i}: {e}", filesystem.mount));
                apart.push(format!("{} is in part-{i}", filesystem.mount));
            }
        }
    }
    let mut layout = String::from("The disks of this server when it was backed up.\n");
    for line in opened.snapshot.meta["server_layout"]
        .as_array()
        .into_iter()
        .flatten()
    {
        layout += line.as_str().unwrap_or_default();
        layout.push('\n');
    }
    for f in &opened.server.filesystems {
        layout += &format!("filesystem {} {}\n", f.mount, f.kind);
    }
    std::fs::write(at(&dir, "disks.txt"), layout).map_err(io_text)?;
    // SAFETY: an open descriptor. Everything is on disk before the restore is called done.
    if unsafe { libc::syncfs(std::os::fd::AsRawFd::as_raw_fd(&dir)) } != 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    Ok(Restored {
        files: archives.iter().map(|a| a.members).sum(),
        bytes,
        apart,
    })
}

/// `/proc/self` means tar itself once tar reads it, so name this process instead.
fn inherited(path: &Path) -> PathBuf {
    match path.strip_prefix("/proc/self") {
        Ok(rest) => Path::new("/proc")
            .join(std::process::id().to_string())
            .join(rest),
        Err(_) => path.to_owned(),
    }
}

fn raw(repo: &Repo, name: &str, mount: &str, out: &mut dyn Write) -> Res<()> {
    let opened = Opened::new(repo, name)?;
    let i = opened
        .server
        .filesystems
        .iter()
        .position(|f| f.mount == mount)
        .ok_or_else(|| {
            let mounts: Vec<_> = opened
                .server
                .filesystems
                .iter()
                .map(|f| f.mount.as_str())
                .collect();
            format!(
                "This backup has no filesystem {mount}. It has: {}",
                mounts.join(" ")
            )
        })?;
    let archive = opened.members(|_| {})?[i];
    let mut input = Part::new(repo, opened.file(BUNDLE), archive.offset, archive.length)?;
    io::copy(&mut input, out).map_err(io_text)?;
    out.flush().map_err(io_text)
}

fn with_store<T>(run: impl FnOnce(&Repo) -> Res<T>) -> Res<T> {
    let _gc = util::gc_lock(true)?;
    run(&store::open_default()?)
}

pub fn command(op: &str, args: &[&str]) -> Res<bool> {
    let print = |value: serde_json::Result<String>| -> Res<bool> {
        println!("{}", value.map_err(|e| e.to_string())?);
        Ok(true)
    };
    match (op, args) {
        ("native-list", [name, folder]) => print(serde_json::to_string(&with_store(|r| {
            list(r, name, folder)
        })?)),
        ("native-file", [name, path, limit, output]) => {
            let limit = limit
                .parse()
                .map_err(|_| "The size limit is a number of bytes")?;
            print(serde_json::to_string(&with_store(|r| {
                fetch(r, name, path, limit, Path::new(output))
            })?))
        }
        ("native-tree", [name, folder]) => print(serde_json::to_string(&with_store(|r| {
            restore_tree(r, name, Path::new(folder))
        })?)),
        ("native-tar", [name, mount]) => {
            with_store(|r| raw(r, name, mount, &mut io::stdout().lock()))?;
            Ok(true)
        }
        _ => Err(format!("{op}: run airgap-engine --help for its arguments")),
    }
}

#[cfg(test)]
mod tests;
