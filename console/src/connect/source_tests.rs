use super::*;
use crate::native_point::Consistency;
use std::os::unix::process::ExitStatusExt;

const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn exit(code: i32) -> ExitStatus {
    ExitStatus::from_raw(code << 8)
}

fn report(middle: &str) -> String {
    format!(
        "sudo: unable to resolve host web\n@identity\t{ID}\n@fs\t0\t/\text4\tlvm\t-\n\
         @fs\t1\t/srv/my\\040data\text4\tlive\tunsupported\n@skip\t/mnt/nas\tnfs4\tnetwork\n\
         @database\tMySQL\n@database\tMySQL\n@disk\tsda 20G disk\n@boot\tuefi\n\
         @begin\t0\n@end\t0\t0\n@begin\t1\n{middle}"
    )
}

fn finish(text: &str, code: i32) -> Res<(ServerCapture, Vec<String>)> {
    let mut reading = Reading::default();
    reading.follow(text.as_bytes(), &mut |_| {});
    reading.finish(exit(code))
}

#[test]
fn a_running_server_counts_and_names_what_moved() {
    let text = report(
        "tar: ./log: file changed as we read it\n\
         tar: ./caf\\303\\251: File removed before we read it\n\
         tar: ./a: b: File shrank by 12 bytes; padding with zeros\n\
         tar: ./gone: Cannot open: No such file or directory\n\
         tar: ./late: Warning: Cannot llistxattr: No such file or directory\n\
         tar: ./sock: socket ignored\n\
         tar: Exiting with failure status due to previous errors\n\
         @end\t1\t2\n@done\t2\n",
    );
    let (server, layout) = finish(&text, 0).unwrap();
    assert_eq!((server.changed, server.vanished), (2, 3));
    assert_eq!(
        server.named,
        [
            "/srv/my data/log",
            "/srv/my data/café",
            "/srv/my data/a: b",
            "/srv/my data/gone",
            "/srv/my data/late"
        ]
    );
    assert_eq!(server.filesystems[1].mount, "/srv/my data");
    assert_eq!(server.filesystems[1].changed, 2);
    assert_eq!(server.filesystems[0].why, None);
    assert_eq!(server.databases, ["MySQL"]);
    assert_eq!(server.left_out[0].why, "network");
    assert_eq!(layout, ["sda 20G disk", "starts with uefi"]);
    assert_eq!(server.consistency(), Consistency::ReadWhileRunning);
}

#[test]
fn the_kernels_own_folders_are_no_changed_files() {
    let text = report("@end\t1\t0\n@done\t2\n").replace(
        "@end\t0\t0\n",
        "tar: ./sys: file changed as we read it\ntar: ./srv/sys: file changed as we read it\n@end\t0\t1\n",
    );
    let (server, _) = finish(&text, 0).unwrap();
    assert_eq!(server.named, ["/srv/sys"]);
    assert_eq!(server.changed, 1);
}

#[test]
fn only_the_first_names_are_kept() {
    let many = "tar: ./f: file changed as we read it\n".repeat(500);
    let (server, _) = finish(&report(&format!("{many}@end\t1\t1\n@done\t2\n")), 0).unwrap();
    assert_eq!((server.changed, server.named.len()), (500, 20));
}

#[test]
fn a_file_that_could_not_be_read_fails_the_backup() {
    for (what, said) in [
        (
            "tar: ./etc/shadow: Cannot open: Permission denied\n@end\t1\t2\n@done\t2\n",
            "Permission denied",
        ),
        (
            "tar: ./d: Read error at byte 0, while reading 512 bytes: Input/output error\n@end\t1\t2\n@done\t2\n",
            "Input/output error",
        ),
        (
            "tar: something tar never said before\n@end\t1\t0\n@done\t2\n",
            "never said before",
        ),
        ("@end\t1\t2\n@done\t2\n", "did not name"),
        ("@error\tsnapshot-full\n", "snapshot ran full"),
        (
            "@end\t1\t0\n@surprise\t1\n@done\t2\n",
            "does not understand",
        ),
    ] {
        let e = finish(&report(what), 0).unwrap_err();
        assert!(e.contains(said), "{what}: {e}");
    }
}

#[test]
fn a_capture_that_stops_early_is_not_a_backup() {
    let whole = report("@end\t1\t0\n@done\t2\n");
    assert!(finish(&whole, 0).is_ok());
    for cut in ["@done", "@end\t1", "@begin\t1", "@begin\t0", "@fs\t0"] {
        let at = whole.find(cut).unwrap();
        let e = finish(&whole[..at], 0).unwrap_err();
        assert!(e.contains("before the end"), "{cut}: {e}");
    }
    assert!(finish(&whole.replace("@done\t2", "@done\t1"), 0).is_err());
    assert!(finish(&whole.replace("@end\t0", "@end\t1"), 0).is_err());
    let e = finish(&whole, 1).unwrap_err();
    assert!(e.contains("no longer lets"), "sudo spoke last: {e}");
}

fn answer(tar: &str) -> String {
    format!(
        "id\t{ID}\nname\tweb\nos\tDebian GNU/Linux 13\nfamily\tdebian \ntar\t{tar}\n\
         fs\t/\text4\tlive\tunsupported\t1000\nfs\t/boot\text4\tlive\t-\t5\n\
         skip\t/media/usb\text4\tremovable\ndatabase\tRedis\ncontainers\tdocker\t3\nend\n"
    )
}

#[test]
fn facts_are_read_whole_or_not_at_all() {
    let found = facts(&answer("gnu")).unwrap();
    assert_eq!((found.identity.as_str(), found.name.as_str()), (ID, "web"));
    assert_eq!((found.filesystems.len(), found.hardware), (2, None));
    let id = "hardware\t42107A1C-5d2e-9f01-aabb-0123456789ab\nend\n";
    let found = facts(&answer("gnu").replace("end\n", id)).unwrap();
    assert_eq!(
        found.hardware.as_deref(),
        Some("1c7a1042-2e5d-019f-aabb-0123456789ab")
    );
    assert_eq!(found.filesystems[0].why.as_deref(), Some("unsupported"));
    assert_eq!((found.containers, found.databases.len()), (3, 1));
    found.ready().unwrap();
    assert!(facts(answer("gnu").trim_end_matches("end\n")).is_err());
    assert!(facts("end\n").is_err());
    assert!(facts(&answer("gnu").replace("/boot", "/bo\\012ot")).is_err());
    for mount in ["/srv/../../x", "//boot", "/boot/"] {
        assert!(facts(&answer("gnu").replace("/boot", mount)).is_err());
    }
    let short = facts(&answer("other")).unwrap().ready().unwrap_err();
    assert!(short.contains("Airgap installs the full one"), "{short}");
    for (tar, lacks) in [
        ("gnu", false),
        ("python", false),
        ("limited", false),
        ("other", true),
        ("none", true),
    ] {
        assert_eq!(facts(&answer(tar)).unwrap().lacks_tar(), lacks, "{tar}");
    }
}

/// Airgap installs what a server needs itself.
#[test]
fn no_sentence_sends_a_person_to_install_something() {
    for text in [
        include_str!("source.rs"),
        include_str!("ssh.rs"),
        include_str!("server.rs"),
    ] {
        for line in text.lines().filter(|l| l.contains('"')) {
            assert!(
                !line.contains("Install ") || line.contains("say("),
                "{line}"
            );
        }
    }
}

#[test]
fn every_code_the_scripts_use_has_its_own_sentence() {
    let unknown = sentence("");
    let mut codes = BTreeSet::new();
    for script in [PROGRAM, GATE] {
        for word in ["fail ", "refuse "] {
            for (at, _) in script.match_indices(word) {
                let code: String = script[at + word.len()..]
                    .chars()
                    .take_while(|c| c.is_ascii_lowercase() || *c == '-')
                    .collect();
                if code.contains('-') || code == "busy" {
                    codes.insert(code);
                }
            }
        }
    }
    assert!(codes.len() > 12, "{codes:?}");
    for code in codes.iter().filter(|c| *c != "tar-") {
        assert_ne!(sentence(code), unknown, "{code}");
    }
    for code in ["tar-none", "tar-other", "tar-limited"] {
        assert_ne!(sentence(code), unknown, "{code}");
    }
}

#[test]
fn ssh_failures_say_what_to_do() {
    for (said, want) in [
        (
            "@@@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @@@",
            "identity has changed",
        ),
        (
            "ssh: connect to host x port 22: Connection refused",
            "does not accept SSH",
        ),
        (
            "ssh: connect to host x port 22: Connection timed out",
            "does not answer",
        ),
        (
            "root@x: Permission denied (publickey).",
            "did not accept Airgap's key",
        ),
        (
            "ssh: Could not resolve hostname x: Name or service not known",
            "spelling",
        ),
    ] {
        assert!(failure(exit(255), said).contains(want), "{said}");
    }
    assert!(failure(exit(124), "").contains("too long"));
    assert!(failure(exit(3), "@error\tbusy\nPermission denied").contains("still running"));
}
