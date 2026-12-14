use airgap_ntfs::journal::{Journal, Window, scan};
use airgap_ntfs::{Identity, Manifest, Metadata, Snapshot, stage, validate_source};
use anyhow::{Result, ensure};
use proptest::prelude::*;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use tempfile::TempDir;

const CLOSE: u32 = 0x8000_0000;

fn record(id: u64, usn: i64, reason: u32) -> [u8; 64] {
    let mut buf = [0; 64];
    buf[0..4].copy_from_slice(&64u32.to_le_bytes());
    buf[4..6].copy_from_slice(&2u16.to_le_bytes());
    buf[8..16].copy_from_slice(&id.to_le_bytes());
    buf[24..32].copy_from_slice(&usn.to_le_bytes());
    buf[40..44].copy_from_slice(&reason.to_le_bytes());
    buf[56..58].copy_from_slice(&2u16.to_le_bytes());
    buf[58..60].copy_from_slice(&60u16.to_le_bytes());
    buf[60] = b'f';
    buf
}

struct Fixture {
    temp: TempDir,
    window: Window,
    events: Vec<[u8; 64]>,
    entries: BTreeMap<String, Metadata>,
    reads: RefCell<Vec<String>>,
    volume: u32,
}

impl Fixture {
    fn new() -> Self {
        let mut fixture = Self {
            temp: TempDir::new().unwrap(),
            window: Window {
                id: 7,
                first: 64,
                lowest_valid: 64,
                next: 64,
            },
            events: Vec::new(),
            entries: BTreeMap::new(),
            reads: RefCell::new(vec![]),
            volume: 42,
        };
        fixture.node("", 1, None);
        fixture
    }

    fn event(&mut self, id: u64, reason: u32) {
        self.events.push(record(id, self.window.next, reason));
        self.window.next += 64;
    }

    fn node(&mut self, name: &str, id: u64, content: Option<&str>) {
        self.entries.insert(
            name.to_owned(),
            Metadata {
                file_id: id,
                directory: content.is_none(),
                links: 1,
                attributes: 0,
                created: 1,
                modified: 1,
                lengths: BTreeMap::new(),
            },
        );
        if let Some(data) = content {
            self.stream(name, "", data);
        }
    }

    fn stream(&mut self, path: &str, key: &str, data: &str) {
        let entry = self.entries.get_mut(path).unwrap();
        entry.lengths.insert(key.to_owned(), data.len() as u64);
        fs::write(
            self.temp.path().join(format!("{}-{key}", entry.file_id)),
            data,
        )
        .unwrap();
    }

    fn baseline(&self) -> (PathBuf, String) {
        let dest = self.temp.path().join("base");
        let result = stage(self, &dest, None).unwrap();
        assert_eq!(result.mode, "full-baseline");
        self.reads.borrow_mut().clear();
        (dest.join("manifest.json"), result.manifest_sha256)
    }
}

impl Journal for Fixture {
    fn query(&self) -> Result<Window> {
        Ok(self.window)
    }

    fn read(&self, id: u64, start: i64, buf: &mut [u8]) -> Result<usize> {
        ensure!(id == self.window.id && start >= self.window.first);
        let event = self
            .events
            .get((start / 64 - 1) as usize)
            .ok_or_else(|| anyhow::anyhow!("gap"))?;
        buf[..8].copy_from_slice(&(start + 64).to_le_bytes());
        buf[8..72].copy_from_slice(event);
        Ok(72)
    }
}

impl Snapshot for Fixture {
    fn identity(&self) -> Result<Identity> {
        Ok(Identity {
            volume: self.volume,
            subtree: "data".into(),
            root_id: 1,
        })
    }

    fn walk(&self, visit: &mut dyn FnMut(String, Metadata) -> Result<()>) -> Result<()> {
        for (name, info) in &self.entries {
            visit(name.clone(), info.clone())?;
        }
        Ok(())
    }

    fn open(&self, path: &str, stream: &str) -> Result<File> {
        self.reads.borrow_mut().push(path.to_owned());
        let id = self.entries[path].file_id;
        Ok(File::open(self.temp.path().join(format!("{id}-{stream}")))?)
    }
}

fn expected_hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn restore_fixture(base: &Path, delta: &Path, expected: &str, output: &Path) -> Result<Manifest> {
    let bytes = fs::read(delta.join("manifest.json"))?;
    ensure!(expected_hash(&bytes) == expected);
    let manifest: Manifest = serde_json::from_slice(&bytes)?;
    let mut links = HashMap::new();
    for (relative, entry) in &manifest.entries {
        let path = output.join(relative);
        if entry.metadata.directory {
            fs::create_dir(path)?;
            continue;
        }
        let id = entry.metadata.file_id;
        if let Some(first) = links.get(&id) {
            fs::hard_link(first, &path)?;
            continue;
        }
        for (key, hash) in &entry.sha256 {
            let object = Path::new("objects").join(hash);
            let data = fs::read(delta.join(&object)).or_else(|_| fs::read(base.join(&object)))?;
            ensure!(data.len() as u64 == entry.metadata.lengths[key]);
            ensure!(expected_hash(&data) == *hash);
            let target = if key.is_empty() {
                path.clone()
            } else {
                path.with_extension(key)
            };
            fs::write(target, data)?;
        }
        links.insert(id, path);
    }
    Ok(manifest)
}

#[test]
fn object_and_manifest_ids_match_the_v1_snapshot_format() -> Result<()> {
    let mut f = Fixture::new();
    f.node("file", 2, Some("abc"));
    f.event(2, CLOSE);
    let (path, digest) = f.baseline();

    // Generated with the v0.1.0 writer and checked against sha256sum.
    assert_eq!(
        digest,
        "96b929cbbd8af690fcc6a739ecbcf96f3a5a182e5c02f905a9b955c0b73a6999"
    );
    let manifest: Manifest = serde_json::from_slice(&fs::read(path)?)?;
    assert_eq!(
        manifest.entries["file"].sha256[""],
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    Ok(())
}

#[test]
fn reconstructs_from_baseline_and_delta_with_rename_deletion_links_and_streams() -> Result<()> {
    let mut f = Fixture::new();
    f.node("keep", 2, Some("stable"));
    f.node("changed", 3, Some("123"));
    f.node("old", 4, Some("moved"));
    f.node("obsolete", 5, Some("bye"));
    f.node("alias", 6, Some("linked"));
    f.node("copy", 6, Some("linked"));
    f.entries.get_mut("alias").unwrap().links = 2;
    f.entries.get_mut("copy").unwrap().links = 2;
    for id in 2..=6 {
        f.event(id, CLOSE);
    }
    let (prior, digest) = f.baseline();
    f.node("changed", 3, Some("321"));
    f.event(3, CLOSE | 1);
    f.entries.remove("old");
    f.entries.remove("obsolete");
    f.node("folder", 7, None);
    f.node("folder/new", 4, Some("moved"));
    f.node("added", 8, Some(""));
    f.stream("added", "alternate", "named");
    let dest = f.temp.path().join("delta");
    let report = stage(&f, &dest, Some((&prior, &digest)))?;
    assert_eq!(report.mode, "incremental");
    assert_eq!((report.files_read, report.files_reused), (5, 1));
    assert!(!f.reads.borrow().iter().any(|p| p == "keep"));
    let restored = f.temp.path().join("restored");
    let manifest = restore_fixture(
        prior.parent().unwrap(),
        &dest,
        &report.manifest_sha256,
        &restored,
    )?;
    assert!(
        !dest
            .join("objects")
            .join(&manifest.entries["keep"].sha256[""])
            .exists()
    );
    assert_eq!(fs::read(restored.join("keep"))?, b"stable");
    assert_eq!(fs::read(restored.join("changed"))?, b"321");
    assert_eq!(fs::read(restored.join("folder/new"))?, b"moved");
    assert_eq!(fs::read(restored.join("added.alternate"))?, b"named");
    assert!(!restored.join("old").exists() && !restored.join("obsolete").exists());
    fs::write(restored.join("alias"), "shared")?;
    assert_eq!(fs::read(restored.join("copy"))?, b"shared");
    fs::write(
        prior
            .parent()
            .unwrap()
            .join("objects")
            .join(&manifest.entries["keep"].sha256[""]),
        "broken",
    )?;
    assert!(
        restore_fixture(
            prior.parent().unwrap(),
            &dest,
            &report.manifest_sha256,
            &f.temp.path().join("damaged")
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn full_reads_on_invalid_baselines_or_journal_failures() -> Result<()> {
    let mut f = Fixture::new();
    f.node("file", 2, Some("first"));
    f.event(2, CLOSE);
    let (prior, digest) = f.baseline();
    f.node("file", 2, Some("other"));
    let original = f.window;
    for case in [
        "digest",
        "volume",
        "rollover",
        "recreated",
        "rewound",
        "stamped",
        "missing",
        "malformed",
    ] {
        let mut expected = digest.clone();
        f.window = original;
        f.volume = 42;
        match case {
            "digest" => expected.clear(),
            "volume" => f.volume += 1,
            "rollover" => {
                f.window.first += 128;
                f.window.next += 64;
            }
            "recreated" => f.window.id += 1,
            "rewound" => f.window.next = f.window.first,
            "stamped" => f.window.lowest_valid = f.window.next,
            "missing" => f.window.next += 64,
            "malformed" => {
                f.event(2, CLOSE);
                f.events[1][4] = 3;
            }
            _ => unreachable!(),
        }
        let report = stage(&f, &f.temp.path().join(case), Some((&prior, &expected)))?;
        assert_eq!(report.files_read, 1, "{case}");
        assert_eq!(report.files_reused, 0, "{case}");
        assert!(report.mode.starts_with("full-"));
    }
    Ok(())
}

#[test]
fn unknown_and_open_files_are_reread_even_with_matching_metadata() -> Result<()> {
    let mut f = Fixture::new();
    for id in 2..=5 {
        f.node(&id.to_string(), id, Some("123"));
    }
    f.event(2, CLOSE);
    f.event(2, 1);
    f.event(4, CLOSE);
    f.event(5, CLOSE);
    let (prior, digest) = f.baseline();
    f.node("2", 2, Some("456"));
    f.node("3", 3, Some("456"));
    f.node("4", 99, Some("456"));
    let result = stage(&f, &f.temp.path().join("delta"), Some((&prior, &digest)))?;
    assert_eq!(result.files_reused, 1);
    assert_eq!(*f.reads.borrow(), ["2", "3", "4"]);
    Ok(())
}

#[test]
fn refuses_unsafe_roots_and_leaves_no_manifest_on_incomplete_read() -> Result<()> {
    let device = r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy4";
    validate_source(device, "Users/Test")?;
    for root in [
        "",
        ".",
        "..",
        "../a",
        "a//b",
        "a:b",
        "NUL.txt",
        r"C:\Windows",
        "a/b.",
        "Lpt²",
    ] {
        assert!(validate_source(device, root).is_err());
    }
    for source in [
        r"\\.\C:",
        r"C:\",
        r"\\server\share",
        &format!("{device}/.."),
    ] {
        assert!(validate_source(source, "data").is_err());
    }
    let mut f = Fixture::new();
    f.node("test", 2, Some("x"));
    f.entries
        .get_mut("test")
        .unwrap()
        .lengths
        .insert("".into(), 20);
    let dest = f.temp.path().join("broken");
    assert!(stage(&f, &dest, None).is_err());
    assert!(!dest.join("manifest.json").exists());
    f.node("test", 2, Some("x"));
    assert!(stage(&f, &dest, None).is_err());
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        rng_seed: proptest::test_runner::RngSeed::Fixed(42),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]
    #[test]
    fn tracks_latest_close_per_id(events in prop::collection::vec((2u64..8, any::<bool>()), 0..48)) {
        let mut f = Fixture::new();
        let mut expected = HashMap::new();
        for (id, closed) in events {
            f.event(id, if closed { CLOSE } else { 1 });
            expected.insert(id, closed);
        }
        prop_assert_eq!(scan(&f, f.window, f.window.first).unwrap(), expected);
    }
}
