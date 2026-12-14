//! The workstation receiver probes the installed writer without opening a repository.
use std::process::{Command, Output};

fn probe(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_airgap-engine"))
        .env_clear()
        .args(args)
        .output()
        .unwrap()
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
