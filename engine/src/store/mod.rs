//! The airgap store: our deduplicating, compressed, encrypted repository.
//!
//! Layout under the root (`/var/backups/vmimages/airgap-store`):
//!
//! - `config.json`: format version, chunker sizes, a key check. Plain JSON; holds no secret.
//! - `packs/<2 hex>/<32 hex>.pack`: chunks, each sealed (zstd, then XChaCha20-Poly1305 with the
//!   chunk's ID as associated data), followed by the pack's own sealed index and a footer.
//! - `snapshots/<run>_<vm>.snap`: one sealed manifest per VM per run: the files (each disk
//!   image, the hardware manifest, the .vmx and .nvram) and each file's ordered chunk list.
//! - `tmp/`: packs and manifests being written; never read. GC sweeps files older than a day.
//! - `quarantine/`: packs that failed to load, moved aside by GC with a `<name>.json` record.
//!
//! A chunk's ID is the BLAKE3 hash of its plaintext. A snapshot exists once its manifest is
//! renamed into `snapshots/`, which happens only after every pack it references is synced.

pub mod crypto;
pub mod pack;
mod pool;
pub mod retention;
pub mod snapshot;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::hash::{HashBackend, Id, cpu_hash};
use crate::space::FreeFn;
use crate::util::{Res, log, rfc3339, unix_now};
use crypto::{Keys, from_hex, to_hex};
use pack::{PackEntry, PackWriter};
use snapshot::{FileEntry, Snapshot};

pub const FORMAT: &str = "airgap-store";
pub const VERSION: u32 = 1;
const KEY_CHECK: &[u8] = b"airgap-store key check";
pub const ZSTD_LEVEL: i32 = 3;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Config {
    pub format: String,
    pub version: u32,
    pub repo_id: String,
    pub created: String,
    pub chunk_min: u32,
    pub chunk_avg: u32,
    pub chunk_max: u32,
    pub pack_target: u64,
    pub compression: String,
    pub cipher: String,
    pub hash: String,
    /// The constant `airgap-store key check` sealed with the repository key and the repo ID as
    /// associated data: opening it proves the key before anything else is read.
    pub key_check: String,
}

/// Where a chunk lives.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Loc {
    pub pack: usize,
    pub offset: u64,
    pub sealed_len: u32,
    pub plain_len: u32,
}

pub struct PackInfo {
    pub name: String,
    pub path: PathBuf,
    pub entries: Vec<PackEntry>,
    pub bytes: u64,
}

pub struct Repo {
    pub root: PathBuf,
    volumes: Vec<pool::Volume>,
    pub cfg: Config,
    keys: Keys,
    pub index: HashMap<Id, Loc>,
    /// Every other copy of a chunk the index resolves elsewhere (an interrupted rewrite leaves
    /// them): reads fall back to them, and GC keeps one that reads when the indexed copy does not.
    pub copies: HashMap<Id, Vec<Loc>>,
    pub packs: Vec<PackInfo>,
    /// Packs that failed to load at open. The repository opens without them; GC quarantines
    /// the damaged ones.
    pub bad_packs: Vec<BadPack>,
    pub space: Space,
}

/// A pack the open skipped.
#[derive(Debug, Clone, Serialize)]
pub struct BadPack {
    pub name: String,
    pub path: PathBuf,
    pub error: String,
    /// True when the content is damaged (quarantined by GC); false when the file could not be
    /// read (left in place).
    pub damaged: bool,
}

/// The space preflight for writes into the store.
#[derive(Clone)]
pub struct Space {
    /// The disk, as an error names it.
    pub label: String,
    pub free: FreeFn,
    /// Free space a new pack written by a backup must leave.
    pub ingest_floor: u64,
}

impl Space {
    pub fn new(root: &Path) -> Self {
        Space {
            label: format!("disk holding {}", root.display()),
            free: crate::space::statvfs_free(),
            ingest_floor: 0,
        }
    }

    /// Returns usable bytes at `at` if `need` fits with `floor` left free.
    /// If the reading fails, rely on the disk to enforce its capacity.
    pub fn require(&self, at: &Path, need: u64, floor: u64) -> Res<u64> {
        match (self.free)(at) {
            Ok(free) => {
                crate::space::require(&self.label, free, need, floor)?;
                Ok(free.saturating_sub(floor))
            }
            Err(e) => {
                log(&format!("free space of the {} not read: {e}", self.label));
                Ok(u64::MAX)
            }
        }
    }
}

/// Files in `tmp/` older than this are leftovers of interrupted writes; GC removes them.
pub const TMP_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(86_400);

/// What one ingest added.
#[derive(Debug, Default, Clone, Copy, Serialize)]
pub struct IngestStats {
    pub chunks: u64,
    pub new_chunks: u64,
    pub bytes: u64,
    pub new_bytes: u64,
    pub stored_bytes: u64,
}

impl Repo {
    /// Creates an empty repository. Refuses a root that already holds one.
    pub fn init(root: &Path, master: &[u8; 32], chunk_avg: u32, pack_target: u64) -> Res<()> {
        if root.join("config.json").exists() {
            return Err(format!("{} already holds a repository", root.display()));
        }
        for d in ["packs", "snapshots", "tmp"] {
            fs::create_dir_all(root.join(d)).map_err(|e| format!("mkdir: {e}"))?;
        }
        let repo_id = to_hex(&crypto::random::<16>());
        let keys = Keys::new(master);
        let cfg = Config {
            format: FORMAT.into(),
            version: VERSION,
            key_check: to_hex(&keys.seal(KEY_CHECK, repo_id.as_bytes())),
            repo_id,
            created: rfc3339(unix_now()),
            chunk_min: chunk_avg / 4,
            chunk_avg,
            chunk_max: chunk_avg * 4,
            pack_target,
            compression: format!("zstd-{ZSTD_LEVEL}"),
            cipher: "xchacha20poly1305".into(),
            hash: "blake3".into(),
        };
        let body = serde_json::to_vec_pretty(&cfg).map_err(|e| e.to_string())?;
        write_synced(&root.join("config.json"), &body, &root.join("tmp"))
    }

    /// Opens a repository: the key must open the key check, then every pack's index is loaded.
    pub fn open(root: &Path, master: &[u8; 32]) -> Res<Self> {
        let mut repo = Self::open_manifests(root, master)?;
        repo.load_packs()?;
        Ok(repo)
    }

    /// Opens just the authenticated manifest reader. Chunk reads require `open`.
    pub(crate) fn open_manifests(root: &Path, master: &[u8; 32]) -> Res<Self> {
        let cfg: Config =
            serde_json::from_slice(&read_repository_file(root, Path::new("config.json"))?)
                .map_err(|e| format!("config.json: {e}"))?;
        if cfg.format != FORMAT || cfg.version != VERSION {
            return Err(format!(
                "unsupported repository {} v{}",
                cfg.format, cfg.version
            ));
        }
        let keys = Keys::new(master);
        let check = from_hex(&cfg.key_check).ok_or("config.json: bad key_check")?;
        match keys.open(&check, cfg.repo_id.as_bytes()) {
            Ok(p) if p == KEY_CHECK => {}
            _ => return Err("wrong store key: it does not open this repository".into()),
        }
        Ok(Repo {
            root: root.to_path_buf(),
            volumes: vec![pool::Volume::direct(root)],
            cfg,
            keys,
            index: HashMap::new(),
            copies: HashMap::new(),
            packs: Vec::new(),
            bad_packs: Vec::new(),
            space: Space::new(root),
        })
    }

    fn pack_paths(&self) -> Res<Vec<PathBuf>> {
        let mut paths = Vec::new();
        let mut names = HashSet::new();
        for volume in self.roots() {
            let root = pool::directory(&volume)?;
            let packs = pool::child_directory(&root, Path::new("packs"))?;
            let mut next = Vec::new();
            for shard in fs::read_dir(pool::fd_path(&packs)).map_err(|e| e.to_string())? {
                let shard = shard.map_err(|e| e.to_string())?;
                let kind = shard.file_type().map_err(|e| e.to_string())?;
                if kind.is_symlink() {
                    return Err("the repository contains a symlink in its packs directory".into());
                }
                if !kind.is_dir() {
                    continue;
                }
                let shard_name = shard.file_name();
                let directory = pool::child_directory(&packs, Path::new(&shard_name))?;
                for entry in fs::read_dir(pool::fd_path(&directory)).map_err(|e| e.to_string())? {
                    let entry = entry.map_err(|e| e.to_string())?;
                    let basename = entry.file_name();
                    let name = Path::new(&basename);
                    if name.extension().and_then(|e| e.to_str()) != Some("pack") {
                        continue;
                    }
                    if !entry.file_type().map_err(|e| e.to_string())?.is_file() {
                        return Err("the repository contains a non-file pack".into());
                    }
                    let id = name
                        .file_stem()
                        .and_then(|v| v.to_str())
                        .ok_or("invalid pack name")?;
                    if !names.insert(id.to_owned()) {
                        return Err(format!("duplicate repository pack ID {id}"));
                    }
                    next.push(volume.join("packs").join(&shard_name).join(name));
                }
            }
            next.sort();
            paths.extend(next);
        }
        Ok(paths)
    }

    fn read_pack_index(
        &self,
        path: &Path,
        name: &str,
    ) -> Result<(Vec<PackEntry>, u64), pack::PackError> {
        let mut file = self
            .open_pack(path)
            .map_err(|e| pack::PackError::Io(format!("pack {name}: {e}")))?;
        pack::read_index_from(&mut file, name, &self.keys)
    }

    /// Loads every pack's index. A pack that fails is skipped and listed in `bad_packs`, so one
    /// damaged pack never keeps the repository from opening; the snapshots that need its chunks
    /// are reported damaged (`damage`).
    fn load_packs(&mut self) -> Res<()> {
        let paths = self.pack_paths()?;
        let loaded: Vec<Result<PackInfo, pack::PackError>> = paths
            .par_iter()
            .map(|p| {
                let name = pack_name(p);
                let (entries, bytes) = self.read_pack_index(p, &name)?;
                Ok(PackInfo {
                    name,
                    path: p.clone(),
                    entries,
                    bytes,
                })
            })
            .collect();
        self.index.clear();
        self.copies.clear();
        self.packs.clear();
        self.bad_packs.clear();
        for (p, info) in paths.iter().zip(loaded) {
            let info = match info {
                Ok(i) => i,
                Err(e) => {
                    log(&format!("store: {}; the pack is skipped", e.text()));
                    self.bad_packs.push(BadPack {
                        name: pack_name(p),
                        path: p.clone(),
                        error: e.text().to_string(),
                        damaged: matches!(e, pack::PackError::Content(_)),
                    });
                    continue;
                }
            };
            let i = self.packs.len();
            for e in &info.entries {
                let loc = Loc {
                    pack: i,
                    offset: e.offset,
                    sealed_len: e.sealed_len,
                    plain_len: e.plain_len,
                };
                match self.index.entry(e.id) {
                    std::collections::hash_map::Entry::Occupied(_) => {
                        self.copies.entry(e.id).or_default().push(loc);
                    }
                    std::collections::hash_map::Entry::Vacant(v) => {
                        v.insert(loc);
                    }
                }
            }
            self.packs.push(info);
        }
        Ok(())
    }

    fn reload(&mut self) -> Res<()> {
        self.load_packs()
    }

    /// Moves every damaged pack the open skipped into `quarantine/`, with a record beside it.
    /// Only GC calls this, holding the engine lock and the GC lock exclusively. Returns the names.
    pub fn quarantine_bad_packs(&mut self) -> Res<Vec<String>> {
        let mut moved = Vec::new();
        for bad in self.bad_packs.iter().filter(|b| b.damaged) {
            let (volume, parent) = self.pack_parent(&bad.path)?;
            let root = pool::directory(&volume.root)?;
            let quarantined = pool::ensure_directory(&root, Path::new("quarantine"))?;
            let tmp = pool::child_directory(&root, Path::new("tmp"))?;
            let member = Path::new(bad.path.file_name().ok_or("pack has no name")?);
            pool::regular(&parent, member)?;
            let saved = format!("{}.pack", bad.name);
            pool::rename_new(&parent, member, &quarantined, Path::new(&saved))?;
            let rec = serde_json::json!({
                "name": bad.name,
                "from": volume.logical.join(self.relative(&bad.path)?),
                "path": volume.logical.join("quarantine").join(&saved),
                "error": bad.error, "time": rfc3339(unix_now())
            });
            let body = serde_json::to_vec_pretty(&rec).map_err(|e| e.to_string())?;
            write_synced(
                &pool::fd_path(&quarantined).join(format!("{}.json", bad.name)),
                &body,
                &pool::fd_path(&tmp),
            )?;
            log(&format!(
                "store: pack {} quarantined: {}",
                bad.name, bad.error
            ));
            moved.push(bad.name.clone());
        }
        self.bad_packs.retain(|b| !b.damaged);
        Ok(moved)
    }

    /// The records of every quarantined pack.
    pub fn quarantined(&self) -> Vec<serde_json::Value> {
        let mut out = Vec::new();
        for volume in &self.volumes {
            let Ok(dir) = pool::directory(&volume.root)
                .and_then(|root| pool::child_directory(&root, Path::new("quarantine")))
            else {
                continue;
            };
            let Ok(entries) = fs::read_dir(pool::fd_path(&dir)) else {
                continue;
            };
            for entry in entries.flatten() {
                let basename = entry.file_name();
                let name = Path::new(&basename);
                if name.extension().and_then(|ext| ext.to_str()) != Some("json") {
                    continue;
                }
                out.push(read_from_dir(&dir, name).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok())
                    .unwrap_or_else(|| serde_json::json!({"name":pack_name(name),"error":"record unreadable"})));
            }
        }
        out.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        out
    }

    /// Removes files in each volume's tmp/ older than max_age, under the engine lock.
    pub fn sweep_tmp(&self, max_age: std::time::Duration) -> u64 {
        let now = std::time::SystemTime::now();
        let mut n = 0;
        for volume in &self.volumes {
            let Ok(dir) = pool::directory(&volume.root)
                .and_then(|root| pool::child_directory(&root, Path::new("tmp")))
            else {
                continue;
            };
            let Ok(entries) = fs::read_dir(pool::fd_path(&dir)) else {
                continue;
            };
            for entry in entries.flatten() {
                let old = entry
                    .metadata()
                    .ok()
                    .filter(|m| m.is_file())
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| now.duration_since(t).ok())
                    .is_some_and(|age| age > max_age);
                if old && fs::remove_file(entry.path()).is_ok() {
                    n += 1;
                }
            }
        }
        if n > 0 {
            log(&format!("store: {n} expired temporary file(s) removed"));
        }
        n
    }

    /// Every snapshot that names a chunk the index lacks, and every manifest that cannot be read.
    pub fn damage(&self) -> Damage {
        let mut d = Damage::default();
        match self.list_snapshots() {
            Err(e) => d.unreadable.push(Unreadable {
                snapshot: "snapshots/".into(),
                error: e,
            }),
            Ok(names) => {
                for n in names {
                    match self.load_snapshot(&n) {
                        Ok(s) => {
                            let missing = s
                                .files
                                .iter()
                                .flat_map(|f| &f.chunks)
                                .filter(|(id, _)| !self.index.contains_key(id))
                                .count() as u64;
                            if missing > 0 {
                                d.damaged.push(Damaged {
                                    snapshot: n,
                                    missing_chunks: missing,
                                });
                            }
                        }
                        Err(error) => d.unreadable.push(Unreadable { snapshot: n, error }),
                    }
                }
            }
        }
        d
    }

    pub fn bytes(&self) -> u64 {
        self.packs.iter().map(|p| p.bytes).sum()
    }

    /// The chunk's copies, the indexed one first.
    fn locs(&self, id: &Id) -> Res<Vec<Loc>> {
        let first = self
            .index
            .get(id)
            .ok_or_else(|| format!("chunk {} is missing", to_hex(id)))?;
        let mut v = vec![*first];
        v.extend(self.copies.get(id).into_iter().flatten().copied());
        Ok(v)
    }

    /// The first copy `read` accepts; when none does, the indexed copy's error.
    fn first_good<T>(&self, id: &Id, read: impl Fn(&Loc) -> Res<T>) -> Res<T> {
        let mut first_err = None;
        for loc in self.locs(id)? {
            match read(&loc) {
                Ok(v) => return Ok(v),
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        Err(first_err.unwrap_or_default())
    }

    /// Reads, authenticates, decompresses and re-hashes one chunk, from the first copy that
    /// passes. Any failure is an error: a chunk that does not match its ID is never returned.
    pub fn read_chunk(&self, id: &Id) -> Res<Vec<u8>> {
        self.first_good(id, |loc| self.read_chunk_at(id, loc))
    }

    fn read_chunk_at(&self, id: &Id, loc: &Loc) -> Res<Vec<u8>> {
        self.read_verified_chunk_at(id, loc).map(|(plain, _)| plain)
    }

    fn read_verified_chunk_at(&self, id: &Id, loc: &Loc) -> Res<(Vec<u8>, Vec<u8>)> {
        let p = &self.packs[loc.pack];
        let (_, parent) = self.pack_parent(&p.path)?;
        let file = pool::fd_path(&parent).join(p.path.file_name().ok_or("pack has no name")?);
        let sealed = pack::read_at(&file, loc.offset, loc.sealed_len as usize)?;
        let plain = authenticate_chunk(&self.keys, id, loc.plain_len, &sealed)
            .map_err(|e| format!("chunk {} in pack {}: {e}", to_hex(id), p.name))?;
        Ok((plain, sealed))
    }

    /// A chunk's zstd frame, authenticated but not decompressed, with its plain length: what a
    /// proxy writes to a restored disk after checking the frame against the id itself.
    pub fn read_frame(&self, id: &Id) -> Res<(Vec<u8>, u32)> {
        self.first_good(id, |loc| self.read_frame_at(id, loc))
    }

    fn read_frame_at(&self, id: &Id, loc: &Loc) -> Res<(Vec<u8>, u32)> {
        let p = &self.packs[loc.pack];
        let (_, parent) = self.pack_parent(&p.path)?;
        let file = pool::fd_path(&parent).join(p.path.file_name().ok_or("pack has no name")?);
        let sealed = pack::read_at(&file, loc.offset, loc.sealed_len as usize)?;
        let z = self
            .keys
            .open(&sealed, id)
            .map_err(|e| format!("chunk {} in pack {}: {e}", to_hex(id), p.name))?;
        Ok((z, loc.plain_len))
    }

    pub fn writer(&mut self) -> Writer<'_> {
        Writer {
            repo: self,
            open: None,
            pending: HashSet::new(),
        }
    }

    fn snapshot_dir(&self) -> Res<fs::File> {
        pool::child_directory(&pool::directory(&self.root)?, Path::new("snapshots"))
    }

    pub fn list_snapshots(&self) -> Res<Vec<String>> {
        let mut v = Vec::new();
        let dir = self.snapshot_dir()?;
        for e in fs::read_dir(pool::fd_path(&dir)).map_err(|e| e.to_string())? {
            let p = e.map_err(|e| e.to_string())?.path();
            if p.extension().and_then(|e| e.to_str()) == Some("snap")
                && let Some(s) = p.file_stem().and_then(|s| s.to_str())
            {
                v.push(s.to_string());
            }
        }
        v.sort();
        Ok(v)
    }

    pub fn load_snapshot(&self, name: &str) -> Res<Snapshot> {
        let sealed = read_from_dir(&self.snapshot_dir()?, Path::new(&format!("{name}.snap")))
            .map_err(|e| format!("snapshot {name}: {e}"))?;
        let plain = self
            .keys
            .open_compressed(&sealed, &snapshot::aad(name), 1 << 30)
            .map_err(|e| format!("snapshot {name}: {e}"))?;
        Snapshot::decode(&plain)
    }

    pub fn save_snapshot(&self, s: &Snapshot) -> Res<()> {
        let name = s.name();
        let sealed = self
            .keys
            .seal_compressed(&s.encode()?, &snapshot::aad(&name), ZSTD_LEVEL)?;
        self.space.require(&self.root, sealed.len() as u64, 0)?;
        let dir = self.snapshot_dir()?;
        let tmp = pool::child_directory(&pool::directory(&self.root)?, Path::new("tmp"))?;
        write_synced(
            &pool::fd_path(&dir).join(format!("{name}.snap")),
            &sealed,
            &pool::fd_path(&tmp),
        )
    }

    pub fn delete_snapshot(&self, name: &str) -> Res<()> {
        let filename = format!("{name}.snap");
        let dir = self.snapshot_dir()?;
        pool::regular(&dir, Path::new(&filename))?;
        fs::remove_file(pool::fd_path(&dir).join(filename))
            .map_err(|e| format!("delete {name}: {e}"))
    }

    /// Streams one file of a snapshot to `out`, every chunk authenticated and re-hashed.
    pub fn restore_file(&self, f: &FileEntry, out: &mut dyn std::io::Write) -> Res<u64> {
        let mut n = 0u64;
        for (id, len) in &f.chunks {
            let c = self.read_chunk(id)?;
            if c.len() != *len as usize {
                return Err(format!("chunk {} has the wrong length", to_hex(id)));
            }
            out.write_all(&c).map_err(|e| format!("write: {e}"))?;
            n += c.len() as u64;
        }
        if n != f.size {
            return Err(format!(
                "{} restored {n} bytes, expected {}",
                f.name, f.size
            ));
        }
        Ok(n)
    }

    /// Re-reads every pack, authenticates and re-hashes every chunk, and checks that every
    /// chunk each snapshot names is present.
    pub fn verify(&self) -> VerifyReport {
        let per_pack: Vec<(u64, u64, Vec<String>)> = self
            .packs
            .par_iter()
            .map(|p| {
                let mut errs = Vec::new();
                let mut bytes = 0u64;
                let open = || -> Res<_> {
                    let file = self.open_pack(&p.path)?;
                    let size = file.metadata().map_err(|e| e.to_string())?.len();
                    Ok((file, size))
                };
                let (file, size) = match open() {
                    Ok(pack) => pack,
                    Err(e) => return (0, 0, vec![format!("pack {}: {e}", p.name)]),
                };
                let mut sealed = Vec::new();
                for e in &p.entries {
                    if e.offset
                        .checked_add(u64::from(e.sealed_len))
                        .is_none_or(|end| end > size)
                    {
                        errs.push(format!("pack {}: entry beyond end", p.name));
                        continue;
                    }
                    let len = e.sealed_len as usize;
                    if len > sealed.len() {
                        if let Err(error) = sealed.try_reserve_exact(len - sealed.len()) {
                            errs.push(format!("pack {}: chunk {}: {error}", p.name, to_hex(&e.id)));
                            continue;
                        }
                        sealed.resize(len, 0);
                    }
                    let chunk = &mut sealed[..len];
                    if let Err(error) = file.read_exact_at(chunk, e.offset) {
                        errs.push(format!("pack {}: chunk {}: {error}", p.name, to_hex(&e.id)));
                        continue;
                    }
                    match self
                        .keys
                        .open_compressed(chunk, &e.id, e.plain_len as usize)
                    {
                        Ok(plain) if cpu_hash(&plain) == e.id => bytes += plain.len() as u64,
                        Ok(_) => errs.push(format!(
                            "pack {}: chunk {} does not match its hash",
                            p.name,
                            to_hex(&e.id)
                        )),
                        Err(x) => {
                            errs.push(format!("pack {}: chunk {}: {x}", p.name, to_hex(&e.id)))
                        }
                    }
                }
                (p.entries.len() as u64, bytes, errs)
            })
            .collect();
        let mut r = VerifyReport::default();
        for b in &self.bad_packs {
            r.errors
                .push(format!("pack {} could not be loaded: {}", b.name, b.error));
        }
        for (c, b, e) in per_pack {
            r.chunks += c;
            r.plain_bytes += b;
            r.errors.extend(e);
        }
        r.packs = self.packs.len() as u64;
        // A snapshot committed after this repository was opened names chunks in packs it has not
        // loaded; those packs are read before any chunk is called missing.
        let mut later: Option<HashSet<Id>> = None;
        match self.list_snapshots() {
            Ok(names) => {
                for n in names {
                    match self.load_snapshot(&n) {
                        Ok(s) => {
                            r.snapshots += 1;
                            for f in &s.files {
                                for (id, _) in &f.chunks {
                                    if !self.index.contains_key(id)
                                        && !later
                                            .get_or_insert_with(|| {
                                                self.ids_in_later_packs(&mut r.errors)
                                            })
                                            .contains(id)
                                    {
                                        r.errors.push(format!(
                                            "snapshot {n}: {} needs missing chunk {}",
                                            f.name,
                                            to_hex(id)
                                        ));
                                    }
                                }
                            }
                        }
                        Err(e) => r.errors.push(e),
                    }
                }
            }
            Err(e) => r.errors.push(e),
        }
        r
    }

    /// The chunk ids in packs that appeared after the open.
    fn ids_in_later_packs(&self, errors: &mut Vec<String>) -> HashSet<Id> {
        let known: HashSet<&Path> = self
            .packs
            .iter()
            .map(|p| p.path.as_path())
            .chain(self.bad_packs.iter().map(|b| b.path.as_path()))
            .collect();
        let mut ids = HashSet::new();
        match self.pack_paths() {
            Ok(paths) => {
                for p in paths.iter().filter(|p| !known.contains(p.as_path())) {
                    match self.read_pack_index(p, &pack_name(p)) {
                        Ok((entries, _)) => ids.extend(entries.iter().map(|e| e.id)),
                        Err(e) => errors.push(e.text().into()),
                    }
                }
            }
            Err(e) => errors.push(e),
        }
        ids
    }

    /// GC with nothing mounted.
    #[cfg(test)]
    pub fn gc(&mut self) -> Res<GcReport> {
        self.gc_pinned(&[])
    }

    /// Mark and sweep, safe on a full disk and beside mounts.
    ///
    /// - `tmp/` files older than a day are removed, and damaged packs the open skipped are
    ///   quarantined (only with nothing mounted, since a mount may read through them).
    /// - Every chunk any snapshot names is live. A manifest that cannot be read blocks GC before
    ///   anything is deleted (`blocked`): its chunks cannot be told from garbage. A chunk a snapshot names
    ///   but no pack holds is damage, recorded in the report; it does not stop GC.
    /// - `mounted` snapshots pin every pack holding any copy of any of their chunks: a mount
    ///   reads through the pack index it loaded, so those packs are neither deleted nor
    ///   rewritten. A mounted snapshot whose manifest is gone defers the sweep.
    /// - Packs with no live chunk go first, which frees space without writing any. Then packs
    ///   less than half live are compacted a new pack at a time: the new pack is synced before
    ///   its sources are deleted, and each new pack first needs two pack targets of free space,
    ///   or compaction stops there and the report says why.
    ///
    /// Only one copy of a live chunk counts as live, so a duplicate left by an interrupted
    /// rewrite is reclaimed. That copy must read back whole (`settle_copies`): GC never deletes
    /// the last copy of a live chunk that reads.
    pub fn gc_pinned(&mut self, mounted: &[String]) -> Res<GcReport> {
        self.check_pack_layout()?;
        let mut report = GcReport {
            tmp_swept: self.sweep_tmp(TMP_MAX_AGE),
            ..GcReport::default()
        };
        if mounted.is_empty() {
            report.quarantined = self.quarantine_bad_packs()?;
        } else if self.bad_packs.iter().any(|b| b.damaged) {
            report.quarantine_deferred = Some("snapshots are mounted".into());
        }
        let names = self.list_snapshots()?;
        let mut live: HashSet<Id> = HashSet::new();
        let mut pinned_ids: HashSet<Id> = HashSet::new();
        for n in &names {
            let s = match self.load_snapshot(n) {
                Ok(s) => s,
                Err(e) => {
                    report.blocked = Some(Blocked {
                        snapshot: n.clone(),
                        error: format!(
                            "{e}; the chunks of an unreadable manifest cannot be told from garbage, so GC deletes nothing until it is repaired or moved aside"
                        ),
                    });
                    return Ok(report);
                }
            };
            let pin = mounted.contains(n);
            let mut missing = 0u64;
            for (id, _) in s.files.iter().flat_map(|f| &f.chunks) {
                if !self.index.contains_key(id) {
                    missing += 1;
                }
                live.insert(*id);
                if pin {
                    pinned_ids.insert(*id);
                }
            }
            if missing > 0 {
                log(&format!(
                    "store: snapshot {n} needs {missing} chunk(s) no pack holds; recorded as damaged"
                ));
                report.damaged.push(Damaged {
                    snapshot: n.clone(),
                    missing_chunks: missing,
                });
            }
        }
        if let Some(m) = mounted.iter().find(|m| !names.contains(m)) {
            report.deferred = Some(format!(
                "{m} is mounted but its manifest is gone, so its packs cannot be pinned"
            ));
            return Ok(report);
        }
        report.pinned_snapshots = mounted.to_vec();
        let (held, purge) = self.settle_copies(&live, &mut report);
        let mut dead: Vec<usize> = Vec::new();
        let mut rewrite: Vec<(usize, Vec<Id>)> = Vec::new();
        for (pi, p) in self.packs.iter().enumerate() {
            if p.entries.iter().any(|e| pinned_ids.contains(&e.id)) {
                report.pinned_packs += 1;
                continue;
            }
            if held.contains(&pi) {
                continue;
            }
            let mut live_bytes = 0u64;
            let mut live_ids = Vec::new();
            for e in &p.entries {
                let resolves_here = self.index.get(&e.id).map(|l| l.pack) == Some(pi);
                if resolves_here && live.contains(&e.id) {
                    live_bytes += u64::from(e.sealed_len);
                    live_ids.push(e.id);
                }
            }
            if live_ids.is_empty() {
                dead.push(pi);
            } else if live_bytes * 2 < p.bytes || purge.contains(&pi) {
                rewrite.push((pi, live_ids));
            }
        }
        // Fully dead packs first: this frees space and writes nothing.
        for pi in dead {
            let p = &self.packs[pi];
            match self.unlink_pack(p) {
                Ok(()) => {
                    report.bytes_freed += p.bytes;
                    report.packs_deleted += 1;
                    report.dead_packs_deleted += 1;
                }
                Err(e) => report.errors.push(format!("delete pack {}: {e}", p.name)),
            }
        }
        self.compact(&rewrite, &mut report);
        // Reload so the index points at the surviving packs only.
        self.reload()?;
        report.live_chunks = live.len() as u64;
        Ok(report)
    }

    /// For each live chunk with more than one copy, makes the index name a copy that reads back
    /// whole, so the copies GC then counts as dead are never the good one. Returns the packs to
    /// keep untouched (a chunk none of whose copies reads: deleting any of them decides nothing
    /// safely) and the packs to rewrite whatever their live share (they hold a damaged copy
    /// whose chunk is now read elsewhere). A chunk with one copy is left to compaction, which
    /// reads every chunk it moves.
    fn settle_copies(
        &mut self,
        live: &HashSet<Id>,
        report: &mut GcReport,
    ) -> (HashSet<usize>, HashSet<usize>) {
        let mut held = HashSet::new();
        let mut purge = HashSet::new();
        let mut moves = Vec::new();
        for (id, others) in self.copies.iter().filter(|(id, _)| live.contains(*id)) {
            let Some(first) = self.index.get(id).copied() else {
                continue;
            };
            let Err(e) = self.read_chunk_at(id, &first) else {
                continue;
            };
            let bad = &self.packs[first.pack].name;
            match others.iter().find(|l| self.read_chunk_at(id, l).is_ok()) {
                Some(good) => {
                    report.errors.push(format!(
                        "chunk {}: {e}; the copy in pack {} reads and is kept, and pack {bad} is rewritten without the damaged one",
                        to_hex(id),
                        self.packs[good.pack].name
                    ));
                    purge.insert(first.pack);
                    moves.push((*id, *good));
                }
                None => {
                    report.errors.push(format!(
                        "chunk {}: no copy reads ({e}); every pack holding one is kept",
                        to_hex(id)
                    ));
                    held.insert(first.pack);
                    held.extend(others.iter().map(|l| l.pack));
                }
            }
        }
        for (id, good) in moves {
            if let Some(loc) = self.index.insert(id, good) {
                let others = self.copies.entry(id).or_default();
                others.retain(|l| *l != good);
                others.push(loc);
            }
        }
        for e in &report.errors {
            log(&format!("store: gc: {e}"));
        }
        (held, purge)
    }

    /// Rewrites the live chunks of `sources` into new packs, one new pack at a time, deleting
    /// each group of sources once the pack holding their chunks is synced.
    fn compact(&mut self, sources: &[(usize, Vec<Id>)], report: &mut GcReport) {
        let target = self.cfg.pack_target;
        let mut w: Option<PackWriter> = None;
        let mut group: Vec<usize> = Vec::new();
        for (pi, ids) in sources {
            // Keep the source whole even when reading a fallback copy with a different size.
            let bytes = ids
                .iter()
                .map(|id| {
                    let indexed = self.index[id].sealed_len;
                    let max = self
                        .copies
                        .get(id)
                        .into_iter()
                        .flatten()
                        .fold(indexed, |size, loc| size.max(loc.sealed_len));
                    u64::from(max)
                })
                .sum();
            if w.as_ref()
                .is_some_and(|writer| !writer.fits(bytes, ids.len()))
                && !self.seal_group(&mut w, &mut group, report)
            {
                return;
            }
            if w.is_none() {
                let pack = PackWriter::initial_size(bytes, ids.len())
                    .and_then(|size| self.create_pack(size.max(target.saturating_mul(2)), false));
                match pack {
                    Ok(x) => w = Some(x),
                    Err(e) => {
                        report.compaction_skipped = Some(e);
                        break;
                    }
                }
            }
            let writer = w.as_mut().expect("open pack");
            let mut whole = true;
            for id in ids {
                // The chunk encryption binds to its ID. The pack index binds to the pack name.
                let r = self
                    .first_good(id, |loc| {
                        self.read_verified_chunk_at(id, loc)
                            .map(|(_, sealed)| (loc.plain_len, sealed))
                    })
                    .and_then(|(len, sealed)| writer.append(*id, len, &sealed));
                match r {
                    Ok(()) => report.rewritten_chunks += 1,
                    Err(e) => {
                        // The source keeps what could not be copied; nothing is lost here.
                        report.errors.push(format!(
                            "pack {} kept: chunk {} not copied: {e}",
                            self.packs[*pi].name,
                            to_hex(id)
                        ));
                        whole = false;
                        break;
                    }
                }
            }
            if whole {
                group.push(*pi);
            }
            if writer.full(target) && !self.seal_group(&mut w, &mut group, report) {
                return;
            }
        }
        self.seal_group(&mut w, &mut group, report);
    }

    /// Finishes the open compaction pack and deletes the sources it holds. False on failure.
    fn seal_group(
        &mut self,
        w: &mut Option<PackWriter>,
        group: &mut Vec<usize>,
        report: &mut GcReport,
    ) -> bool {
        let Some(writer) = w.take() else {
            return true;
        };
        if writer.count() == 0 {
            writer.abandon();
        } else {
            match writer.finish(&self.keys) {
                Ok(_) => report.packs_written += 1,
                Err(e) => {
                    report.compaction_skipped = Some(format!("writing a compacted pack: {e}"));
                    group.clear();
                    return false;
                }
            }
        }
        for pi in group.drain(..) {
            let p = &self.packs[pi];
            match self.unlink_pack(p) {
                Ok(()) => {
                    report.bytes_freed += p.bytes;
                    report.packs_deleted += 1;
                    report.compacted_packs += 1;
                }
                Err(e) => report.errors.push(format!("delete pack {}: {e}", p.name)),
            }
        }
        true
    }
}

pub fn authenticate_chunk(keys: &Keys, id: &Id, len: u32, sealed: &[u8]) -> Res<Vec<u8>> {
    let plain = keys.open_compressed(sealed, id, len as usize)?;
    if plain.len() != len as usize || cpu_hash(&plain) != *id {
        return Err(format!("chunk {} does not match its hash", to_hex(id)));
    }
    Ok(plain)
}

/// A manifest that cannot be read, which keeps GC from deleting anything.
#[derive(Debug, Default, Serialize)]
pub struct Blocked {
    pub snapshot: String,
    pub error: String,
}

#[derive(Debug, Default, Serialize)]
pub struct Damaged {
    pub snapshot: String,
    pub missing_chunks: u64,
}

#[derive(Debug, Default, Serialize)]
pub struct Unreadable {
    pub snapshot: String,
    pub error: String,
}

#[derive(Debug, Default, Serialize)]
pub struct Damage {
    pub damaged: Vec<Damaged>,
    pub unreadable: Vec<Unreadable>,
}

fn pack_name(p: &Path) -> String {
    p.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string()
}

#[derive(Debug, Default, Serialize)]
pub struct VerifyReport {
    pub packs: u64,
    pub chunks: u64,
    pub plain_bytes: u64,
    pub snapshots: u64,
    pub errors: Vec<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct GcReport {
    pub live_chunks: u64,
    /// Every pack deleted: `dead_packs_deleted` plus `compacted_packs`.
    pub packs_deleted: u64,
    pub dead_packs_deleted: u64,
    pub compacted_packs: u64,
    pub packs_written: u64,
    pub rewritten_chunks: u64,
    pub bytes_freed: u64,
    /// Why compaction stopped early (space, a write that failed); dead packs were still freed.
    pub compaction_skipped: Option<String>,
    /// Snapshots mounted while GC ran, and the packs their chunks pinned.
    pub pinned_snapshots: Vec<String>,
    pub pinned_packs: u64,
    /// Snapshots naming chunks no pack holds.
    pub damaged: Vec<Damaged>,
    /// Packs moved into `quarantine/` by this GC.
    pub quarantined: Vec<String>,
    pub quarantine_deferred: Option<String>,
    pub tmp_swept: u64,
    /// Set when GC deleted nothing because of this.
    pub deferred: Option<String>,
    /// Set when GC deleted nothing because this manifest cannot be read; stands until a person
    /// repairs or moves it aside.
    pub blocked: Option<Blocked>,
    pub errors: Vec<String>,
}

/// Adds chunks to new packs. Dropping a writer without `finish` leaves only files in `tmp/`.
pub struct Writer<'a> {
    pub repo: &'a mut Repo,
    open: Option<PackWriter>,
    pending: HashSet<Id>,
}

impl Writer<'_> {
    pub fn knows(&self, id: &Id) -> bool {
        self.repo.index.contains_key(id) || self.pending.contains(id)
    }

    /// Splits `input` with FastCDC, hashes chunks in batches with `hasher`, seals the new ones
    /// in parallel and appends them. Returns the file's chunk list.
    pub fn ingest(
        &mut self,
        name: &str,
        input: impl Read,
        hasher: &dyn HashBackend,
        stats: &mut IngestStats,
    ) -> Res<FileEntry> {
        let (min, avg, max) = (
            self.repo.cfg.chunk_min,
            self.repo.cfg.chunk_avg,
            self.repo.cfg.chunk_max,
        );
        let mut cdc =
            fastcdc::v2020::StreamCDC::new(input, min as usize, avg as usize, max as usize);
        let mut entry = FileEntry {
            name: name.to_string(),
            size: 0,
            chunks: Vec::new(),
        };
        let batch_bytes = (max as usize) * 8;
        loop {
            let mut batch: Vec<Vec<u8>> = Vec::new();
            let mut size = 0usize;
            while size < batch_bytes {
                match cdc.next() {
                    Some(Ok(c)) => {
                        size += c.data.len();
                        batch.push(c.data);
                    }
                    Some(Err(e)) => return Err(format!("reading {name}: {e}")),
                    None => break,
                }
            }
            if batch.is_empty() {
                break;
            }
            self.add_batch(&batch, hasher, &mut entry, stats)?;
        }
        Ok(entry)
    }

    /// Stores fixed-size blocks (disk images read by CBT): hashed with `hasher`, new ones sealed
    /// and appended. Returns each block's ID in order.
    pub fn put_blocks(
        &mut self,
        blocks: &[Vec<u8>],
        hasher: &dyn HashBackend,
        stats: &mut IngestStats,
    ) -> Res<Vec<Id>> {
        let mut e = FileEntry {
            name: String::new(),
            size: 0,
            chunks: Vec::with_capacity(blocks.len()),
        };
        self.add_batch(blocks, hasher, &mut e, stats)?;
        Ok(e.chunks.into_iter().map(|(id, _)| id).collect())
    }

    /// Stores blocks a proxy has already hashed and compressed. Each frame is decompressed and
    /// re-hashed here first, so a proxy can never place content under the wrong id; new ones are
    /// sealed as they arrived, without compressing again.
    pub fn put_packed(
        &mut self,
        blocks: Vec<(Id, u32, Vec<u8>)>,
        stats: &mut IngestStats,
    ) -> Res<Vec<Id>> {
        blocks
            .par_iter()
            .map(|(id, n, z)| crate::proxyproto::unpack(id, *n, z).map(|_| ()))
            .collect::<Res<Vec<()>>>()?;
        let mut ids = Vec::with_capacity(blocks.len());
        let mut fresh = Vec::new();
        for (id, n, z) in blocks {
            stats.chunks += 1;
            stats.bytes += u64::from(n);
            ids.push(id);
            if !self.knows(&id) && !fresh.iter().any(|(f, _, _)| *f == id) {
                fresh.push((id, n, z));
            }
        }
        let keys = &self.repo.keys;
        let sealed: Vec<(Id, u32, Vec<u8>)> = fresh
            .into_par_iter()
            .map(|(id, n, z)| (id, n, keys.seal(&z, &id)))
            .collect();
        self.append_sealed(sealed, stats)?;
        Ok(ids)
    }

    fn add_batch(
        &mut self,
        batch: &[Vec<u8>],
        hasher: &dyn HashBackend,
        entry: &mut FileEntry,
        stats: &mut IngestStats,
    ) -> Res<()> {
        let refs: Vec<&[u8]> = batch.iter().map(Vec::as_slice).collect();
        let ids = hasher.hash_batch(&refs)?;
        if ids.len() != batch.len() {
            return Err(format!(
                "{} returned the wrong number of hashes",
                hasher.name()
            ));
        }
        let mut fresh: Vec<(usize, Id)> = Vec::new();
        for (i, id) in ids.iter().enumerate() {
            stats.chunks += 1;
            stats.bytes += batch[i].len() as u64;
            entry.size += batch[i].len() as u64;
            entry.chunks.push((*id, batch[i].len() as u32));
            if !self.knows(id) && !fresh.iter().any(|(_, f)| f == id) {
                fresh.push((i, *id));
            }
        }
        let keys = &self.repo.keys;
        let sealed: Vec<(Id, u32, Vec<u8>)> = fresh
            .par_iter()
            .map(|(i, id)| {
                keys.seal_compressed(&batch[*i], id, ZSTD_LEVEL)
                    .map(|s| (*id, batch[*i].len() as u32, s))
            })
            .collect::<Res<_>>()?;
        self.append_sealed(sealed, stats)
    }

    fn append_sealed(
        &mut self,
        sealed: Vec<(Id, u32, Vec<u8>)>,
        stats: &mut IngestStats,
    ) -> Res<()> {
        let target = self.repo.cfg.pack_target;
        for (id, plain_len, s) in sealed {
            let bytes = s.len() as u64;
            if self.open.as_ref().is_some_and(|w| !w.fits(bytes, 1)) {
                self.seal_open()?;
            }
            if self.open.is_none() {
                let need = target.max(PackWriter::initial_size(bytes, 1)?);
                self.open = Some(self.repo.create_pack(need, true)?);
            }
            let w = self.open.as_mut().expect("open pack");
            w.append(id, plain_len, &s)?;
            self.pending.insert(id);
            stats.new_chunks += 1;
            stats.new_bytes += u64::from(plain_len);
            stats.stored_bytes += bytes;
            if w.full(target) {
                self.seal_open()?;
            }
        }
        Ok(())
    }

    fn seal_open(&mut self) -> Res<()> {
        if let Some(w) = self.open.take() {
            if w.count() == 0 {
                w.abandon();
                return Ok(());
            }
            let done = w.finish(&self.repo.keys)?;
            let i = self.repo.packs.len();
            for e in &done.entries {
                self.repo.index.entry(e.id).or_insert(Loc {
                    pack: i,
                    offset: e.offset,
                    sealed_len: e.sealed_len,
                    plain_len: e.plain_len,
                });
                self.pending.remove(&e.id);
            }
            self.repo.packs.push(done);
        }
        Ok(())
    }

    /// Seals the open pack and writes the snapshot manifest; the snapshot exists from here on.
    pub fn commit(self, s: &Snapshot) -> Res<()> {
        self.commit_checked(s, |_, _| Ok(()))
    }

    pub fn commit_checked(
        mut self,
        s: &Snapshot,
        check: impl FnOnce(&Repo, &Snapshot) -> Res<()>,
    ) -> Res<()> {
        self.seal_open()?;
        for f in &s.files {
            for (id, _) in &f.chunks {
                if !self.repo.index.contains_key(id) {
                    return Err(format!("commit: chunk {} was never stored", to_hex(id)));
                }
            }
        }
        check(self.repo, s)?;
        self.repo.save_snapshot(s)
    }

    /// Discards the open pack (its chunks were never committed).
    pub fn abandon(mut self) {
        if let Some(w) = self.open.take() {
            w.abandon();
        }
    }
}

/// The production repository with the key from `/etc/airgap-engine/store.key`.
pub fn open_default() -> Res<Repo> {
    let key = crypto::load_key(Path::new(crate::paths::STORE_KEY))?;
    Repo::open_active(&key)
}

fn read_from_dir(dir: &fs::File, path: &Path) -> Res<Vec<u8>> {
    let mut bytes = Vec::new();
    pool::regular(dir, path)?
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    Ok(bytes)
}

fn read_repository_file(root: &Path, file: &Path) -> Res<Vec<u8>> {
    read_from_dir(&pool::directory(root)?, file)
}

/// Writes through a file in `tmp`, syncs it, renames it into place and syncs the directory.
pub fn write_synced(path: &Path, body: &[u8], tmp_dir: &Path) -> Res<()> {
    use std::io::Write;
    fs::create_dir_all(tmp_dir).map_err(|e| format!("mkdir {}: {e}", tmp_dir.display()))?;
    let tmp = tmp_dir.join(format!(
        "{}.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("f"),
        to_hex(&crypto::random::<8>())
    ));
    let mut f = fs::File::create(&tmp).map_err(|e| format!("create {}: {e}", tmp.display()))?;
    f.write_all(body)
        .map_err(|e| format!("write {}: {e}", tmp.display()))?;
    f.sync_all()
        .map_err(|e| format!("sync {}: {e}", tmp.display()))?;
    drop(f);
    if let Some(d) = path.parent() {
        fs::create_dir_all(d).map_err(|e| format!("mkdir {}: {e}", d.display()))?;
    }
    fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))?;
    if let Some(d) = path.parent()
        && let Ok(dir) = fs::File::open(d)
    {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
pub mod tests;
