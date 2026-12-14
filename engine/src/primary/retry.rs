//! Identify an interrupted copy without adopting a working or retained generation.

use super::{SourceFiles, directory_identity, entry_file, io_error, is_hex, open_new, sync_dir};
use crate::{
    repository::{self, Pinned, Selection},
    util::Res,
};
use std::{
    fs,
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
};

const MARKER: &str = ".airgap-primary-retry";
const SCRATCH: &str = "primary-transfer";
const HEADER: &str = "Airgap primary migration v1";

pub(super) struct Attempt {
    key: String,
    active: Vec<(PathBuf, (u64, u64))>,
}

impl Attempt {
    pub(super) fn new(
        selection: Option<&Selection>,
        target_id: &str,
        base: &Pinned,
        sources: &[Pinned],
        files: &SourceFiles,
        config_digest: &str,
    ) -> Res<Self> {
        let mut hash = blake3::Hasher::new();
        hash.update(HEADER.as_bytes());
        hash.update(repository::capacity::revision(selection, config_digest).as_bytes());
        hash.update(target_id.as_bytes());
        hash_directory(&mut hash, base)?;
        let mut active = Vec::with_capacity(sources.len());
        for source in sources {
            let identity = hash_directory(&mut hash, source)?;
            active.push((source.path.clone(), identity));
        }
        for (name, file) in files {
            hash.update(name.as_os_str().as_encoded_bytes());
            hash.update(b"\0");
            hash.update(&(file.volume as u64).to_le_bytes());
            hash.update(&file.bytes.to_le_bytes());
        }
        Ok(Self {
            key: hash.finalize().to_hex().to_string(),
            active,
        })
    }

    pub(super) fn resume(&self, root: &Pinned) -> Res<Option<Pinned>> {
        let identity = directory_identity(root)?;
        if self
            .active
            .iter()
            .any(|(path, inode)| *path == root.path || *inode == identity)
        {
            return Ok(None);
        }
        let Some(tmp) = directory(root)? else {
            return Ok(None);
        };
        let matches = read_marker(&tmp)? == Some(self.marker(root, &tmp)?);
        Ok(matches.then_some(tmp))
    }

    pub(super) fn remember(&self, root: &Pinned) -> Res<Pinned> {
        let tmp = root.directory("tmp")?;
        let path = tmp.io_path();
        let mut file = open_new(&path.join(MARKER))?;
        file.write_all(self.marker(root, &tmp)?.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(io_error)?;
        sync_dir(&path)?;
        sync_dir(&root.io_path())?;
        Ok(tmp)
    }

    fn marker(&self, root: &Pinned, tmp: &Pinned) -> Res<String> {
        let mut hash = blake3::Hasher::new();
        hash_directory(&mut hash, root)?;
        hash_directory(&mut hash, tmp)?;
        Ok(format!("{HEADER}\n{}\n{}\n", self.key, hash.finalize()))
    }
}

fn hash_directory(hash: &mut blake3::Hasher, root: &Pinned) -> Res<(u64, u64)> {
    let (device, inode) = directory_identity(root)?;
    hash.update(root.path.as_os_str().as_encoded_bytes());
    hash.update(b"\0");
    hash.update(&device.to_le_bytes());
    hash.update(&inode.to_le_bytes());
    Ok((device, inode))
}

fn directory(root: &Pinned) -> Res<Option<Pinned>> {
    match fs::symlink_metadata(root.io_path().join("tmp")) {
        Ok(_) => root.directory("tmp").map(Some),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(error)),
    }
}

fn read_marker(tmp: &Pinned) -> Res<Option<String>> {
    let path = tmp.io_path().join(MARKER);
    match fs::symlink_metadata(&path) {
        Ok(_) => (),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(error)),
    }
    let mut bytes = Vec::new();
    entry_file(tmp, Path::new(MARKER))?
        .take((HEADER.len() + 2 * 64 + 4) as u64)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    Ok(String::from_utf8(bytes).ok().filter(|marker| {
        let mut fields = marker.split('\n');
        matches!(
            (fields.next(), fields.next(), fields.next(), fields.next(), fields.next()),
            (Some(HEADER), Some(key), Some(binding), Some(""), None)
                if is_hex(key, 64) && is_hex(binding, 64)
        )
    }))
}

pub(super) fn retire(root: &Pinned) -> Res<()> {
    if let Some(tmp) = directory(root)?
        && read_marker(&tmp)?.is_some()
    {
        let path = tmp.io_path();
        fs::remove_file(path.join(MARKER)).map_err(io_error)?;
        sync_dir(&path)?;
    }
    Ok(())
}

pub(super) fn reclaim_scratch(tmp: &Pinned) -> Res<PathBuf> {
    if read_marker(tmp)?.is_none() {
        return Err("the interrupted primary copy no longer has its retry marker".into());
    }
    let directory = tmp.io_path();
    let scratch = directory.join(SCRATCH);
    for entry in fs::read_dir(&directory).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        match entry.file_name().to_str() {
            Some(MARKER) => (),
            Some(SCRATCH) if entry.file_type().map_err(io_error)?.is_file() => (),
            _ => return Err("unexpected temporary data in the interrupted primary copy".into()),
        }
    }
    // The final filename, if linked before interruption, survives unlinking the scratch name.
    match fs::remove_file(&scratch) {
        Ok(()) => sync_dir(&directory)?,
        Err(error) if error.kind() == ErrorKind::NotFound => (),
        Err(error) => return Err(io_error(error)),
    }
    Ok(scratch)
}
