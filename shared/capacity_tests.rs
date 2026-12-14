use super::*;
use crate::testdir::TempDir;
use std::os::unix::fs::{PermissionsExt, symlink};

fn extra(n: usize) -> Extent {
    Extent {
        id: format!("{n:064x}"),
        generation: format!("{n:032x}"),
        enabled: true,
        reserve_gib: 15,
    }
}

fn pool() -> Selection {
    Selection {
        version: 2,
        id: LOCAL_ID.into(),
        location: PathBuf::from(DEFAULT_ROOT),
        generation: String::new(),
        config_digest: checksum(b"sample repository"),
        extents: vec![extra(1)],
    }
}

#[test]
fn selection_preserves_existing_repositories_and_bounds_expansion() {
    let mut selection = pool();
    let digest = selection.config_digest.clone();
    let reviewed = revision(Some(&selection), &digest);
    validate_selection(&selection).unwrap();
    assert_eq!(reviewed.len(), 64);
    assert_ne!(reviewed, revision(None, &digest));
    assert_ne!(reviewed, revision(Some(&selection), "different"));
    selection.extents[0].enabled = false;
    assert_ne!(reviewed, revision(Some(&selection), &digest));
    selection.extents = (1..=16).map(extra).collect();
    validate_selection(&selection).unwrap();
    selection.extents.push(extra(17));
    assert!(validate_selection(&selection).is_err());
    selection.extents.clear();
    assert!(validate_selection(&selection).is_err());
    selection.version = 1;
    assert!(validate_selection(&selection).is_err());
    selection.generation = extra(1).generation;
    selection.location = PathBuf::from(LOCAL_MOUNT).join("airgap-store.primary");
    validate_selection(&selection).unwrap();
    let plain = serde_json::to_value(&selection).unwrap();
    assert!(plain.get("extents").is_none());
    assert_eq!(
        serde_json::from_value::<Selection>(plain).unwrap(),
        selection
    );
    selection.extents.push(extra(2));
    assert!(validate_selection(&selection).is_err());
    selection.version = 2;
    validate_selection(&selection).unwrap();
    selection.extents[0]
        .generation
        .clone_from(&selection.generation);
    assert!(validate_selection(&selection).is_err());
}

#[test]
fn network_primary_needs_its_own_valid_id_and_absolute_location() {
    let mut selection = pool();
    selection.id = extra(2).id;
    selection.generation = extra(2).generation;
    selection.location = "/mnt/repository/primary".into();
    selection.extents[0].id = LOCAL_ID.into();
    validate_selection(&selection).unwrap();
    for path in ["relative", "/mnt/repository/../other"] {
        let mut invalid = selection.clone();
        invalid.location = path.into();
        assert!(validate_selection(&invalid).is_err());
    }
    selection.id = "not-a-target".into();
    assert!(validate_selection(&selection).is_err());
}

#[test]
fn member_identity_reserve_and_duplicate_checks() {
    let mut selection = pool();
    for (reserve, valid) in [
        (0, false),
        (14, false),
        (15, true),
        (65536, true),
        (65537, false),
    ] {
        selection.extents[0].reserve_gib = reserve;
        assert_eq!(valid_members(&selection), valid);
    }
    let mut bad = vec![];
    for id in [
        LOCAL_ID.to_string(),
        "A".repeat(64),
        "a".repeat(63),
        extra(1).id,
    ] {
        bad.push(Extent { id, ..extra(2) });
    }
    for generation in [
        "".into(),
        "../packs".into(),
        "b".repeat(33),
        extra(1).generation,
    ] {
        bad.push(Extent {
            generation,
            ..extra(2)
        });
    }
    for changed in bad {
        selection.extents = vec![extra(1), changed];
        assert!(validate_selection(&selection).is_err());
    }
    selection = pool();
    selection.location = PathBuf::from("/mnt/unrelated");
    assert!(validate_selection(&selection).is_err());
    selection = pool();
    selection.version = 3;
    assert!(validate_selection(&selection).is_err());
}

#[test]
fn paused_volume_requires_its_own_intact_marker_and_pinned_directories() {
    let mount = TempDir::new("capacity-pins");
    let pin = pin_test(&mount).unwrap();
    let mut extent = extra(8);
    extent.enabled = false;
    extent.reserve_gib = 19;
    let digest = checksum(b"primary");
    let base = mount.join(".airgap-capacity");
    let root = base.join(&extent.generation);
    let marker = root.join(".airgap-volume");
    assert!(bind(&pin, &extent, &digest).is_err());
    for dir in [&base, &root, &root.join("packs"), &root.join("tmp")] {
        fs::create_dir(dir).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(&marker, extent.marker(&digest)).unwrap();
    fs::set_permissions(&marker, fs::Permissions::from_mode(0o644)).unwrap();
    let volume = bind(&pin, &extent, &digest).unwrap();
    assert!(!volume.enabled);
    assert_eq!(volume.reserve_bytes, 19 << 30);
    assert_eq!(volume.path, fs::canonicalize(&root).unwrap());
    let mut seen = HashSet::new();
    unique(volume, &mut seen).unwrap();
    assert!(unique(pin_test(&mount).unwrap(), &mut seen).is_err());
    assert!(bind(&pin, &extent, &checksum(b"other")).is_err());
    for dir in [
        &base,
        &root,
        &root.join("packs"),
        &root.join("tmp"),
        &marker,
    ] {
        let old = fs::metadata(dir).unwrap().permissions();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(bind(&pin, &extent, &digest).is_err());
        fs::set_permissions(dir, old).unwrap();
    }
    fs::rename(&marker, root.join("other")).unwrap();
    symlink("other", &marker).unwrap();
    assert!(bind(&pin, &extent, &digest).is_err());
    fs::remove_file(&marker).unwrap();
    fs::rename(root.join("other"), &marker).unwrap();
    fs::remove_dir(root.join("packs")).unwrap();
    symlink("tmp", root.join("packs")).unwrap();
    assert!(bind(&pin, &extent, &digest).is_err());
}

#[test]
fn incomplete_or_untrusted_repository_config_cannot_size_the_pool() {
    let root = TempDir::new("capacity-config");
    let pin = pin_test(&root).unwrap();
    let config_path = root.join("config.json");
    assert!(config(&pin).is_err());
    for bad in [
        "",
        "{}",
        r#"{"pack_target":-1}"#,
        r#"{"pack_target":0}"#,
        r#"{"pack_target":"1024"}"#,
    ] {
        fs::write(&config_path, bad).unwrap();
        assert!(config(&pin).is_err());
    }
    let valid = br#"{"pack_target":268435456}"#;
    fs::write(&config_path, valid).unwrap();
    assert_eq!(config(&pin).unwrap(), (checksum(valid), 256 << 20));
    fs::rename(&config_path, root.join("external")).unwrap();
    symlink("external", &config_path).unwrap();
    assert!(config(&pin).is_err());
}

#[test]
fn report_accepts_exactly_one_pack_after_reserve() {
    let mut report = Report {
        volumes: vec![],
        usable: 0,
        error: None,
        pack: Some(256 << 20),
        revision: String::new(),
    };
    let reserve = 15 << 30;
    let remaining = 256 << 20;
    let free = reserve + remaining;
    for (index, role) in ["candidate", "active"].into_iter().enumerate() {
        report.record("short", "Short", role, reserve, Ok((free - 1, free * 2)));
        report.record("exact", "Exact", role, reserve, Ok((free, free * 2)));
        let short = &report.volumes[index * 2];
        let exact = &report.volumes[index * 2 + 1];
        assert!(short["reason"].is_string());
        assert_eq!(short["available"], role == "active");
        assert_eq!(short["usable_bytes"], 0);
        assert!(exact["reason"].is_null());
        assert_eq!(exact["available"], true);
        assert_eq!(
            exact["usable_bytes"],
            if role == "active" { remaining } else { 0 }
        );
    }
    assert_eq!(report.usable, remaining);
}

#[test]
fn report_counts_only_writable_headroom_and_distinguishes_missing_members() {
    let dir = TempDir::new("capacity-measure");
    let mut report = Report {
        volumes: vec![],
        usable: 0,
        error: None,
        pack: Some(1),
        revision: String::new(),
    };
    report.row("a", "Candidate", "candidate", 0, Err("unavailable".into()));
    assert!(report.error.is_none());
    assert_eq!(report.volumes[0]["available"], false);
    report.row("b", "Extra", "paused", 0, pin_test(&dir));
    assert_eq!(report.volumes[1]["available"], true);
    assert_eq!(report.volumes[1]["usable_bytes"], 0);
    report.row("c", "Full", "active", u64::MAX, pin_test(&dir));
    assert_eq!(report.volumes[2]["available"], true);
    assert!(report.volumes[2]["reason"].is_string());
    assert_eq!(report.usable, 0);
    report.row("d", "Candidate", "candidate", 0, pin_test(&dir));
    assert_eq!(report.usable, 0);
    report.row("e", "Working", "primary", 0, pin_test(&dir));
    assert_eq!(report.volumes[4]["free_bytes"], report.usable);
    assert!(report.usable > 0);
    assert!(report.error.is_none());
    report.row("f", "Disconnected", "paused", 0, Err("missing".into()));
    assert_eq!(report.error.as_deref(), Some("Disconnected: missing"));
}

#[test]
fn discovery_never_offers_a_read_only_backing_filesystem_for_enrollment() {
    let mounts = "4 1 0:10 / /mnt/media rw - xfs /dev/vdb ro\n5 1 0:11 / /srv/media ro - zfs pool/media rw\n6 1 0:12 / /srv/ok rw - ext4 /dev/vdc rw";
    let choices = parse_targets(mounts, Purpose::Setup);
    assert_eq!(choices.len(), 3);
    assert!(!choices[0].writable);
    assert_eq!(choices[1].writable, !is_root());
    assert!(choices[2].writable);
    assert!(parse_targets(mounts, Purpose::Primary).is_empty());
}
