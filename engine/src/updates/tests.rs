use super::*;
use crate::testdir::TempDir;
use policy::{Platform, sha256};
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::collections::BTreeSet;

fn signer() -> Ed25519KeyPair {
    Ed25519KeyPair::from_seed_unchecked(&[42; 32]).unwrap()
}

fn config() -> Config {
    Config {
        role: Role::Server,
        target: "test-site".into(),
        public_key: crate::store::crypto::to_hex(signer().public_key().as_ref()),
        os_updates: false,
        worker_url: None,
        worker_slots: BTreeSet::new(),
        extra_jobs: BTreeSet::new(),
    }
}

fn fixture(slot: Slot, name: &str, version: &str, contents: &[u8]) -> Artifact {
    Artifact {
        slot,
        name: name.into(),
        version: version.into(),
        bytes: contents.len() as u64,
        sha256: sha256(contents),
    }
}

fn release() -> Release {
    Release {
        schema: 1,
        target: "test-site".into(),
        role: Role::Server,
        platform: Platform::Debian,
        arch: "amd64".into(),
        sequence: 5,
        issued_at: 100,
        expires_at: 200,
        artifacts: vec![
            fixture(Slot::Package, "airgap-next.deb", "0.3.0-1", b"new"),
            fixture(
                Slot::RollbackPackage,
                "airgap-previous.deb",
                "0.2.0-1",
                b"old",
            ),
        ],
    }
}

fn signed_config(
    config: &Config,
    release: &Release,
    platform: Platform,
    now: u64,
) -> Res<(Release, Attempt)> {
    let manifest = serde_json::to_vec(release).unwrap();
    let sig = crate::store::crypto::to_hex(signer().sign(&manifest).as_ref());
    policy::authenticate(config, platform, &release.arch, now, &manifest, &sig)
}

#[test]
fn signed_policy_rejects_tampering_wrong_audience_expiry_and_an_older_sequence() {
    let config = config();
    let mut release = release();
    let (_, attempt) = signed_config(&config, &release, Platform::Debian, 150).unwrap();
    assert!(policy::fresh(&attempt, None).unwrap());
    assert!(!policy::fresh(&attempt, Some(&attempt)).unwrap());
    assert!(signed_config(&config, &release, Platform::Debian, 200).is_err());
    assert!(signed_config(&config, &release, Platform::Arch, 150).is_err());
    release.sequence = 4;
    let (_, older) = signed_config(&config, &release, Platform::Debian, 150).unwrap();
    assert!(policy::fresh(&older, Some(&attempt)).is_err());
    let manifest = serde_json::to_vec(&release).unwrap();
    let sig = crate::store::crypto::to_hex(signer().sign(&manifest).as_ref());
    release.target = "another-server".into();
    let altered = serde_json::to_vec(&release).unwrap();
    assert!(policy::authenticate(&config, Platform::Debian, "amd64", 150, &altered, &sig).is_err());
    assert!(signed_config(&config, &release, Platform::Debian, 150).is_err());
}

#[test]
fn a_signed_server_release_cannot_install_other_packages_or_escape_staging() {
    let config = config();
    let mut release = release();
    let a = &release.artifacts[0];
    let valid = Package {
        name: policy::PACKAGE.into(),
        version: a.version.clone(),
        arch: "amd64".into(),
    };
    assert!(host::check_package(&valid, a, "amd64").is_ok());
    assert!(
        host::check_package(
            &Package {
                name: "unrelated-package".into(),
                ..valid.clone()
            },
            a,
            "amd64"
        )
        .is_err()
    );
    assert!(
        host::check_package(
            &Package {
                arch: "arm64".into(),
                ..valid
            },
            a,
            "amd64"
        )
        .is_err()
    );
    release.artifacts[0].name = "../airgap-next.deb".into();
    assert!(signed_config(&config, &release, Platform::Debian, 150).is_err());
    release.artifacts[0].name = "airgap-next.deb".into();
    release.artifacts.pop();
    assert!(signed_config(&config, &release, Platform::Debian, 150).is_err());
}

#[test]
fn worker_enrollment_only_accepts_its_declared_binaries() {
    let mut config = config();
    config.role = Role::Worker;
    config.worker_slots = BTreeSet::from([Slot::EngineAdapters]);
    config.worker_url = Some("https://updates.example.net/worker".into());
    assert!(config.validate().is_ok());
    let mut release = release();
    release.role = Role::Worker;
    release.platform = Platform::Linux;
    release.arch = "x86_64".into();
    assert!(signed_config(&config, &release, Platform::Linux, 150).is_err());
    release.artifacts = vec![fixture(Slot::EngineAdapters, "engine", "0.3.0", b"engine")];
    assert!(signed_config(&config, &release, Platform::Linux, 150).is_ok());
    release.artifacts[0].name = PENDING_NAME.into();
    assert!(signed_config(&config, &release, Platform::Linux, 150).is_err());
    release.artifacts[0].name = "engine".into();
    release
        .artifacts
        .push(fixture(Slot::Console, "console", "0.3.0", b"console"));
    assert!(signed_config(&config, &release, Platform::Linux, 150).is_err());
    config.os_updates = true;
    assert!(config.validate().is_err());
    config.os_updates = false;
    config.worker_url = Some("http://updates.example.net/worker".into());
    assert!(config.validate().is_err());
}

#[test]
fn failed_worker_preflight_retains_only_the_validated_enrollment_role() {
    let mut native_header = [0; 64];
    File::open("/proc/self/exe")
        .unwrap()
        .read_exact(&mut native_header)
        .unwrap();
    let mut wrong_machine = native_header;
    wrong_machine[18] ^= 0x80;
    let cases = [
        (
            "bad-signature",
            Some(native_header),
            false,
            "signature did not verify",
        ),
        ("missing-artifact", None, true, "Cannot open update file"),
        (
            "wrong-machine",
            Some(wrong_machine),
            true,
            "ELF architecture differs",
        ),
        (
            "truncated-elf",
            Some(native_header),
            true,
            "Invalid ELF entry point or program header table",
        ),
        (
            "non-elf",
            Some([b'x'; 64]),
            true,
            "Expected a native-endian Linux ELF executable",
        ),
    ];

    for slot in [Slot::EngineAdapters, Slot::Console] {
        for (case, contents, authentic, expected_error) in cases {
            let dir = TempDir::new(case);
            let state = State::new(&dir.join("state"));
            let _lock = state.lock().unwrap();
            ensure_dir(&state.transaction, 0o700).unwrap();
            let source = state.root.join("incoming");
            ensure_dir(&source, 0o700).unwrap();

            let mut config = config();
            config.role = Role::Worker;
            config.worker_slots.insert(slot);
            let config_path = dir.join("config.json");
            write_json(&config_path, &config).unwrap();

            let host = Host {
                platform: Platform::Linux,
                arch: std::env::consts::ARCH.into(),
            };
            let now = unix_now();
            let bytes = contents.unwrap_or(native_header);
            let name = slot.binary().unwrap();
            let release = Release {
                role: Role::Worker,
                platform: host.platform,
                arch: host.arch.clone(),
                issued_at: now,
                expires_at: now + 60,
                artifacts: vec![fixture(slot, name, "0.3.0", &bytes)],
                ..release()
            };
            let manifest = serde_json::to_vec(&release).unwrap();
            let signature = if authentic {
                crate::store::crypto::to_hex(signer().sign(&manifest).as_ref())
            } else {
                "0".repeat(128)
            };
            write_file_atomic(&source.join("manifest.json"), &manifest).unwrap();
            write_file_atomic(&source.join("manifest.sig"), signature.as_bytes()).unwrap();
            if contents.is_some() {
                write_file_atomic(&source.join(name), &bytes).unwrap();
            }

            let error = run_attempt(&state, &config_path, |state, config| {
                stage(state, config, &host).map(|app| app.is_some())
            })
            .unwrap_err();
            assert!(error.contains(expected_error), "{case}: {error}");
            let status: serde_json::Value = read_optional(&state.status()).unwrap().unwrap();
            assert_eq!(status["state"], "failed");
            assert_eq!(status["role"], "worker");
            assert_eq!(status["message"], error);
            assert_eq!(status["os_applied"], false);
            assert!(status["reboot_required"].is_null());
            assert!(!state.pending().exists());
            assert!(!state.last().exists());
        }
    }
}

#[test]
fn failed_or_missing_enrollment_never_guesses_the_worker_role() {
    let dir = TempDir::new("invalid-update-enrollment");
    let state = State::new(&dir.join("state"));
    let _lock = state.lock().unwrap();
    let config_path = dir.join("config.json");
    for input in [
        None,
        Some(r#"{"role":"worker"}"#),
        Some(
            r#"{"role":"worker","target":"test-site","public_key":"bad","worker_slots":["console"]}"#,
        ),
    ] {
        if let Some(input) = input {
            write_file_atomic(&config_path, input.as_bytes()).unwrap();
        }
        assert!(
            run_attempt(&state, &config_path, |_, _| panic!(
                "Invalid enrollment ran"
            ))
            .is_err()
        );
        let status: serde_json::Value = read_optional(&state.status()).unwrap().unwrap();
        assert_eq!(status["state"], "failed");
        assert!(status["role"].is_null());
        assert!(!state.pending().exists());
    }
}

#[test]
fn native_airgap_executable_passes_worker_preflight() {
    let engine = File::open("/proc/self/exe").unwrap();
    executable::check(&engine, executable::running_architecture().unwrap()).unwrap();
}

#[test]
fn updater_refuses_parallel_work_until_the_owning_lock_is_released() {
    let dir = TempDir::new("updates-lock");
    let state = State::new(&dir.join("state"));
    let guard = state.lock().unwrap();
    assert!(state.lock().is_err());
    drop(guard);
    assert!(state.lock().is_ok());
}

#[test]
fn active_worker_checks_include_executables_replaced_while_running() {
    let procfs = TempDir::new("updates-processes");
    let pid = procfs.join("123");
    fs::create_dir(&pid).unwrap();
    let target = Path::new(BINARIES).join("engine-adapters");
    symlink("/usr/bin/unrelated", pid.join("exe")).unwrap();
    assert!(!processes_using(&procfs, std::slice::from_ref(&target)).unwrap());
    fs::remove_file(pid.join("exe")).unwrap();
    symlink(format!("{} (deleted)", target.display()), pid.join("exe")).unwrap();
    assert!(processes_using(&procfs, &[target]).unwrap());
}

#[test]
fn maintenance_unit_scope_excludes_unrelated_airgap_products() {
    let extras = BTreeSet::from(["site-backup.service".into()]);
    assert!(host::managed_unit("airgap-engine-backup.service", &extras));
    assert!(host::managed_unit(
        "airgap-job@aaf0123411223344.timer",
        &extras
    ));
    assert!(host::managed_unit("site-backup.timer", &extras));
    assert!(!host::managed_unit("airgap-soc.service", &extras));
    assert!(!host::managed_unit("airgap-updates.service", &extras));
}

#[test]
fn arch_os_packages_require_signatures_from_trusted_keys() {
    assert!(host::trusted_arch_policy(
        "PackageRequired\nPackageTrustedOnly\nDatabaseOptional\nDatabaseTrustedOnly\n"
    ));
    assert!(!host::trusted_arch_policy(
        "PackageOptional\nPackageTrustedOnly"
    ));
    assert!(!host::trusted_arch_policy(
        "PackageRequired\nPackageTrustAll"
    ));
    assert!(!host::trusted_arch_policy(
        "DatabaseRequired\nDatabaseTrustedOnly"
    ));
}

#[test]
fn rejected_artifact_leaves_the_installed_binary_and_can_be_rolled_back_idempotently() {
    let dir = TempDir::new("updates-rollback");
    let bin = dir.join("bin");
    ensure_dir(&bin, 0o755).unwrap();
    let current = bin.join("engine-adapters");
    fs::write(&current, b"old").unwrap();
    fs::set_permissions(&current, fs::Permissions::from_mode(0o755)).unwrap();
    let old = fixture(
        Slot::EngineAdapters,
        ".previous-engine-adapters",
        "0.2.0",
        b"old",
    );
    let new = fixture(
        Slot::EngineAdapters,
        "next-engine-adapters",
        "0.3.0",
        b"new",
    );
    let file = WorkerFile {
        slot: Slot::EngineAdapters,
        original: old.clone(),
        mode: 0o755,
        gid: fs::metadata(&current).unwrap().gid(),
    };
    write_file_atomic(&dir.join(&old.name), b"old").unwrap();
    write_file_atomic(&dir.join(&new.name), b"bad").unwrap();
    assert!(replace_worker(&dir, &bin, &file, &new).is_err());
    assert_eq!(fs::read(&current).unwrap(), b"old");
    fs::write(dir.join(&new.name), b"new").unwrap();
    replace_worker(&dir, &bin, &file, &new).unwrap();
    assert_eq!(fs::read(&current).unwrap(), b"new");
    for _ in 0..2 {
        replace_worker(&dir, &bin, &file, &old).unwrap();
        assert_eq!(fs::read(&current).unwrap(), b"old");
        assert_eq!(fs::metadata(&current).unwrap().mode() & 0o777, 0o755);
    }
}
