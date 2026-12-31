//! The pushed workstation receiver has to work with the site's own file creation mask.
use std::{
    fs,
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        process::CommandExt,
    },
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

#[test]
fn receive_keeps_the_site_group_and_replaces_only_valid_reports() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o2750)).unwrap();
    let path = dir.join("status.json");
    let input = dir.join("input");
    let run = |mask, verb: &str, text: &str| {
        fs::write(&input, text).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_airgap-console"));
        cmd.env_clear()
            .args(["backup-progress", verb])
            .arg(&path)
            .stdin(fs::File::open(&input).unwrap());
        // SAFETY: umask is async-signal-safe and changes only this child.
        unsafe {
            cmd.pre_exec(move || {
                libc::umask(mask);
                Ok(())
            });
        }
        cmd.output().unwrap()
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let fresh = serde_json::json!({"observed_at":now, "job": null});
    for (mask, expected) in [(0o002, 0o640), (0o022, 0o640), (0o077, 0o600)] {
        let result = run(mask, "receive", &fresh.to_string());
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let saved = fs::metadata(&path).unwrap();
        assert_eq!(saved.gid(), fs::metadata(dir).unwrap().gid());
        assert_eq!(saved.mode() & 0o777, expected);
        assert_eq!(fs::metadata(dir).unwrap().mode() & 0o7777, 0o2750);
        for (verb, text) in [
            ("recieve", fresh.to_string()),
            ("receive", r#"{"observed_at":1,"job":null}"#.into()),
            ("receive", "{".into()),
        ] {
            assert!(!run(mask, verb, &text).status.success(), "{verb} {text}");
            assert_eq!(fs::metadata(&path).unwrap().ino(), saved.ino());
        }
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).unwrap(),
            fresh
        );
    }
}
