use super::*;
use crate::testdir::TempDir;
use serde_json::{Value, json};
use std::os::unix::fs::{PermissionsExt, symlink};

const JOB: &str = "airgap-job@0011223344556677";
const UNIT: &str = "etc/systemd/system/airgap-job@0011223344556677.timer";

fn write(root: &Path, file: &str, bytes: impl AsRef<[u8]>) {
    let path = rooted(root, file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn synthetic_site(root: &Path) -> PathBuf {
    write(
        root,
        site::SITE_DEFAULT,
        include_str!("../../../etc/airgap/site.example.json"),
    );
    rooted(root, site::SITE_DEFAULT)
}

#[test]
fn verified_rebuild_preserves_definitions_and_leaves_activation_links_absent() {
    let source = TempDir::new("portable-source");
    let site_path = synthetic_site(&source);
    write(
        &source,
        paths::CONSOLE_CONFIG,
        br#"{"backup_progress_hosts":{"lab":"Lab workstation"}}"#,
    );
    write(
        &source,
        jobs::FILE,
        format!(r#"{{"{JOB}":{{"name":"Lab backup","members":[],"options":{{}}}}}}"#),
    );
    write(&source, sources::CATALOG, br#"{"sources":[{"id":"20261117T020000-bbbbbb","connection":"primary","platform":"vcenter","address":"vcenter.example.com","label":"Lab vCenter","scanned":45,"attempted":45,"instance":"test-vcenter","error":"old scan message","rule_inventory":{"folders":{"group-1":{"label":"Test lab","vms":["vm-1"]}}},"objects":[{"id":"vm-1","kind":"vm","name":"lab-vm","state":"running","identity":"identity-1"}]}]}"#);
    write(&source, cloud::CONFIG, br#"{"primary":"1234123412341234","profiles":{"1234123412341234":{"connection":"b2","name":"Lab archive","prefix":"lab/","binding":{"provider":"b2","credential":"B2_LAB"}}},"revision":"revision"}"#);
    write(&source, repository::SELECTION_PATH, json!({"version":1,"id":"local","location":"/repo","generation":"a".repeat(32),"config_digest":"b".repeat(64)}).to_string());
    write(
        &source,
        "/etc/backups/creds.env",
        b"UNRELATED_SYNTHETIC_CREDENTIAL=value",
    );
    write(
        &source,
        "/etc/airgap-console/oidc.env",
        b"MOCK_OIDC_SETTINGS",
    );
    write(
        &source,
        "/etc/systemd/system/other.service",
        b"[Service]\nExecStart=/bin/false\n",
    );
    let setting = timers::portable::Setting {
        schedule: Some(timers::Schedule {
            days: vec![1, 6],
            time: "02:30".into(),
            zone: "UTC".into(),
            every_hours: 0,
        }),
        enabled_at_source: true,
    };
    let (_, timer) = timers::portable::render(JOB, &setting).unwrap().unwrap();
    write(&source, UNIT, &timer);
    let wants = source.join("etc/systemd/system/timers.target.wants");
    fs::create_dir(&wants).unwrap();
    symlink(
        format!("../{JOB}.timer"),
        wants.join(format!("{JOB}.timer")),
    )
    .unwrap();

    let key = crypto::key_file().unwrap();
    let archive = export_from(&source, &site_path, &key).unwrap();
    assert_ne!(archive, export_from(&source, &site_path, &key).unwrap());
    let verified = verify(archive, &key).unwrap();
    assert!(verified.preview.schedules[JOB].enabled_at_source);
    assert_eq!(verified.preview.jobs, [JOB]);
    assert_eq!(verified.preview.sources, 1);
    assert_eq!(verified.preview.destinations, 1);
    let result = TempDir::new("portable-result");
    let output = result.join("new");
    verified.prepare_at(&output).unwrap();
    assert_eq!(
        fs::metadata(&output).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(fs::read_to_string(output.join(UNIT)).unwrap(), timer);
    assert!(
        !output
            .join("etc/systemd/system/timers.target.wants")
            .exists()
    );
    assert!(!output.join("etc/systemd/system/other.service").exists());
    assert!(!output.join("etc/backups/creds.env").exists());
    assert!(!output.join("etc/airgap-console/oidc.env").exists());
    let saved =
        |name| serde_json::from_slice::<Value>(&fs::read(rooted(&output, name)).unwrap()).unwrap();
    assert_eq!(
        saved(site::SITE_DEFAULT),
        serde_json::from_slice::<Value>(&fs::read(&site_path).unwrap()).unwrap()
    );
    assert_eq!(saved(jobs::FILE)[JOB]["name"], "Lab backup");
    assert_eq!(
        saved(sources::CATALOG)["sources"][0]["instance"],
        "test-vcenter"
    );
    assert!(
        saved(sources::CATALOG)["sources"][0]
            .get("rule_inventory")
            .is_none()
    );
    assert_eq!(saved(sources::CATALOG)["sources"][0]["scanned"], 0);
    assert_eq!(saved(sources::CATALOG)["sources"][0]["error"], Value::Null);
    assert_eq!(saved(cloud::CONFIG)["primary"], "1234123412341234");
    assert_eq!(saved(repository::SELECTION_PATH)["location"], "/repo");
    assert!(verified.prepare_at(&output).is_err());
    assert_eq!(fs::read_dir(&result).unwrap().count(), 1);
    assert_eq!(fs::read_to_string(output.join(UNIT)).unwrap(), timer);
}

#[test]
fn refuses_wrong_key_tampering_truncation_and_unsupported_schema() {
    let source = TempDir::new("portable-damage");
    let site_path = synthetic_site(&source);
    let key = crypto::key_file().unwrap();
    let archive = export_from(&source, &site_path, &key).unwrap();
    assert!(verify(archive.clone(), &key).is_ok());
    assert!(
        verify(archive.clone(), &crypto::key_file().unwrap())
            .err()
            .unwrap()
            .contains("authenticate")
    );
    for index in 0..archive.len() {
        let mut changed = archive.clone();
        changed[index] ^= 1;
        assert!(verify(changed, &key).is_err(), "changed byte {index}");
    }
    assert!(verify(archive[..archive.len() - 1].to_vec(), &key).is_err());
    let mut bundle = Bundle::capture(&source, &site_path).unwrap();
    bundle.schema += 1;
    let wrong_version = crypto::seal(
        serde_json::to_vec(&bundle).unwrap(),
        crypto::key(&key).unwrap(),
    )
    .unwrap();
    assert_eq!(
        verify(wrong_version, &key).err().unwrap(),
        "Unsupported configuration schema."
    );
    let mut value = serde_json::to_value(bundle).unwrap();
    value["schema"] = json!(FORMAT);
    value["extra_file"] = json!("../../arbitrary");
    let unknown = crypto::seal(
        serde_json::to_vec(&value).unwrap(),
        crypto::key(&key).unwrap(),
    )
    .unwrap();
    assert!(
        verify(unknown, &key)
            .err()
            .unwrap()
            .contains("unsupported settings")
    );
}

#[test]
fn refuses_unmanaged_directives_and_unknown_site_fields() {
    let source = TempDir::new("portable-directives");
    let site_path = synthetic_site(&source);
    write(
        &source,
        jobs::FILE,
        format!(r#"{{"{JOB}":{{"name":"Lab backup","members":[],"options":{{}}}}}}"#),
    );
    write(&source, UNIT, b"# Managed by Airgap Console\n[Timer]\nOnCalendar=*-*-* 02:00:00 UTC\nUnit=other.service\n");
    let key = crypto::key_file().unwrap();
    assert!(
        export_from(&source, &site_path, &key)
            .unwrap_err()
            .contains("unsupported local systemd directives")
    );
    write(
        &source,
        site::SITE_DEFAULT,
        br#"{"credential_value":"unexported fixture"}"#,
    );
    assert!(
        export_from(&source, &site_path, &key)
            .unwrap_err()
            .contains("unsupported fields")
    );
}
