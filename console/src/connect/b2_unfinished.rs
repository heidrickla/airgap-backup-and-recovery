//! B2 setups that are not finished: one note each, written before anything is made. It has the
//! id that names everything the setup makes, and no key. The next setup in the same account
//! clears what is left and then drops the note.
use super::Res;
use crate::{credentials::Store, operation_lock::OperationLock, paths::STATE_DIR};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, DirBuilder, File},
    io::{ErrorKind, Write},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Made {
    /// The Backblaze account, whose keys alone can clear it.
    pub account: String,
    pub bucket: String,
    /// Whether the setup makes keys. One with a key that is already limited saves only that.
    pub keys: bool,
}

pub(super) struct Unfinished {
    pub dir: PathBuf,
    /// Where the logins of the destinations are kept.
    pub store: Store,
    /// Whether a setup is finished: its connection and its archive are both saved.
    pub finished: fn(&str) -> Res<bool>,
    /// Takes a connection off the list that has no archive. Fine when it is not there.
    pub unlist: fn(&str) -> Res<()>,
}

impl Unfinished {
    pub fn system() -> Self {
        Self {
            dir: Path::new(STATE_DIR).join("b2-setups"),
            store: Store::system(),
            finished: |id| {
                Ok(super::registry::read()?.clouds.contains_key(id)
                    && crate::destinations::has_archive(id)?)
            },
            unlist: super::registry::unlist,
        }
    }

    fn failed(e: std::io::Error) -> String {
        format!("Cannot write down what Airgap makes at Backblaze: {e}")
    }

    /// Keeps a second setup from clearing what this one is making.
    pub fn lock(&self) -> Res<OperationLock> {
        DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&self.dir)
            .map_err(Self::failed)?;
        let dir = File::open(&self.dir).map_err(Self::failed)?;
        OperationLock::acquire(
            dir,
            "Another Backblaze setup is running now. Wait until it is done, then try again.",
        )
    }

    /// Takes connections without an archive off the list, so that their names are free again. What
    /// a job names stays, and the setup says so when it clears the rest.
    pub fn unlist_all(&self) -> Res<()> {
        for (id, _) in self.all()? {
            if !(self.finished)(&id)? {
                let _ = (self.unlist)(&id);
            }
        }
        Ok(())
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    pub fn note(&self, id: &str, made: &Made) -> Res<()> {
        let bytes = serde_json::to_vec(made).map_err(|e| e.to_string())?;
        let write = || {
            let mut new = tempfile::NamedTempFile::new_in(&self.dir)?;
            new.write_all(&bytes)?;
            new.as_file().sync_all()?;
            new.persist(self.file(id))?;
            File::open(&self.dir)?.sync_all()
        };
        write().map_err(Self::failed)
    }

    pub fn forget(&self, id: &str) -> Res<()> {
        match fs::remove_file(self.file(id)) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(Self::failed(e)),
            _ => Ok(()),
        }
    }

    pub fn all(&self) -> Res<Vec<(String, Made)>> {
        let mut found = Vec::new();
        for entry in fs::read_dir(&self.dir).map_err(Self::failed)? {
            let path = entry.map_err(Self::failed)?.path();
            let id = path.file_stem().and_then(|id| id.to_str());
            let Some(id) = id.filter(|id| crate::credentials::id_ok(id)) else {
                continue;
            };
            let bytes = fs::read(&path).map_err(Self::failed)?;
            let made = serde_json::from_slice(&bytes).map_err(|_| {
                format!("{} is damaged. Delete it, then try again.", path.display())
            })?;
            found.push((id.to_owned(), made));
        }
        Ok(found)
    }
}
