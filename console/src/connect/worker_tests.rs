use super::*;
use crate::{
    connect::ssh::{Auth, Login, accepted, host_key},
    sys,
};

fn setup<'a>(b2: &'a Zeroizing<Vec<u8>>, key: &'a Zeroizing<Vec<u8>>) -> Setup<'a> {
    Setup {
        config: b"{}",
        b2,
        store_key: key,
    }
}

#[test]
fn units_run_the_pushed_programs() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../etc/systemd/system");
    let units = unit_files(&repo).unwrap();
    assert_eq!(units.len(), 6);
    for (name, text) in &units {
        assert!(!text.contains("/usr/bin/airgap"), "{name}");
        if name.ends_with(".service") {
            assert!(
                text.contains(&format!("ExecStart={HOME}/airgap-")),
                "{name}"
            );
        }
    }
    let e = unit_files(Path::new("/nonexistent")).unwrap_err();
    assert!(e.contains("Reinstall"), "{e}");
}

#[test]
fn the_script_is_whole_and_carries_no_secret_in_the_clear() {
    let b2 = Zeroizing::new(b"not-a-real-key AIRGAP-FILE\nAIRGAP-FILE\n@ok".repeat(9));
    let key = Zeroizing::new(vec![7u8; 32]);
    let units = [(SERVICE, "[Unit]\n".to_owned())];
    let sent = [
        ("/tmp/airgap-push.a/file".to_owned(), "0".repeat(64)),
        ("/tmp/airgap-push.b/file".to_owned(), "1".repeat(64)),
    ];
    let text = script("install", &units, &sent, Some(&setup(&b2, &key)));
    for mark in [
        "VERB", "SERVICE", "TIMERS", "UNITS", "SENT", "TAKE", "FILES",
    ] {
        assert!(!text.contains(&format!("@{mark}@")), "{mark}");
    }
    assert!(!text.contains("not-a-real-key"));
    assert!(text.contains(&format!(
        "take '/tmp/airgap-push.b/file' {} airgap-console\n",
        "1".repeat(64)
    )));
    sys::output_with_stdin(sys::cmd("sh").unwrap().arg("-n"), text.as_bytes()).unwrap();
    let update = script("update", &units, &sent, None);
    assert!(
        !update.contains("secret airgap-workstation") && !update.contains("workstation.json\" <<")
    );
}

/// A computer made of folders, with a systemctl and an rm that can refuse.
struct Computer(crate::testdir::TempDir);

impl Computer {
    fn with_the_program() -> Self {
        let it = Self(crate::testdir::TempDir::new("worker-remove"));
        for (name, text) in [
            ("id", "echo 0"),
            (
                "systemctl",
                "case $1 in\nlist-units) [ \"$4\" != --state=activating ] || exec cat \"$B/busy\"; cat \"$B/running\" ;;\nstop) [ -e \"$B/stuck\" ] || : >\"$B/running\" ;;\nesac",
            ),
            (
                "rm",
                "for last; do :; done\n[ \"$last\" != \"$(cat \"$B/keep\" 2>/dev/null)\" ] || exit 1\nexec /bin/rm \"$@\"",
            ),
        ] {
            fs::create_dir_all(it.0.join("mock")).unwrap();
            crate::testdir::stub(
                &it.0.join(format!("mock/{name}")),
                &format!("#!/bin/sh\nB={}\n{text}\n", it.0.display()),
            );
        }
        for file in Self::FILES {
            it.write(file, "x");
        }
        it.write("run/systemd/system/x", "");
        it.write("running", "");
        it.write("busy", "");
        it
    }

    const FILES: [&str; 6] = [
        "libexec/airgap/pushed",
        "libexec/airgap/airgap-engine",
        "etc/systemd/system/airgap-engine-tree-backup.timer",
        "etc/systemd/system/timers.target.wants/airgap-engine-tree-backup.timer",
        "etc/airgap-engine/workstation.json",
        "etc/airgap-engine/workstation-credentials/airgap-workstation-b2.json",
    ];

    fn write(&self, name: &str, text: &str) {
        let file = self.0.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }

    fn left(&self) -> usize {
        Self::FILES
            .iter()
            .filter(|f| self.0.join(f).exists())
            .count()
    }

    /// The last line of a removal.
    fn remove(&self) -> String {
        let here = |path: &str| format!("{}/{path}", self.0.display());
        let text = script("remove", &[], &[], None)
            .replace("/usr/bin/airgap-engine", &here("package"))
            .replace(
                "PATH=/usr/sbin",
                &format!("PATH={}:/usr/sbin", here("mock")),
            )
            .replace("/usr/local/", &here(""))
            .replace("/etc/", &here("etc/"))
            .replace("/var/lib/", &here("var/"))
            .replace("/run/", &here("run/"));
        self.write("script", &text);
        let out = sys::cmd("sh")
            .unwrap()
            .arg(self.0.join("script"))
            .output()
            .unwrap();
        let said = String::from_utf8(out.stdout).unwrap();
        said.lines().last().unwrap_or_default().to_owned()
    }
}

/// Removal says it is done only when it is, and can be repeated until then.
#[test]
fn a_program_that_is_still_there_is_not_reported_as_removed() {
    let it = Computer::with_the_program();
    it.write(
        "running",
        "airgap-engine-tree-scrub.service loaded active running x\n",
    );
    it.write("stuck", "");
    it.write(
        "busy",
        "airgap-workstation-full@1.service loaded activating start x\n",
    );
    assert_eq!(it.remove(), "@error\tworker-busy");
    it.write("busy", "");
    assert_eq!(it.remove(), "@error\tstill-running");
    assert_eq!(
        it.left(),
        Computer::FILES.len(),
        "nothing goes while it runs"
    );
    fs::remove_file(it.0.join("stuck")).unwrap();
    // Every file in turn cannot be deleted. The note of the push outlasts each of them.
    for file in &Computer::FILES[1..] {
        it.write("keep", &it.0.join(file).display().to_string());
        assert_eq!(it.remove(), "@error\tprogram-left", "{file}");
        assert!(it.0.join(file).exists() && it.0.join(Computer::FILES[0]).exists());
        it.write("keep", "");
        for file in Computer::FILES {
            it.write(file, "x");
        }
    }
    assert_eq!(it.remove(), "@ok");
    assert_eq!(it.left(), 0);
    assert_eq!(it.remove(), "@ok", "nothing left is fine too");
}

#[test]
fn files_outside_the_program_s_folder_are_removed_without_its_note() {
    let it = Computer::with_the_program();
    fs::remove_dir_all(it.0.join("libexec")).unwrap();
    // Unless the package came since: then they are the package's.
    it.write("package", "");
    assert_eq!((it.remove().as_str(), it.left()), ("@ok", 4));
    fs::remove_file(it.0.join("package")).unwrap();
    assert_eq!((it.remove().as_str(), it.left()), ("@ok", 0));
}

#[test]
fn every_reason_a_removal_gives_has_its_own_sentence() {
    let unknown = crate::connect::ssh::step_failed("");
    for code in ["still-running", "program-left", "not-back"] {
        assert!(SCRIPT.contains(code));
        assert_ne!(crate::connect::ssh::step_failed(code), unknown, "{code}");
    }
}

/// AIRGAP_LIVE is `push|update|tampered|remove <address> <user> <key file> <programs> <units>`.
#[test]
#[ignore = "needs a computer to install on"]
fn live() {
    let words = std::env::var("AIRGAP_LIVE").unwrap();
    let words: Vec<_> = words.split(' ').collect();
    let login = Login {
        address: words[1],
        user: words[2],
        auth: Auth::Key {
            file: Path::new(words[3]),
            sudo: None,
        },
    };
    let host = accepted(words[1], &host_key(words[1]).unwrap().fingerprint).unwrap();
    let session = Session::open(&login, &host).unwrap();
    let mut say = |line: &str| println!("LIVE-LOG {line}");
    let (b2, key) = (
        Zeroizing::new(b"{}".to_vec()),
        Zeroizing::new(vec![7u8; 32]),
    );
    let setup = setup(&b2, &key);
    let from = || (Path::new(words[4]), Path::new(words[5]));
    let done = match words[0] {
        "push" => send(from(), &session, Some(&setup), &mut say),
        "update" => send(from(), &session, None, &mut say),
        // A program that changed on its way: what arrived is not what was announced.
        "tampered" => (|| {
            let units = unit_files(from().1)?;
            let mut sent = Vec::new();
            for name in NAMES {
                sent.push((session.upload(&from().0.join(name))?, "0".repeat(64)));
            }
            let text = script("install", &units, &sent, Some(&setup));
            session.as_root(&text, "5m").map(|lines| lines.join(" "))
        })(),
        "remove" => remove(&session, &mut say).map(|n| n.to_string()),
        other => panic!("{other}"),
    };
    println!("LIVE-{done:?}");
}
