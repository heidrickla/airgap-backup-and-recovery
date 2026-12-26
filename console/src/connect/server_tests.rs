use super::*;
use crate::connect::{ssh::step_failed, tests::act_with};

const BLOB: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIJxhYmNkZWZnaGlqa2xtbm9wcXJzdHV2d3h5ejAxMjM0";

#[test]
fn scripts_are_filled_in_and_parse() {
    let script = install_script("airgap:sys-1:00", &format!("ssh-ed25519 {BLOB}"));
    let remove = remove_script("airgap:sys-1:", "airgap:sys-1:00");
    for text in [
        &script,
        &remove,
        &source::PROGRAM.to_owned(),
        &source::GATE.to_owned(),
    ] {
        let marks = [
            "@TAG@", "@KEY@", "@PIN@", "@SIZE@", "@GATE@", "@DROP@", "@KEEP@",
        ];
        assert!(marks.iter().all(|m| !text.contains(m)));
        sys::output_with_stdin(sys::cmd("sh").unwrap().args(["-n"]), text.as_bytes()).unwrap();
    }
    assert!(script.contains(source::GATE));
    assert!(script.contains(&format!(
        "{} {} airgap:sys-1:00",
        source::digest(source::PROGRAM),
        source::PROGRAM.len()
    )));
    assert!(script.contains(r#"RULE="$USER_NAME ALL=(root) NOPASSWD: $FOLDER/source.sh \"\"""#));
}

#[test]
fn every_failure_of_a_step_has_a_next_step() {
    let unknown = step_failed("");
    for script in [INSTALL, REMOVE, TAR] {
        for (at, _) in script.match_indices("fail ") {
            let code: String = script[at + 5..]
                .chars()
                .take_while(|c| c.is_ascii_lowercase() || *c == '-')
                .collect();
            if code.contains('-') {
                assert_ne!(step_failed(&code), unknown, "{code}");
            }
        }
    }
}

#[test]
fn ssh_settings_that_keep_the_account_out_are_named() {
    let lines =
        |text: &str| -> Vec<String> { text.lines().map(|l| format!("@sshd\t{l}")).collect() };
    let usual = "pubkeyauthentication yes\npermitrootlogin prohibit-password\nauthorizedkeysfile .ssh/authorized_keys .ssh/authorized_keys2";
    assert_eq!(kept_out(&lines(usual), ACCOUNT), None);
    for (extra, want) in [
        ("allowusers me", "AllowUsers"),
        ("allowgroups wheel", "AllowGroups"),
        ("pubkeyauthentication no", "PubkeyAuthentication"),
        ("authorizedkeysfile /etc/keys/%u", "AuthorizedKeysFile"),
    ] {
        let why = kept_out(&lines(extra), ACCOUNT).unwrap();
        assert!(why.contains(want) && why.contains("sshd_config"), "{why}");
    }
    assert_eq!(
        kept_out(&lines("allowusers me airgap-backup@10.0.0.1"), ACCOUNT),
        None
    );
    assert!(
        kept_out(&lines("permitrootlogin no"), "root")
            .unwrap()
            .contains("PermitRootLogin")
    );
}

#[test]
fn ids_stay_inside_their_folder() {
    for bad in ["", "..", "a/b", "A", "-x", "a.b"] {
        assert!(!id_ok(bad), "{bad}");
    }
    assert!(id_ok("sys-0123abcd"));
}

/// The next connection of that server takes the same id, and with it whatever is left there.
#[test]
fn a_server_that_was_off_when_it_was_removed_stays_on_record_without_its_key() {
    let base = crate::testdir::TempDir::new("server-forget");
    let folder = base.join("sys-1a2b3c4d");
    let system = System {
        name: "Files".into(),
        fingerprint: "SHA256:x".into(),
        profile: json!({"address":"files.example"}),
    };
    for left in [true, false] {
        fs::create_dir_all(&folder).unwrap();
        private_file(&folder.join("key"), "x").unwrap();
        forget(&folder, &system, left).unwrap();
        assert!(!folder.join("key").exists());
        assert_eq!(folder.exists(), left);
    }
}

/// The settings of the access that worked are there until the new ones are, and again if those
/// cannot be put there.
#[test]
fn a_renewed_access_replaces_the_earlier_one_whole_or_not_at_all() {
    let base = crate::testdir::TempDir::new("server-renew");
    let folder = base.join("sys-1a2b3c4d");
    let read = |name: &str| fs::read_to_string(folder.join(name)).unwrap();
    let fill = |path: &Path, key: &str| {
        private_file(&path.join("key"), key).unwrap();
        let settings = format!("  IdentityFile {}/key\n", path.display());
        private_file(&path.join("ssh_config"), &settings).unwrap();
    };
    private_dir(&folder).unwrap();
    fill(&folder, "old");
    let new = Unfinished::make(base.join("sys-1a2b3c4d.new")).unwrap();
    fill(&new.0, "new");
    new.put_in_place(&folder).unwrap();
    drop(new);
    assert_eq!(read("key"), "new");
    let settings = format!("  IdentityFile {}/key\n", folder.display());
    assert_eq!(read("ssh_config"), settings);
    assert_eq!(fs::read_dir(&*base).unwrap().count(), 1);
    // The system does not rename a folder by this name, whoever asks.
    private_dir(&base.join("stuck")).unwrap();
    let stuck = Unfinished(base.join("stuck/."));
    fill(&stuck.0, "third");
    assert!(stuck.put_in_place(&folder).is_err());
    assert_eq!(read("key"), "new");
}

#[test]
fn a_person_is_asked_only_for_what_the_server_takes() {
    let fields = |user, takes| -> Vec<String> {
        let ask = question("web", user, takes, "to look", &[("key_id", "Key ID")]);
        assert!(ask.prompt.contains("once, to look."), "{}", ask.prompt);
        // Only a key has more than one line.
        assert!(
            ask.fields
                .iter()
                .all(|f| f.lines == (f.name == "private_key"))
        );
        ask.fields.into_iter().map(|f| f.name).collect()
    };
    assert_eq!(fields("me", Takes::Password), ["password", "key_id"]);
    assert_eq!(
        fields("me", Takes::Key),
        ["private_key", "password", "key_id"]
    );
    assert_eq!(fields("root", Takes::Key), ["private_key", "key_id"]);
    assert_eq!(
        fields("root", Takes::Unknown),
        ["private_key", "password", "key_id"]
    );
}

/// A server can take a password from one user and only a key from another, either way round.
#[test]
fn the_login_form_fits_the_user_who_signs_in() {
    for (admin, root) in [(Takes::Key, Takes::Password), (Takes::Password, Takes::Key)] {
        let answer = json!({"fields":{"username":"admin","password":"pw-1","private_key":"key-1"}});
        let (outcome, _, saved, _base) = act_with("server-user", answer, |ctx| {
            let (user, takes, typed) = ask_login(ctx, "web", None, "to look", &[], |user| {
                Ok(if user == "root" { root } else { admin })
            })?;
            assert_eq!((user.as_str(), takes), ("admin", admin));
            assert_eq!(typed.get("private_key").is_ok(), admin == Takes::Key);
            Ok(Outcome::new("", json!({})))
        });
        outcome.unwrap();
        let asked: Vec<Vec<_>> = saved
            .iter()
            .filter_map(|r| r.awaiting_secret.as_ref())
            .map(|ask| ask.fields.iter().map(|f| f.name.as_str()).collect())
            .collect();
        let second = if admin == Takes::Key {
            vec!["private_key", "password"]
        } else {
            vec!["password"]
        };
        assert_eq!(asked, [vec!["username"], second]);
    }
}

#[test]
fn a_pasted_key_reaches_ssh_as_it_was_made() {
    let typed = json!({"private_key":"\r\n-----BEGIN KEY-----\r\nabc \r\n-----END KEY-----"});
    let typed: std::collections::BTreeMap<String, crate::connect::secret::Secret> =
        serde_json::from_value(typed).unwrap();
    let mut file = Vec::new();
    write_key(&mut file, typed["private_key"].expose()).unwrap();
    assert_eq!(file, b"-----BEGIN KEY-----\nabc\n-----END KEY-----\n");
}

#[test]
fn a_change_made_from_an_old_page_is_refused() {
    current("", "").unwrap();
    assert!(current("ab", "").unwrap_err().contains("Refresh"));
}

/// A server with a short tar and a package manager that `outcome` describes, in one folder.
struct Small(tempfile::TempDir);

impl Small {
    fn new(manager: &str, outcome: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let put = |name: &str, text: &str| {
            crate::testdir::stub(&bin.join(name), &format!("#!/bin/sh\n{text}\n"));
        };
        put("id", "echo 0");
        put("tar", "echo tar busybox");
        for name in [
            "grep", "head", "tail", "tr", "cut", "sed", "rm", "cat", "sh",
        ] {
            let real = ["/usr/bin", "/bin"]
                .iter()
                .map(|d| Path::new(d).join(name))
                .find(|p| p.exists())
                .unwrap();
            std::os::unix::fs::symlink(real, bin.join(name)).unwrap();
        }
        if !manager.is_empty() {
            put(
                manager,
                &format!("echo \"$*\" >>{0}/calls\n{outcome}", dir.path().display()),
            );
        }
        Self(dir)
    }

    fn run(&self, script: &str) -> String {
        let root = self.0.path();
        let script = script
            .replace("/usr/local/lib/airgap", &root.display().to_string())
            .replace(
                "PATH=/usr/sbin:/usr/bin:/sbin:/bin",
                &format!("PATH={}/bin", root.display()),
            );
        let said = sys::cmd("/bin/sh")
            .unwrap()
            .args(["-c", &script])
            .output()
            .unwrap();
        String::from_utf8(said.stdout).unwrap()
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.0.path().join("calls")).unwrap_or_default()
    }

    fn note(&self) -> Option<String> {
        fs::read_to_string(self.0.path().join("installed")).ok()
    }
}

/// The part of remove.sh that concerns tar.
fn spare_tar(folder: &str) -> String {
    let start = REMOVE.find("has() {").unwrap();
    let last = REMOVE.find("spare_tar() {").unwrap();
    let end = last + REMOVE[last..].find("\n}\n").unwrap() + 3;
    format!(
        "PATH=/usr/sbin:/usr/bin:/sbin:/bin\nFOLDER={folder}\nfail() {{ printf '@error\\t%s\\n' \"$1\"; exit 3; }}\n{}spare_tar\necho @ok\n",
        &REMOVE[start..end]
    )
}

const TAR_ARRIVES: &str = r#"echo 'echo tar \(GNU tar\) 1.35' >"${0%/*}/tar""#;

/// opkg with a list of its own, where tar brings liblzma, and which answers a removal like the
/// real one: with a failure although it worked.
fn opkg(install: &str) -> Small {
    let server = Small::new("opkg", "");
    let list = server.0.path().join("list");
    fs::write(&list, "busybox - 1\nxz - 5\n").unwrap();
    let text = format!(
        r#"#!/bin/sh
L={0}
case $1 in
    list-installed) if [ -n "${{2:-}}" ]; then grep "^$2 " $L; else cat $L; fi; exit ;;
esac
echo "$*" >>{1}/calls
case $1 in
    install) {install} ;;
    remove)
        case $2 in liblzma) ! grep -q '^tar ' $L || {{ echo 'liblzma is depended upon by packages: tar'; exit 0; }} ;; esac
        grep -v "^$2 " $L >$L.new; cat $L.new >$L; exit 255 ;;
esac
"#,
        list.display(),
        server.0.path().display()
    );
    crate::testdir::stub(&server.0.path().join("bin/opkg"), &text);
    server
}

#[test]
fn airgap_installs_tar_with_apk_and_takes_only_its_own_away() {
    let server = Small::new("apk", TAR_ARRIVES);
    let folder = server.0.path().display().to_string();
    assert_eq!(server.run(&spare_tar(&folder)), "@ok\n");
    assert_eq!(server.calls(), "", "nothing was installed, so nothing goes");
    assert_eq!(server.run(TAR), "@ok\n");
    assert_eq!(server.note().unwrap(), "apk\n");
    let install = "add --no-cache --wait 60 --virtual .airgap-tar tar\n";
    assert_eq!(server.calls(), install);
    // A second setup finds a full tar and leaves the note of the first.
    assert_eq!(server.run(TAR), "@ok\n");
    assert_eq!(server.run(&spare_tar(&folder)), "@ok\n");
    let both = format!("{install}del --wait 60 .airgap-tar\n");
    assert_eq!(server.calls(), both);
}

#[test]
fn airgap_takes_everything_away_that_came_with_tar_from_opkg() {
    let arrives = format!("{TAR_ARRIVES}; echo 'liblzma - 5' >>$L; echo 'tar - 1' >>$L");
    let list = |server: &Small| fs::read_to_string(server.0.path().join("list")).unwrap();
    let server = opkg(&arrives);
    let folder = server.0.path().display().to_string();
    assert_eq!(server.run(TAR), "@ok\n");
    assert_eq!(server.note().unwrap(), "opkg  liblzma tar\n");
    assert_eq!(server.run(&spare_tar(&folder)), "@ok\n");
    assert_eq!(list(&server), "busybox - 1\nxz - 5\n");
    // Half an install is written down as well, and goes the same way.
    let server = opkg("echo 'liblzma - 5' >>$L; echo 'Failed to download tar'; exit 1");
    let folder = server.0.path().display().to_string();
    let said = server.run(TAR);
    assert_eq!(said, "@why\tFailed to download tar\n@error\tno-tar\n");
    assert_eq!(server.run(&spare_tar(&folder)), "@ok\n");
    assert_eq!(list(&server), "busybox - 1\nxz - 5\n");
}

#[test]
fn a_package_manager_that_fails_says_why() {
    let server = Small::new(
        "apk",
        "echo 'WARNING: fetching https://x: DNS: name does not exist' >&2; echo 'ERROR: unable to select packages:' >&2; exit 1",
    );
    assert_eq!(
        server.run(TAR),
        "@why\tWARNING: fetching https://x: DNS: name does not exist\n@error\tno-tar\n"
    );
    let none = Small::new("", "").run(TAR);
    assert!(none.ends_with("@error\tno-manager\n"), "{none}");
    // It said that all went well, and tar is still the short one.
    let short = Small::new("apk", "exit 0").run(TAR);
    assert!(short.ends_with("@error\tno-tar\n"), "{short}");
}

/// What removal does about the processes of our user, 990. `runs` are the number of a process, its
/// user, its control group and its program. `each_second` happens to them while the script waits.
fn wait_for_end(runs: &[(u32, u32, &str, &str)], each_second: &str) -> (String, String) {
    let server = Small::new("systemctl", r#"rm -r "${0%/*}/../proc/21""#);
    let root = server.0.path();
    for (pid, uid, group, program) in runs {
        let folder = root.join(format!("proc/{pid}"));
        fs::create_dir_all(&folder).unwrap();
        let status = format!("Name:\tx\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\nGid:\t0\n");
        fs::write(folder.join("status"), status).unwrap();
        fs::write(folder.join("cgroup"), format!("0::{group}\n")).unwrap();
        fs::write(folder.join("cmdline"), program.replace(' ', "\0")).unwrap();
    }
    fs::write(root.join("passwd"), "airgap-backup:x:990:990::/:/bin/sh\n").unwrap();
    let waits = format!(
        "#!/bin/sh\necho sleep >>{0}/calls\ncd {0}/proc\n{each_second}\n",
        root.display()
    );
    crate::testdir::stub(&root.join("bin/sleep"), &waits);
    std::os::unix::fs::symlink("/usr/bin/awk", root.join("bin/awk")).unwrap();
    let start = REMOVE.find("reading() {").unwrap();
    let end = REMOVE.find("main() {").unwrap();
    // The folder of the test has more parts than /proc, and awk counts them.
    let parts = root.components().count() - 1;
    let script = format!(
        "PATH=/usr/sbin:/usr/bin:/sbin:/bin\nset -uf\nUSER_NAME=airgap-backup\nfail() {{ printf '@error\\t%s\\n' \"$1\"; exit 3; }}\n{}wait_for_end\necho @ok\n",
        &REMOVE[start..end]
    )
    .replace("/etc/passwd", &root.join("passwd").display().to_string())
    .replace("/proc/", &format!("{}/proc/", root.display()))
    .replace("$6 == id || $7 == id || $8 == id {print $3}", &format!("$({parts}+6) == id {{print $({parts}+3)}}"));
    (server.run(&script), server.calls())
}

/// Seconds after the last sign-in only systemd's manager for the user is left.
#[test]
fn removal_waits_for_our_user_and_never_ends_a_backup() {
    const MANAGER: (u32, u32, &str, &str) = (
        21,
        990,
        "/user.slice/user-990.slice/user@990.service/init.scope",
        "/usr/lib/systemd/systemd --user",
    );
    const SESSION: (u32, u32, &str, &str) = (
        22,
        990,
        "/user.slice/user-990.slice/session-4.scope",
        "sshd-session: airgap-backup",
    );
    const READER: (u32, u32, &str, &str) = (
        23,
        0,
        "/user.slice/user-990.slice/session-4.scope",
        "sh /run/airgap-source/run.a1B2c3/source capture auto",
    );
    const OTHER: (u32, u32, &str, &str) = (24, 1000, "/user.slice", "sh");
    const STOP: &str = "stop --no-block user@990.service\n";
    let sleeps = |calls: &str| calls.matches("sleep").count();
    assert_eq!(wait_for_end(&[OTHER], ""), ("@ok\n".into(), String::new()));
    let (said, calls) = wait_for_end(&[MANAGER, OTHER], "");
    assert_eq!(
        (said.as_str(), calls.as_str()),
        ("@ok\n", &*format!("{STOP}sleep\n"))
    );
    // A check that ends meanwhile is waited for, and the manager goes only after it.
    let ends = "[ ! -d 23 ] || { rm -r 23; exit; }\nrm -rf 22";
    let (said, calls) = wait_for_end(&[MANAGER, SESSION, READER], ends);
    assert_eq!(said, "@ok\n");
    assert_eq!(calls, format!("sleep\nsleep\n{STOP}sleep\n"));
    // One that goes on is left alone, also when its connection is gone.
    for runs in [
        &[MANAGER, SESSION, READER][..],
        &[MANAGER, READER],
        &[MANAGER, SESSION],
    ] {
        let (said, calls) = wait_for_end(runs, "");
        assert_eq!(said, "@error\tuser-busy\n");
        assert_eq!((calls.contains("stop"), sleeps(&calls)), (false, 20));
    }
}

#[test]
fn tar_that_another_package_needs_by_now_stays() {
    for (answer, want) in [
        (
            "echo 'Package tar is depended upon by packages: x'",
            "@ok\n",
        ),
        (
            "echo 'Could not lock /var/lock/opkg.lock'",
            "@why\tCould not lock /var/lock/opkg.lock\n@error\ttar-left\n",
        ),
    ] {
        let server = Small::new("opkg", "");
        fs::write(server.0.path().join("installed"), "opkg tar\n").unwrap();
        let text = format!(
            "#!/bin/sh\ncase $1 in list-installed) echo 'tar - 1' ;; *) {answer} ;; esac\n"
        );
        crate::testdir::stub(&server.0.path().join("bin/opkg"), &text);
        let folder = server.0.path().display().to_string();
        assert_eq!(server.run(&spare_tar(&folder)), want);
    }
}

#[test]
fn a_server_goes_by_the_name_it_gives_itself() {
    let named = |own: &str, others: &[&str]| {
        own_name(own, "10.77.0.11", |name| {
            others.iter().any(|other| other.eq_ignore_ascii_case(name))
        })
    };
    assert_eq!(named("web01", &[]), "web01");
    assert_eq!(named("web01", &["WEB01"]), "web01 (10.77.0.11)");
    assert_eq!(
        named("web01", &["web01", "web01 (10.77.0.11)"]),
        "10.77.0.11"
    );
    for nameless in ["", "localhost", "localhost.localdomain"] {
        assert_eq!(named(nameless, &[]), "10.77.0.11");
    }
    // A name may have 64 characters, address included.
    let long = "a".repeat(64);
    assert_eq!(named(&long, &[]), long);
    assert_eq!(named(&long, &[&long]), "10.77.0.11");
}
