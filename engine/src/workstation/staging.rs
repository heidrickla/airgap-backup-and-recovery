use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::Path;

use serde::de::DeserializeOwned;

use crate::store::crypto::{random, to_hex};
use crate::util::Res;

pub(super) enum Journal {
    Receipts,
    Verification,
}

impl Journal {
    fn name(self) -> &'static str {
        match self {
            Self::Receipts => "receipts",
            Self::Verification => "verification",
        }
    }
}

pub struct Owner {
    dir: File,
    _lock: File,
}

pub struct Sealed {
    name: String,
    file: File,
}

fn directory_names(file: &File) -> Res<Vec<String>> {
    let fd = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let dir = unsafe { libc::fdopendir(fd) };
    if dir.is_null() {
        unsafe { libc::close(fd) };
        return Err(std::io::Error::last_os_error().to_string());
    }
    let result = (|| {
        let mut names = Vec::new();
        loop {
            unsafe { *libc::__errno_location() = 0 };
            let entry = unsafe { libc::readdir(dir) };
            if entry.is_null() {
                if unsafe { *libc::__errno_location() } != 0 {
                    return Err(std::io::Error::last_os_error().to_string());
                }
                break;
            }
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }
                .to_str()
                .map_err(|e| e.to_string())?;
            if name != "." && name != ".." {
                names.push(name.to_string());
            }
        }
        Ok(names)
    })();
    unsafe { libc::closedir(dir) };
    result
}

impl Sealed {
    pub(super) fn name(&self) -> &str {
        &self.name
    }
    pub(super) fn file(&self) -> &File {
        &self.file
    }

    pub(super) fn sha256(&self) -> Res<(u64, String)> {
        let mut file = self.file.try_clone().map_err(|e| e.to_string())?;
        file.rewind().map_err(|e| e.to_string())?;
        let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
        let mut buffer = vec![0; 1 << 20];
        let mut size = 0;
        loop {
            let read = file.read(&mut buffer).map_err(|e| e.to_string())?;
            if read == 0 {
                return Ok((size, to_hex(digest.finish().as_ref())));
            }
            digest.update(&buffer[..read]);
            size += read as u64;
        }
    }
}

impl Owner {
    pub fn open(path: &Path, repository: &str) -> Res<Self> {
        Self::open_with_policy(path, repository, cfg!(test))
    }

    fn open_with_policy(path: &Path, repository: &str, allow_tmpfs: bool) -> Res<Self> {
        let mut created = false;
        if !path.exists() {
            let parent = path.parent().ok_or("staging parent absent")?;
            if !parent.exists() {
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(parent)
                    .map_err(|e| format!("staging parent: {e}"))?;
                File::open(parent.parent().ok_or("staging grandparent absent")?)
                    .and_then(|f| f.sync_all())
                    .map_err(|e| e.to_string())?;
            }
            fs::DirBuilder::new()
                .mode(0o700)
                .create(path)
                .map_err(|e| format!("staging directory: {e}"))?;
            created = true;
        }
        let c = CString::new(path.as_os_str().as_encoded_bytes()).map_err(|e| e.to_string())?;
        let fd = unsafe {
            libc::open(
                c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let dir = unsafe { File::from_raw_fd(fd) };
        let mut fs_info = unsafe { std::mem::zeroed::<libc::statfs>() };
        if unsafe { libc::fstatfs(dir.as_raw_fd(), &mut fs_info) } != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        if !allow_tmpfs && fs_info.f_type == 0x01021994 {
            return Err("workstation staging cannot be on tmpfs".into());
        }
        if created {
            File::open(path.parent().ok_or("staging parent absent")?)
                .and_then(|f| f.sync_all())
                .map_err(|e| e.to_string())?;
        }
        let m = dir.metadata().map_err(|e| e.to_string())?;
        if !m.is_dir()
            || (m.uid() != 0 && !(cfg!(test) && m.uid() == unsafe { libc::geteuid() }))
            || m.mode() & 0o777 != 0o700
        {
            return Err("staging directory must be root owned and mode 0700".into());
        }
        let marker = c"repository";
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                marker.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd >= 0 {
            let mut contents = Vec::new();
            unsafe { File::from_raw_fd(fd) }
                .take(4096)
                .read_to_end(&mut contents)
                .map_err(|e| e.to_string())?;
            if contents != repository.as_bytes() {
                return Err("staging repository marker differs".into());
            }
        } else if std::io::Error::last_os_error().kind() == std::io::ErrorKind::NotFound {
            if !directory_names(&dir)?.is_empty() {
                return Err("unowned non-empty staging directory".into());
            }
            let fd = unsafe {
                libc::openat(
                    dir.as_raw_fd(),
                    marker.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600,
                )
            };
            if fd < 0 {
                return Err(std::io::Error::last_os_error().to_string());
            }
            let mut f = unsafe { File::from_raw_fd(fd) };
            f.write_all(repository.as_bytes())
                .and_then(|_| f.sync_all())
                .map_err(|e| e.to_string())?;
            dir.sync_all().map_err(|e| e.to_string())?;
        } else {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let name = c"lock";
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let lock = unsafe { File::from_raw_fd(fd) };
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(Self { dir, _lock: lock })
    }

    fn openat_io(&self, name: &str, flags: i32, mode: u32) -> std::io::Result<File> {
        if name.contains('/') || name.contains('\0') || name.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "bad staging name",
            ));
        }
        let c = CString::new(name).map_err(std::io::Error::other)?;
        let fd = unsafe {
            libc::openat(
                self.dir.as_raw_fd(),
                c.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                mode,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn openat(&self, name: &str, flags: i32, mode: u32) -> Res<File> {
        self.openat_io(name, flags, mode)
            .map_err(|e| format!("staging {name}: {e}"))
    }

    pub fn create(&self, label: &str) -> Res<(File, String)> {
        let name = self.reserve(label);
        let f = self.create_named(&name)?;
        Ok((f, name))
    }

    pub fn reserve(&self, label: &str) -> String {
        format!("{label}-{}", to_hex(&random::<16>()))
    }

    pub fn create_named(&self, name: &str) -> Res<File> {
        super::fault::hit("create")?;
        self.openat(name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o600)
    }

    pub fn seal(&self, name: String) -> Res<Sealed> {
        let f = self.openat(&name, libc::O_RDONLY, 0)?;
        self.seal_file(name, f)
    }

    fn seal_file(&self, name: String, f: File) -> Res<Sealed> {
        let m = f.metadata().map_err(|e| e.to_string())?;
        if !m.is_file() || m.mode() & 0o777 != 0o600 {
            return Err("staged object is not private".into());
        }
        f.sync_all().map_err(|e| e.to_string())?;
        self.dir.sync_all().map_err(|e| e.to_string())?;
        Ok(Sealed { file: f, name })
    }

    pub fn lookup(&self, name: &str) -> Res<Option<Sealed>> {
        match self.openat_io(name, libc::O_RDONLY, 0) {
            Ok(f) => self.seal_file(name.to_string(), f).map(Some),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("staging {name}: {e}")),
        }
    }

    pub fn checkpoint(&self, bytes: &[u8]) -> Res<()> {
        let (mut f, name) = self.create("state")?;
        let result = (|| {
            super::fault::hit("checkpoint_write")?;
            f.write_all(bytes).map_err(|e| e.to_string())?;
            f.sync_all().map_err(|e| e.to_string())?;
            drop(f);
            super::fault::hit("checkpoint_before")?;
            let a = CString::new(name.as_str()).map_err(|e| e.to_string())?;
            let rc = unsafe {
                libc::renameat(
                    self.dir.as_raw_fd(),
                    a.as_ptr(),
                    self.dir.as_raw_fd(),
                    c"checkpoint".as_ptr(),
                )
            };
            if rc != 0 {
                return Err(std::io::Error::last_os_error().to_string());
            }
            self.dir.sync_all().map_err(|e| e.to_string())?;
            super::fault::hit("checkpoint_after")
        })();
        if result.is_err() {
            let _ = self.remove(&name);
        }
        result
    }

    pub fn checkpoint_bytes(&self) -> Res<Option<Vec<u8>>> {
        match self.openat_io("checkpoint", libc::O_RDONLY, 0) {
            Ok(mut f) => {
                let mut bytes = Vec::new();
                f.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
                Ok(Some(bytes))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("checkpoint: {e}")),
        }
    }

    pub(super) fn append_record(
        &self,
        journal: Journal,
        committed: u64,
        record: &[u8],
    ) -> Res<u64> {
        let end = committed
            .checked_add(record.len() as u64 + 1)
            .ok_or("journal offset overflow")?;
        let flags = libc::O_RDWR | if committed == 0 { libc::O_CREAT } else { 0 };
        let mut file = self.openat(journal.name(), flags, 0o600)?;
        let size = journal_size(&file, committed)?;
        if size != committed {
            // A failed append or checkpoint publication can leave an uncommitted tail.
            file.set_len(committed).map_err(|e| e.to_string())?;
        }
        file.seek(SeekFrom::Start(committed))
            .map_err(|e| e.to_string())?;
        super::fault::hit("receipt_before")?;
        file.write_all(record).map_err(|e| e.to_string())?;
        super::fault::hit("receipt_partial")?;
        file.write_all(b"\n").map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        if committed == 0 {
            self.dir.sync_all().map_err(|e| e.to_string())?;
        }
        super::fault::hit("receipt_after")?;
        Ok(end)
    }

    pub(super) fn visit_records<T: DeserializeOwned>(
        &self,
        journal: Journal,
        committed: u64,
        mut visit: impl FnMut(T) -> Res<()>,
    ) -> Res<()> {
        if committed == 0 {
            return Ok(());
        }
        let file = self.openat(journal.name(), libc::O_RDONLY, 0)?;
        journal_size(&file, committed)?;
        let mut reader = BufReader::new(file.take(committed));
        let mut line = Vec::new();
        let mut remaining = committed;
        while remaining != 0 {
            line.clear();
            let read = reader
                .read_until(b'\n', &mut line)
                .map_err(|e| e.to_string())?;
            if read == 0 || line.last() != Some(&b'\n') {
                return Err("journal has an incomplete committed record".into());
            }
            visit(serde_json::from_slice(&line).map_err(|e| format!("journal record: {e}"))?)?;
            remaining -= read as u64;
        }
        Ok(())
    }

    pub(super) fn remove_journal(&self, journal: Journal) -> Res<()> {
        self.remove(journal.name())
    }

    pub fn remove(&self, name: &str) -> Res<()> {
        if name.contains('/') || name.contains('\0') {
            return Err("bad staging name".into());
        }
        let c = CString::new(name).map_err(|e| e.to_string())?;
        let rc = unsafe { libc::unlinkat(self.dir.as_raw_fd(), c.as_ptr(), 0) };
        if rc != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::NotFound {
                return Ok(());
            }
            return Err(error.to_string());
        }
        self.dir.sync_all().map_err(|e| e.to_string())
    }

    pub fn sweep_recorded(&self, names: &[String], keep: &[&str]) -> Res<()> {
        for name in names {
            if keep.contains(&name.as_str()) {
                continue;
            }
            if self.lookup(name)?.is_some() {
                self.remove(name)?;
            }
        }
        Ok(())
    }
}

fn journal_size(file: &File, committed: u64) -> Res<u64> {
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.mode() & 0o777 != 0o600 || metadata.len() < committed {
        return Err("journal is not private or is shorter than the checkpoint".into());
    }
    Ok(metadata.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn sweep_uses_open_directory_after_path_is_replaced() {
        let t = TempDir::new("stage-dir-replaced");
        let original = t.join("stage");
        let stage = Owner::open(&original, "fixture").unwrap();
        let (f, name) = stage.create("pack").unwrap();
        drop(f);
        let moved = t.join("moved");
        fs::rename(&original, &moved).unwrap();
        fs::create_dir(&original).unwrap();
        fs::write(original.join("pack-replacement"), b"keep").unwrap();
        stage
            .sweep_recorded(std::slice::from_ref(&name), &[])
            .unwrap();
        assert!(!moved.join(name).exists());
        assert_eq!(
            fs::read(original.join("pack-replacement")).unwrap(),
            b"keep"
        );
    }

    #[test]
    fn seal_rejects_a_nonregular_entry() {
        let t = TempDir::new("stage-nonregular");
        let stage = Owner::open(&t.join("stage"), "fixture").unwrap();
        fs::DirBuilder::new()
            .mode(0o600)
            .create(t.join("stage/pack-fake"))
            .unwrap();
        assert!(stage.seal("pack-fake".into()).is_err());
    }

    #[test]
    fn staging_marker_rejects_unowned_namespaces() {
        let t = TempDir::new("stage-marker");
        let path = t.join("stage");
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(path.join("pack-someone-else"), b"keep").unwrap();
        assert!(Owner::open(&path, "fixture").is_err());
        assert_eq!(fs::read(path.join("pack-someone-else")).unwrap(), b"keep");
        fs::remove_file(path.join("pack-someone-else")).unwrap();
        drop(Owner::open(&path, "fixture").unwrap());
        assert!(Owner::open(&path, "another-repository").is_err());
    }

    #[test]
    fn run_plan_refuses_tmpfs_staging() {
        let t = TempDir::new("stage-tmpfs-policy");
        let path = t.join("stage");
        let mut info = unsafe { std::mem::zeroed::<libc::statfs>() };
        let c = CString::new(t.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::statfs(c.as_ptr(), &mut info) }, 0);
        if info.f_type == 0x01021994 {
            assert!(Owner::open_with_policy(&path, "fixture", false).is_err());
        }
    }
}
