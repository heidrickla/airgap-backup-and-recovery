use super::*;
use crate::testdir::TempDir;
use std::os::unix::fs::symlink;

pub(super) fn config(root: &Path) -> Config {
    Config {
        provider: "vcf-automation".into(),
        installation: "site-1".into(),
        tenant: "tenant-a".into(),
        project: "prod".into(),
        namespace: Some("ns2".into()),
        spool: Some(root.to_path_buf()),
        recovery: None,
        max_age_seconds: 300,
        workloads: vec![Asset {
            id: "accounting".into(),
            identity: "vm-940b".into(),
            name: "Accounting".into(),
            format: "ova".into(),
            mount: None,
            postgresql: None,
            kubernetes: None,
            ovirt_ova: None,
        }],
    }
}

#[test]
fn preserve_all_tenant_coordinates_and_block_cross_tenant_or_old_data() -> Res<()> {
    let root = TempDir::new("tenant-lineage");
    let c = config(&root);
    c.check()?;
    assert_eq!(c.scope(), "vcf-automation/site-1/tenant-a/prod/ns2");
    let a = &c.workloads[0];
    let data = b"a tenant's bytes";
    let m = Manifest {
        schema: 1,
        scope: c.scope(),
        id: a.id.clone(),
        identity: a.identity.clone(),
        format: a.format.clone(),
        captured: 500,
        sha256: crate::repository::checksum(data),
        bytes: data.len() as u64,
    };
    let payload = root.join(m.filename());
    new_file(&payload)?.write_all(data).unwrap();
    serde_json::to_writer(new_file(&root.join("accounting.json"))?, &m).unwrap();
    for t in [499, 801] {
        assert!(c.manifest(a, t).is_err());
    }
    for field in 0..7 {
        let mut x = c.clone();
        match field {
            0 => x.tenant = "tenant-b".into(),
            1 => x.project = "elsewhere".into(),
            2 => x.namespace = Some("ns1".into()),
            3 => x.installation = "other".into(),
            4 => x.provider = "morpheus-enterprise".into(),
            5 => x.workloads[0].identity = "vm-940c".into(),
            _ => x.workloads[0].format = "qcow2".into(),
        }
        assert!(x.manifest(&x.workloads[0], 600).is_err());
    }
    let (m, f) = c.manifest(a, 800)?;
    let copy = root.join("copy");
    m.copy(f, &copy, 1000)?;
    fs::write(&payload, [0; 16]).unwrap();
    assert!(
        m.copy(source(&payload)?.0, &root.join("corrupt"), 1000)
            .is_err()
    );
    let out = recover_file(&root, &copy, "rehearsal", "bundle")?;
    assert!(out.contains(&m.sha256));
    assert!(recover_file(&root, &copy, "rehearsal", "bundle").is_err());
    assert!(recover_file(&root, &copy, "../new", "bundle").is_err());
    assert_eq!(fs::read(root.join("rehearsal.bundle")).unwrap(), data);
    let link = root.join("link");
    symlink(&copy, &link).unwrap();
    assert!(source(&link).is_err());
    fs::hard_link(&copy, root.join("alias")).unwrap();
    assert!(source(&copy).is_err());
    Ok(())
}

#[test]
fn reject_ambiguous_source_but_keep_each_missing_member_visible() -> Res<()> {
    let root = TempDir::new("export-id");
    let mut c = config(&root);
    let objects = c.scan()?.objects;
    assert_eq!(objects.len(), 1);
    assert_eq!(objects[0].state.as_deref(), Some("missing"));
    assert!(c.preflight(&objects[0]).is_err());
    c.namespace = None;
    assert!(c.check().is_err());
    c.provider = "vcloud-director".into();
    c.check()?;
    c.workloads.push(c.workloads[0].clone());
    assert!(c.check().is_err());
    c.workloads.pop();
    c.project = "../tenant-b".into();
    assert!(c.check().is_err());
    Ok(())
}

#[test]
fn catalog_lists_each_export_label_once() {
    let doc = include_str!("../../../../docs/WORKLOAD-CATALOG.md");
    let table = doc.split_once("## Export source labels").unwrap().1;
    let mut documented = BTreeSet::new();
    for line in table
        .lines()
        .take_while(|s| !s.starts_with("## "))
        .filter(|s| s.starts_with('|'))
    {
        for label in line.split('`').skip(1).step_by(2) {
            assert!(
                documented.insert(label),
                "Duplicate label {label} in catalog"
            );
        }
    }
    for &(kind, providers) in EXPORT_FAMILIES {
        for &provider in providers {
            assert_eq!(category(provider), Some(kind));
            assert!(
                documented.remove(provider),
                "Missing or repeated provider {provider}"
            );
        }
    }
    assert!(documented.is_empty(), "Unsupported labels {documented:?}");
}

#[test]
fn stage_registered_exports_using_enrolled_provider_and_point_format() -> Res<()> {
    let root = TempDir::new("export-formats");
    let spool = root.join("spool");
    let recovery = root.join("recovered");
    fs::create_dir(&spool).unwrap();
    fs::create_dir(&recovery).unwrap();
    let input = root.join("producer-file");
    let data = b"producer payload";
    new_file(&input)?.write_all(data).unwrap();
    let captured = now() - 5;
    let known = [
        ("sql-server", "mssql-bak", "bak"),
        ("nfs", "posix-tar", "tar"),
        ("smb", "posix-tar", "tar"),
        ("nas", "posix-tar", "tar"),
        ("file-server", "posix-tar", "tar"),
        ("postgresql", "pg-custom", "dump"),
        ("rds", "pg-custom", "dump"),
        ("azure-postgresql", "pg-custom", "dump"),
        ("xcp-ng", "xva", "xva"),
        ("xenserver", "xva", "xva"),
        ("aix", "mksysb", "mksysb"),
        ("aix", "savevg", "savevg"),
        ("solaris", "flash-archive", "flar"),
        ("solaris", "unified-archive", "uar"),
        ("solaris", "zfs-send", "zfs"),
        ("ovirt", "ova", "bundle"),
        ("linux", "mssql-bak", "bundle"),
        ("sql-server", "legacy-export", "bundle"),
    ];
    // Projection workloads have a separate, pinned capture and restore test.
    let complete_files = EXPORT_FAMILIES
        .iter()
        .flat_map(|(_, providers)| providers.iter().copied())
        .filter(|provider| !kubernetes::family(provider))
        .map(|provider| (provider, "complete-export", "bundle"));
    for (i, (provider, format, extension)) in known.into_iter().chain(complete_files).enumerate() {
        let mut config = config(&spool);
        config.provider = provider.into();
        config.workloads[0].format = format.into();
        let o = config.scan()?.objects.remove(0);
        let asset = config.asset(&o)?;
        publish::publish(&config, &asset.id, captured, &input)?;
        let (manifest, file) = config.registered(asset)?;
        let staged = root.join(format!("verified-{i}"));
        manifest.copy(file, &staged, 1024)?;
        let origin = Origin {
            kind: o.kind.clone(),
            format: manifest.format,
            captured: manifest.captured,
        };
        let destination = format!("sample-{i}");
        let result = config.restore_into(&recovery, &o, &staged, &destination, Some(&origin))?;
        let name = format!("{destination}.{extension}");
        assert!(result.contains(&name) && result.contains(&manifest.sha256));
        let output = recovery.join(name);
        assert_eq!(fs::read(&output).unwrap(), data);
        assert_eq!(output.metadata().unwrap().mode() & 0o777, 0o600);
    }
    Ok(())
}

#[test]
fn stage_mounted_share_archive_only_when_origin_matches_enrollment() -> Res<()> {
    let root = TempDir::new("export-tar");
    let mut config = config(&root.join("spool"));
    config.provider = "nfs".into();
    config.workloads[0].format = "posix-tar".into();
    config.workloads[0].mount = Some(Mount {
        directory: root.join("read-only-test-share"),
        remote: "filer.example.test:/exports/engineering".into(),
    });
    let recovery = root.join("recovered");
    fs::create_dir(&recovery).unwrap();
    let o = config.scan()?.objects.remove(0);
    let origin = Origin {
        kind: "share".into(),
        format: "posix-tar".into(),
        captured: now() - 1,
    };
    let staged = root.join("workload.bundle");
    let payload = b"hello from a share";
    let mut archive = tar::Builder::new(new_file(&staged)?);
    let mut header = tar::Header::new_ustar();
    header.set_size(payload.len() as u64);
    header.set_mode(0o600);
    archive
        .append_data(&mut header, "hello.txt", &payload[..])
        .unwrap();
    archive.finish().unwrap();
    drop(archive);

    for wrong in [
        None,
        Some(Origin {
            kind: "server".into(),
            ..origin.clone()
        }),
        Some(Origin {
            format: "unified-archive".into(),
            ..origin.clone()
        }),
        Some(Origin {
            captured: 0,
            ..origin.clone()
        }),
    ] {
        assert!(
            config
                .restore_into(&recovery, &o, &staged, "wrong", wrong.as_ref())
                .is_err()
        );
        assert_eq!(fs::read_dir(&recovery).unwrap().count(), 0);
    }
    config.restore_into(&recovery, &o, &staged, "rehearsal", Some(&origin))?;
    let output = fs::read(recovery.join("rehearsal.tar")).unwrap();
    assert_eq!(fs::read(&staged).unwrap(), output);
    let mut restored = tar::Archive::new(&output[..]);
    let mut entries = restored.entries().unwrap();
    let mut entry = entries.next().unwrap().unwrap();
    assert_eq!(entry.path().unwrap(), Path::new("hello.txt"));
    let mut recovered = Vec::new();
    entry.read_to_end(&mut recovered).unwrap();
    assert_eq!(recovered, payload);
    assert!(entries.next().is_none());
    Ok(())
}

#[test]
fn bind_postgres_workload_to_exact_source_and_keep_connection_settings_private() -> Res<()> {
    let doc = include_str!("../../../../docs/POSTGRESQL.md");
    let sample = doc
        .split_once("```json\n")
        .unwrap()
        .1
        .split_once("\n```")
        .unwrap()
        .0;
    let v: serde_json::Value = serde_json::from_str(sample).unwrap();
    let registered = v["native"]["export"].clone();
    let config: Config = serde_json::from_value(registered.clone()).unwrap();
    let object = config.scan()?.objects.remove(0);
    assert_eq!(object.kind, "database");
    assert!(config.logical_postgresql(&object));
    let view = serde_json::to_string(&object).unwrap();
    assert!(!view.contains("ledger-backup") && !view.contains("/etc/airgap"));
    for field in ["database", "database_oid", "endpoint"] {
        let mut changed = registered.clone();
        let config = &mut changed["workloads"][0]["postgresql"];
        config[field] = match field {
            "database" => "other".into(),
            "database_oid" => 16391.into(),
            _ => serde_json::json!({"transport":"tls","host":"other.example.test","port":5432}),
        };
        let changed: Config = serde_json::from_value(changed).unwrap();
        assert!(changed.asset(&object).is_err(), "{field}");
    }
    let mut unsafe_socket = registered;
    unsafe_socket["workloads"][0]["postgresql"]["endpoint"] = serde_json::json!({
        "transport":"socket","directory":"/var/run/postgresql,db.example.test","port":5432,"peer":"postgres"
    });
    let unsafe_socket: Config = serde_json::from_value(unsafe_socket).unwrap();
    assert!(unsafe_socket.check().is_err());
    Ok(())
}

// Optional integration rehearsal. The caller mounts read-only test shares
// in advance. All writes go under a disposable root-owned staging tree.
#[test]
#[ignore = "requires isolated read-only SMB and NFS lab mounts and private staging"]
fn mounted_shares_capture_and_recover() -> Res<()> {
    let lab = std::env::var_os("AIRGAP_SHARE_TEST_ROOT")
        .map(PathBuf::from)
        .ok_or("Set AIRGAP_SHARE_TEST_ROOT to a new, private fixture directory")?;
    private(&lab)?;
    let cases = [
        ("nfs", "NFS Files", "127.0.0.1:/srv/share-test-data"),
        ("smb", "SMB Files", "//127.0.0.1/Engineering Files"),
    ];
    for (provider, mount, remote) in cases {
        let mut c = config(&lab.join("incoming"));
        c.provider = provider.to_owned();
        c.recovery = Some(lab.join("recovered"));
        c.workloads[0].format = "posix-tar".to_owned();
        c.workloads[0].mount = Some(Mount {
            directory: Path::new("/mnt").join(mount),
            remote: remote.to_owned(),
        });
        let o = c.scan()?.objects.remove(0);
        assert_eq!(o.state.as_deref(), Some("available"));
        c.preflight(&o)?;
        let path = lab.join(format!("{provider}.bundle"));
        let (origin, _) = c.capture(&o, &path, 32 << 20, None)?;
        let msg = c.restore(&o, &path, provider, Some(&origin))?;
        assert!(msg.contains(&format!("{provider}.tar")));
        let archive = lab.join(format!("recovered/{provider}.tar"));
        assert_eq!(fs::read(&path).unwrap(), fs::read(&archive).unwrap());
        assert!(c.restore(&o, &path, provider, Some(&origin)).is_err());
        let mut wrong = c.clone();
        wrong.workloads[0]
            .mount
            .as_mut()
            .unwrap()
            .remote
            .push_str("-other");
        assert!(wrong.preflight(&o).is_err());
    }
    Ok(())
}
