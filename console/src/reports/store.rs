use super::{
    Ledger, Res,
    schedule::{Archive, ArchiveMeta, ScheduleFile, archive_id_ok},
};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, chown},
    path::{Path, PathBuf},
};

const MAX_LEDGER: u64 = 128 * 1024 * 1024;
pub(super) const MAX_REPORT: u64 = 24 * 1024 * 1024;
const MAX_INDEX: u64 = 128 * 1024;

/// The Console may read these files through its group. Only root creates or mutates them.
pub(super) struct Store {
    root: PathBuf,
    owner: u32,
    group: Option<u32>,
}

pub(super) struct WriteLock(File);

impl Drop for WriteLock {
    fn drop(&mut self) {
        // A process fork can briefly inherit this descriptor. Release the writer explicitly.
        let _ = self.0.unlock();
    }
}

impl Store {
    pub(super) fn system() -> Self {
        Self {
            root: Path::new(crate::paths::STATE_DIR).join("reports"),
            owner: 0,
            group: crate::sys::gid_of(crate::paths::GROUP),
        }
    }

    #[cfg(test)]
    pub(super) fn test(root: &Path) -> Self {
        Self {
            root: root.into(),
            owner: unsafe { libc::geteuid() },
            group: None,
        }
    }

    fn archives_dir(&self) -> PathBuf {
        self.root.join("archive")
    }

    fn folder(&self, path: &Path, create: bool) -> Res<bool> {
        if create {
            match DirBuilder::new().mode(0o750).create(path) {
                Ok(()) => {
                    if let Some(group) = self.group {
                        chown(path, Some(self.owner), Some(group))
                            .map_err(|_| "Cannot set reporting directory group.")?;
                    }
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(_) => return Err("Cannot create reporting directory.".into()),
            }
        }
        match fs::symlink_metadata(path) {
            Ok(meta)
                if meta.is_dir()
                    && meta.uid() == self.owner
                    && meta.mode() & 0o027 == 0
                    && self.group.is_none_or(|gid| meta.gid() == gid) =>
            {
                Ok(true)
            }
            Err(e) if e.kind() == ErrorKind::NotFound && !create => Ok(false),
            _ => Err("Reporting directory has invalid ownership, access or type.".into()),
        }
    }

    pub(super) fn lock(&self) -> Res<WriteLock> {
        #[cfg(not(test))]
        if self.group.is_none() {
            return Err("Reporting requires the installed console group.".into());
        }
        self.folder(&self.root, true)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.root.join("write.lock"))
            .map_err(|_| "Cannot open reporting lock.")?;
        let meta = lock
            .metadata()
            .map_err(|_| "Cannot inspect reporting lock.")?;
        if !meta.is_file()
            || meta.uid() != self.owner
            || meta.mode() & 0o077 != 0
            || meta.nlink() != 1
        {
            return Err("Reporting lock has invalid ownership, access or type.".into());
        }
        lock.try_lock()
            .map_err(|_| "Another reporting write is active. Try again.")?;
        let lock = WriteLock(lock);
        self.folder(&self.archives_dir(), true)?;
        self.remove_interrupted_writes(&self.root)?;
        self.remove_interrupted_writes(&self.archives_dir())?;
        Ok(lock)
    }

    fn remove_interrupted_writes(&self, dir: &Path) -> Res<()> {
        for entry in fs::read_dir(dir).map_err(|_| "Cannot inspect reporting writes.")? {
            let entry = entry.map_err(|_| "Cannot inspect reporting writes.")?;
            let name = entry.file_name();
            if name
                .to_str()
                .and_then(|name| name.strip_prefix(".write-"))
                .is_some_and(|suffix| {
                    suffix.len() == 24
                        && suffix
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                })
                && fs::symlink_metadata(entry.path()).is_ok_and(|meta| {
                    meta.is_file() && meta.uid() == self.owner && meta.nlink() == 1
                })
            {
                fs::remove_file(entry.path())
                    .map_err(|_| "Cannot remove an interrupted reporting write.")?;
            }
        }
        Ok(())
    }

    fn read<T: DeserializeOwned>(&self, path: &Path, max: u64) -> Res<Option<T>> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("Cannot open reporting state.".into()),
        };
        let meta = file
            .metadata()
            .map_err(|_| "Cannot inspect reporting state.")?;
        if !meta.is_file()
            || meta.uid() != self.owner
            || meta.mode() & 0o037 != 0
            || self.group.is_some_and(|gid| meta.gid() != gid)
            || meta.len() > max
            || meta.nlink() != 1
        {
            return Err("Reporting state has invalid ownership, access, type or size.".into());
        }
        let mut data = Vec::with_capacity(meta.len() as usize);
        file.take(max + 1)
            .read_to_end(&mut data)
            .map_err(|_| "Cannot read reporting state.")?;
        if data.len() as u64 > max {
            return Err("Reporting state exceeds its limit.".into());
        }
        serde_json::from_slice(&data)
            .map(Some)
            .map_err(|_| "Reporting state cannot be decoded.".into())
    }

    fn write<T: Serialize>(&self, path: &Path, value: &T, max: u64) -> Res<()> {
        let data = serde_json::to_vec(value).map_err(|_| "Cannot encode reporting state.")?;
        if data.len() as u64 > max {
            return Err("Reporting state exceeds its limit.".into());
        }
        let parent = path.parent().ok_or("Invalid reporting state path.")?;
        let mut nonce = [0u8; 12];
        use ring::rand::SecureRandom;
        ring::rand::SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| "Cannot reserve reporting write.")?;
        let suffix: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
        let tmp = parent.join(format!(".write-{suffix}"));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o640)
            .open(&tmp)
            .map_err(|_| "Cannot reserve reporting write.")?;
        let result = (|| {
            if let Some(group) = self.group {
                file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o640))?;
                std::os::unix::fs::fchown(&file, Some(self.owner), Some(group))?;
            }
            file.write_all(&data)?;
            file.sync_all()?;
            fs::rename(&tmp, path)?;
            File::open(parent)?.sync_all()
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result.map_err(|_| "Cannot commit reporting state.".into())
    }

    pub(super) fn ledger(&self) -> Res<Ledger> {
        if !self.folder(&self.root, false)? {
            return Ok(Ledger::default());
        }
        let ledger: Ledger = self
            .read(&self.root.join("history.json"), MAX_LEDGER)?
            .unwrap_or_default();
        if ledger.version != 1 {
            return Err("Unsupported reporting history version.".into());
        }
        Ok(ledger)
    }

    pub(super) fn save_ledger(&self, ledger: &Ledger) -> Res<()> {
        self.write(&self.root.join("history.json"), ledger, MAX_LEDGER)
    }

    pub(super) fn schedules(&self) -> Res<ScheduleFile> {
        if !self.folder(&self.root, false)? {
            return Ok(ScheduleFile::default());
        }
        let file: ScheduleFile = self
            .read(&self.root.join("schedules.json"), MAX_INDEX)?
            .unwrap_or_default();
        file.validate_stored()?;
        Ok(file)
    }

    pub(super) fn save_schedules(&self, schedules: &ScheduleFile) -> Res<()> {
        self.write(&self.root.join("schedules.json"), schedules, MAX_INDEX)
    }

    pub(super) fn archive(&self, id: &str) -> Res<Option<Archive>> {
        if !archive_id_ok(id) {
            return Err("Invalid report archive ID.".into());
        }
        if !self.folder(&self.root, false)? || !self.folder(&self.archives_dir(), false)? {
            return Ok(None);
        }
        let doc: Option<Archive> =
            self.read(&self.archives_dir().join(format!("{id}.json")), MAX_REPORT)?;
        if doc
            .as_ref()
            .is_some_and(|doc| doc.meta.id != id || doc.meta.version != 1)
        {
            return Err("Invalid report archive.".into());
        }
        Ok(doc)
    }

    pub(super) fn save_archive(&self, archive: &Archive) -> Res<()> {
        self.write(
            &self
                .archives_dir()
                .join(format!("{}.json", archive.meta.id)),
            archive,
            MAX_REPORT,
        )
    }

    pub(super) fn archive_meta(&self, id: &str) -> Res<Option<ArchiveMeta>> {
        let found: Option<ArchiveMeta> =
            self.read(&self.archives_dir().join(format!("{id}.meta")), MAX_INDEX)?;
        if found
            .as_ref()
            .is_some_and(|meta| meta.id != id || meta.version != 1)
        {
            return Err("Invalid report archive metadata.".into());
        }
        Ok(found)
    }

    pub(super) fn save_archive_meta(&self, meta: &ArchiveMeta) -> Res<()> {
        self.write(
            &self.archives_dir().join(format!("{}.meta", meta.id)),
            meta,
            MAX_INDEX,
        )
    }

    pub(super) fn archives(&self) -> Res<Vec<ArchiveFile>> {
        if !self.folder(&self.root, false)? || !self.folder(&self.archives_dir(), false)? {
            return Ok(vec![]);
        }
        let mut files = Vec::new();
        for entry in fs::read_dir(self.archives_dir()).map_err(|_| "Cannot list report archive.")? {
            let entry = entry.map_err(|_| "Cannot list report archive entry.")?;
            let filename = entry.file_name();
            let Some(id) = filename
                .to_str()
                .and_then(|s| s.strip_suffix(".json"))
                .filter(|id| archive_id_ok(id))
            else {
                continue;
            };
            let meta = fs::symlink_metadata(entry.path())
                .map_err(|_| "Cannot inspect report archive entry.")?;
            if meta.is_file()
                && meta.uid() == self.owner
                && meta.mode() & 0o037 == 0
                && meta.nlink() == 1
            {
                let slot = id
                    .rsplit_once('-')
                    .and_then(|(_, slot)| slot.parse().ok())
                    .unwrap_or(0);
                files.push(ArchiveFile {
                    id: id.into(),
                    size: meta.len(),
                    slot,
                });
            }
        }
        files.sort_unstable_by(|a, b| b.slot.cmp(&a.slot).then_with(|| b.id.cmp(&a.id)));
        Ok(files)
    }

    pub(super) fn remove_archive(&self, id: &str) -> Res<()> {
        if !archive_id_ok(id) {
            return Err("Invalid report archive ID.".into());
        }
        for ext in ["meta", "json"] {
            match fs::remove_file(self.archives_dir().join(format!("{id}.{ext}"))) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(_) => return Err("Cannot expire report archive.".into()),
            }
        }
        File::open(self.archives_dir())
            .and_then(|dir| dir.sync_all())
            .map_err(|_| "Cannot commit report archive expiration.".into())
    }
}

pub(super) struct ArchiveFile {
    pub(super) id: String,
    pub(super) size: u64,
    pub(super) slot: i64,
}
