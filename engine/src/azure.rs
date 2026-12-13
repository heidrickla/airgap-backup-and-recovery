//! Independent, append-only archive sets for the committed Airgap store.

mod http;

use crate::{
    offsite, paths,
    store::{Repo, crypto},
    util::{self, Res},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::CString,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Seek, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Component, Path},
};

const MAX_CATALOG: usize = 16 * 1024 * 1024;
const MAX_OBJECTS: usize = 35_000;
const MAX_OBJECT_BYTES: u64 = 5_000 * 1024 * 1024;
const LIST_LIMIT: usize = 1_000;
const CREDS: &str = "/etc/backups/creds.env";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    account: String,
    container: String,
    prefix: String,
    credential: String,
}

impl Profile {
    fn parse(value: &Value) -> Res<Self> {
        let mut profile: Self = serde_json::from_value(value.clone())
            .map_err(|_| "invalid Azure archive profile fields")?;
        let lower_digits = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        if !(3..=24).contains(&profile.account.len())
            || !profile.account.bytes().all(lower_digits)
            || !(3..=63).contains(&profile.container.len())
            || !profile
                .container
                .starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            || !profile
                .container
                .ends_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            || profile.container.contains("--")
            || !profile
                .container
                .bytes()
                .all(|b| lower_digits(b) || b == b'-')
            || profile.prefix.len() > 250
            || profile.prefix.contains("//")
            || !safe_path(profile.prefix.trim_end_matches('/'))
            || profile.credential.is_empty()
            || profile.credential.len() > 64
            || !profile.credential.as_bytes()[0].is_ascii_uppercase()
            || !profile
                .credential
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        {
            return Err(
                "invalid Azure archive account, container, prefix or credential name".into(),
            );
        }
        profile
            .prefix
            .truncate(profile.prefix.trim_end_matches('/').len());
        Ok(profile)
    }

    fn catalog_prefix(&self) -> String {
        format!("{}/catalog/", self.prefix)
    }

    fn catalog_key(&self, id: &str) -> String {
        let order = 9_999_999_999 - set_time(id).unwrap_or_default();
        format!("{}{order:010}-{id}.json", self.catalog_prefix())
    }

    fn object_key(&self, id: &str, path: &str) -> String {
        format!("{}/sets/{id}/{path}", self.prefix)
    }

    fn catalog_aad(&self, id: &str) -> String {
        format!(
            "airgap-azure-catalog-v1:{}/{}/{}/{id}",
            self.account, self.container, self.prefix
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tier {
    Online,
    Archive,
    Rehydrating,
    Unknown,
}

#[derive(Clone)]
struct Blob {
    bytes: u64,
    etag: String,
    version: Option<String>,
    tier: Tier,
    locked: bool,
}

trait Transport {
    fn list(&mut self, prefix: &str, limit: usize) -> Res<(Vec<String>, bool)>;
    fn put(&mut self, key: &str, bytes: u64, body: &mut dyn Read) -> Res<(String, Option<String>)>;
    fn head(&mut self, key: &str, version: Option<&str>) -> Res<Option<Blob>>;
    fn get(&mut self, key: &str, version: Option<&str>, etag: &str) -> Res<Box<dyn Read>>;
    fn tier(&mut self, key: &str, version: Option<&str>, etag: &str, tier: &str) -> Res<()>;
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Object {
    path: String,
    bytes: u64,
    digest: String,
    etag: String,
    version: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    schema: u8,
    id: String,
    created: u64,
    objects: Vec<Object>,
}

impl Catalog {
    fn validate(&self, id: &str) -> Res<()> {
        let paths: BTreeSet<_> = self
            .objects
            .iter()
            .map(|object| object.path.as_str())
            .collect();
        if self.schema != 1
            || self.id != id
            || set_time(id) != Some(self.created)
            || self.objects.len() > MAX_OBJECTS
            || paths.len() != self.objects.len()
            || !paths.contains("config.json")
            || !paths.iter().any(|p| p.starts_with("snapshots/"))
            || self.objects.iter().any(|o| {
                !store_path(&o.path)
                    || o.bytes == 0
                    || o.bytes > MAX_OBJECT_BYTES
                    || !hex(&o.digest, 64)
                    || !etag_ok(&o.etag)
                    || o.version.as_deref().is_some_and(|v| !version_ok(v))
            })
        {
            return Err("invalid Azure archive catalog".into());
        }
        Ok(())
    }
}

pub fn run(
    operation: &str,
    value: &Value,
    set: Option<&str>,
    destination: Option<&Path>,
) -> Res<Value> {
    let profile = Profile::parse(value)?;
    validate_operation(operation, set, destination)?;
    let sas = util::read_env_file(CREDS)?
        .remove(&profile.credential)
        .ok_or("the Azure archive SAS is not provisioned")?;
    let mut azure = http::Azure::new(&profile.account, &profile.container, sas)?;
    match operation {
        "test" => {
            azure.list(&profile.catalog_prefix(), 1)?;
            return Ok(json!({"status":"available"}));
        }
        "list" | "recent" => return list(&mut azure, &profile),
        _ => {}
    }
    let key = crypto::load_key(Path::new(paths::STORE_KEY))?;
    let seal = crypto::Keys::new(&key);
    if operation == "copy" {
        let target = blake3::hash(profile.catalog_aad("").as_bytes()).to_hex();
        let _target = util::lock_at(
            &Path::new("/run/airgap-engine").join(format!("azure-{target}.lock")),
            false,
            "the Azure archive target lock",
        )?;
        let engine = util::engine_lock()?;
        let _gc = util::gc_lock(true)?;
        let root = paths::store_root()?;
        let plan = plan(&root, &key)?;
        drop(engine);
        let created = now();
        let id = format!("{created:010}-{}", crypto::to_hex(&crypto::random::<16>()));
        eprintln!("Azure archive set planned: {id}");
        return copy(&mut azure, &profile, &seal, &root, &plan, &id, created)
            .map_err(|e| format!("Azure archive set {id}: {e}"));
    }
    let id = set.ok_or("select a committed Azure archive set")?;
    let catalog = load(&mut azure, &profile, &seal, id)?;
    match operation {
        "status" => status(&mut azure, &profile, &catalog, false),
        "rehydrate" => status(&mut azure, &profile, &catalog, true),
        "stage" => stage(
            &mut azure,
            &profile,
            &catalog,
            destination.ok_or("select a fresh stage destination")?,
        ),
        _ => Err("unknown Azure archive operation".into()),
    }
}

fn validate_operation(operation: &str, set: Option<&str>, destination: Option<&Path>) -> Res<()> {
    let valid = match operation {
        "test" | "copy" | "list" | "recent" => set.is_none() && destination.is_none(),
        "status" | "rehydrate" => set.and_then(set_time).is_some() && destination.is_none(),
        "stage" => {
            set.and_then(set_time).is_some()
                && destination.is_some_and(|d| {
                    d.is_absolute()
                        && d.file_name().is_some()
                        && d.components()
                            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
                })
        }
        _ => false,
    };
    if !valid {
        return Err("invalid Azure archive operation, set ID or stage destination".into());
    }
    Ok(())
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn hex(input: &str, n: usize) -> bool {
    input.len() == n
        && input
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn set_time(id: &str) -> Option<u64> {
    let (time, random) = id.split_once('-')?;
    if time.len() != 10 || !time.bytes().all(|b| b.is_ascii_digit()) || !hex(random, 32) {
        return None;
    }
    time.parse().ok().filter(|t| *t > 0)
}

fn safe_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 512
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/-._".contains(&b))
        && path.split('/').all(|p| !matches!(p, "" | "." | ".."))
}

fn store_path(path: &str) -> bool {
    if !safe_path(path) {
        return false;
    }
    let parts: Vec<_> = path.split('/').collect();
    match parts.as_slice() {
        ["config.json"] => true,
        ["snapshots", name] => name.strip_suffix(".snap").is_some_and(|n| !n.is_empty()),
        ["packs", dir, name] => {
            hex(dir, 2)
                && name.strip_suffix(".pack").is_some_and(|n| {
                    n.starts_with(dir) && !n.is_empty() && n.len() <= 128 && hex(n, n.len())
                })
        }
        _ => false,
    }
}

fn etag_ok(etag: &str) -> bool {
    etag.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .is_some_and(|s| {
            !s.is_empty()
                && s.len() <= 100
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn version_ok(version: &str) -> bool {
    (20..=48).contains(&version.len())
        && version.ends_with('Z')
        && version
            .bytes()
            .all(|b| b.is_ascii_digit() || b"-:T.Z".contains(&b))
}

fn plan(root: &Path, key: &[u8; 32]) -> Res<Vec<(String, u64)>> {
    let repo = Repo::open(root, key)?;
    let manifests = repo.list_snapshots()?;
    if manifests.is_empty() {
        return Err("the Airgap store has no committed snapshots".into());
    }
    let mut packs = BTreeSet::new();
    let mut needed = BTreeSet::from(["config.json".to_string()]);
    for name in manifests {
        let snapshot = repo.load_snapshot(&name)?;
        needed.insert(format!("snapshots/{name}.snap"));
        for file in &snapshot.files {
            for (id, length) in &file.chunks {
                let location = repo
                    .index
                    .get(id)
                    .filter(|p| p.plain_len == *length)
                    .ok_or("committed snapshot has a missing archive chunk")?;
                packs.insert(location.pack);
            }
        }
    }
    for index in packs {
        let pack = repo
            .packs
            .get(index)
            .ok_or("archive pack index is invalid")?;
        needed.insert(
            pack.path
                .strip_prefix(root)
                .ok()
                .and_then(Path::to_str)
                .ok_or("archive pack is outside the local store")?
                .to_owned(),
        );
    }
    let mut out = Vec::new();
    for object in offsite::scan(root)? {
        if needed.remove(&object.rel) {
            if !store_path(&object.rel) || object.size == 0 || object.size > MAX_OBJECT_BYTES {
                return Err("committed object is outside supported Azure archive bounds".into());
            }
            out.push((object.rel, object.size));
        }
    }
    if !needed.is_empty() || out.len() > MAX_OBJECTS {
        return Err("the committed archive plan is incomplete or too large".into());
    }
    Ok(out)
}

fn copy(
    azure: &mut impl Transport,
    profile: &Profile,
    seal: &crypto::Keys,
    root: &Path,
    plan: &[(String, u64)],
    id: &str,
    created: u64,
) -> Res<Value> {
    let mut catalog = Catalog {
        schema: 1,
        id: id.into(),
        created,
        objects: Vec::new(),
    };
    for (relative, bytes) in plan {
        let key = profile.object_key(id, relative);
        let mut local = open_object(root, relative, *bytes)?;
        let digest = digest(&mut local, *bytes, &mut io::sink())?;
        local
            .rewind()
            .map_err(|_| "cannot rewind local archive object")?;
        let (etag, version) = azure.put(&key, *bytes, &mut local)?;
        let object = Object {
            path: relative.clone(),
            bytes: *bytes,
            digest,
            etag,
            version,
        };
        let online = azure
            .head(&key, object.version.as_deref())?
            .ok_or("new Azure object is missing")?;
        if !same(&online, &object) || online.tier != Tier::Online || !online.locked {
            return Err(
                "Azure online object lacks the expected identity or locked retention".into(),
            );
        }
        verify(azure, &key, &object, &mut io::sink())?;
        azure.tier(&key, object.version.as_deref(), &object.etag, "Archive")?;
        let archived = azure
            .head(&key, object.version.as_deref())?
            .ok_or("archived object is missing")?;
        if !same(&archived, &object) || archived.tier != Tier::Archive || !archived.locked {
            return Err("Azure has not confirmed the locked object in Archive".into());
        }
        catalog.objects.push(object);
    }
    catalog.validate(id)?;
    let data = serde_json::to_vec(&catalog).map_err(|_| "cannot encode Azure archive catalog")?;
    let data = seal.seal(&data, profile.catalog_aad(id).as_bytes());
    if data.len() > MAX_CATALOG {
        return Err("sealed Azure archive catalog is too large".into());
    }
    let key = profile.catalog_key(id);
    let bytes = data.len() as u64;
    let (etag, version) = azure.put(&key, bytes, &mut data.as_slice())?;
    let saved = azure
        .head(&key, version.as_deref())?
        .ok_or("published Azure archive catalog is missing")?;
    if saved.bytes != bytes
        || saved.etag != etag
        || saved.version != version
        || saved.tier != Tier::Online
        || !saved.locked
    {
        return Err("Azure archive catalog publication lacks confirmed locked retention".into());
    }
    let readback = read_small(azure.get(&key, version.as_deref(), &etag)?, MAX_CATALOG)?;
    if readback != data {
        return Err("Azure archive catalog readback differs".into());
    }
    Ok(summary(&catalog, "offline"))
}

fn open_object(root: &Path, relative: &str, bytes: u64) -> Res<File> {
    if !store_path(relative) {
        return Err("invalid archive object path".into());
    }
    let path = root.join(relative);
    for parent in path.ancestors().skip(1).take_while(|p| p.starts_with(root)) {
        if !fs::symlink_metadata(parent).is_ok_and(|meta| meta.is_dir()) {
            return Err("archive object path includes an unexpected directory".into());
        }
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| "cannot open local archive object")?;
    if !file
        .metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() == bytes)
    {
        return Err("local object changed after the archive plan".into());
    }
    Ok(file)
}

fn read_small(reader: impl Read, limit: usize) -> Res<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Azure response read failed")?;
    if bytes.len() > limit {
        return Err("Azure response exceeds its size limit".into());
    }
    Ok(bytes)
}

fn digest(mut source: impl Read, bytes: u64, target: &mut dyn Write) -> Res<String> {
    let mut hash = blake3::Hasher::new();
    let mut remaining = bytes;
    let mut buffer = vec![0u8; 128 * 1024];
    while remaining > 0 {
        let chunk = remaining.min(buffer.len() as u64) as usize;
        let n = source
            .read(&mut buffer[..chunk])
            .map_err(|_| "Azure archive read failed")?;
        if n == 0 {
            return Err("archive object is shorter than expected".into());
        }
        target
            .write_all(&buffer[..n])
            .map_err(|_| "cannot write staged Azure archive object")?;
        hash.update(&buffer[..n]);
        remaining -= n as u64;
    }
    if source
        .read(&mut buffer[..1])
        .map_err(|_| "cannot finish reading Azure archive object")?
        != 0
    {
        return Err("archive object exceeds its declared size".into());
    }
    Ok(hash.finalize().to_hex().to_string())
}

fn verify(azure: &mut impl Transport, key: &str, item: &Object, output: &mut dyn Write) -> Res<()> {
    let read = azure.get(key, item.version.as_deref(), &item.etag)?;
    if digest(read, item.bytes, output)? != item.digest {
        return Err("Azure archive byte digest differs".into());
    }
    Ok(())
}

fn same(blob: &Blob, object: &Object) -> bool {
    blob.bytes == object.bytes && blob.etag == object.etag && blob.version == object.version
}

fn load(
    azure: &mut impl Transport,
    profile: &Profile,
    seal: &crypto::Keys,
    id: &str,
) -> Res<Catalog> {
    let key = profile.catalog_key(id);
    let blob = azure
        .head(&key, None)?
        .ok_or("no committed Azure archive catalog for this set")?;
    if blob.tier != Tier::Online || blob.bytes == 0 || blob.bytes > MAX_CATALOG as u64 {
        return Err("Azure archive catalog is unavailable or outside its size limit".into());
    }
    let data = read_small(
        azure.get(&key, blob.version.as_deref(), &blob.etag)?,
        MAX_CATALOG,
    )?;
    if data.len() as u64 != blob.bytes {
        return Err("Azure archive catalog read was incomplete".into());
    }
    let bytes = seal
        .open(&data, profile.catalog_aad(id).as_bytes())
        .map_err(|_| "Azure archive catalog could not be authenticated with the store key")?;
    let catalog: Catalog =
        serde_json::from_slice(&bytes).map_err(|_| "invalid Azure archive catalog data")?;
    catalog.validate(id)?;
    Ok(catalog)
}

fn list(azure: &mut impl Transport, profile: &Profile) -> Res<Value> {
    let prefix = profile.catalog_prefix();
    let (names, truncated) = azure.list(&prefix, LIST_LIMIT)?;
    let sets = names
        .iter()
        .filter_map(|name| {
            let (_, id) = name
                .strip_prefix(&prefix)?
                .strip_suffix(".json")?
                .split_once('-')?;
            if profile.catalog_key(id) != *name {
                return None;
            }
            Some((set_time(id)?, id))
        })
        .collect::<BTreeSet<_>>();
    let capped = truncated || sets.len() > 100;
    let sets = sets
        .into_iter()
        .rev()
        .take(100)
        .map(|(created, id)| json!({"id":id,"created":created}))
        .collect::<Vec<_>>();
    Ok(json!({"sets":sets,"truncated":capped}))
}

fn summary(catalog: &Catalog, state: &str) -> Value {
    json!({
        "id":catalog.id,"created":catalog.created,"status":state,"objects":catalog.objects.len(),
        "bytes":catalog.objects.iter().map(|o| o.bytes).sum::<u64>(),
    })
}

fn status(
    azure: &mut impl Transport,
    profile: &Profile,
    catalog: &Catalog,
    rehydrate: bool,
) -> Res<Value> {
    let mut counts = BTreeMap::from([
        ("online", 0),
        ("offline", 0),
        ("rehydrating", 0),
        ("unavailable", 0),
    ]);
    let mut offline = Vec::new();
    for item in &catalog.objects {
        let key = profile.object_key(&catalog.id, &item.path);
        let blob = azure.head(&key, item.version.as_deref())?;
        let state = match blob.filter(|b| same(b, item)).map(|b| b.tier) {
            Some(Tier::Online) => "online",
            Some(Tier::Rehydrating) => "rehydrating",
            Some(Tier::Archive) => {
                offline.push((key, item));
                "offline"
            }
            _ => "unavailable",
        };
        *counts.get_mut(state).expect("known tier") += 1;
    }
    if rehydrate && counts["unavailable"] != 0 {
        return Err(
            "archive set has missing or changed objects. Rehydration was not requested".into(),
        );
    }
    for (index, (key, object)) in offline.iter().enumerate().filter(|_| rehydrate) {
        azure.tier(key, object.version.as_deref(), &object.etag, "Hot").map_err(|e| {
            format!("{e}. Rehydration accepted for {index} preceding objects. Check set status before retrying.")
        })?;
        *counts.get_mut("rehydrating").expect("known tier") += 1;
        *counts.get_mut("offline").expect("known tier") -= 1;
    }
    let state = ["unavailable", "rehydrating", "offline"]
        .into_iter()
        .find(|state| counts[state] > 0)
        .unwrap_or("online");
    let mut result = summary(catalog, state);
    for (name, count) in counts {
        result[name] = json!(count);
    }
    Ok(result)
}

fn stage(
    azure: &mut impl Transport,
    profile: &Profile,
    catalog: &Catalog,
    destination: &Path,
) -> Res<Value> {
    if status(azure, profile, catalog, false)?["status"] != "online" {
        return Err("the complete Azure archive set must be online before staging".into());
    }
    let parent = destination
        .parent()
        .ok_or("stage destination has no parent")?;
    for directory in parent.ancestors() {
        if !fs::symlink_metadata(directory)
            .is_ok_and(|meta| meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o022 == 0)
        {
            return Err("stage destination requires a trusted, root-owned parent directory".into());
        }
    }
    if !matches!(fs::symlink_metadata(destination), Err(error) if error.kind() == io::ErrorKind::NotFound)
    {
        return Err("stage destination must be new".into());
    }
    let bytes = catalog.objects.iter().map(|item| item.bytes).sum::<u64>();
    if crate::space::free_bytes(parent)? < bytes {
        return Err("insufficient space to stage the full Azure archive set".into());
    }
    let stage = parent.join(format!(
        ".airgap-azure-stage-{}",
        crypto::to_hex(&crypto::random::<16>())
    ));
    DirBuilder::new()
        .mode(0o700)
        .create(&stage)
        .map_err(|_| "cannot prepare private Azure stage")?;
    materialize(azure, profile, catalog, &stage)
        .map_err(|e| format!("{e}. Partial Azure stage retained at {}", stage.display()))?;
    publish(&stage, destination)?;
    let mut result = summary(catalog, "staged");
    result["destination"] = json!(destination);
    Ok(result)
}

fn materialize(
    azure: &mut impl Transport,
    profile: &Profile,
    catalog: &Catalog,
    stage: &Path,
) -> Res<()> {
    let mut directories = BTreeSet::from([stage.to_path_buf()]);
    for folder in ["packs", "snapshots"] {
        let directory = stage.join(folder);
        DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .map_err(|_| "cannot prepare staged Airgap store folders")?;
        directories.insert(directory);
    }
    for item in &catalog.objects {
        let key = profile.object_key(&catalog.id, &item.path);
        let path = stage.join(&item.path);
        let parent = path.parent().ok_or("invalid staged object path")?;
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(|_| "cannot create archive stage directories")?;
        directories.insert(parent.to_path_buf());
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|_| "cannot create staged archive object")?;
        verify(azure, &key, item, &mut file)?;
        file.sync_all()
            .map_err(|_| "cannot sync staged Azure archive object")?;
    }
    for directory in directories.iter().rev() {
        File::open(directory)
            .and_then(|file| file.sync_all())
            .map_err(|_| "cannot sync staged Azure archive directory")?;
    }
    Ok(())
}

fn publish(stage: &Path, destination: &Path) -> Res<()> {
    let source =
        CString::new(stage.as_os_str().as_bytes()).map_err(|_| "invalid local archive stage")?;
    let dest = CString::new(destination.as_os_str().as_bytes())
        .map_err(|_| "invalid local archive destination")?;
    // The paths are NUL-terminated. RENAME_NOREPLACE refuses even an existing empty destination.
    let err = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            dest.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if err != 0 {
        return Err(format!(
            "cannot publish verified Azure stage: {}. Verified stage retained at {}",
            io::Error::last_os_error(),
            stage.display()
        ));
    }
    if let Some(parent) = destination.parent() {
        File::open(parent)
            .and_then(|file| file.sync_all())
            .map_err(|_| {
                format!(
                    "Azure stage published at {} but its directory sync failed",
                    destination.display()
                )
            })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
