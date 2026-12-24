//! Copies chosen live paths into a root on a ZFS dataset just before the run's snapshot, so files
//! from a disk without snapshots join the same recovery point. The copies are ordinary entries of
//! that root: the scan, the packs and the restore know nothing about them.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::manifest::{Entry, Kind};
use super::restore::metadata;
use super::txn::{
    Config, Protected, Root, SourceEntry, SourceKind, children, entry_metadata, link_target,
    protected_sources, source_stat,
};
use super::{xattrs, zfs};
use crate::store::crypto::{random, to_hex};
use crate::util::Res;

/// Holds unfinished copies, and marks a directory whose other contents this module may remove.
const PARTIAL: &str = ".airgap-collect";
const FILE_PASSES: u32 = 4;
const DATABASE_PASSES: u32 = 10;
const PAUSE: Duration = Duration::from_millis(250);
const SQLITE_HEADER: &[u8] = b"SQLite format 3\0";
const SQLITE_COMPANIONS: [&str; 3] = ["-journal", "-shm", "-wal"];

/// Brings the copies of every root that includes live paths up to date.
pub(super) fn refresh(cfg: &Config, zfs: &zfs::Owner, live: &Path) -> Res<()> {
    let roots: Vec<_> = cfg
        .roots
        .iter()
        .filter(|root| !root.include.is_empty())
        .collect();
    if roots.is_empty() {
        return Ok(());
    }
    let protected = protected_sources(cfg)?;
    for root in roots {
        let target = zfs.copy_root(&root.dataset, &root.path)?;
        collect(root, live, target, &protected, PAUSE, &mut |_| {})?.print(&root.name);
    }
    Ok(())
}

#[derive(Debug, Default)]
struct Report {
    copied: u64,
    bytes: u64,
    unchanged: u64,
    removed: u64,
    special: u64,
    missing: Vec<PathBuf>,
    unsettled: Vec<PathBuf>,
    managed: Vec<PathBuf>,
    mounts: Vec<PathBuf>,
}

impl Report {
    fn print(&self, root: &str) {
        eprintln!(
            "collected live files for {root}: copied={} bytes={} unchanged={} removed={}",
            self.copied, self.bytes, self.unchanged, self.removed
        );
        if self.special > 0 {
            eprintln!(
                "skipped {} sockets, pipes and devices for {root}",
                self.special
            );
        }
        for (what, paths) in [
            ("included paths that do not exist", &self.missing),
            ("files that kept changing, last copy kept", &self.unsettled),
            ("Airgap's own files, left out", &self.managed),
            ("other file systems, left out", &self.mounts),
        ] {
            if !paths.is_empty() {
                eprintln!("{what} for {root}: {}", paths.len());
            }
            for path in paths {
                eprintln!("  {}", path.display());
            }
        }
    }
}

/// `copied` runs after each file's bytes are read and before its source is checked again.
fn collect(
    root: &Root,
    live: &Path,
    target: File,
    protected: &[Protected],
    pause: Duration,
    copied: &mut dyn FnMut(&Path),
) -> Res<Report> {
    let place = root.path.display();
    let found = target.metadata().map_err(|e| format!("{place}: {e}"))?;
    if found.uid() != unsafe { libc::geteuid() } || found.mode() & 0o077 != 0 {
        return Err(format!(
            "{place} holds copies of private files and must be owned by root with mode 0700"
        ));
    }
    let names = children(&target).map_err(|e| format!("{place}: {e}"))?;
    if !names.is_empty() && !names.iter().any(|name| name == PARTIAL) {
        return Err(format!(
            "{place} already holds other files, which collecting would remove: use a new directory"
        ));
    }
    // Everything below this descriptor is reachable only by root, so paths through it cannot
    // be redirected, whoever owns the directories above it.
    let base = PathBuf::from(format!("/proc/self/fd/{}", target.as_raw_fd()));
    let source = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOATIME)
        .open(live)
        .map_err(|e| format!("{}: {e}", live.display()))?;
    let mut run = Collector {
        root,
        protected,
        target: Arc::new(target),
        base,
        pause,
        copied,
        found: BTreeSet::new(),
        links: HashMap::new(),
        claimed: HashMap::new(),
        report: Report::default(),
    };
    run.clear_partial()?;
    run.children(Arc::new(source), &[], false, 0)?;
    run.clear_partial()?;
    run.report.missing = root
        .include
        .iter()
        .filter(|path| !run.found.contains(*path))
        .cloned()
        .collect();
    Ok(run.report)
}

type Identity = (u64, u64);
/// Any write, replacement or metadata change of a file alters one of these.
type Stamp = (Identity, i64, (i64, i64), (i64, i64));

fn identity(m: &libc::stat) -> Identity {
    (m.st_dev, m.st_ino)
}

fn stamp(m: &libc::stat) -> Stamp {
    (
        identity(m),
        m.st_size,
        (m.st_mtime, m.st_mtime_nsec),
        (m.st_ctime, m.st_ctime_nsec),
    )
}

/// Two writes within one kernel tick can leave the same times. Once the file clock has passed
/// `changed`, any further write leaves a later one. A file dated in the future is not waited for.
fn wait_for_a_later_timestamp(changed: (i64, i64)) {
    for _ in 0..20 {
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        unsafe { libc::clock_gettime(libc::CLOCK_REALTIME_COARSE, &mut now) };
        if (now.tv_sec, now.tv_nsec) > changed {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn file_type(m: &libc::stat) -> u32 {
    m.st_mode & libc::S_IFMT
}

fn absolute(path: &[u8]) -> PathBuf {
    Path::new("/").join(OsStr::from_bytes(path))
}

/// Access times are left out: reading a file must not make its copy look stale.
fn same(a: &Entry, b: &Entry) -> bool {
    (a.uid, a.gid, a.mode, a.mtime_sec, a.mtime_nsec)
        == (b.uid, b.gid, b.mode, b.mtime_sec, b.mtime_nsec)
        && a.xattrs == b.xattrs
        && a.kind == b.kind
}

struct Directory {
    file: Arc<File>,
    path: Vec<u8>,
    device: u64,
    whole: bool,
    names: Vec<OsString>,
    /// Names already dealt with, and whether each has a copy to keep.
    done: BTreeMap<OsString, bool>,
}

impl Directory {
    fn child(&self, name: &OsStr) -> Vec<u8> {
        let mut path = self.path.clone();
        if !path.is_empty() {
            path.push(b'/');
        }
        path.extend_from_slice(name.as_bytes());
        path
    }

    fn stat(&self, name: &OsStr) -> Res<Option<libc::stat>> {
        match source_stat(&self.file, Some(name)) {
            Ok(m) => Ok(Some(m)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", absolute(&self.child(name)).display())),
        }
    }

    fn entry(&self, name: &OsStr, m: &libc::stat) -> SourceEntry {
        SourceEntry {
            directory: Arc::clone(&self.file),
            name: Some(name.to_owned()),
            metadata: *m,
            path: self.child(name),
            kind: SourceKind::File,
        }
    }
}

enum Scope {
    /// An included path or something inside one.
    Whole,
    /// A directory on the way to an included path.
    Through,
    Out,
}

struct Staged {
    stamp: Stamp,
    partial: PathBuf,
}

/// One file of a unit that has to be copied as of a single moment.
struct Member {
    name: OsString,
    present: Option<Identity>,
    staged: Option<Staged>,
}

impl Member {
    fn new(name: OsString) -> Self {
        Self {
            name,
            present: None,
            staged: None,
        }
    }
}

struct Collector<'a> {
    root: &'a Root,
    protected: &'a [Protected],
    target: Arc<File>,
    base: PathBuf,
    pause: Duration,
    copied: &'a mut dyn FnMut(&Path),
    found: BTreeSet<PathBuf>,
    /// The first copy made of each source file that has several names.
    links: HashMap<Identity, Vec<u8>>,
    /// The source file that each copy with several names stands for.
    claimed: HashMap<u64, Identity>,
    report: Report,
}

impl Collector<'_> {
    fn copy_path(&self, path: &[u8]) -> PathBuf {
        self.base.join(OsStr::from_bytes(path))
    }

    fn new_partial(&self) -> PathBuf {
        self.base.join(PARTIAL).join(to_hex(&random::<16>()))
    }

    fn clear_partial(&self) -> Res<()> {
        let folder = self.base.join(PARTIAL);
        let failed = |e: std::io::Error| format!("clear unfinished copies: {e}");
        match fs::DirBuilder::new().mode(0o700).create(&folder) {
            Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(failed(e)),
            _ => {}
        }
        for left in fs::read_dir(&folder).map_err(failed)? {
            fs::remove_file(left.map_err(failed)?.path()).map_err(failed)?;
        }
        Ok(())
    }

    /// The nearest rule wins, so an included path inside an excluded one is still collected.
    fn scope(&self, path: &Path, parent_whole: bool) -> Scope {
        let excluded = |rule: &PathBuf| {
            if rule.is_absolute() {
                rule == path
            } else {
                path.file_name() == Some(rule.as_os_str())
            }
        };
        if self.root.include.iter().any(|rule| rule == path)
            || (parent_whole && !self.root.exclude.iter().any(excluded))
        {
            Scope::Whole
        } else if self.root.include.iter().any(|rule| rule.starts_with(path)) {
            Scope::Through
        } else {
            Scope::Out
        }
    }

    /// The copy at `path` with its size and inode, if there is one.
    fn existing(&self, path: &[u8]) -> Res<Option<(Entry, libc::stat)>> {
        let name = OsStr::from_bytes(path);
        let m = match source_stat(&self.target, Some(name)) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("copy of {}: {e}", absolute(path).display())),
        };
        let copy = SourceEntry {
            directory: Arc::clone(&self.target),
            name: Some(name.to_owned()),
            metadata: m,
            path: path.to_vec(),
            kind: SourceKind::File,
        };
        Ok(Some((self.describe(&copy)?, m)))
    }

    fn describe(&self, source: &SourceEntry) -> Res<Entry> {
        let mut entry = entry_metadata(self.root, source)?;
        if file_type(&source.metadata) == libc::S_IFLNK
            && let Some((directory, name)) = source.child()
        {
            entry.kind = Kind::Symlink {
                target: link_target(directory, name)?,
            };
        }
        Ok(entry)
    }

    fn remove(&mut self, path: &[u8]) -> Res<()> {
        let copy = self.copy_path(path);
        let removed = fs::symlink_metadata(&copy).and_then(|m| {
            if m.is_dir() {
                fs::remove_dir_all(&copy)
            } else {
                fs::remove_file(&copy)
            }
        });
        removed.map_err(|e| format!("remove copy of {}: {e}", absolute(path).display()))
    }

    fn publish(&mut self, partial: &Path, path: &[u8]) -> Res<()> {
        let copy = self.copy_path(path);
        if fs::symlink_metadata(&copy).is_ok_and(|m| m.is_dir()) {
            self.remove(path)?;
        }
        fs::rename(partial, &copy)
            .map_err(|e| format!("publish copy of {}: {e}", absolute(path).display()))
    }

    fn children(&mut self, file: Arc<File>, path: &[u8], whole: bool, device: u64) -> Res<()> {
        let names = children(&file).map_err(|e| format!("{}: {e}", absolute(path).display()))?;
        let mut dir = Directory {
            file,
            path: path.to_vec(),
            device,
            whole,
            names,
            done: BTreeMap::new(),
        };
        for name in dir.names.clone() {
            if !dir.done.contains_key(&name) {
                let kept = self.visit(&mut dir, &name)?;
                dir.done.insert(name, kept);
            }
        }
        let copies = File::open(self.copy_path(path))
            .map_err(|e| e.to_string())
            .and_then(|copy| children(&copy))
            .map_err(|e| format!("copy of {}: {e}", absolute(path).display()))?;
        for name in copies {
            let marker = path.is_empty() && name == PARTIAL;
            if !marker && dir.done.get(&name) != Some(&true) {
                self.remove(&dir.child(&name))?;
                self.report.removed += 1;
            }
        }
        Ok(())
    }

    /// Returns whether the name has a copy to keep.
    fn visit(&mut self, dir: &mut Directory, name: &OsStr) -> Res<bool> {
        let path = absolute(&dir.child(name));
        let scope = self.scope(&path, dir.whole);
        if matches!(scope, Scope::Out) {
            return Ok(false);
        }
        let mut attempt = 0;
        loop {
            let Some(m) = dir.stat(name)? else {
                return Ok(false);
            };
            attempt += 1;
            match self.place(dir, name, &path, &scope, &m) {
                // The name moved to another file between two calls, so the error is not about
                // what is there now.
                Err(_)
                    if attempt < FILE_PASSES
                        && dir.stat(name)?.is_none_or(|now| {
                            (identity(&now), file_type(&now)) != (identity(&m), file_type(&m))
                        }) => {}
                other => return other,
            }
        }
    }

    fn place(
        &mut self,
        dir: &mut Directory,
        name: &OsStr,
        path: &Path,
        scope: &Scope,
        m: &libc::stat,
    ) -> Res<bool> {
        let kind = file_type(m);
        let mut device = dir.device;
        let whole = matches!(scope, Scope::Whole);
        if !whole {
            if kind == libc::S_IFLNK {
                return Err(format!(
                    "an included path passes through the symbolic link {}: name its real location",
                    path.display()
                ));
            }
            if kind != libc::S_IFDIR {
                return Ok(false);
            }
        } else if self.root.include.iter().any(|rule| rule == path) {
            self.found.insert(path.to_owned());
            device = m.st_dev;
        } else if m.st_dev != device {
            self.report.mounts.push(path.to_owned());
            return Ok(false);
        }
        // A copy has a new inode, which the scan's own check could not recognize.
        if self
            .protected
            .iter()
            .any(|item| (item.dev, item.ino) == identity(m))
        {
            self.report.managed.push(path.to_owned());
            return Ok(false);
        }
        match kind {
            libc::S_IFDIR => self.directory(dir, name, m, whole, device),
            libc::S_IFLNK => self.symlink(dir, name, m),
            libc::S_IFREG => self.file(dir, name, m),
            _ => {
                self.report.special += 1;
                Ok(false)
            }
        }
    }

    fn directory(
        &mut self,
        dir: &Directory,
        name: &OsStr,
        m: &libc::stat,
        whole: bool,
        device: u64,
    ) -> Res<bool> {
        let source = dir.entry(name, m);
        let path = source.path.clone();
        let failed = |e: String| format!("{}: {e}", absolute(&path).display());
        let wanted = self.describe(&source).map_err(failed)?;
        let opened = source
            .open(libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOATIME)
            .map_err(failed)?;
        let copy = self.copy_path(&path);
        let found = self.existing(&path)?;
        let ready = found
            .as_ref()
            .is_some_and(|(_, m)| file_type(m) == libc::S_IFDIR);
        if !ready {
            if found.is_some() {
                self.remove(&path)?;
            }
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&copy)
                .map_err(|e| failed(e.to_string()))?;
        }
        self.children(Arc::new(opened), &path, whole, device)?;
        // Last, since filling the directory changes its times.
        if let Some((current, _)) = self.existing(&path)?
            && !same(&current, &wanted)
        {
            xattrs::remove_others(&copy, &current.xattrs, &wanted.xattrs)
                .and_then(|()| metadata(&copy, &wanted, false))
                .map_err(failed)?;
        }
        Ok(true)
    }

    fn symlink(&mut self, dir: &Directory, name: &OsStr, m: &libc::stat) -> Res<bool> {
        let source = dir.entry(name, m);
        let failed = |e: String| format!("{}: {e}", absolute(&source.path).display());
        let wanted = self.describe(&source).map_err(failed)?;
        if let Some((current, _)) = self.existing(&source.path)?
            && same(&current, &wanted)
        {
            return Ok(true);
        }
        let Kind::Symlink { target } = &wanted.kind else {
            return Err(failed("not a symbolic link".into()));
        };
        let partial = self.new_partial();
        symlink(OsStr::from_bytes(target), &partial).map_err(|e| failed(e.to_string()))?;
        metadata(&partial, &wanted, true).map_err(failed)?;
        self.publish(&partial, &source.path)?;
        Ok(true)
    }

    fn file(&mut self, dir: &mut Directory, name: &OsStr, m: &libc::stat) -> Res<bool> {
        let path = dir.child(name);
        if m.st_nlink > 1
            && let Some(first) = self.links.get(&identity(m)).cloned()
        {
            self.link(&first, &path)?;
            return Ok(true);
        }
        let companions = SQLITE_COMPANIONS.map(|suffix| {
            let mut companion = name.to_owned();
            companion.push(suffix);
            companion
        });
        let mut members = vec![Member::new(name.to_owned())];
        let mut database = companions
            .iter()
            .any(|companion| dir.names.binary_search(companion).is_ok());
        if database {
            members.extend(companions.iter().cloned().map(Member::new));
        }
        let mut pass = 0;
        // A pass that finds nothing to copy proves the unit: every copy still matched its source
        // when the pass began, so together they are the files as of that moment.
        let settled = loop {
            let (stable, header) = self.pass(dir, &mut members)?;
            if stable {
                break true;
            }
            if header && !database {
                database = true;
                members.extend(companions.iter().cloned().map(Member::new));
            }
            pass += 1;
            let limit = if database {
                DATABASE_PASSES
            } else {
                FILE_PASSES
            };
            if pass == limit {
                break false;
            }
        };
        let shown = absolute(&path);
        if !settled {
            if database {
                return Err(format!(
                    "{}: the database changed during each of {pass} copies: close the program that writes it, or exclude it",
                    shown.display()
                ));
            }
            if members[0].staged.is_none() {
                return Err(format!(
                    "{}: replaced during each of {pass} copies",
                    shown.display()
                ));
            }
            self.report.unsettled.push(shown);
        }
        let mut kept = false;
        for (index, member) in members.into_iter().enumerate() {
            let path = dir.child(&member.name);
            if let Some(source) = member.present {
                if let Some(staged) = &member.staged {
                    self.publish(&staged.partial, &path)?;
                    self.report.copied += 1;
                } else {
                    self.report.unchanged += 1;
                }
                if index == 0 {
                    kept = true;
                    if m.st_nlink > 1 {
                        self.links.insert(source, path);
                    }
                }
            }
            if index > 0 {
                dir.done.insert(member.name, member.present.is_some());
            }
        }
        Ok(kept)
    }

    /// Copies each member whose copy no longer matches it. Returns whether there was none, and
    /// whether a copied member is a SQLite database.
    fn pass(&mut self, dir: &Directory, members: &mut [Member]) -> Res<(bool, bool)> {
        let mut stable = true;
        let mut header = false;
        for (index, member) in members.iter_mut().enumerate() {
            let regular = |m: &libc::stat| file_type(m) == libc::S_IFREG;
            let Some(mut m) = dir.stat(&member.name)?.filter(regular) else {
                member.present = None;
                member.staged = None;
                continue;
            };
            member.present = Some(identity(&m));
            if let Some(staged) = &member.staged {
                if staged.stamp == stamp(&m) {
                    continue;
                }
                // It changed during its copy, so give the writer time to finish.
                std::thread::sleep(self.pause);
                match dir.stat(&member.name)?.filter(regular) {
                    Some(now) => m = now,
                    None => {
                        stable = false;
                        continue;
                    }
                }
            }
            let source = dir.entry(&member.name, &m);
            match self.copy(&source, member.staged.is_some()) {
                Ok(None) => {}
                Ok(Some((partial, database))) => {
                    stable = false;
                    header |= index == 0 && database;
                    let staged = Staged {
                        stamp: stamp(&m),
                        partial,
                    };
                    if let Some(old) = member.staged.replace(staged) {
                        fs::remove_file(&old.partial)
                            .map_err(|e| format!("remove unfinished copy: {e}"))?;
                    }
                    (self.copied)(&absolute(&source.path));
                }
                Err(e) => {
                    if dir
                        .stat(&member.name)?
                        .is_some_and(|now| stamp(&now) == stamp(&m))
                    {
                        return Err(format!("{}: {e}", absolute(&source.path).display()));
                    }
                    stable = false;
                }
            }
        }
        Ok((stable, header))
    }

    /// Copies one file next to its place unless the published copy already matches it.
    fn copy(&mut self, source: &SourceEntry, stale: bool) -> Res<Option<(PathBuf, bool)>> {
        let wanted = self.describe(source)?;
        let m = &source.metadata;
        if !stale
            && let Some((current, copy)) = self.existing(&source.path)?
            && copy.st_size == m.st_size
            && same(&current, &wanted)
            // Names that are separate files now must not go on sharing one copy.
            && (copy.st_nlink == 1
                || *self.claimed.entry(copy.st_ino).or_insert(identity(m)) == identity(m))
        {
            return Ok(None);
        }
        wait_for_a_later_timestamp((m.st_ctime, m.st_ctime_nsec));
        let input = source.open(libc::O_RDONLY | libc::O_NOATIME | libc::O_NONBLOCK)?;
        let mut header = [0; SQLITE_HEADER.len()];
        let database =
            input.read_exact_at(&mut header, 0).is_ok() && header.as_slice() == SQLITE_HEADER;
        let partial = self.new_partial();
        // Stopping at the size first seen keeps a file that only grows from never ending.
        self.report.bytes += OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&partial)
            .and_then(|mut out| std::io::copy(&mut input.take(m.st_size as u64), &mut out))
            .map_err(|e| e.to_string())?;
        metadata(&partial, &wanted, false)?;
        Ok(Some((partial, database)))
    }

    fn link(&mut self, first: &[u8], path: &[u8]) -> Res<()> {
        let inode = |path: &Path| fs::symlink_metadata(path).map(|m| m.ino()).ok();
        let original = self.copy_path(first);
        if inode(&original) == inode(&self.copy_path(path)) {
            return Ok(());
        }
        let partial = self.new_partial();
        fs::hard_link(&original, &partial)
            .map_err(|e| format!("link copy of {}: {e}", absolute(path).display()))?;
        self.publish(&partial, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    struct Fixture {
        t: TempDir,
        root: Root,
        protected: Vec<Protected>,
    }

    impl Fixture {
        fn new(tag: &str, include: &[&str], exclude: &[&str]) -> Self {
            let t = TempDir::new(tag);
            fs::create_dir(t.join("live")).unwrap();
            fs::DirBuilder::new()
                .mode(0o700)
                .create(t.join("copy"))
                .unwrap();
            let root = Root {
                name: "system".into(),
                dataset: "pool/system".into(),
                path: t.join("copy"),
                include: include.iter().map(PathBuf::from).collect(),
                exclude: exclude.iter().map(PathBuf::from).collect(),
            };
            Self {
                t,
                root,
                protected: vec![],
            }
        }

        fn live(&self, path: &str) -> PathBuf {
            self.t.join("live").join(path)
        }

        fn copy(&self, path: &str) -> PathBuf {
            self.t.join("copy").join(path)
        }

        fn write(&self, path: &str, bytes: impl AsRef<[u8]>) {
            let path = self.live(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }

        fn run_with(&self, copied: &mut dyn FnMut(&Path)) -> Res<Report> {
            let target = File::open(&self.root.path).unwrap();
            collect(
                &self.root,
                &self.t.join("live"),
                target,
                &self.protected,
                Duration::from_millis(1),
                copied,
            )
        }

        fn run(&self) -> Report {
            self.run_with(&mut |_| {}).unwrap()
        }

        fn copies(&self, path: &str) -> Vec<String> {
            let mut names: Vec<_> = fs::read_dir(self.copy(path))
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
    }

    fn attribute(name: &str, value: &[u8]) -> xattrs::Attribute {
        xattrs::Attribute {
            name: name.into(),
            value: value.to_vec(),
        }
    }

    fn attributes(path: &Path) -> Vec<(String, Vec<u8>)> {
        xattrs::read(&File::open(path).unwrap(), None)
            .unwrap()
            .into_iter()
            .map(|a| (String::from_utf8(a.name).unwrap(), a.value))
            .collect()
    }

    fn facts(path: &Path) -> (u32, u32, u32, i64, i64) {
        let m = fs::symlink_metadata(path).unwrap();
        (m.uid(), m.gid(), m.mode(), m.mtime(), m.mtime_nsec())
    }

    #[test]
    fn copies_follow_changes_and_deletions_and_leave_unchanged_files_alone() {
        let f = Fixture::new("collect-follow", &["/etc", "/home/me/.ssh"], &[]);
        f.write("etc/ssh/key", b"private");
        f.write("etc/changed", b"one");
        f.write("etc/deleted", b"gone soon");
        f.write("etc/becomes-dir", b"file");
        f.write("etc/becomes-file/child", b"child");
        f.write("etc/tree/deep/file", b"deep");
        f.write("home/me/.ssh/id", b"identity");
        f.write("home/me/unselected", b"not included");
        symlink("ssh/key", f.live("etc/link")).unwrap();
        symlink("/nowhere", f.live("etc/dangling")).unwrap();
        fs::set_permissions(f.live("etc/ssh/key"), fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(f.live("etc/ssh"), fs::Permissions::from_mode(0o750)).unwrap();
        fs::set_permissions(f.live("home/me"), fs::Permissions::from_mode(0o711)).unwrap();
        for path in ["etc/ssh/key", "etc/ssh"] {
            xattrs::write(&f.live(path), &[attribute("user.fixture", &[0, 255])]).unwrap();
        }
        // A socket address holds 107 bytes, fewer than a deep checkout's temporary path.
        let etc = File::open(f.live("etc")).unwrap();
        let _socket = UnixListener::bind(format!("/proc/self/fd/{}/s", etc.as_raw_fd())).unwrap();
        if unsafe { libc::geteuid() } == 0 {
            std::os::unix::fs::chown(f.live("home/me/.ssh/id"), Some(1234), Some(5678)).unwrap();
        }

        let first = f.run();
        assert_eq!((first.copied, first.unchanged, first.special), (7, 0, 1));
        assert_eq!(first.missing, Vec::<PathBuf>::new());
        assert_eq!(f.copies("home/me"), [".ssh"]);
        for path in [
            "etc",
            "etc/ssh",
            "etc/ssh/key",
            "etc/link",
            "etc/dangling",
            "etc/tree/deep/file",
            "home/me",
            "home/me/.ssh/id",
        ] {
            assert_eq!(facts(&f.live(path)), facts(&f.copy(path)), "{path}");
        }
        for path in ["etc/ssh/key", "etc/ssh"] {
            assert_eq!(
                attributes(&f.copy(path)),
                [("user.fixture".into(), vec![0, 255])]
            );
        }
        assert_eq!(
            fs::read_link(f.copy("etc/dangling")).unwrap(),
            Path::new("/nowhere")
        );

        let inode = |path: &str| {
            let m = fs::symlink_metadata(f.copy(path)).unwrap();
            (m.ino(), m.ctime(), m.ctime_nsec())
        };
        let untouched = ["etc", "etc/ssh", "etc/ssh/key", "etc/link", "etc/tree/deep"];
        let before = untouched.map(inode);
        let second = f.run();
        assert_eq!((second.copied, second.unchanged, second.removed), (0, 7, 0));
        assert_eq!(before, untouched.map(inode));

        f.write("etc/changed", b"two, longer");
        fs::remove_file(f.live("etc/deleted")).unwrap();
        fs::remove_dir_all(f.live("etc/tree")).unwrap();
        fs::remove_file(f.live("etc/becomes-dir")).unwrap();
        f.write("etc/becomes-dir/child", b"now inside");
        fs::remove_dir_all(f.live("etc/becomes-file")).unwrap();
        f.write("etc/becomes-file", b"now a file");
        fs::remove_file(f.live("etc/link")).unwrap();
        symlink("changed", f.live("etc/link")).unwrap();
        for path in ["etc/ssh/key", "etc/ssh"] {
            let c = std::ffi::CString::new(f.live(path).as_os_str().as_bytes()).unwrap();
            assert_eq!(
                unsafe { libc::lremovexattr(c.as_ptr(), c"user.fixture".as_ptr()) },
                0
            );
        }
        fs::set_permissions(f.live("etc/ssh/key"), fs::Permissions::from_mode(0o400)).unwrap();
        let third = f.run();
        assert_eq!(third.copied, 4);
        assert_eq!(
            f.copies("etc"),
            [
                "becomes-dir",
                "becomes-file",
                "changed",
                "dangling",
                "link",
                "ssh"
            ]
        );
        assert_eq!(fs::read(f.copy("etc/changed")).unwrap(), b"two, longer");
        assert_eq!(
            fs::read(f.copy("etc/becomes-dir/child")).unwrap(),
            b"now inside"
        );
        assert_eq!(fs::read(f.copy("etc/becomes-file")).unwrap(), b"now a file");
        assert_eq!(
            fs::read_link(f.copy("etc/link")).unwrap(),
            Path::new("changed")
        );
        for path in ["etc", "etc/ssh", "etc/ssh/key"] {
            assert_eq!(facts(&f.live(path)), facts(&f.copy(path)), "{path}");
            assert!(attributes(&f.copy(path)).is_empty(), "{path}");
        }
        assert!(f.copies(PARTIAL).is_empty());
    }

    #[test]
    fn a_file_changed_during_its_copy_is_copied_again() {
        let f = Fixture::new("collect-moving", &["/data"], &[]);
        f.write("data/config", b"old old");
        let mut copies = 0;
        let report = f
            .run_with(&mut |path| {
                assert_eq!(path, Path::new("/data/config"));
                copies += 1;
                if copies == 1 {
                    f.write("data/config", b"new contents");
                }
            })
            .unwrap();
        assert_eq!(fs::read(f.copy("data/config")).unwrap(), b"new contents");
        assert_eq!((copies, report.unsettled.len()), (2, 0));

        // A log that never stops growing keeps its last copy, a prefix of the live file.
        f.write("data/log", b"line\n");
        let report = f
            .run_with(&mut |path| {
                if path == Path::new("/data/log") {
                    let mut log = fs::read(f.live("data/log")).unwrap();
                    log.extend(b"line\n");
                    f.write("data/log", log);
                }
            })
            .unwrap();
        assert_eq!(report.unsettled, [PathBuf::from("/data/log")]);
        let kept = fs::read(f.copy("data/log")).unwrap();
        assert!(kept.len() > b"line\n".len());
        assert!(fs::read(f.live("data/log")).unwrap().starts_with(&kept));
        assert!(f.copies(PARTIAL).is_empty());
        // The kept copy is not mistaken for the settled file afterwards.
        f.run();
        assert_eq!(
            fs::read(f.copy("data/log")).unwrap(),
            fs::read(f.live("data/log")).unwrap()
        );
    }

    fn database(generation: usize) -> Vec<u8> {
        let mut bytes = SQLITE_HEADER.to_vec();
        bytes.extend(vec![b'0' + generation as u8; 100 + generation]);
        bytes
    }

    #[test]
    fn a_database_and_its_wal_are_copied_as_of_one_moment() {
        let f = Fixture::new("collect-sqlite", &["/app"], &[]);
        let commit = |generation: usize| {
            f.write("app/state.db", database(generation));
            f.write("app/state.db-wal", vec![b'w'; generation]);
        };
        let matches = |generation: usize| {
            assert_eq!(
                fs::read(f.copy("app/state.db")).unwrap(),
                database(generation)
            );
            assert_eq!(
                fs::read(f.copy("app/state.db-wal")).unwrap().len(),
                generation
            );
        };
        commit(1);
        let mut changed = false;
        // The database is already copied when both files move on, before the WAL is read.
        f.run_with(&mut |path| {
            if path == Path::new("/app/state.db") && !std::mem::replace(&mut changed, true) {
                commit(2);
            }
        })
        .unwrap();
        assert!(changed);
        matches(2);

        // An unchanged database is not read again for a new WAL.
        f.write("app/state.db-wal", vec![b'w'; 9]);
        let report = f.run();
        assert_eq!((report.copied, report.unchanged), (1, 1));

        let mut generation = 3;
        commit(generation);
        let error = f
            .run_with(&mut |path| {
                if path == Path::new("/app/state.db") {
                    generation += 1;
                    commit(generation);
                }
            })
            .unwrap_err();
        assert!(
            error.starts_with("/app/state.db: the database changed"),
            "{error}"
        );

        // Closing the database removes its WAL, and the copy must not keep the old one.
        fs::remove_file(f.live("app/state.db-wal")).unwrap();
        f.run();
        assert_eq!(f.copies("app"), ["state.db"]);
    }

    /// A tick is up to 10 ms, so equal-sized writes made right after one another reach the case
    /// where the second leaves the times of the first.
    #[test]
    fn a_write_in_the_same_clock_tick_is_not_missed() {
        let f = Fixture::new("collect-tick", &["/data"], &[]);
        for round in 0..200 {
            f.write("data/file", format!("{round:04} old"));
            let mut changed = false;
            f.run_with(&mut |_| {
                if !std::mem::replace(&mut changed, true) {
                    f.write("data/file", format!("{round:04} new"));
                }
            })
            .unwrap();
            assert_eq!(
                fs::read_to_string(f.copy("data/file")).unwrap(),
                format!("{round:04} new")
            );
        }
    }

    #[test]
    fn a_wal_that_appears_while_a_lone_database_is_copied_joins_it() {
        let f = Fixture::new("collect-sqlite-open", &["/app"], &[]);
        f.write("app/state.db", database(1));
        let mut opened = false;
        f.run_with(&mut |_| {
            if !std::mem::replace(&mut opened, true) {
                f.write("app/state.db", database(2));
                f.write("app/state.db-wal", b"frames");
            }
        })
        .unwrap();
        assert_eq!(fs::read(f.copy("app/state.db")).unwrap(), database(2));
        assert_eq!(fs::read(f.copy("app/state.db-wal")).unwrap(), b"frames");
    }

    #[test]
    fn acls_are_copied_and_not_inherited_from_the_copied_directory() {
        let f = Fixture::new("collect-acl", &["/etc"], &[]);
        f.write("etc/listed", b"x");
        // Version 2, then tag, permissions and ID for the owner, user 1234, group, mask and others.
        let mut acl = 2_u32.to_le_bytes().to_vec();
        for (tag, mode, id) in [
            (1_u16, 7_u16, u32::MAX),
            (2, 4, 1234),
            (4, 5, u32::MAX),
            (16, 7, u32::MAX),
            (32, 0, u32::MAX),
        ] {
            acl.extend(tag.to_le_bytes());
            acl.extend(mode.to_le_bytes());
            acl.extend(id.to_le_bytes());
        }
        let access = attribute("system.posix_acl_access", &acl);
        if let Err(e) = xattrs::write(&f.live("etc/listed"), &[access]) {
            eprintln!("no ACL support for the test directory, not checked: {e}");
            return;
        }
        f.write("etc/plain", b"x");
        f.write("etc/sub/plain", b"x");
        let inherited = attribute("system.posix_acl_default", &acl);
        xattrs::write(&f.live("etc"), &[inherited]).unwrap();
        f.run();
        // The copied directory now has a default ACL that new files in it would inherit.
        f.write("etc/plain", b"changed");
        fs::remove_dir_all(f.copy("etc/sub")).unwrap();
        f.run();
        for path in ["etc", "etc/listed", "etc/plain", "etc/sub", "etc/sub/plain"] {
            assert_eq!(facts(&f.live(path)), facts(&f.copy(path)), "{path}");
            assert_eq!(
                attributes(&f.live(path)),
                attributes(&f.copy(path)),
                "{path}"
            );
        }
        assert_eq!(f.run().copied, 0);
    }

    /// Needs mounted file systems below one directory, and root to copy their owners.
    #[test]
    fn other_file_systems_below_an_included_path_are_reported_and_skipped() {
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("not checked: needs root");
            return;
        }
        let f = Fixture::new("collect-mounts", &["/dev"], &[]);
        let target = File::open(&f.root.path).unwrap();
        let report = collect(
            &f.root,
            Path::new("/"),
            target,
            &[],
            Duration::ZERO,
            &mut |_| {},
        )
        .unwrap();
        assert!(report.mounts.contains(&PathBuf::from("/dev/pts")));
        assert!(!f.copy("dev/pts").exists());
        assert!(report.special > 0);
    }

    #[test]
    fn hard_links_are_shared_only_while_the_source_shares_them() {
        let f = Fixture::new("collect-links", &["/data"], &[]);
        f.write("data/a", b"shared");
        fs::hard_link(f.live("data/a"), f.live("data/b")).unwrap();
        fs::create_dir(f.live("data/sub")).unwrap();
        fs::hard_link(f.live("data/a"), f.live("data/sub/c")).unwrap();
        let inode = |path: &str| fs::metadata(f.copy(path)).unwrap().ino();
        assert_eq!(f.run().copied, 1);
        assert_eq!(inode("data/a"), inode("data/b"));
        assert_eq!(inode("data/a"), inode("data/sub/c"));
        assert_eq!(f.run().copied, 0);

        // The same bytes and times in two separate files look unchanged one by one.
        let kept = fs::metadata(f.live("data/b")).unwrap();
        fs::remove_file(f.live("data/b")).unwrap();
        f.write("data/b", b"shared");
        fs::hard_link(f.live("data/b"), f.live("data/d")).unwrap();
        File::options()
            .write(true)
            .open(f.live("data/b"))
            .unwrap()
            .set_modified(kept.modified().unwrap())
            .unwrap();
        f.run();
        assert_eq!(inode("data/a"), inode("data/sub/c"));
        assert_eq!(inode("data/b"), inode("data/d"));
        assert_ne!(inode("data/a"), inode("data/b"));
        assert_eq!(fs::read(f.copy("data/b")).unwrap(), b"shared");
    }

    #[test]
    fn excluded_names_and_paths_stay_out_and_the_nearest_rule_wins() {
        let f = Fixture::new(
            "collect-exclude",
            &["/home/me", "/home/me/cache/keep"],
            &["node_modules", "cache", "/home/me/only-here"],
        );
        f.write("home/me/notes", b"kept");
        f.write("home/me/app/node_modules/lib", b"rebuilt");
        f.write("home/me/app/node_modules-notes", b"kept");
        f.write("home/me/cache/junk", b"rebuilt");
        f.write("home/me/cache/keep/token", b"kept");
        f.write("home/me/only-here/x", b"left out");
        f.write("home/me/app/only-here", b"kept");
        f.run();
        assert_eq!(f.copies("home/me"), ["app", "cache", "notes"]);
        assert_eq!(f.copies("home/me/app"), ["node_modules-notes", "only-here"]);
        assert_eq!(f.copies("home/me/cache"), ["keep"]);
        assert_eq!(f.copies("home/me/cache/keep"), ["token"]);
    }

    #[test]
    fn a_missing_path_is_reported_and_an_unreadable_one_stops_the_run() {
        let f = Fixture::new(
            "collect-missing",
            &["/etc", "/opt/absent", "/etc/file/below"],
            &[],
        );
        f.write("etc/file", b"x");
        let report = f.run();
        assert_eq!(
            report.missing,
            [
                PathBuf::from("/opt/absent"),
                PathBuf::from("/etc/file/below")
            ]
        );
        // Root reads any file, so permissions cannot make one unreadable for it.
        if unsafe { libc::geteuid() } != 0 {
            f.write("etc/file", b"changed");
            fs::set_permissions(f.live("etc/file"), fs::Permissions::from_mode(0o000)).unwrap();
            let error = f.run_with(&mut |_| {}).unwrap_err();
            assert!(error.starts_with("/etc/file: "), "{error}");
            assert_eq!(fs::read(f.copy("etc/file")).unwrap(), b"x");
        }
    }

    #[test]
    fn a_symbolic_link_never_leads_the_copy_elsewhere() {
        let f = Fixture::new("collect-symlink", &["/lib/keys", "/etc"], &[]);
        f.write("usr/lib/keys", b"key");
        f.write("etc/plain", b"x");
        f.write("outside/secret", b"not selected");
        symlink("../outside", f.live("etc/dir")).unwrap();
        symlink("usr/lib", f.live("lib")).unwrap();
        let error = f.run_with(&mut |_| {}).unwrap_err();
        assert!(error.contains("symbolic link /lib"), "{error}");
        fs::remove_file(f.live("lib")).unwrap();
        f.run();
        assert!(
            fs::symlink_metadata(f.copy("etc/dir"))
                .unwrap()
                .is_symlink()
        );

        // A file swapped for a link after it was listed is taken as the link.
        f.write("etc/plain", b"changed");
        f.write("etc/a", b"first");
        f.run_with(&mut |path| {
            if path == Path::new("/etc/a") {
                fs::remove_file(f.live("etc/plain")).unwrap();
                symlink("../outside/secret", f.live("etc/plain")).unwrap();
            }
        })
        .unwrap();
        assert!(
            fs::symlink_metadata(f.copy("etc/plain"))
                .unwrap()
                .is_symlink()
        );
    }

    #[test]
    fn airgaps_own_files_are_left_out_of_the_copies() {
        let mut f = Fixture::new("collect-managed", &["/etc"], &[]);
        f.write("etc/airgap-engine/store.key", b"key");
        f.write("etc/other", b"x");
        let path = f.live("etc/airgap-engine");
        let m = fs::metadata(&path).unwrap();
        f.protected.push(Protected {
            name: "engine config",
            path,
            dev: m.dev(),
            ino: m.ino(),
        });
        let report = f.run();
        assert_eq!(report.managed, [PathBuf::from("/etc/airgap-engine")]);
        assert_eq!(f.copies("etc"), ["other"]);
    }

    #[test]
    fn the_copies_need_a_private_directory_of_their_own() {
        let f = Fixture::new("collect-target", &["/etc"], &[]);
        f.write("etc/key", b"x");
        let mode = |mode| {
            fs::set_permissions(&f.root.path, fs::Permissions::from_mode(mode)).unwrap();
        };
        for loose in [0o750, 0o701] {
            mode(loose);
            let error = f.run_with(&mut |_| {}).unwrap_err();
            assert!(error.contains("0700"), "{error}");
            assert!(f.copies("").is_empty());
        }
        mode(0o700);
        fs::write(f.copy("somebody's file"), b"keep").unwrap();
        let error = f.run_with(&mut |_| {}).unwrap_err();
        assert!(error.contains("already holds other files"), "{error}");
        assert_eq!(f.copies(""), ["somebody's file"]);
        fs::remove_file(f.copy("somebody's file")).unwrap();
        f.run();
        // Leftovers of an interrupted run and of a dropped include go away.
        fs::write(f.copy(PARTIAL).join("left"), b"half").unwrap();
        fs::write(f.copy("stale"), b"old").unwrap();
        f.run();
        assert_eq!(f.copies(""), [PARTIAL, "etc"]);
        assert!(f.copies(PARTIAL).is_empty());
    }
}
