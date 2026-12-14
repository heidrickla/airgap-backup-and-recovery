use anyhow::{Result, ensure};
use journal::{Changes, Journal, Window};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;

#[path = "../../../shared/hex.rs"]
mod hex;
pub mod journal;
#[cfg(windows)]
pub mod windows;

const FORMAT: &str = "airgap-ntfs-v1";

pub fn validate_source(device: &str, subtree: &str) -> Result<()> {
    let suffix = device
        .strip_prefix(r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy")
        .unwrap_or_default();
    ensure!(
        !suffix.is_empty() && suffix.bytes().all(|c| c.is_ascii_digit()),
        "use a held VSS shadow copy device"
    );
    for name in subtree.split('/') {
        validate_name(name)?;
    }
    Ok(())
}

pub fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && !name.ends_with(['.', ' '])
            && !name.contains(['/', '\\', ':', '?', '*', '<', '>', '|', '"'])
            && !name.chars().any(char::is_control),
        "unsupported path component"
    );
    let base = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    ensure!(
        !matches!(
            base.as_str(),
            "NUL" | "CON" | "AUX" | "PRN" | "CONIN$" | "CONOUT$"
        ) && !["COM", "LPT"]
            .iter()
            .any(|p| base
                .strip_prefix(p)
                .is_some_and(|s| s.chars().count() == 1 && "123456789¹²³".contains(s))),
        "reserved device name"
    );
    Ok(())
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Identity {
    pub volume: u32,
    pub subtree: String,
    pub root_id: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Metadata {
    pub file_id: u64,
    pub directory: bool,
    pub links: u32,
    pub attributes: u32,
    pub created: u64,
    pub modified: u64,
    // The empty stream name denotes the file's unnamed data.
    pub lengths: BTreeMap<String, u64>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Entry {
    pub metadata: Metadata,
    pub closed: bool,
    pub sha256: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Manifest {
    pub format: String,
    pub source: Identity,
    pub journal: Option<Window>,
    pub entries: BTreeMap<String, Entry>,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub mode: &'static str,
    pub files_read: usize,
    pub files_reused: usize,
    pub manifest_sha256: String,
}

fn digest(bytes: &[u8]) -> String {
    hex::to_hex(&Sha256::digest(bytes))
}

fn verified(previous: Option<(&Path, &str)>, source: &Identity) -> Option<Manifest> {
    let (path, expected) = previous?;
    let bytes = fs::read(path).ok()?;
    if digest(&bytes) != expected {
        return None;
    }
    let manifest: Manifest = serde_json::from_slice(&bytes).ok()?;
    (manifest.format == FORMAT && &manifest.source == source).then_some(manifest)
}

struct Plan {
    mode: &'static str,
    window: Option<Window>,
    changes: Changes,
}

impl Plan {
    fn build(journal: &impl Journal, previous: Option<Window>) -> Self {
        let full = Self {
            mode: "full-no-journal",
            window: None,
            changes: Changes::new(),
        };
        let Some(window) = journal.query().ok().filter(|w| w.valid()) else {
            return full;
        };
        let (mode, start) = match previous {
            Some(prior) if window.follows(prior) => ("incremental", prior.next),
            Some(_) => ("full-discontinuity", window.floor()),
            None => ("full-baseline", window.floor()),
        };
        match journal::scan(journal, window, start) {
            Ok(changes) => Self {
                mode,
                window: Some(window),
                changes,
            },
            Err(_) => full,
        }
    }

    fn unchanged(&self, metadata: &Metadata, old: &Entry) -> bool {
        self.mode == "incremental"
            && old.closed
            && metadata.links == 1
            && !self.changes.contains_key(&metadata.file_id)
            && old.metadata == *metadata
            && old.sha256.keys().eq(metadata.lengths.keys())
            && old
                .sha256
                .values()
                .all(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    }
}

pub trait Snapshot: Journal {
    fn identity(&self) -> Result<Identity>;
    fn walk(&self, visit: &mut dyn FnMut(String, Metadata) -> Result<()>) -> Result<()>;
    fn open(&self, relative: &str, stream: &str) -> Result<File>;
}

fn store(mut input: File, length: u64, objects: &Path, buffer: &mut [u8]) -> Result<String> {
    let temporary = objects.join("pending");
    let mut output = File::create_new(&temporary)?;
    let mut hash = Sha256::new();
    let mut total = 0;
    loop {
        let count = input.read(buffer)?;
        if count == 0 {
            break;
        }
        total += count as u64;
        hash.update(&buffer[..count]);
        output.write_all(&buffer[..count])?;
    }
    ensure!(total == length, "snapshot stream length mismatch");
    output.sync_all()?;
    drop(output);
    let id = hex::to_hex(&hash.finalize());
    let object = objects.join(&id);
    if object.try_exists()? {
        fs::remove_file(temporary)?;
    } else {
        fs::rename(temporary, object)?;
    }
    Ok(id)
}

pub fn stage(
    snapshot: &impl Snapshot,
    destination: &Path,
    previous: Option<(&Path, &str)>,
) -> Result<Report> {
    let source = snapshot.identity()?;
    let prior = verified(previous, &source);
    let plan = Plan::build(snapshot, prior.as_ref().and_then(|m| m.journal));
    let mut report = Report {
        mode: plan.mode,
        files_read: 0,
        files_reused: 0,
        manifest_sha256: String::new(),
    };
    let mut entries = BTreeMap::new();
    let objects = destination.join("objects");
    fs::create_dir(destination)?;
    fs::create_dir(&objects)?;
    let mut buffer = vec![0; 1024 * 1024];
    snapshot.walk(&mut |path, metadata| {
        if !path.is_empty() {
            for name in path.split('/') {
                validate_name(name)?;
            }
        }
        ensure!(
            metadata.directory != metadata.lengths.contains_key("")
                && metadata.links > 0
                && !entries.contains_key(&path),
            "invalid snapshot inventory"
        );
        let unchanged = prior
            .as_ref()
            .and_then(|m| m.entries.get(&path))
            .filter(|old| plan.unchanged(&metadata, old));
        let closed = plan
            .changes
            .get(&metadata.file_id)
            .copied()
            .unwrap_or(unchanged.is_some());
        let sha256 = if let Some(old) = unchanged {
            report.files_reused += usize::from(!metadata.directory);
            old.sha256.clone()
        } else {
            report.files_read += usize::from(!metadata.directory);
            let mut hashes = BTreeMap::new();
            for (name, length) in &metadata.lengths {
                if !name.is_empty() {
                    validate_name(name)?;
                }
                let input = snapshot.open(&path, name)?;
                hashes.insert(name.clone(), store(input, *length, &objects, &mut buffer)?);
            }
            hashes
        };
        entries.insert(
            path,
            Entry {
                metadata,
                closed,
                sha256,
            },
        );
        Ok(())
    })?;
    ensure!(
        entries
            .get("")
            .is_some_and(|e| e.metadata.directory && e.metadata.file_id == source.root_id)
            && snapshot.identity()? == source,
        "snapshot root changed"
    );
    let manifest = Manifest {
        format: FORMAT.into(),
        source,
        journal: plan.window,
        entries,
    };
    let pending = destination.join("manifest.pending");
    let bytes = serde_json::to_vec(&manifest)?;
    let mut output = File::create_new(&pending)?;
    output.write_all(&bytes)?;
    output.sync_all()?;
    drop(output);
    fs::rename(pending, destination.join("manifest.json"))?;
    report.manifest_sha256 = digest(&bytes);
    Ok(report)
}
