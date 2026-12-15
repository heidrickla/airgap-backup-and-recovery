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
        spool: root.to_path_buf(),
        recovery: None,
        max_age_seconds: 300,
        workloads: vec![Asset {
            id: "accounting".into(),
            identity: "vm-940b".into(),
            name: "Accounting".into(),
            format: "ova".into(),
            mount: None,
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
    let out = recover_file(&root, &copy, "rehearsal")?;
    assert!(out.contains(&m.sha256));
    assert!(recover_file(&root, &copy, "rehearsal").is_err());
    assert!(recover_file(&root, &copy, "../new").is_err());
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
