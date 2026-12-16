//! The workstation receiver probes the installed writer without opening a repository.
use std::process::{Command, Output};

fn probe(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_airgap-engine"))
        .env_clear()
        .env("AIRGAP_STATE_DIR", "/dev/null")
        .env("AIRGAP_WORKERS_CONF", "/dev/null")
        .env("RAYON_NUM_THREADS", "2")
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn information_does_not_start_the_requested_operation() {
    for command in ["bench-hash", "tree-restore"] {
        let out = probe(&[command, "--help"]);
        assert!(out.status.success(), "{command}");
        assert!(out.stderr.is_empty());
        let help = std::str::from_utf8(&out.stdout).unwrap();
        assert!(
            help.lines()
                .any(|l| l.split_whitespace().nth(1) == Some(command)),
            "{command}"
        );
    }
    for args in [
        &["bench-hash", "--version"][..],
        &["bench-hash", "--", "--help"],
        &["bench-hash", "--jobs", "1", "--help"],
        &["bench-hash", "--dry-run"],
        &["invented", "--help"],
    ] {
        let out = probe(args);
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
    }
    let out = probe(&["--version"]);
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        concat!("airgap-engine ", env!("CARGO_PKG_VERSION"), "\n")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn help_reports_an_output_error_without_panicking() {
    let full = std::fs::File::options()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_airgap-engine"))
        .arg("--help")
        .stdout(full)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stderr.starts_with(b"airgap-engine: "));
}

#[test]
fn help_advertises_the_workstation_commands_on_stdout() {
    for args in [["--help"], ["-h"]] {
        let out = probe(&args);
        assert!(out.status.success());
        assert!(out.stderr.is_empty());
        let text = std::str::from_utf8(&out.stdout).unwrap();
        for prefix in [
            "airgap-engine tree-backup [--full-after LAST_RUN]",
            "airgap-engine tree-rollup <run> <days> ",
            "airgap-engine tree-audit <run> ",
            "airgap-engine mount-serve <name>",
            "airgap-engine mount-stop <name>",
            "airgap-engine openstack-volume backup <registration>",
            "airgap-engine openstack-volume <restore|status> <registration> <point>",
        ] {
            assert!(
                text.lines().any(|line| line.starts_with(prefix)),
                "{prefix}"
            );
        }
    }
    for args in [&[][..], &["--help", "ignored"], &["unknown"]] {
        assert!(!probe(args).status.success());
    }
}
