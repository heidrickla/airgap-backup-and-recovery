//! Verify the working repository before publishing changes to its storage topology.

mod capacity;
mod retry;

use crate::repository::{self, LOCAL_ID, Pinned, SELECTION_PATH, Selection};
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

pub fn run(args: &[&str]) -> Res<Value> {
    match args {
        ["targets"] => repository::choices(),
        ["test", id, _] => {
            let target = repository::find(id)?;
            let free = probe(&target.pin_mount()?)?;
            Ok(json!({"id":target.id,"path":target.base,"free_bytes":free,"verified":true}))
        }
        ["activate", id, expected] => activate(id, expected),
        [op, id, revision, reserve] => capacity::run(op, id, revision, reserve),
        _ => Err("expected primary targets, a test or activation, or a capacity operation".into()),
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

fn public_directory(parent: &Pinned, name: &str) -> Res<Pinned> {
    fs::DirBuilder::new()
        .mode(0o755)
        .create(parent.io_path().join(name))
        .map_err(io_error)?;
    let directory = parent.directory(name)?;
    publish_directory(&directory)?;
    Ok(directory)
}

fn publish_directory(directory: &Pinned) -> Res<()> {
    File::open(directory.io_path())
        .and_then(|file| file.set_permissions(fs::Permissions::from_mode(0o755)))
        .map_err(io_error)
}

// The Console opens these directories to verify the selected volume. A resumed
// copy must preserve any access restrictions set by the operator.
fn metadata_dir(parent: &Pinned, name: &str) -> Res<Pinned> {
    let dir = match fs::symlink_metadata(parent.io_path().join(name)) {
        Ok(_) => parent.directory(name)?,
        Err(e) if e.kind() == ErrorKind::NotFound => public_directory(parent, name)?,
        Err(e) => return Err(format!("cannot inspect repository directory {name}: {e}")),
    };
    check_metadata_dir(&dir)?;
    Ok(dir)
}

fn check_metadata_dir(dir: &Pinned) -> Res<()> {
    let metadata = fs::metadata(dir.io_path()).map_err(io_error)?;
    check_metadata_access(metadata.mode(), metadata.gid(), airgap_gid().ok())
}

fn check_metadata_access(mode: u32, group: u32, console: Option<u32>) -> Res<()> {
    // Unix selects the group bits for group members even if others have more access.
    let read_and_search = match console {
        Some(gid) if gid == group => 0o050,
        Some(_) => 0o005,
        None => 0o055,
    };
    if mode & 0o022 != 0 || mode & read_and_search != read_and_search {
        return Err("repository metadata directories require Console read access without group or public writes".into());
    }
    Ok(())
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

fn probe(mount: &Pinned) -> Res<u64> {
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
        crate::space::free_bytes(&probe)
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
    repository::find(LOCAL_ID)?
        .pin_mount()?
        .directory("airgap-store")
}

fn source_roots(selection: Option<&Selection>) -> Res<Vec<Pinned>> {
    match selection {
        Some(selection) => repository::capacity::pins(Some(selection)),
        None => Ok(vec![active_source()?]),
    }
}

fn same_roots(first: &[Pinned], next: &[Pinned]) -> Res<()> {
    if first.len() != next.len() {
        return Err("the working repository volume list changed".into());
    }
    for (before, after) in first.iter().zip(next) {
        if before.path != after.path
            || before.mount_id != after.mount_id
            || directory_identity(before)? != directory_identity(after)?
        {
            return Err("a working repository mount or generation changed".into());
        }
    }
    Ok(())
}

fn directory_identity(root: &Pinned) -> Res<(u64, u64)> {
    let metadata = fs::metadata(root.io_path()).map_err(io_error)?;
    Ok((metadata.dev(), metadata.ino()))
}

fn verified_config(repo: Repo) -> Res<Config> {
    let report = repo.verify();
    if let Some(first) = report.errors.first() {
        return Err(format!("repository verification failed: {first}"));
    }
    Ok(repo.cfg)
}

fn topology_locks() -> Res<(File, File)> {
    let engine = crate::journal::try_engine_lock()?.ok_or("another engine job is running")?;
    let gc = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open("/run/airgap-engine/gc.lock")
        .map_err(io_error)?;
    gc.try_lock()
        .map_err(|_| "another task is reading the engine store")?;
    Ok((engine, gc))
}

fn quiescent() -> Res<()> {
    if !crate::mount::active()?.is_empty()
        || !crate::journal::leftovers(&crate::journal::Journal::default_path())?.is_empty()
    {
        return Err("unmount recovery points and finish interrupted jobs before changing the primary repository".into());
    }
    Ok(())
}

fn active_id(selection: Option<&Selection>) -> &str {
    selection.map_or(LOCAL_ID, |s| s.id.as_str())
}

fn confirm_selection(previous: Option<&Selection>) -> Res<()> {
    if repository::selection()?.as_ref() != previous {
        return Err("the selected primary changed during the repository operation".into());
    }
    Ok(())
}

fn activate(id: &str, expected: &str) -> Res<Value> {
    let _locks = topology_locks()?;
    let selection = repository::selection()?;
    let current = active_id(selection.as_ref());
    if expected != current {
        return Err("the selected primary changed since this request was made".into());
    }
    if id == current {
        source_roots(selection.as_ref())?;
        return repository::choices();
    }
    quiescent()?;
    migrate(selection.as_ref(), id)
}

fn migrate(selection: Option<&Selection>, id: &str) -> Res<Value> {
    let sources = source_roots(selection)?;
    let source = sources
        .first()
        .ok_or("the working primary is unavailable")?;
    let files = source_files(&sources)?;
    let key = crypto::load_key(Path::new(crate::paths::STORE_KEY))?;
    let verify = source_roots(selection)?;
    same_roots(&sources, &verify)?;
    let config_digest = repository::config_digest(&source.io_path())?;
    let source_config = verified_config(Repo::open_pinned(verify, &key)?)?;

    let target = repository::find(id)?;
    let mount = target.pin_mount()?;
    probe(&mount)?;
    let base_name = target
        .base
        .file_name()
        .and_then(|v| v.to_str())
        .ok_or("invalid primary target path")?;
    let base = metadata_dir(&mount, base_name)?;
    let attempt = if sources.len() > 1 {
        Some(retry::Attempt::new(
            selection,
            id,
            &base,
            &sources,
            &files,
            &config_digest,
        )?)
    } else {
        None
    };
    let destination = prepare_generation(
        &base,
        &generation_id(&config_digest, &files),
        attempt.as_ref(),
    )?;
    let copied_bytes = copy_verified(
        &sources,
        &files,
        &destination,
        &source_config,
        &config_digest,
        &key,
        crate::space::free_bytes,
    )?;
    let live_base = repository::find(id)?.pin_mount()?.directory(base_name)?;
    same_roots(
        std::slice::from_ref(&base),
        std::slice::from_ref(&live_base),
    )?;
    let verified = live_base.directory(&destination.generation)?;
    same_roots(
        std::slice::from_ref(&destination.root),
        std::slice::from_ref(&verified),
    )?;
    if repository::config_digest(&verified.io_path())? != config_digest {
        return Err("the copied repository changed during verification".into());
    }
    confirm_selection(selection)?;
    same_roots(&sources, &source_roots(selection)?)?;
    if repository::config_digest(&source.io_path())? != config_digest
        || source_files(&sources)? != files
    {
        return Err("the source repository changed during verification".into());
    }
    check_holds(&verified, &files)?;
    let selected_path = verified.path.clone();
    // Expire the old primary's retry marker before it can become a retained generation.
    retry::retire(source)?;
    commit(&Selection {
        version: 1,
        id: id.into(),
        generation: destination.generation,
        config_digest,
        location: target.base,
        extents: Vec::new(),
    })?;
    if attempt.is_some()
        && let Err(error) = retry::retire(&verified)
    {
        crate::util::log(&format!(
            "could not retire the selected primary's retry marker: {error}"
        ));
    }
    Ok(
        json!({"ok":true,"current":id,"path":selected_path,"copied_bytes":copied_bytes,"verified":true}),
    )
}

fn is_hex(name: &str, n: usize) -> bool {
    name.len() == n
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn generation_id(config: &str, entries: &SourceFiles) -> String {
    let mut h = blake3::Hasher::new();
    h.update(config.as_bytes());
    for (name, file) in entries {
        h.update(name.as_os_str().as_encoded_bytes());
        h.update(b"\0");
        file.hash_into(&mut h);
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

struct Destination {
    generation: String,
    root: Pinned,
    staging: Option<Pinned>,
}

fn prepare_generation(
    base: &Pinned,
    legacy_name: &str,
    attempt: Option<&retry::Attempt>,
) -> Res<Destination> {
    let root = base.io_path();
    let mut resumable = None;
    for entry in fs::read_dir(&root).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        let filename = entry.file_name();
        let filename = filename
            .to_str()
            .filter(|s| is_hex(s, 32))
            .ok_or("unrelated data in the dedicated primary target directory")?;
        let dir = base.directory(filename)?;
        owned(&dir.io_path())?;
        if let Some(attempt) = attempt
            && let Some(staging) = attempt.resume(&dir)?
        {
            if resumable.is_some() {
                return Err(
                    "more than one primary generation matches this interrupted operation".into(),
                );
            }
            resumable = Some(Destination {
                generation: filename.to_owned(),
                root: dir,
                staging: Some(staging),
            });
        }
    }
    if let Some(resumable) = resumable {
        check_metadata_dir(&resumable.root)?;
        for child in ["packs", "snapshots", "tmp"] {
            check_metadata_dir(&resumable.root.directory(child)?)?;
        }
        return Ok(resumable);
    }
    let name = attempt.map_or_else(|| legacy_name.to_owned(), |_| random_name());
    let path = root.join(&name);
    match fs::create_dir(&path) {
        Ok(()) => {
            let dir = base.directory(&name)?;
            publish_directory(&dir)?;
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
        Err(e) if e.kind() == ErrorKind::AlreadyExists && attempt.is_none() => (),
        Err(e) => return Err(e.to_string()),
    }
    let pinned = base.directory(&name)?;
    owned(&pinned.io_path())?;
    check_metadata_dir(&pinned)?;
    for child in ["packs", "snapshots", "tmp"] {
        metadata_dir(&pinned, child)?;
    }
    let staging = attempt
        .map(|attempt| attempt.remember(&pinned))
        .transpose()?;
    Ok(Destination {
        generation: name,
        root: pinned,
        staging,
    })
}

#[derive(Clone, Copy)]
enum Contents {
    Primary,
    Capacity,
    Destination,
}

#[derive(PartialEq, Eq)]
struct InputFile {
    volume: usize,
    bytes: u64,
    hold: Option<blake3::Hash>,
}

impl InputFile {
    fn hash_into(&self, hash: &mut blake3::Hasher) {
        hash.update(&self.bytes.to_le_bytes());
        // A longer deadline may replace a hold without changing its size.
        if let Some(value) = self.hold {
            hash.update(value.as_bytes());
        }
    }
}

fn is_hold(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "rollup")
}

fn hold_digest(root: &Pinned, name: &Path) -> Res<blake3::Hash> {
    let mut hash = blake3::Hasher::new();
    let limit = crate::store::rollup::MAX_RECORD;
    if io::copy(&mut source_file(root, name)?.take(limit + 1), &mut hash).map_err(io_error)? > limit
    {
        return Err("oversized rollup hold in repository".into());
    }
    Ok(hash.finalize())
}

fn check_holds(root: &Pinned, files: &SourceFiles) -> Res<()> {
    for (name, file) in files {
        if let Some(expected) = file.hold
            && hold_digest(root, name)? != expected
        {
            return Err("a rollup hold changed during the repository copy".into());
        }
    }
    Ok(())
}

type SourceFiles = BTreeMap<PathBuf, InputFile>;

fn source_files(roots: &[Pinned]) -> Res<SourceFiles> {
    let mut merged = BTreeMap::new();
    for (volume, root) in roots.iter().enumerate() {
        let contents = if volume == 0 {
            Contents::Primary
        } else {
            Contents::Capacity
        };
        for (name, bytes) in inventory(root, contents)? {
            let hold = is_hold(&name)
                .then(|| hold_digest(root, &name))
                .transpose()?;
            if merged
                .insert(
                    name,
                    InputFile {
                        volume,
                        bytes,
                        hold,
                    },
                )
                .is_some()
            {
                return Err(
                    "the same logical repository file exists on more than one volume".into(),
                );
            }
        }
    }
    Ok(merged)
}

fn sizes(files: &SourceFiles) -> BTreeMap<PathBuf, u64> {
    files
        .iter()
        .map(|(name, entry)| (name.clone(), entry.bytes))
        .collect()
}

fn entry_parent(root: &Pinned, relative: &Path, create: bool) -> Res<Option<Pinned>> {
    let parent = relative.parent().ok_or("repository entry has no parent")?;
    let mut pinned = None;
    for part in parent {
        let directory = pinned.as_ref().unwrap_or(root);
        let name = part.to_str().ok_or("invalid repository directory")?;
        if create {
            make_dir(&directory.io_path().join(name))?;
        }
        pinned = Some(directory.directory(name)?);
    }
    Ok(pinned)
}

fn entry_file(directory: &Pinned, relative: &Path) -> Res<File> {
    let name = relative
        .file_name()
        .ok_or("repository entry has no filename")?;
    let file = checked_file(&directory.io_path().join(name))?;
    if let Some(id) = &directory.mount_id
        && repository::mount_id(file.as_raw_fd())? != *id
    {
        return Err("repository entry is on a different mount".into());
    }
    Ok(file)
}

fn source_file(root: &Pinned, relative: &Path) -> Res<File> {
    let parent = entry_parent(root, relative, false)?;
    entry_file(parent.as_ref().unwrap_or(root), relative)
}

fn copy_verified(
    sources: &[Pinned],
    files: &SourceFiles,
    destination: &Destination,
    config: &Config,
    config_digest: &str,
    key: &[u8; 32],
    free: impl FnOnce(&Path) -> Res<u64>,
) -> Res<u64> {
    let target = destination.root.io_path();
    let wanted = sizes(files);
    let present = inventory(&destination.root, Contents::Destination)?;
    let copied = transfer(
        |name| {
            let file = files
                .get(name)
                .ok_or("repository file is missing from the source inventory")?;
            source_file(&sources[file.volume], name)
        },
        &destination.root,
        &wanted,
        &present,
        destination.staging.as_ref(),
        free,
    )?;
    if inventory(&destination.root, Contents::Destination)? != wanted {
        return Err("the copied repository inventory does not match the selected source".into());
    }
    check_holds(&destination.root, files)?;
    if verified_config(Repo::open(&target, key)?)? != *config
        || repository::config_digest(&target)? != config_digest
    {
        return Err("the copied repository has a different identity".into());
    }
    sync_dir(&destination.root.directory("packs")?.io_path())?;
    sync_dir(&target)?;
    Ok(copied)
}

fn inventory(root: &Pinned, contents: Contents) -> Res<BTreeMap<PathBuf, u64>> {
    let mut result = BTreeMap::new();
    for entry in fs::read_dir(root.io_path()).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        let name = entry.file_name();
        let name = name
            .to_str()
            .ok_or("unexpected non-UTF-8 repository entry")?;
        match name {
            "config.json" if !matches!(contents, Contents::Capacity) => {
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
            "snapshots" if !matches!(contents, Contents::Capacity) => {
                let dir = root.directory(name)?;
                inventory_files(&dir, Path::new(name), &mut result, |f| {
                    f.strip_suffix(".snap")
                        .or_else(|| f.strip_suffix(".rollup"))
                        .and_then(crate::store::snapshot::split_name)
                        .is_some()
                })?;
            }
            "tmp" => {
                root.directory(name)?;
            }
            "quarantine" if !matches!(contents, Contents::Destination) => {
                root.directory(name)?;
            }
            OWNER if !matches!(contents, Contents::Capacity) => owned(&root.io_path())?,
            capacity::MARKER if matches!(contents, Contents::Capacity) => {
                checked_file(&entry.path())?;
            }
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

fn digest(mut file: File) -> Res<blake3::Hash> {
    let mut h = blake3::Hasher::new();
    io::copy(&mut file, &mut h).map_err(io_error)?;
    Ok(h.finalize())
}

fn transfer(
    source: impl Fn(&Path) -> Res<File>,
    target: &Pinned,
    wanted: &BTreeMap<PathBuf, u64>,
    present: &BTreeMap<PathBuf, u64>,
    staging: Option<&Pinned>,
    free: impl FnOnce(&Path) -> Res<u64>,
) -> Res<u64> {
    for (name, bytes) in present {
        let parent = entry_parent(target, name, false)?;
        let parent = parent.as_ref().unwrap_or(target);
        if wanted.get(name) != Some(bytes)
            || digest(source(name)?)? != digest(entry_file(parent, name)?)?
        {
            return Err("the target contains an extra or conflicting repository file".into());
        }
        sync_dir(&parent.io_path())?;
    }
    let needed = wanted
        .iter()
        .filter(|(name, _)| !present.contains_key(*name))
        .try_fold(0u64, |sum, (_, bytes)| {
            sum.checked_add(*bytes)
                .ok_or("repository transfer is too large")
        })?;
    let live_tmp = target.directory("tmp")?;
    if let Some(staging) = staging {
        same_roots(
            std::slice::from_ref(staging),
            std::slice::from_ref(&live_tmp),
        )?;
    }
    let tmp = staging.unwrap_or(&live_tmp);
    let scratch = staging.map(retry::reclaim_scratch).transpose()?;
    crate::space::require(
        "primary target",
        free(&target.io_path())?,
        needed,
        crate::space::STORE.floor,
    )?;
    for (name, bytes) in wanted
        .iter()
        .filter(|(name, _)| !present.contains_key(*name))
    {
        let parent_pin = entry_parent(target, name, true)?;
        let parent = parent_pin.as_ref().unwrap_or(target).io_path();
        let output = parent.join(name.file_name().ok_or("repository entry has no filename")?);
        let temp = scratch
            .clone()
            .unwrap_or_else(|| tmp.io_path().join(format!("primary-{}", random_name())));
        let mut out = open_new(&temp)?;
        let result = (|| {
            if !is_hold(name) {
                out.set_permissions(fs::Permissions::from_mode(0o644))
                    .map_err(io_error)?;
            }
            let copied = io::copy(&mut source(name)?, &mut out).map_err(io_error)?;
            out.sync_all().map_err(io_error)?;
            if copied != *bytes || digest(source(name)?)? != digest(checked_file(&temp)?)? {
                return Err("copied repository file did not match its source".into());
            }
            fs::hard_link(&temp, &output).map_err(io_error)?;
            sync_dir(&parent)?;
            fs::remove_file(&temp).map_err(io_error)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result?;
    }
    Ok(needed)
}

fn airgap_gid() -> Res<u32> {
    let group = fs::read_to_string("/etc/group").map_err(io_error)?;
    group
        .lines()
        .find_map(|line| {
            let mut fields = line.split(':');
            (fields.next()? == "airgap")
                .then(|| fields.nth(1)?.parse::<u32>().ok())
                .flatten()
        })
        .ok_or_else(|| "the airgap group is not installed".into())
}

fn commit(selection: &Selection) -> Res<()> {
    let path = Path::new(SELECTION_PATH);
    let gid = airgap_gid()?;
    repository::validate_selection(selection)?;
    let body = serde_json::to_vec_pretty(selection).map_err(|e| e.to_string())?;
    publish(path, &body, Some(gid))?;
    if repository::selection()?.as_ref() != Some(selection) {
        return Err("published repository selection failed readback verification".into());
    }
    Ok(())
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
