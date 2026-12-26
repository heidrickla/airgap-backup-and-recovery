use std::process::{Command, Output};

fn probe(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_airgap-console"))
        .env_clear()
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn help_covers_the_dispatched_commands_without_a_site_file() {
    let out = probe(&["--help"]);
    assert!(out.status.success());
    assert!(out.stderr.is_empty());
    let help = std::str::from_utf8(&out.stdout).unwrap();
    assert_eq!(probe(&["-h"]).stdout, out.stdout);
    for command in [
        "serve",
        "overview",
        "inventory",
        "inventory-probe",
        "b2-metrics",
        "cleanup-due",
        "cleanroom list",
        "cleanroom show PLAN",
        "run-job",
        "retry-job",
        "retry-jobs",
        "archive-job",
        "import-forest",
        "register-export",
        "portable keygen",
        "portable export",
        "portable preview",
        "portable prepare",
        "backup-progress receive",
        "backup-progress observe",
        "backup-progress observe-rollup",
        "act",
        "askpass",
        "guest-serve",
        "guest-stop",
        "workstation-request",
        "workstation-full-run",
        "native-request proxmox",
        "native-request docker",
        "native-thaw",
    ] {
        let invocation = format!("airgap-console {command}");
        assert!(
            help.lines()
                .any(|line| line == invocation || line.starts_with(&format!("{invocation} "))),
            "{command}"
        );
    }
    for verb in ["register-export", "cleanroom", "portable"] {
        let invocation = format!("airgap-console {verb}");
        let out = probe(&[verb, "--help"]);
        assert!(out.status.success(), "{verb}");
        assert!(out.stderr.is_empty());
        assert!(
            std::str::from_utf8(&out.stdout)
                .unwrap()
                .contains(&invocation)
        );
    }
    let version = probe(&["--version"]);
    assert!(version.status.success());
    assert_eq!(
        String::from_utf8(version.stdout).unwrap(),
        concat!("airgap-console ", env!("CARGO_PKG_VERSION"), "\n")
    );
    for args in [
        &[][..],
        &["--help", "ignored"],
        &["unknown", "--help"],
        &["portable", "preview", "--help"],
        &["overview", "--dry-run"],
    ] {
        let out = probe(args);
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
    }
}
