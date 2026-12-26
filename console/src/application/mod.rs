//! SQLite record recovery from an exact read-only guest recovery point.
mod sqlite;
#[cfg(test)]
mod tests;
mod wal;

use crate::operation_lock::OperationLock;
use crate::{
    act::{self, ActResult, Log},
    browse, engine_act, inventory, media,
    model::Inventory,
    paths::{DOWNLOADS, GROUP, STATE_DIR},
    repository::checksum,
    staged_vm, sys,
    timefmt::now,
    validate::{self, RecoveryPoint},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Read},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, chown},
    path::{Path, PathBuf},
};

type Res<T> = Result<T, String>;
const TTL: i64 = 3600;
const MAX_BYTES: u64 = 512 * 1024 * 1024;
const RESERVE: u64 = 1024 * 1024 * 1024;
const MAX_STAGES: usize = 4;
const REPORT_MAX: u64 = 2 * 1024 * 1024;
const DB: &str = "guest.sqlite";
const WAL: &str = "guest.sqlite-wal";
const OUTPUT_PREFIX: &str = ".sqlite-output-";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "origin", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Guest {
    Engine {
        snapshot: String,
        disk: String,
        path: String,
    },
    VmExport {
        stage: String,
        vm: String,
        point: String,
        disk: String,
        path: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Task {
    Stage {
        guest: Guest,
    },
    Page {
        stage: String,
        table: String,
        search: String,
        offset: usize,
    },
    Export {
        stage: String,
        table: String,
        keys: Vec<String>,
    },
    Close {
        stage: String,
    },
}

impl Guest {
    fn path(&self) -> &str {
        match self {
            Self::Engine { path, .. } | Self::VmExport { path, .. } => path,
        }
    }

    fn point(&self) -> RecoveryPoint {
        match self {
            Self::Engine { snapshot, .. } => RecoveryPoint::Engine(snapshot.clone()),
            Self::VmExport { vm, point, .. } => RecoveryPoint::Vm(format!("{vm}|{point}")),
        }
    }

    fn with_files<T>(&self, log: &mut Log, f: impl FnOnce(&Path) -> Res<T>) -> Res<T> {
        match self {
            Self::Engine { snapshot, disk, .. } => {
                let root = engine_act::ensure_guest(snapshot, disk, log)?;
                f(Path::new(&root))
            }
            Self::VmExport {
                stage,
                vm,
                point,
                disk,
                path,
            } => staged_vm::with_guest(
                staged_vm::Target {
                    stage,
                    vm,
                    point,
                    disk,
                    path,
                },
                f,
            ),
        }
    }
}

impl Task {
    pub fn summary(&self) -> &'static str {
        match self {
            Self::Stage { .. } => "open SQLite database from guest recovery point",
            Self::Page { .. } => "browse SQLite recovery records",
            Self::Export { .. } => "export selected SQLite recovery records",
            Self::Close { .. } => "close SQLite recovery workspace",
        }
    }

    pub fn point(&self) -> Option<RecoveryPoint> {
        match self {
            Self::Stage { guest } => Some(guest.point()),
            _ => None,
        }
    }

    pub fn validate(&self, inv: &Inventory) -> Res<()> {
        match self {
            Self::Stage { guest } => {
                let path = guest.path();
                if path == "/" || !browse::guest_path_ok(path) {
                    return Err("Choose a regular file in the selected guest disk.".into());
                }
                match guest {
                    Guest::Engine {
                        snapshot,
                        disk,
                        path,
                    } => validate::engine_guest_path(inv, snapshot, disk, path),
                    Guest::VmExport {
                        stage,
                        vm,
                        point,
                        disk,
                        path,
                    } => staged_vm::Target {
                        stage,
                        vm,
                        point,
                        disk,
                        path,
                    }
                    .validate(inv, true),
                }
            }
            Self::Page {
                stage,
                table,
                search,
                offset,
            } if validate::id_ok(stage)
                && sqlite::name_ok(table)
                && search.len() <= 160
                && !search.chars().any(char::is_control)
                && *offset <= sqlite::MAX_OFFSET
                && offset.is_multiple_of(sqlite::PAGE) =>
            {
                Ok(())
            }
            Self::Export { stage, table, keys }
                if validate::id_ok(stage)
                    && sqlite::name_ok(table)
                    && sqlite::selection_ok(keys) =>
            {
                Ok(())
            }
            Self::Close { stage } if validate::id_ok(stage) => Ok(()),
            _ => Err(
                "Choose a current SQLite workspace, supported table, and valid record selection."
                    .into(),
            ),
        }
    }

    pub fn execute(&self, id: &str, log: &mut Log, result: &mut ActResult) -> Res<String> {
        let root = Storage::system();
        let account = inventory::uid_of(GROUP)
            .zip(sys::gid_of(GROUP))
            .filter(|(uid, gid)| *uid != 0 && *gid != 0)
            .ok_or("The dedicated Airgap account is required for SQLite recovery.")?;
        let sqlite = sqlite::Sqlite {
            executable: Path::new("/usr/bin/sqlite3"),
            account: Some(account),
        };
        match self {
            Self::Stage { guest } => {
                let _guard = root.lock(true, true)?;
                root.prune(now())?;
                let count = fs::read_dir(&root.dir)
                    .map_err(|_| "Cannot list SQLite workspaces.")?
                    .flatten()
                    .filter(|entry| entry.file_name().to_str().is_some_and(is_workspace))
                    .count();
                if count >= MAX_STAGES {
                    return Err("Close an existing SQLite workspace before opening another.".into());
                }
                let free = sys::df(&root.dir.to_string_lossy()).map_or(0, |(_, free)| free);
                let limit = MAX_BYTES.min(free.saturating_sub(RESERVE));
                let staged = Pending::new(
                    root.dir.join(format!(".pending-{id}")),
                    root.owner,
                    root.group,
                    0o750,
                )?;
                let copy = Pending::new(staged.0.join("copy"), root.owner, root.group, 0o750)?;
                let (has_wal, commits) = guest.with_files(log, |mount| {
                    root.take_files(mount, guest.path(), &copy.0, limit)
                })?;
                let path = staged.0.join(DB);
                let db = root.seal_copy(&copy.0, &path, &sqlite, limit)?;
                drop(copy);
                sqlite.check(&path)?;
                let tables = sqlite.tables(&path)?;
                let point = guest.point();
                let at = now();
                let meta = Workspace {
                    point: point.clone(),
                    created: at,
                    db,
                };
                root.save(&staged.0.join("workspace.json"), &meta)?;
                root.publish(&staged, id, &json!({"stage":id,"tables":tables,"expires_at":at+TTL,"wal_commits":commits,"has_wal":has_wal}))?;
                result.recovery_point = Some(point);
                Ok(format!(
                    "SQLite workspace verified. {} ordinary tables are available.",
                    tables.len()
                ))
            }
            Self::Page {
                stage,
                table,
                search,
                offset,
            } => {
                let _guard = root.lock(false, false)?;
                let meta = root.open(stage, now())?;
                let path = root.dir.join(stage).join(DB);
                let scope = meta.scope(stage, table)?;
                let page = sqlite.page(&path, &scope, table, search, *offset)?;
                root.open(stage, now())?;
                root.save_report(id, &json!({"stage":stage,"table":table,"page":page}))?;
                result.recovery_point = Some(meta.point);
                Ok("SQLite page ready.".into())
            }
            Self::Export { stage, table, keys } => {
                let _guard = root.lock(false, false)?;
                let meta = root.open(stage, now())?;
                let path = root.dir.join(stage).join(DB);
                let scope = meta.scope(stage, table)?;
                let pending = Pending::new(
                    Path::new(DOWNLOADS).join(format!("{OUTPUT_PREFIX}{id}")),
                    account.0,
                    Some(account.1),
                    0o700,
                )?;
                let output = pending.0.join("selection.sqlite3");
                let rows = sqlite.export(&path, &scope, table, keys, &output)?;
                root.open(stage, now())?;
                pending.protect(root.owner, root.group, 0o750)?;
                let md = fs::symlink_metadata(&output)
                    .map_err(|_| "SQLite did not produce an output file.")?;
                if !md.is_file()
                    || md.uid() != account.0
                    || md.nlink() != 1
                    || md.len() > 24 * 1024 * 1024
                {
                    return Err("SQLite did not produce a private regular output file.".into());
                }
                let file = format!("{id}.file");
                act::finish_download(output.to_str().expect("local fixed output path"))?;
                media::rename_new(&output, &Path::new(DOWNLOADS).join(&file))
                    .map_err(|_| "A download already uses this request ID.")?;
                result.download = Some(file);
                result.download_name = Some("selected-records.sqlite3".into());
                result.recovery_point = Some(meta.point);
                Ok(format!(
                    "Verified {rows} selected records in a new SQLite database."
                ))
            }
            Self::Close { stage } => {
                let _guard = root.lock(true, false)?;
                root.close(stage)?;
                Ok("SQLite workspace closed.".into())
            }
        }
    }
}

struct Pending(PathBuf);

impl Pending {
    fn new(path: PathBuf, owner: u32, group: Option<u32>, mode: u32) -> Res<Self> {
        fs::DirBuilder::new()
            .mode(mode)
            .create(&path)
            .map_err(|_| "Cannot create a private SQLite workspace.")?;
        let pending = Self(path);
        pending.protect(owner, group, mode)?;
        Ok(pending)
    }

    fn protect(&self, owner: u32, group: Option<u32>, mode: u32) -> Res<()> {
        chown(&self.0, Some(owner), group)
            .and_then(|()| fs::set_permissions(&self.0, fs::Permissions::from_mode(mode)))
            .map_err(|_| "Cannot set SQLite workspace ownership.".into())
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct FileStamp {
    inode: u64,
    device: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileStamp {
    fn read(path: &Path) -> Res<Self> {
        let md =
            fs::symlink_metadata(path).map_err(|_| "A SQLite recovery file is unavailable.")?;
        if !md.is_file() {
            return Err("SQLite recovery requires regular files.".into());
        }
        Ok(Self {
            inode: md.ino(),
            device: md.dev(),
            size: md.len(),
            modified: (md.mtime(), md.mtime_nsec()),
            changed: (md.ctime(), md.ctime_nsec()),
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Workspace {
    point: RecoveryPoint,
    created: i64,
    db: FileStamp,
}

impl Workspace {
    fn scope(&self, id: &str, table: &str) -> Res<String> {
        serde_json::to_vec(&(id, table, self))
            .map(|bytes| checksum(&bytes))
            .map_err(|_| "Cannot bind the record selection to this recovery point.".into())
    }
}

struct Storage {
    dir: PathBuf,
    owner: u32,
    group: Option<u32>,
}

fn is_workspace(name: &str) -> bool {
    validate::id_ok(name.strip_prefix(".pending-").unwrap_or(name))
}

impl Storage {
    fn system() -> Self {
        Self {
            dir: Path::new(STATE_DIR).join("application-recovery"),
            owner: 0,
            group: sys::gid_of(GROUP),
        }
    }

    fn lock(&self, exclusive: bool, create: bool) -> Res<OperationLock> {
        if create {
            match fs::DirBuilder::new().mode(0o700).create(&self.dir) {
                Ok(()) => chown(&self.dir, Some(self.owner), self.group)
                    .and_then(|()| {
                        fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o750))
                    })
                    .map_err(|_| "Cannot set SQLite storage ownership and permissions.")?,
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
                Err(_) => return Err("Cannot prepare SQLite staging storage.".into()),
            }
        }
        let md =
            fs::symlink_metadata(&self.dir).map_err(|_| "No SQLite recovery workspace is open.")?;
        if !md.is_dir() || md.uid() != self.owner || md.mode() & 0o027 != 0 {
            return Err("Invalid SQLite staging storage ownership.".into());
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.dir.join(".lock"))
            .map_err(|_| "Cannot open the SQLite workspace lock.")?;
        let file = OperationLock::of(file);
        let locked = if exclusive {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        locked.map_err(
            |_| "Another SQLite operation is using this workspace. Try again when it finishes.",
        )?;
        Ok(file)
    }

    fn save(&self, path: &Path, value: &impl Serialize) -> Res<()> {
        let json =
            serde_json::to_vec(value).map_err(|_| "Cannot encode the SQLite recovery result.")?;
        if json.len() as u64 > REPORT_MAX {
            return Err("The SQLite recovery result exceeds its limit.".into());
        }
        sys::write_atomic(
            path.to_str().ok_or("Invalid SQLite recovery path.")?,
            &json,
            0o640,
            self.group,
        )
    }

    fn save_report(&self, id: &str, report: &Value) -> Res<()> {
        self.save(&self.dir.join(format!("{id}.json")), report)
    }

    fn publish(&self, staged: &Pending, id: &str, report: &Value) -> Res<()> {
        self.save(&staged.0.join("stage.json"), report)?;
        media::rename_new(&staged.0, &self.dir.join(id))
            .map_err(|_| "The SQLite workspace already exists or cannot be published.".into())
    }

    fn report(&self, id: &str, at: i64) -> Option<Value> {
        let bytes = self
            .read(&self.dir.join(id).join("stage.json"), REPORT_MAX)
            // Page and legacy stage reports use the request ID in the storage root.
            .or_else(|_| self.read(&self.dir.join(format!("{id}.json")), REPORT_MAX))
            .ok()?;
        let report: Value = serde_json::from_slice(&bytes).ok()?;
        self.open(report["stage"].as_str()?, at).ok()?;
        Some(report)
    }

    fn read(&self, path: &Path, max: u64) -> Res<Vec<u8>> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|_| "The SQLite workspace or report has expired.")?;
        let md = file
            .metadata()
            .map_err(|_| "Cannot inspect the SQLite recovery file.")?;
        if !md.is_file() || md.uid() != self.owner || md.mode() & 0o027 != 0 || md.len() > max {
            return Err("Invalid SQLite recovery file ownership or length.".into());
        }
        let mut bytes = Vec::new();
        file.take(max + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "Cannot read the SQLite recovery file.")?;
        if bytes.len() as u64 > max {
            return Err("SQLite recovery file exceeds its limit.".into());
        }
        Ok(bytes)
    }

    fn workspace_dir(&self, id: &str) -> Res<Option<PathBuf>> {
        if !validate::id_ok(id) {
            return Err("Invalid SQLite workspace ID.".into());
        }
        let dir = self.dir.join(id);
        let md = match fs::symlink_metadata(&dir) {
            Ok(md) => md,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("Cannot inspect the SQLite workspace directory.".into()),
        };
        if !md.is_dir() || md.uid() != self.owner || md.mode() & 0o027 != 0 {
            return Err("Invalid SQLite workspace directory.".into());
        }
        Ok(Some(dir))
    }

    fn close(&self, id: &str) -> Res<()> {
        if let Some(dir) = self.workspace_dir(id)? {
            fs::remove_dir_all(dir).map_err(|_| "Cannot close the SQLite workspace.")?;
        }
        Ok(())
    }

    fn open(&self, id: &str, at: i64) -> Res<Workspace> {
        let dir = self
            .workspace_dir(id)?
            .ok_or("The SQLite workspace has expired.")?;
        let meta: Workspace =
            serde_json::from_slice(&self.read(&dir.join("workspace.json"), 128 * 1024)?)
                .map_err(|_| "The SQLite workspace record is malformed.")?;
        if !fresh(meta.created, at) {
            return Err("The SQLite workspace has expired. Open the recovery point again.".into());
        }
        if meta.db != FileStamp::read(&dir.join(DB))? {
            return Err(
                "The staged SQLite database changed. Open the guest recovery point again.".into(),
            );
        }
        Ok(meta)
    }

    fn take_files(&self, root: &Path, guest: &str, dir: &Path, limit: u64) -> Res<(bool, usize)> {
        let main = browse::resolve(root, guest)?;
        let wal_path = format!("{guest}-wal");
        let sibling = |suffix: &str| {
            let mut path = main.as_os_str().to_os_string();
            path.push(suffix);
            PathBuf::from(path)
        };
        let optional = |suffix: &str| match fs::symlink_metadata(sibling(suffix)) {
            Ok(_) => FileStamp::read(&sibling(suffix)).map(Some),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(_) => Err("A SQLite sidecar cannot be inspected.".into()),
        };
        let before = FileStamp::read(&main)?;
        let wal_before = optional("-wal")?;
        if optional("-journal")?.is_some_and(|journal| journal.size != 0) {
            return Err("This recovery point has a rollback journal. Use a checkpointed SQLite recovery point.".into());
        }
        if before
            .size
            .saturating_add(wal_before.as_ref().map_or(0, |wal| wal.size))
            > limit
        {
            return Err(
                "The SQLite database and WAL exceed the 512 MiB or available-space limit.".into(),
            );
        }
        let copied = browse::copy_out(root, guest, &dir.join(DB), limit)?;
        let wal_copied = if wal_before.is_some() {
            Some(browse::copy_out(
                root,
                &wal_path,
                &dir.join(WAL),
                limit.saturating_sub(copied),
            )?)
        } else {
            None
        };
        if before != FileStamp::read(&main)?
            || wal_before != optional("-wal")?
            || optional("-journal")?.is_some_and(|journal| journal.size != 0)
            || copied != before.size
            || wal_copied != wal_before.as_ref().map(|wal| wal.size)
        {
            return Err("The SQLite database or its sidecar changed during staging.".into());
        }
        let page = wal::page_size(&dir.join(DB))?;
        let has_wal = wal_before.is_some();
        let commits = if has_wal {
            wal::verify(&dir.join(WAL), page)?
        } else {
            0
        };
        Ok((has_wal, commits))
    }

    fn seal_copy(
        &self,
        dir: &Path,
        target: &Path,
        sqlite: &sqlite::Sqlite<'_>,
        limit: u64,
    ) -> Res<FileStamp> {
        let source = dir.join(DB);
        let wal = dir.join(WAL);
        if fs::symlink_metadata(&wal).is_ok_and(|md| md.len() > 0) {
            if let Some((uid, gid)) = sqlite.account {
                // SQLite creates its own disposable WAL index alongside these copies.
                for (path, mode) in [
                    (source.as_path(), 0o600),
                    (wal.as_path(), 0o600),
                    (dir, 0o700),
                ] {
                    chown(path, Some(uid), Some(gid))
                        .and_then(|()| fs::set_permissions(path, fs::Permissions::from_mode(mode)))
                        .map_err(|_| "Cannot prepare the private SQLite checkpoint.")?;
                }
            }
            sqlite.checkpoint(&source, limit)?;
            match fs::symlink_metadata(wal) {
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Ok(md) if md.is_file() && md.len() == 0 => {}
                _ => return Err("SQLite left frames in the copied WAL after checkpointing.".into()),
            }
            chown(dir, Some(self.owner), self.group)
                .and_then(|()| fs::set_permissions(dir, fs::Permissions::from_mode(0o750)))
                .map_err(|_| "Cannot seal the private SQLite checkpoint.")?;
        }
        let md = fs::symlink_metadata(&source)
            .map_err(|_| "The SQLite checkpoint did not produce a database.")?;
        if !md.is_file() || md.nlink() != 1 || md.len() > limit {
            return Err("The SQLite checkpoint did not produce a bounded regular database.".into());
        }
        media::rename_new(&source, target)
            .map_err(|_| "Cannot publish the checked SQLite copy.")?;
        chown(target, Some(self.owner), self.group)
            .and_then(|()| fs::set_permissions(target, fs::Permissions::from_mode(0o440)))
            .map_err(|_| "Cannot protect the staged SQLite database.")?;
        FileStamp::read(target)
    }

    fn prune(&self, at: i64) -> Res<()> {
        for entry in fs::read_dir(&self.dir)
            .map_err(|_| "Cannot list SQLite recovery storage.")?
            .flatten()
        {
            let Ok(md) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if md.uid() != self.owner || md.mtime() > at - TTL {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if md.is_dir() && is_workspace(name) {
                let _ = fs::remove_dir_all(entry.path());
            } else if md.is_file() && name.strip_suffix(".json").is_some_and(validate::id_ok) {
                let _ = fs::remove_file(entry.path());
            }
        }
        Ok(())
    }
}

pub fn report(id: &str, finished: i64, at: i64) -> Option<Value> {
    if !validate::id_ok(id) || !fresh(finished, at) {
        return None;
    }
    Storage::system().report(id, at)
}

fn fresh(created: i64, at: i64) -> bool {
    at.checked_sub(created)
        .is_some_and(|age| (0..TTL).contains(&age))
}

pub fn cleanup() {
    let root = Storage::system();
    if let Ok(_guard) = root.lock(true, false) {
        let at = now();
        let _ = root.prune(at);
        if let Ok(entries) = fs::read_dir(DOWNLOADS) {
            for entry in entries.flatten() {
                if entry.file_name().to_str().is_some_and(|name| {
                    name.strip_prefix(OUTPUT_PREFIX)
                        .is_some_and(validate::id_ok)
                }) && fs::symlink_metadata(entry.path())
                    .is_ok_and(|md| md.is_dir() && md.mtime() <= at - TTL)
                {
                    let _ = fs::remove_dir_all(entry.path());
                }
            }
        }
    }
}
