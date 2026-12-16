use super::*;
use crate::{native_point::Origin, testdir::TempDir};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt};

fn id(n: u32) -> String {
    format!("75f6566c-d61e-412f-8fd2-{n:012}")
}

fn hash(n: u32) -> String {
    format!("{n:064x}")
}

fn config(spool: &Path, provider: &str, kind: Kind) -> Config {
    serde_json::from_value(json!({
        "provider":provider, "installation":"west-1", "tenant":"finance", "project":"ledger",
        "namespace":"payments", "spool":spool, "max_age_seconds":3600,
        "workloads":[{
            "id":"ledger", "identity":id(3), "name":"Ledger", "format":FORMAT,
            "kubernetes":{"cluster_uid":id(1), "namespace_uid":id(2), "kind":kind, "name":"ledger"}
        }]
    }))
    .unwrap()
}

fn claim(name: &str, n: u32, capture: i64) -> Value {
    json!({
        "rechecked":true,
        "claim":{"name":name,"uid":id(n),"created":capture-200,"pv_name":format!("pv-{n}"),
            "storage_class":"ceph","size_bytes":1048576,"access_modes":["ReadWriteOnce"],"bound":true},
        "pv":{"name":format!("pv-{n}"),"uid":id(n+1),"claim_name":name,"claim_namespace":"payments",
            "claim_uid":id(n),"driver":"rbd.csi.ceph.example","volume_handle_sha256":hash(n),"filesystem":true},
        "snapshot":{"name":format!("snapshot-{n}"),"uid":id(n+2),"source_claim":name,
            "bound_content":format!("content-{n}"),"created":capture,"restore_size_bytes":2097152,"ready":true},
        "content":{"name":format!("content-{n}"),"uid":id(n+3),"snapshot_name":format!("snapshot-{n}"),
            "snapshot_namespace":"payments","snapshot_uid":id(n+2),"driver":"rbd.csi.ceph.example",
            "source_volume_handle_sha256":hash(n),"snapshot_handle_sha256":hash(n+1),"deletion_policy":"Retain",
            "ready":true}
    })
}

fn fixture(c: &Config, captured: i64) -> Value {
    json!({
        "schema":1, "scope":c.scope(),"cluster_uid":id(1),"namespace":"payments","namespace_uid":id(2),
        "collection":{"started":captured+10,"finished":captured+20,"complete":true},
        "workload":{
            "api_version":"apps/v1", "kind":"Deployment","name":"ledger","uid":id(3),"generation":4,
            "resource_version_sha256":hash(40),"rechecked_resource_version_sha256":hash(40),"replicas":1,
            "selector":{"backup.example.test/workload":"ledger"},
            "containers":[{"name":"ledger","image":format!("registry.example.test/billing/ledger@sha256:{}", hash(42)),
                "mounts":[{"volume":"vol","mount_path":"/mnt/state","read_only":true}]}],
            "volumes":[{"name":"vol","claim":"ledger-pvc"}]
        },
        "claims":[claim("ledger-pvc",10,captured)]
    })
}

fn as_evidence(value: Value) -> Evidence {
    serde_json::from_value(value).unwrap()
}

fn write(path: &Path, value: &Value) {
    fs::write(path, serde_json::to_vec(value).unwrap()).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn publishes_and_recovers_an_exact_credential_free_bundle() -> Res<()> {
    let root = TempDir::new("kubernetes");
    let spool = root.join("spool");
    let recovery = root.join("recover");
    fs::create_dir(&spool).unwrap();
    fs::create_dir(&recovery).unwrap();
    for dir in [&root.0, &spool, &recovery] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut c = config(&spool, "openshift", Kind::Deployment);
    c.recovery = Some(recovery.clone());
    c.check()?;
    let captured = super::super::now() - 60;
    let a = &c.workloads[0];
    let input = root.join("projection.json");
    write(&input, &fixture(&c, captured));
    assert!(publish::publish(&c, "ledger", captured + 1, &input).is_err());
    assert!(publish::publish(&c, "ledger", captured - 3600, &input).is_err());
    publish::publish(&c, "ledger", captured, &input)?;
    let (m, f) = c.manifest(a, super::super::now())?;
    assert_eq!(m.captured, captured);
    assert_eq!(m.identity, format!("{}/{}/{}", id(1), id(2), id(3)));
    assert!(c.manifest(a, captured + 3601).is_err());
    assert!(c.registered_for_capture(a, Some(captured + 1)).is_err());
    assert_eq!(
        c.registered_for_capture(a, Some(captured))?.0.captured,
        captured
    );
    assert_eq!(c.registered(a)?.0.captured, captured);

    let staged = root.join("workload.bundle");
    let private_root = super::super::private(&spool).is_ok();
    let o = c.scan()?.objects.remove(0);
    assert_eq!(o.identity.as_deref(), Some(m.identity.as_str()));
    if private_root {
        assert_eq!(o.state.as_deref(), Some("available"));
        assert_eq!(o.registered_export_captured_at, Some(captured));
        c.preflight(&o)?;
        assert!(
            c.capture(&o, &staged, 1_000_000, Some(captured + 1))
                .is_err()
        );
        assert!(!staged.exists());
        let (origin, consistency) = c.capture(&o, &staged, 1_000_000, Some(captured))?;
        assert_eq!(origin.captured, captured);
        assert_eq!(origin.format, POINT_FORMAT);
        assert!(consistency.is_none());
        let mut wrong = origin.clone();
        wrong.captured += 1;
        assert!(c.restore(&o, &staged, "wrong-time", Some(&wrong)).is_err());
        let result = c.restore(&o, &staged, "working-copy", Some(&origin))?;
        assert!(result.contains("live CSI snapshot identities"));
        assert_eq!(
            fs::read(recovery.join("working-copy.json")).unwrap(),
            fs::read(&staged).unwrap()
        );
        assert!(
            c.restore(&o, &staged, "working-copy", Some(&origin))
                .is_err()
        );
    } else {
        assert!(o.registered_export_captured_at.is_none());
        m.copy(f, &staged, 1_000_000)?;
        verify(&c, a, &staged, Some(captured))?;
        assert_eq!(o.state.as_deref(), Some("missing"));
    }
    let actual: Value = serde_json::from_slice(&fs::read(&staged).unwrap()).unwrap();
    assert_eq!(actual["evidence"]["workload"]["uid"], id(3));
    assert_eq!(actual["recovery"]["volume_data_copied"], false);
    assert_eq!(actual["recovery"]["workload_draft"]["spec"]["replicas"], 0);
    assert_eq!(
        actual["recovery"]["pvc_drafts"][0]["spec"]["dataSource"]["name"],
        "snapshot-10"
    );
    assert_eq!(
        actual["recovery"]["pvc_drafts"][0]["spec"]["resources"]["requests"]["storage"],
        "2097152"
    );
    let mut changed = actual.clone();
    changed["recovery"]["pvc_drafts"][0]["spec"]["dataSource"]["name"] = json!("mismatched");
    write(&staged, &changed);
    assert!(verify(&c, a, &staged, Some(captured)).is_err());

    if private_root {
        let origin = Origin {
            kind: "application".into(),
            captured,
            format: POINT_FORMAT.into(),
        };
        assert!(c.restore(&o, &staged, "mismatched", Some(&origin)).is_err());
        assert!(!recovery.join("mismatched.json").exists());
    }
    let mut old = fixture(&c, captured);
    old["collection"]["complete"] = json!(false);
    write(&input, &old);
    assert!(publish::publish(&c, "ledger", captured, &input).is_err());
    assert_eq!(c.manifest(a, super::super::now())?.0.sha256, m.sha256);
    Ok(())
}

#[test]
fn validates_pinned_identifiers_age_and_complete_csi_binding() {
    let root = TempDir::new("kubernetes-evidence");
    let c = config(&root, "kubernetes", Kind::Deployment);
    let a = &c.workloads[0];
    let captured = super::super::now() - 60;
    let evidence = fixture(&c, captured);
    assert_eq!(
        as_evidence(evidence.clone()).check(&c, a).unwrap(),
        captured
    );
    for (path, bad) in [
        ("/scope", json!("other-installation")),
        ("/cluster_uid", json!(id(100))),
        ("/namespace_uid", json!(id(101))),
        ("/namespace", json!("another-namespace")),
        ("/collection/complete", json!(false)),
        ("/collection/finished", json!(super::super::now() + 3600)),
        ("/workload/api_version", json!("core/v1")),
        ("/workload/uid", json!(id(100))),
        (
            "/workload/rechecked_resource_version_sha256",
            json!(hash(99)),
        ),
        ("/claims", json!([])),
        ("/claims/0/rechecked", json!(false)),
        ("/claims/0/claim/bound", json!(false)),
        ("/claims/0/claim/created", json!(captured + 1)),
        ("/claims/0/pv/claim_namespace", json!("elsewhere")),
        ("/claims/0/pv/claim_uid", json!(id(100))),
        ("/claims/0/pv/filesystem", json!(false)),
        ("/claims/0/snapshot/ready", json!(false)),
        ("/claims/0/snapshot/source_claim", json!("another-claim")),
        ("/claims/0/content/ready", json!(false)),
        ("/claims/0/content/driver", json!("ebs.csi.example")),
        ("/claims/0/content/snapshot_uid", json!(id(100))),
        (
            "/claims/0/content/source_volume_handle_sha256",
            json!(hash(80)),
        ),
        ("/claims/0/content/snapshot_handle_sha256", json!("")),
        (
            "/workload/containers/0/image",
            json!("https://unsupported.invalid/value"),
        ),
        (
            "/workload/containers/0/mounts/0/mount_path",
            json!("/mnt/../etc"),
        ),
    ] {
        let mut rejected = evidence.clone();
        *rejected.pointer_mut(path).unwrap() = bad;
        assert!(as_evidence(rejected).check(&c, a).is_err(), "{path}");
    }
    let mut duplicate = evidence.clone();
    duplicate["claims"]
        .as_array_mut()
        .unwrap()
        .push(evidence["claims"][0].clone());
    assert!(as_evidence(duplicate).check(&c, a).is_err());
    for (path, field) in [
        ("/", "data"),
        ("/workload", "annotations"),
        ("/workload/containers/0", "env"),
        ("/workload/containers/0", "command"),
        ("/claims/0/content", "snapshot_handle"),
    ] {
        let mut rejected = evidence.clone();
        let parent = if path == "/" {
            &mut rejected
        } else {
            rejected.pointer_mut(path).unwrap()
        };
        parent[field] = json!("unsupported evidence field");
        assert!(
            serde_json::from_value::<Evidence>(rejected).is_err(),
            "{path}/{field}"
        );
    }
}

#[test]
fn statefulset_checks_every_active_ordinal_and_keeps_original_replica_count() {
    let root = TempDir::new("kubernetes-stateful");
    let c = config(&root, "kubernetes", Kind::StatefulSet);
    let captured = super::super::now() - 60;
    let mut evidence = fixture(&c, captured);
    let w = &mut evidence["workload"];
    w["kind"] = json!("StatefulSet");
    w["replicas"] = json!(2);
    w["stateful"] = json!({"service_name":"ledger-headless", "ordinal_start":4,
       "templates":[{"name":"vol","storage_class":"ceph","size_bytes":1048576,"access_modes":["ReadWriteOnce"]}]});
    w["volumes"] = json!([]);
    evidence["claims"] = json!([
        claim("vol-ledger-4", 10, captured),
        claim("vol-ledger-5", 20, captured - 10)
    ]);
    let a = &c.workloads[0];
    let snapshot = as_evidence(evidence.clone());
    assert_eq!(snapshot.check(&c, a).unwrap(), captured - 10);
    let draft = serde_json::to_value(recovery::Plan::new(&snapshot)).unwrap();
    assert_eq!(draft["workload_draft"]["spec"]["ordinals"]["start"], 4);
    assert_eq!(draft["workload_draft"]["spec"]["replicas"], 0);
    assert_eq!(snapshot.workload.replicas, 2);
    assert_eq!(draft["pvc_drafts"].as_array().unwrap().len(), 2);
    evidence["claims"] = json!([
        claim("vol-ledger-4", 10, captured),
        claim("vol-ledger-6", 20, captured)
    ]);
    assert!(as_evidence(evidence.clone()).check(&c, a).is_err());
    evidence["claims"] = json!([claim("vol-ledger-4", 10, captured)]);
    assert!(as_evidence(evidence).check(&c, a).is_err());
}

#[test]
fn stateless_workload_needs_no_snapshot_and_keeps_its_configuration_time() {
    let root = TempDir::new("kubernetes-stateless");
    let c = config(&root, "kubernetes", Kind::Deployment);
    let captured = super::super::now() - 60;
    let mut projection = fixture(&c, captured);
    projection["claims"] = json!([]);
    projection["workload"]["volumes"] = json!([]);
    projection["workload"]["containers"][0]["mounts"] = json!([]);
    assert_eq!(
        as_evidence(projection).check(&c, &c.workloads[0]).unwrap(),
        captured + 10
    );
}

#[test]
fn legacy_opaque_imports_and_wrong_family_cannot_bypass_the_projection() {
    let root = TempDir::new("kubernetes-compat");
    let mut c = config(&root, "kubernetes", Kind::Deployment);
    c.workloads[0].kubernetes = None;
    assert!(c.check().is_err());
    c.workloads[0].format = "opaque".into();
    c.check().unwrap();
    let captured = super::super::now() - 60;
    let input = root.join("input");
    write(&input, &fixture(&c, captured));
    assert!(publish::publish(&c, "ledger", captured, &input).is_err());
    let object = c.scan().unwrap().objects.remove(0);
    assert!(c.preflight(&object).unwrap_err().contains("projection"));
    assert!(
        c.capture(&object, &root.join("out"), 1_000_000, None)
            .is_err()
    );
    assert!(config(&root, "aix", Kind::Deployment).check().is_err());
}
