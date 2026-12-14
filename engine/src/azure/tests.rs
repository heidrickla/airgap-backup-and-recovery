use super::*;
use crate::testdir::TempDir;

const ID: &str = "1760000000-00000000000000000000000000000001";
const SNAP: &str = "snapshots/20261213-050000_VM.snap";
const PACK: &str = "packs/ab/abababababababababababababababab.pack";

#[derive(Default)]
struct Fake {
    blobs: BTreeMap<String, (Vec<u8>, Blob)>,
    calls: Vec<String>,
    corrupt_read: Option<String>,
    locked: bool,
}

impl Fake {
    fn ready() -> Self {
        Self {
            locked: true,
            ..Self::default()
        }
    }
}

impl Transport for Fake {
    fn list(&mut self, prefix: &str, limit: usize) -> Res<(Vec<String>, bool)> {
        let mut keys = self
            .blobs
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect::<Vec<_>>();
        let truncated = keys.len() > limit;
        keys.truncate(limit);
        Ok((keys, truncated))
    }
    fn put(&mut self, key: &str, bytes: u64, body: &mut dyn Read) -> Res<(String, Option<String>)> {
        if self.blobs.contains_key(key) {
            return Err("refuse overwrite".into());
        }
        let mut data = Vec::new();
        body.read_to_end(&mut data).map_err(|e| e.to_string())?;
        assert_eq!(data.len() as u64, bytes);
        let etag = format!("\"tag{}\"", self.blobs.len());
        let version = Some("2026-12-13T00:00:00.0000000Z".into());
        self.calls.push(format!("put {key}"));
        self.blobs.insert(
            key.into(),
            (
                data,
                Blob {
                    bytes,
                    etag: etag.clone(),
                    version: version.clone(),
                    tier: Tier::Online,
                    locked: self.locked,
                },
            ),
        );
        Ok((etag, version))
    }
    fn head(&mut self, key: &str, version: Option<&str>) -> Res<Option<Blob>> {
        Ok(self.blobs.get(key).and_then(|(_, blob)| {
            (version.is_none() || version == blob.version.as_deref()).then(|| blob.clone())
        }))
    }
    fn get(&mut self, key: &str, version: Option<&str>, etag: &str) -> Res<Box<dyn Read>> {
        self.calls.push(format!("get {key}"));
        let (bytes, blob) = self.blobs.get(key).ok_or("missing object")?;
        assert_eq!(blob.version.as_deref(), version);
        assert_eq!(blob.etag, etag);
        assert_eq!(blob.tier, Tier::Online);
        let mut bytes = bytes.clone();
        if self.corrupt_read.as_deref() == Some(key) {
            bytes[0] ^= 1;
        }
        Ok(Box::new(io::Cursor::new(bytes)))
    }
    fn tier(&mut self, key: &str, version: Option<&str>, etag: &str, tier: &str) -> Res<()> {
        self.calls.push(format!("tier {key} {tier}"));
        let (_, blob) = self.blobs.get_mut(key).ok_or("missing object")?;
        assert_eq!(blob.version.as_deref(), version);
        assert_eq!(blob.etag, etag);
        blob.tier = if tier == "Archive" {
            Tier::Archive
        } else {
            Tier::Rehydrating
        };
        Ok(())
    }
}

fn profile() -> Profile {
    Profile::parse(&json!({"account":"airgapstore","container":"archive-data","prefix":"store/archive/","credential":"AZURE_ARCHIVE_SAS"})).unwrap()
}

fn source() -> (TempDir, Vec<offsite::Local>) {
    let tmp = TempDir::new("azure-source");
    let data = [
        ("config.json", b"cfg".as_slice()),
        (SNAP, b"sealed-manifest"),
        (PACK, b"encrypted-pack"),
    ];
    let plan = data
        .iter()
        .map(|&(name, bytes)| {
            let (root, kind) = match name {
                PACK => (tmp.join("secondary"), offsite::Kind::Pack),
                SNAP => (tmp.0.clone(), offsite::Kind::Manifest),
                _ => (tmp.0.clone(), offsite::Kind::Config),
            };
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
            offsite::Local::load(&root, name.into(), kind).unwrap()
        })
        .collect();
    (tmp, plan)
}

#[test]
fn archive_from_pooled_referenced_packs_stages_as_an_independent_store() {
    use crate::hash::Cpu;
    use crate::store::{IngestStats, snapshot::Snapshot};

    let source = TempDir::new("azure-plan");
    let key = [6; 32];
    Repo::init(&source.0, &key, 1 << 20, 8 << 20).unwrap();
    let mut repo = Repo::open(&source.0, &key).unwrap();
    let make = |repo: &mut Repo, run: &str, contents: &[u8]| {
        let mut writer = repo.writer();
        let file = writer
            .ingest("disk.raw", contents, &Cpu, &mut IngestStats::default())
            .unwrap();
        let snapshot = Snapshot {
            vm: "VM".into(),
            run: run.into(),
            time: "2026-12-13T05:00:00Z".into(),
            meta: json!({}),
            files: vec![file],
        };
        writer.commit(&snapshot).unwrap();
        snapshot.name()
    };
    let deleted = make(&mut repo, "20261213-040000", b"no longer referenced");
    let extra = TempDir::new("azure-volume");
    repo.add_test_volume(&extra, 0, true);
    let primary = repo.root.clone();
    repo.space.free = std::sync::Arc::new(move |root| {
        Ok(if root == primary.as_path() {
            32 << 10
        } else {
            1 << 40
        })
    });
    make(&mut repo, "20261213-050000", b"archive this");
    assert!(
        repo.packs[1]
            .path
            .canonicalize()
            .unwrap()
            .starts_with(extra.0.canonicalize().unwrap())
    );
    repo.delete_snapshot(&deleted).unwrap();
    assert_eq!(repo.packs.len(), 2);
    let plan = plan(&repo).unwrap();
    let names: Vec<_> = plan.iter().map(|source| source.rel.as_str()).collect();
    assert!(
        names.contains(
            &repo
                .relative(&repo.packs[1].path)
                .unwrap()
                .to_str()
                .unwrap()
        )
    );
    assert!(names.contains(&"config.json"));
    assert!(names.contains(&SNAP));
    assert_eq!(
        names
            .iter()
            .filter(|path| path.starts_with("packs/"))
            .count(),
        1
    );

    let profile = profile();
    let seal = crypto::Keys::new(&key);
    let mut azure = Fake::ready();
    copy(
        &mut azure,
        &profile,
        &seal,
        &plan,
        ID,
        set_time(ID).unwrap(),
    )
    .unwrap();
    let catalog = load(&mut azure, &profile, &seal, ID).unwrap();
    for (_, blob) in azure.blobs.values_mut() {
        blob.tier = Tier::Online;
    }
    let staged = TempDir::new("azure-pooled-stage");
    materialize(&mut azure, &profile, &catalog, &staged.0).unwrap();
    let independent = Repo::open(&staged.0, &key).unwrap();
    let manifests = independent.list_snapshots().unwrap();
    assert_eq!(manifests, ["20261213-050000_VM"]);
    let snapshot = independent.load_snapshot(&manifests[0]).unwrap();
    let mut restored = Vec::new();
    independent
        .restore_file(&snapshot.files[0], &mut restored)
        .unwrap();
    assert_eq!(restored, b"archive this");
}

#[test]
fn copy_verifies_bytes_before_archive_and_publishes_the_catalog_last() {
    let (from, plan) = source();
    let profile = profile();
    let seal = crypto::Keys::new(&[8; 32]);
    let mut azure = Fake::ready();
    let result = copy(
        &mut azure,
        &profile,
        &seal,
        &plan,
        ID,
        set_time(ID).unwrap(),
    )
    .unwrap();
    assert_eq!(result["status"], "offline");
    for (index, source) in plan.iter().enumerate() {
        let key = profile.object_key(ID, &source.rel);
        assert_eq!(
            &azure.calls[index * 3..index * 3 + 3],
            &[
                format!("put {key}"),
                format!("get {key}"),
                format!("tier {key} Archive"),
            ]
        );
    }
    let catalog_key = profile.catalog_key(ID);
    assert_eq!(azure.calls[9], format!("put {catalog_key}"));
    assert!(load(&mut azure, &profile, &crypto::Keys::new(&[0; 32]), ID).is_err());
    assert_eq!(list(&mut azure, &profile).unwrap()["sets"][0]["id"], ID);
    let catalog = load(&mut azure, &profile, &seal, ID).unwrap();
    assert_eq!(
        status(&mut azure, &profile, &catalog, false).unwrap()["offline"],
        3
    );
    assert_eq!(
        status(&mut azure, &profile, &catalog, true).unwrap()["rehydrating"],
        3
    );
    let n = azure.calls.len();
    assert_eq!(
        status(&mut azure, &profile, &catalog, true).unwrap()["rehydrating"],
        3
    );
    assert_eq!(azure.calls.len(), n);
    for (_, blob) in azure.blobs.values_mut() {
        blob.tier = Tier::Online;
    }
    let dest = TempDir::new("azure-stage");
    materialize(&mut azure, &profile, &catalog, &dest.0).unwrap();
    for source in plan {
        let root = if source.rel == PACK {
            from.join("secondary")
        } else {
            from.0.clone()
        };
        assert_eq!(
            fs::read(dest.join(&source.rel)).unwrap(),
            fs::read(root.join(&source.rel)).unwrap()
        );
    }
}

#[test]
fn corruption_or_missing_lock_cannot_create_a_committed_archive() {
    let (_from, plan) = source();
    let profile = profile();
    let seal = crypto::Keys::new(&[8; 32]);
    let key = profile.object_key(ID, "config.json");
    for corrupt in [true, false] {
        let mut azure = Fake {
            locked: corrupt,
            corrupt_read: corrupt.then(|| key.clone()),
            ..Fake::default()
        };
        assert!(
            copy(
                &mut azure,
                &profile,
                &seal,
                &plan,
                ID,
                set_time(ID).unwrap()
            )
            .is_err()
        );
        assert!(!azure.blobs.contains_key(&profile.catalog_key(ID)));
        assert_eq!(azure.blobs[&key].1.tier, Tier::Online);
        assert!(azure.calls.iter().all(|call| !call.starts_with("tier ")));
    }
}

#[test]
fn scope_and_local_publish_refuse_untrusted_paths_or_overwrites() {
    let mut json = json!({"account":"airgapstore","container":"archive-data","prefix":"store/archive/","credential":"AZURE_ARCHIVE_SAS"});
    for (field, bad) in [
        ("account", "untrusted.host"),
        ("container", "other/x"),
        ("prefix", "../x"),
        ("credential", "value=secret"),
    ] {
        let saved = json[field].clone();
        json[field] = bad.into();
        assert!(Profile::parse(&json).is_err());
        json[field] = saved;
    }
    assert!(!store_path("packs/aa/../secret"));
    assert!(validate_operation("stage", Some(ID), Some(Path::new("/a/../b"))).is_err());
    assert!(digest(b"longer".as_slice(), 2, &mut io::sink()).is_err());
    assert!(digest(b"short".as_slice(), 6, &mut io::sink()).is_err());
    let temp = TempDir::new("azure-publish");
    let from = temp.join("scratch");
    let dest = temp.join("final");
    fs::create_dir(&from).unwrap();
    fs::create_dir(&dest).unwrap();
    assert!(publish(&from, &dest).is_err());
    assert!(from.is_dir() && dest.is_dir());
}
