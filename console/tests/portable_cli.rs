use serde_json::Value;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(fixture: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_airgap-console"))
        .current_dir(fixture)
        .arg("portable")
        .args(args)
        .output()
        .unwrap()
}

fn okay(output: Output) -> Vec<u8> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[test]
fn portable_fresh_root_roundtrip_and_conflicts_use_the_normal_cli() {
    let path = std::env::temp_dir().join(format!("airgap-portable-cli-{}", std::process::id()));
    fs::create_dir(&path).unwrap();
    let fixture = Fixture(path);
    let path = &fixture.0;
    fs::create_dir_all(path.join("source/etc/airgap")).unwrap();
    fs::write(
        path.join("source/etc/airgap/site.json"),
        br#"{"vms":["lab-example"]}"#,
    )
    .unwrap();
    assert!(okay(run(path, &["keygen", "recovery.key"])).is_empty());
    assert!(okay(run(path, &["keygen", "other.key"])).is_empty());
    assert_eq!(
        fs::metadata(path.join("recovery.key"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(
        okay(run(
            path,
            &["export", "source.airgap", "recovery.key", "source"]
        ))
        .is_empty()
    );
    assert!(
        !run(path, &["export", "source.airgap", "other.key", "source"])
            .status
            .success()
    );
    let preview = okay(run(path, &["preview", "source.airgap", "recovery.key"]));
    assert!(!path.join("recovered").exists());
    assert!(
        !run(
            path,
            &["prepare", "source.airgap", "other.key", "recovered"]
        )
        .status
        .success()
    );
    assert!(!path.join("recovered").exists());
    assert_eq!(
        preview,
        okay(run(
            path,
            &["prepare", "source.airgap", "recovery.key", "recovered"]
        ))
    );
    let site: Value =
        serde_json::from_slice(&fs::read(path.join("recovered/etc/airgap/site.json")).unwrap())
            .unwrap();
    assert_eq!(site["vms"][0], "lab-example");
    assert!(
        !run(
            path,
            &["prepare", "source.airgap", "recovery.key", "recovered"]
        )
        .status
        .success()
    );
    assert_eq!(
        preview,
        okay(run(path, &["preview", "source.airgap", "recovery.key"]))
    );
}
