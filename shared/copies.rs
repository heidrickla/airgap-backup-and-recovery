//! One record per job and destination: the points still to be copied there and the sets that
//! hold the points already copied. The engine lists a point before the point exists, so no
//! cleanup ever sees one whose copy nobody knows about. The console takes it off again once it
//! is copied. Every change holds the lock of the folder.
use crate::operation_lock::OperationLock;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{ErrorKind, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, fchown},
    path::{Path, PathBuf},
};

pub const DIR: &str = "/var/lib/airgap-console/copies";
/// Tells the engine which copies the points of this run need, as JSON of `Owed`.
pub const ENV: &str = "AIRGAP_JOB_COPIES";

/// For how many days nobody can delete a copy in B2. The Console says so before a person chooses
/// it, and the engine locks everything a copy needs for at least as long.
#[allow(dead_code)] // The Console only checks its sentence against it.
pub const LOCK_DAYS: u64 = 30;

/// The copies every point of one job run needs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Owed {
    pub job: String,
    pub destinations: Vec<String>,
}

#[allow(dead_code)] // Only the engine makes points.
impl Owed {
    /// Lists a point for every destination, or for none. Returns where it was not listed yet.
    pub fn list(&self, dir: &Path, point: &str) -> Result<Vec<String>, String> {
        let _lock = lock(dir)?;
        let mut added = Vec::new();
        for destination in &self.destinations {
            match self.add(dir, destination, point) {
                Ok(false) => {}
                Ok(true) => added.push(destination.clone()),
                Err(e) => {
                    self.take_off(dir, point, &added);
                    return Err(e);
                }
            }
        }
        Ok(added)
    }

    fn add(&self, dir: &Path, destination: &str, point: &str) -> Result<bool, String> {
        let mut record = load(dir, &self.job, destination)?;
        if record.knows(point) {
            return Ok(false);
        }
        record.pending.push(point.into());
        // A new backup is worth a new try, however long the last failure said to wait.
        record.next = 0;
        save(dir, &record).map(|()| true)
    }

    /// Takes a point off the list that was never made.
    pub fn withdraw(&self, dir: &Path, point: &str, added: &[String]) {
        if let Ok(_lock) = lock(dir) {
            self.take_off(dir, point, added);
        }
    }

    // What stays listed is only looked for once and then let go.
    fn take_off(&self, dir: &Path, point: &str, added: &[String]) {
        for destination in added {
            if let Ok(mut record) = load(dir, &self.job, destination) {
                record.pending.retain(|name| name != point);
                let _ = save(dir, &record);
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub job: String,
    pub destination: String,
    pub pending: Vec<String>,
    #[serde(default)]
    pub sets: Vec<Set>,
    /// Failures in a row since the last good copy.
    #[serde(default)]
    pub attempts: u32,
    /// Not before this time, in Unix seconds.
    #[serde(default)]
    pub next: i64,
    #[serde(default)]
    pub last: Option<Last>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub failed: BTreeMap<String, Failed>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<Attempt>,
}

/// One copy under way, saved before it starts. The destination keeps the set under this id, so a
/// try after a lost answer finds what is there already.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Attempt {
    pub id: String,
    pub points: Vec<String>,
}

/// A point that cannot be copied as it is, while others can. It stays pending.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Failed {
    pub reason: String,
    pub attempts: u32,
    /// The Unix time before which it is left alone.
    pub next: i64,
}

impl Record {
    pub fn knows(&self, point: &str) -> bool {
        let copied = self.sets.iter().flat_map(|set| &set.points);
        copied.chain(&self.pending).any(|name| name == point)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Set {
    pub id: String,
    pub created: u64,
    pub bytes: u64,
    pub points: Vec<String>,
    /// The Unix time until which nobody can delete it, where the place locks its files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked_until: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Last {
    pub time: i64,
    pub ok: bool,
    pub message: String,
}

/// Every record in `dir`. None exist until a job names a destination. A record that cannot be
/// read is an error, since taking it for empty would let retention delete a waiting point.
pub fn read_all(dir: &Path) -> Result<Vec<Record>, String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("Cannot read the copy records: {e}")),
    };
    let mut records = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|e| format!("Cannot read the copy records: {e}"))?
            .path();
        if path.extension().is_some_and(|e| e == "json") {
            records.push(read(&path)?.ok_or("A copy record disappeared while it was read.")?);
        }
    }
    Ok(records)
}

pub fn read(path: &Path) -> Result<Option<Record>, String> {
    let name = || path.file_name().unwrap_or_default().to_string_lossy();
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| format!("The copy record {} is damaged.", name())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("Cannot read the copy record {}: {e}", name())),
    }
}

fn file(dir: &Path, job: &str, destination: &str) -> Result<PathBuf, String> {
    let plain = |name: &str| {
        (1..=64).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_@".contains(&b))
    };
    if !plain(job) || !plain(destination) {
        return Err("Invalid copy destination.".into());
    }
    Ok(dir.join(format!("{job}--{destination}.json")))
}

/// Held for every change of a record. Take no other lock while holding it.
pub fn lock(dir: &Path) -> Result<OperationLock, String> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o750)
        .create(dir)
        .and_then(|()| File::open(dir))
        .and_then(|folder| {
            show(&folder, 0o750)?;
            let folder = OperationLock::of(folder);
            folder.lock()?;
            Ok(folder)
        })
        .map_err(|e| format!("Cannot use the copy records: {e}"))
}

/// The web page runs as the group `airgap` and reads the records. Only root writes them,
/// whatever umask the service that made the file had.
fn show(file: &File, mode: u32) -> std::io::Result<()> {
    let now = file.metadata()?;
    // Only root has a group to give it to.
    let root = now.uid() == 0;
    if let Some(group) = root.then(page_group).flatten()
        && now.gid() != group
    {
        fchown(file, None, Some(group))?;
    }
    if now.mode() & 0o7777 != mode {
        file.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

fn page_group() -> Option<u32> {
    let groups = fs::read_to_string("/etc/group").ok()?;
    groups.lines().find_map(|line| {
        let mut fields = line.split(':');
        (fields.next() == Some("airgap")).then(|| fields.nth(1)?.parse().ok())?
    })
}

/// Lets the page read records that an earlier version made for root alone.
#[allow(dead_code)] // The Console does this for both.
pub fn show_all(dir: &Path) -> Result<(), String> {
    let _lock = lock(dir)?;
    let shown = fs::read_dir(dir).and_then(|entries| {
        for entry in entries {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == "json") {
                show(&File::open(path)?, 0o640)?;
            }
        }
        Ok(())
    });
    shown.map_err(|e| format!("Cannot use the copy records: {e}"))
}

pub fn load(dir: &Path, job: &str, destination: &str) -> Result<Record, String> {
    Ok(
        read(&file(dir, job, destination)?)?.unwrap_or_else(|| Record {
            job: job.into(),
            destination: destination.into(),
            ..Record::default()
        }),
    )
}

/// Synced before it counts, so a power cut cannot lose the list.
pub fn save(dir: &Path, record: &Record) -> Result<(), String> {
    save_with(dir, record, |folder| File::open(folder)?.sync_all())
}

fn save_with(
    dir: &Path,
    record: &Record,
    sync: impl Fn(&Path) -> std::io::Result<()>,
) -> Result<(), String> {
    let path = file(dir, &record.job, &record.destination)?;
    let bytes = serde_json::to_vec(record).map_err(|e| e.to_string())?;
    let temporary = path.with_extension("tmp");
    fs::read_dir(dir)
        .and_then(|mut entries| {
            // Without any record the folder may be new, and then its own name must last too.
            if entries.next().is_none()
                && let Some(parent) = dir.parent()
            {
                sync(parent)?;
            }
            let mut out = File::create(&temporary)?;
            show(&out, 0o640)?;
            out.write_all(&bytes)?;
            out.sync_all()?;
            fs::rename(&temporary, &path)?;
            sync(dir)
        })
        .map_err(|e| format!("Cannot save the copy record: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;
    use std::cell::RefCell;

    /// A point is made once its record is saved. A power cut must not take the folder away then.
    #[test]
    fn the_first_record_lasts_with_the_folder_it_is_in() {
        let base = TempDir::new("copies-sync");
        let dir = base.join("copies");
        let _lock = lock(&dir).unwrap();
        let record = load(&dir, "airgap-job@1", "dst-00000001").unwrap();
        let failed = save_with(&dir, &record, |folder| {
            Err(std::io::Error::other(folder.display().to_string()))
        });
        assert!(failed.unwrap_err().contains(&base.display().to_string()));
        assert!(read_all(&dir).unwrap().is_empty());
        let synced = RefCell::new(Vec::new());
        let save = || {
            save_with(&dir, &record, |folder| {
                synced.borrow_mut().push(folder.to_path_buf());
                Ok(())
            })
            .unwrap();
            synced.take()
        };
        assert_eq!(save(), [base.0.as_path(), dir.as_path()]);
        assert_eq!(save(), [dir.as_path()], "the folder is there to stay");
    }
}
