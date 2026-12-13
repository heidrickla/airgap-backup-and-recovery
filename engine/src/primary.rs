//! Verify and copy one encrypted repository before changing its selected location.

use crate::repository::{self, LOCAL_ID, Pinned, SELECTION_PATH, Selection, Target};
use crate::store::{Config, Repo, crypto};
use crate::util::Res;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const OWNER: &str = ".airgap-primary";
const OWNER_DATA: &[u8] = b"Airgap primary repository generation v1\n";

pub fn run(operation: &str, id: &str, expected: &str) -> Res<Value> {
    match operation {
        "test" => preflight(&repository::find(id)?),
        "activate" => activate(id, expected),
        _ => Err("expected a primary repository test or activation".into()),
    }
}

fn io_error(e: io::Error) -> String {
    e.to_string()
}

fn random_name() -> String {
    crypto::to_hex(&crypto::random::<16>())
}

fn checked_file(path: &Path) -> Res<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(io_error)?;
    if !file.metadata().map_err(io_error)?.is_file() {
        return Err("repository entry is not a regular file".into());
    }
    Ok(file)
}

fn make_dir(path: &Path) -> Res<()> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

fn open_new(path: &Path) -> Res<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(io_error)
}

fn sync_dir(path: &Path) -> Res<()> {
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(io_error)
}

fn preflight(target: &Target) -> Res<Value> {
    let mount = target.pin_mount()?;
    let probe = mount
        .io_path()
        .join(format!(".airgap-probe-{}", random_name()));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&probe)
        .map_err(io_error)?;
    let before = probe.join("before");
    let after = probe.join("after");
    let linked = probe.join("linked");
    let result = (|| {
        let expected = crypto::random::<32>();
        let mut file = open_new(&before)?;
        file.write_all(&expected)
            .and_then(|()| file.sync_all())
            .map_err(io_error)?;
        drop(file);
        fs::rename(&before, &after).map_err(io_error)?;
        sync_dir(&probe)?;
        let mut data = Vec::new();
        checked_file(&after)?
            .take(33)
            .read_to_end(&mut data)
            .map_err(io_error)?;
        if data != expected || before.exists() {
            return Err("primary target failed its rename/readback probe".into());
        }
        fs::hard_link(&after, &linked)
            .map_err(|e| format!("primary target cannot publish a verified file without replacing an existing one: {e}"))?;
        match fs::hard_link(&after, &linked) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
            _ => return Err("primary target did not reliably refuse an existing filename".into()),
        }
        Ok(
            json!({"id":target.id,"path":target.base,"free_bytes":crate::space::free_bytes(&probe)?,"verified":true}),
        )
    })();
    let cleanup = (|| {
        for file in [before, after, linked] {
            if let Err(e) = fs::remove_file(file)
                && e.kind() != ErrorKind::NotFound
            {
                return Err(e.to_string());
            }
        }
        fs::remove_dir(probe).map_err(io_error)
    })();
    cleanup.map_err(|e| format!("could not remove the primary target test probe: {e}"))?;
    result
}

fn active_source() -> Res<Pinned> {
    if repository::selection()?.is_some() {
        repository::pin_active()
    } else {
        repository::find(LOCAL_ID)?
            .pin_mount()?
            .directory("airgap-store")
    }
}

fn verified_config(root: &Path) -> Res<Config> {
    let key = crypto::load_key(Path::new(crate::paths::STORE_KEY))?;
    let repo = Repo::open(root, &key)?;
    let report = repo.verify();
    if !report.errors.is_empty() {
        return Err(format!(
            "repository verification found {} errors",
            report.errors.len()
        ));
    }
    Ok(repo.cfg)
}

fn activate(id: &str, expected: &str) -> Res<Value> {
    let _engine = crate::journal::try_engine_lock()?.ok_or("another engine job is running")?;
    let _gc = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open("/run/airgap-engine/gc.lock")
        .map_err(io_error)?;
    _gc.try_lock()
        .map_err(|_| "another task is reading the engine store")?;
    let selection = repository::selection()?;
    let current = selection.as_ref().map_or(LOCAL_ID, |s| s.id.as_str());
    if expected != current {
        return Err("the selected primary changed since this request was made".into());
    }
    if id == current {
        active_source()?;
        return repository::choices();
    }
    if !crate::mount::active()?.is_empty()
        || !crate::journal::leftovers(&crate::journal::Journal::default_path())?.is_empty()
    {
        return Err("unmount recovery points and finish interrupted jobs before changing the primary repository".into());
    }
    let source = active_source()?;
    let target = repository::find(id)?;
    preflight(&target)?;
    let mount = target.pin_mount()?;
    let base_name = target
        .base
        .file_name()
        .and_then(|v| v.to_str())
        .ok_or("invalid primary target path")?;
    make_dir(&mount.io_path().join(base_name))?;
    let base = mount.directory(base_name)?;
    let source_root = source.io_path();
    let source_files = inventory(&source, true)?;
    let source_config = verified_config(&source_root)?;
    let config_digest = repository::config_digest(&source_root)?;
    let generation = generation_id(&config_digest, &source_files);
    let destination = prepare_generation(&base, &generation)?;
    let destination_root = destination.io_path();
    let present = inventory(&destination, false)?;
    let needed = transfer(
        &source_root,
        &destination_root,
        &source_files,
        &present,
        crate::space::free_bytes,
    )?;
    if inventory(&destination, false)? != source_files {
        return Err("the copied repository inventory does not match the selected source".into());
    }
    let target_config = verified_config(&destination_root)?;
    if target_config != source_config
        || repository::config_digest(&destination_root)? != config_digest
    {
        return Err("the copied repository has a different identity".into());
    }
    let confirmed = repository::find(id)?
        .pin_mount()?
        .directory(base_name)?
        .directory(&generation)?;
    let verified_fs = fs::metadata(&destination_root).map_err(io_error)?;
    let confirmed_fs = fs::metadata(confirmed.io_path()).map_err(io_error)?;
    if confirmed.mount_id != destination.mount_id
        || (confirmed_fs.dev(), confirmed_fs.ino()) != (verified_fs.dev(), verified_fs.ino())
        || repository::config_digest(&confirmed.io_path())? != config_digest
    {
        return Err("the selected network mount changed during verification".into());
    }
    let selected_path = confirmed.path.clone();
    commit(&Selection {
        version: 1,
        id: id.into(),
        generation,
        config_digest,
        location: target.base,
    })?;
    Ok(json!({"current":id,"path":selected_path,"copied_bytes":needed,"verified":true}))
}

fn is_hex(name: &str, n: usize) -> bool {
    name.len() == n
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn generation_id(config: &str, entries: &BTreeMap<PathBuf, u64>) -> String {
    let mut h = blake3::Hasher::new();
    h.update(config.as_bytes());
    for (name, size) in entries {
        h.update(name.as_os_str().as_encoded_bytes());
        h.update(b"\0");
        h.update(&size.to_le_bytes());
    }
    h.finalize().to_hex()[..32].to_string()
}

fn owned(path: &Path) -> Res<()> {
    let mut marker = Vec::new();
    checked_file(&path.join(OWNER))?
        .take(OWNER_DATA.len() as u64 + 1)
        .read_to_end(&mut marker)
        .map_err(io_error)?;
    if marker != OWNER_DATA {
        return Err("a target generation does not belong to Airgap".into());
    }
    Ok(())
}

fn prepare_generation(base: &Pinned, name: &str) -> Res<Pinned> {
    let root = base.io_path();
    for entry in fs::read_dir(&root).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        let filename = entry.file_name();
        let filename = filename
            .to_str()
            .filter(|s| is_hex(s, 32))
            .ok_or("unrelated data in the dedicated primary target directory")?;
        let dir = base.directory(filename)?;
        owned(&dir.io_path())?;
    }
    let path = root.join(name);
    match fs::create_dir(&path) {
        Ok(()) => {
            let dir = base.directory(name)?;
            let dir_path = dir.io_path();
            let mut marker = open_new(&dir_path.join(OWNER))?;
            marker
                .set_permissions(fs::Permissions::from_mode(0o644))
                .map_err(io_error)?;
            marker
                .write_all(OWNER_DATA)
                .and_then(|()| marker.sync_all())
                .map_err(io_error)?;
            sync_dir(&dir_path)?;
            sync_dir(&root)?;
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e.to_string()),
    }
    let pinned = base.directory(name)?;
    owned(&pinned.io_path())?;
    for child in ["packs", "snapshots", "tmp"] {
        make_dir(&pinned.io_path().join(child))?;
        pinned.directory(child)?;
    }
    Ok(pinned)
}

fn inventory(root: &Pinned, source: bool) -> Res<BTreeMap<PathBuf, u64>> {
    let mut result = BTreeMap::new();
    for entry in fs::read_dir(root.io_path()).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        let name = entry.file_name();
        let name = name
            .to_str()
            .ok_or("unexpected non-UTF-8 repository entry")?;
        match name {
            "config.json" => {
                result.insert(
                    name.into(),
                    checked_file(&entry.path())?
                        .metadata()
                        .map_err(io_error)?
                        .len(),
                );
            }
            "packs" => {
                let packs = root.directory(name)?;
                for shard in fs::read_dir(packs.io_path()).map_err(io_error)? {
                    let shard = shard.map_err(io_error)?;
                    let dir = shard.file_name();
                    let dir = dir
                        .to_str()
                        .filter(|s| is_hex(s, 2))
                        .ok_or("unexpected repository pack shard")?;
                    let pinned = packs.directory(dir)?;
                    inventory_files(&pinned, &Path::new(name).join(dir), &mut result, |f| {
                        f.strip_suffix(".pack")
                            .is_some_and(|id| is_hex(id, 32) && id.starts_with(dir))
                    })?;
                }
            }
            "snapshots" => {
                let dir = root.directory(name)?;
                inventory_files(&dir, Path::new(name), &mut result, |f| {
                    f.strip_suffix(".snap")
                        .and_then(crate::store::snapshot::split_name)
                        .is_some()
                })?;
            }
            "tmp" => {
                root.directory(name)?;
            }
            "quarantine" if source => {
                root.directory(name)?;
            }
            OWNER => owned(&root.io_path())?,
            _ => return Err("unexpected data in the primary repository".into()),
        }
    }
    Ok(result)
}

fn inventory_files(
    directory: &Pinned,
    relative: &Path,
    result: &mut BTreeMap<PathBuf, u64>,
    valid: impl Fn(&str) -> bool,
) -> Res<()> {
    for entry in fs::read_dir(directory.io_path()).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        let file = entry.file_name();
        let file = file
            .to_str()
            .filter(|name| valid(name))
            .ok_or("unexpected committed repository filename")?;
        result.insert(
            relative.join(file),
            checked_file(&entry.path())?
                .metadata()
                .map_err(io_error)?
                .len(),
        );
    }
    Ok(())
}

fn digest(path: &Path) -> Res<blake3::Hash> {
    let mut h = blake3::Hasher::new();
    io::copy(&mut checked_file(path)?, &mut h).map_err(io_error)?;
    Ok(h.finalize())
}

fn transfer(
    source: &Path,
    target: &Path,
    wanted: &BTreeMap<PathBuf, u64>,
    present: &BTreeMap<PathBuf, u64>,
    free: impl FnOnce(&Path) -> Res<u64>,
) -> Res<u64> {
    for (name, bytes) in present {
        if wanted.get(name) != Some(bytes)
            || digest(&source.join(name))? != digest(&target.join(name))?
        {
            return Err("the target contains an extra or conflicting repository file".into());
        }
    }
    let needed = wanted
        .iter()
        .filter(|(name, _)| !present.contains_key(*name))
        .try_fold(0u64, |sum, (_, bytes)| {
            sum.checked_add(*bytes)
                .ok_or("repository transfer is too large")
        })?;
    crate::space::require(
        "primary target",
        free(target)?,
        needed,
        crate::space::STORE.floor,
    )?;
    for (name, bytes) in wanted
        .iter()
        .filter(|(name, _)| !present.contains_key(*name))
    {
        let output = target.join(name);
        let parent = output.parent().ok_or("repository entry has no parent")?;
        make_dir(parent)?;
        if parent != target && !parent.symlink_metadata().map_err(io_error)?.is_dir() {
            return Err("target repository parent is not a directory".into());
        }
        let temp = target
            .join("tmp")
            .join(format!("primary-{}", random_name()));
        let result = (|| {
            let input = source.join(name);
            let mut out = open_new(&temp)?;
            out.set_permissions(fs::Permissions::from_mode(0o644))
                .map_err(io_error)?;
            let copied = io::copy(&mut checked_file(&input)?, &mut out).map_err(io_error)?;
            out.sync_all().map_err(io_error)?;
            if copied != *bytes || digest(&input)? != digest(&temp)? {
                return Err("copied repository file did not match its source".into());
            }
            fs::hard_link(&temp, &output).map_err(io_error)?;
            sync_dir(parent)?;
            fs::remove_file(&temp).map_err(io_error)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result?;
    }
    Ok(needed)
}

fn commit(selection: &Selection) -> Res<()> {
    let path = Path::new(SELECTION_PATH);
    let group = fs::read_to_string("/etc/group").map_err(io_error)?;
    let gid = group
        .lines()
        .find_map(|line| {
            let mut fields = line.split(':');
            (fields.next()? == "airgap")
                .then(|| fields.nth(1)?.parse::<u32>().ok())
                .flatten()
        })
        .ok_or("the airgap group is not installed")?;
    let body = serde_json::to_vec_pretty(selection).map_err(|e| e.to_string())?;
    publish(path, &body, Some(gid))
}

fn publish(path: &Path, body: &[u8], gid: Option<u32>) -> Res<()> {
    let parent = path.parent().ok_or("primary selection has no parent")?;
    let temp = parent.join(format!(".primary-{}", random_name()));
    let result = (|| {
        let mut file = open_new(&temp)?;
        if let Some(gid) = gid
            && unsafe { libc::fchown(file.as_raw_fd(), 0, gid) } != 0
        {
            return Err(io::Error::last_os_error().to_string());
        }
        file.set_permissions(fs::Permissions::from_mode(0o640))
            .map_err(io_error)?;
        file.write_all(body)
            .and_then(|()| file.sync_all())
            .map_err(io_error)?;
        fs::rename(&temp, path).map_err(io_error)?;
        sync_dir(parent).map_err(|e| {
            format!("selection published, but syncing its parent directory failed: {e}")
        })
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests;
