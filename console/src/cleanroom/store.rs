use super::{Record, Res};
use crate::{operation_lock::OperationLock, paths, sys, validate::id_ok};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, chown};
use std::path::{Path, PathBuf};

const DIRECTORY: &str = "/var/lib/airgap-console/cleanrooms";
const MAX_PLAN_BYTES: u64 = 2 * 1024 * 1024;

pub(super) struct Store {
    base: PathBuf,
    owner: u32,
    group: Option<u32>,
}

impl Store {
    pub(super) fn system() -> Self {
        Self {
            base: DIRECTORY.into(),
            owner: 0,
            group: sys::gid_of(paths::GROUP),
        }
    }

    #[cfg(test)]
    pub(super) fn fixture(base: PathBuf) -> Self {
        Self {
            base,
            owner: unsafe { libc::geteuid() },
            group: None,
        }
    }

    fn verify(&self) -> Res<bool> {
        match fs::symlink_metadata(&self.base) {
            Ok(meta) if meta.is_dir() && meta.uid() == self.owner && meta.mode() & 0o027 == 0 => {
                Ok(true)
            }
            Ok(_) => Err("Invalid cleanroom store ownership or permissions".into()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(_) => Err("Cannot inspect the cleanroom store".into()),
        }
    }

    pub(super) fn lock(&self) -> Res<OperationLock> {
        if !self.verify()? {
            match fs::DirBuilder::new().mode(0o750).create(&self.base) {
                Ok(()) => {
                    if let Some(gid) = self.group {
                        chown(&self.base, Some(self.owner), Some(gid))
                            .map_err(|_| "Cannot set the cleanroom store group")?;
                    }
                    fs::set_permissions(&self.base, fs::Permissions::from_mode(0o750))
                        .map_err(|_| "Cannot set the cleanroom store permissions")?;
                    File::open(self.base.parent().ok_or("Missing cleanroom store parent")?)
                        .and_then(|f| f.sync_all())
                        .map_err(|_| "Cannot sync the cleanroom store parent")?;
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
                Err(_) => return Err("Cannot create the cleanroom store".into()),
            }
            self.verify()?;
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.base.join("lock"))
            .map_err(|_| "Cannot open the cleanroom operation lock")?;
        self.check_file(&lock)?;
        OperationLock::acquire(lock, "Another cleanroom operation is running")
    }

    fn record_path(&self, id: &str) -> Res<PathBuf> {
        if !id_ok(id) {
            return Err("Invalid cleanroom plan identifier".into());
        }
        Ok(self.base.join(format!("{id}.json")))
    }

    pub(super) fn read(&self, id: &str) -> Res<Option<Record>> {
        let path = self.record_path(id)?;
        if !self.verify()? {
            return Ok(None);
        }
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("Cannot read the cleanroom plan".into()),
        };
        self.check_file(&file)?;
        let mut bytes = Vec::new();
        file.take(MAX_PLAN_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "Cannot read the cleanroom plan")?;
        if bytes.len() as u64 > MAX_PLAN_BYTES {
            return Err("Cleanroom plan exceeds its size limit".into());
        }
        let record: Record =
            serde_json::from_slice(&bytes).map_err(|_| "Malformed cleanroom plan")?;
        if record.id != id || record.schema != 1 {
            return Err("Unexpected identity in the stored cleanroom plan".into());
        }
        Ok(Some(record))
    }

    pub(super) fn write(&self, record: &Record) -> Res<()> {
        if !self.verify()? {
            return Err("Cleanroom store is unavailable".into());
        }
        let path = self.record_path(&record.id)?;
        let bytes = serde_json::to_vec(record).map_err(|_| "Cannot encode the cleanroom plan")?;
        if bytes.len() as u64 > MAX_PLAN_BYTES {
            return Err("Cleanroom plan exceeds its size limit".into());
        }
        let temp = self.base.join(format!(
            ".{}-{}",
            record.id,
            crate::serve::api::new_id(crate::timefmt::now())
        ));
        let write = (|| -> std::io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)?;
            if let Some(gid) = self.group {
                chown(&temp, Some(self.owner), Some(gid))?;
            }
            file.write_all(&bytes)?;
            file.set_permissions(fs::Permissions::from_mode(0o640))?;
            file.sync_all()?;
            fs::rename(&temp, path)?;
            sync(&self.base)
        })();
        if write.is_err() {
            let _ = fs::remove_file(&temp);
        }
        write.map_err(|_| "Cannot save the cleanroom checkpoint durably".into())
    }

    pub(super) fn list(&self) -> Res<Vec<Record>> {
        if !self.verify()? {
            return Ok(Vec::new());
        }
        let mut found = Vec::new();
        for entry in fs::read_dir(&self.base).map_err(|_| "Cannot list cleanroom plans")? {
            let entry = entry.map_err(|_| "Cannot inspect a cleanroom plan")?;
            let name = entry.file_name();
            if let Some(id) = name
                .to_str()
                .and_then(|name| name.strip_suffix(".json"))
                .filter(|id| id_ok(id))
                && let Some(record) = self.read(id)?
            {
                found.push(record);
            }
        }
        found.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(found)
    }
    fn check_file(&self, file: &File) -> Res<()> {
        let meta = file
            .metadata()
            .map_err(|_| "Cannot inspect the cleanroom state file")?;
        if !meta.is_file() || meta.uid() != self.owner || meta.mode() & 0o027 != 0 {
            return Err("Cleanroom state file is outside the root-owned store boundary".into());
        }
        Ok(())
    }
}

fn sync(path: &Path) -> std::io::Result<()> {
    File::open(path)?.sync_all()
}
