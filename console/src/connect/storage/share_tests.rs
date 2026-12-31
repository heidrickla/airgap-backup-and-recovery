use super::super::{
    fake::Fake,
    host::{On, Reach},
};
use super::*;
use std::{fs, os::unix::fs::PermissionsExt};

const ID: &str = "dst-0a1b2c3d";

fn attempt(fake: &Fake, protocol: Protocol, share: &str) -> Res<(Mount, Vec<String>)> {
    let password = Zeroizing::new("it's, a #test".to_string());
    use_share(
        fake,
        &mount::exclusive(fake)?,
        &UseShare {
            id: ID,
            name: "Office NAS",
            address: "nas.example",
            protocol,
            share,
            login: Some(Login {
                username: "OFFICE\\backup",
                password: &password,
            }),
            registered: &[],
        },
    )
}

fn clean(fake: &Fake) {
    assert!(fake.units().is_empty());
    assert!(!fake.root.join(format!("etc/airgap/shares.d/{ID}")).exists());
    assert!(
        !fake
            .root
            .join("var/lib/airgap-console/connect-pending.json")
            .exists()
    );
    assert_eq!(fake.mountinfo().lines().count(), 1);
}

#[test]
fn a_share_is_signed_and_its_password_stays_in_the_private_file() {
    let fake = Fake::new("connect-smb");
    let (mount, warnings) = attempt(&fake, Protocol::Smb, "Back ups").unwrap();
    assert!(warnings.is_empty());
    assert_eq!(mount.path, format!("/srv/airgap-destinations/{ID}"));
    let name = format!("srv-airgap\\x2ddestinations-dst\\x2d{}.mount", &ID[4..]);
    assert_eq!(fake.units(), [name.as_str()]);
    let unit = fs::read_to_string(fake.root.join("etc/systemd/system").join(name)).unwrap();
    assert!(unit.contains("What=//nas.example/Back ups\n"), "{unit}");
    for option in [
        "vers=3",
        "sec=ntlmsspi",
        "nosuid",
        "nodev",
        "noexec",
        "nofail",
    ] {
        assert!(unit.contains(option), "{option}: {unit}");
    }
    let file = fs::read_to_string(fake.root.join(format!("etc/airgap/shares.d/{ID}")));
    assert_eq!(
        file.unwrap(),
        "username=backup\npassword=it's, a #test\ndomain=OFFICE\n"
    );
    assert!(!fake.log.borrow().iter().any(|line| line.contains("#test")));
    for line in fake
        .log
        .borrow()
        .iter()
        .filter(|l| l.starts_with("smbclient"))
    {
        assert!(line.contains("--client-protection=sign"), "{line}");
    }
    mount::settle(&fake, ID).unwrap();
    let again = attempt(&fake, Protocol::Smb, "back UPS").unwrap_err();
    assert!(
        again.contains("already one of your destinations"),
        "{again}"
    );
    assert!(!unit.contains("#test"));
    assert!(!serde_json::to_string(&mount).unwrap().contains("#test"));

    mount::remove(&fake, &mount::exclusive(&fake).unwrap(), &mount, &|| Ok(())).unwrap();
    clean(&fake);
}

#[test]
fn an_older_protocol_is_used_only_with_a_warning_and_smb_1_never() {
    let version = (
        1,
        "protocol negotiation failed: NT_STATUS_NOT_SUPPORTED".to_string(),
    );
    let mut fake = Fake::new("connect-old");
    fake.answers.insert("protocol=SMB3".into(), version.clone());
    let (mount, warnings) = attempt(&fake, Protocol::Smb, "Backups").unwrap();
    assert_eq!(warnings, [OLD_SMB]);
    assert!(mount.options.contains("vers=2.1,sec=ntlmsspi"));

    let mut fake = Fake::new("connect-oldest");
    fake.answers.insert("smbclient".into(), version);
    let error = attempt(&fake, Protocol::Smb, "Backups").unwrap_err();
    assert!(error.contains("only offers SMB 1"), "{error}");
    clean(&fake);

    let mut fake = Fake::new("connect-nfs3");
    fake.answers.insert(
        "vers=4".into(),
        (32, "mount.nfs: Protocol not supported".into()),
    );
    let (mount, warnings) = attempt(&fake, Protocol::Nfs, "/export/backups").unwrap();
    assert_eq!(warnings, [OLD_NFS]);
    assert_eq!(mount.options, "vers=3");

    // NFS 4 hides a folder this server may not use, and NFS 3 says why.
    let mut fake = Fake::new("connect-nfs-hidden");
    for (version, said) in [
        ("vers=4", "mount.nfs: No such file or directory"),
        ("vers=3", "mount.nfs: access denied by server"),
    ] {
        fake.answers.insert(version.into(), (32, said.into()));
    }
    let error = attempt(&fake, Protocol::Nfs, "/export/backups").unwrap_err();
    assert!(error.contains("NFS permissions"), "{error}");
}

#[test]
fn each_failure_says_what_to_do_and_leaves_nothing_behind() {
    for (protocol, command, said, expected) in [
        (
            Protocol::Smb,
            "smbclient",
            "session setup failed: NT_STATUS_LOGON_FAILURE",
            "did not accept this user name",
        ),
        (
            Protocol::Smb,
            "smbclient",
            "tree connect failed: NT_STATUS_BAD_NETWORK_NAME",
            "has no share named",
        ),
        (
            Protocol::Smb,
            "smbclient",
            "tree connect failed: NT_STATUS_ACCESS_DENIED",
            "Give it read and write access",
        ),
        (
            Protocol::Smb,
            "smbclient",
            "NT_STATUS_ACCOUNT_LOCKED_OUT",
            "has locked this account",
        ),
        (
            Protocol::Smb,
            "smbclient",
            "NT_STATUS_PASSWORD_EXPIRED",
            "has expired",
        ),
        (
            Protocol::Smb,
            "smbclient",
            "tree: NT_STATUS_SOMETHING_NEW x",
            "(NT_STATUS_SOMETHING_NEW)",
        ),
        (
            Protocol::Smb,
            "mount -t",
            "mount: unknown filesystem type 'cifs'",
            "linux-modules-extra",
        ),
        (
            Protocol::Smb,
            "mount -t",
            "mount error(13): Permission denied",
            "did not let this account",
        ),
        (
            Protocol::Nfs,
            "mount -t",
            "mount.nfs: access denied by server while mounting",
            "NFS permissions",
        ),
        (
            Protocol::Nfs,
            "mount -t",
            "mount.nfs: mounting x failed, reason given by server: No such file or directory",
            "has no NFS folder",
        ),
        (
            Protocol::Nfs,
            "mount -t",
            "mount.nfs: Connection refused",
            "does not answer",
        ),
    ] {
        let mut fake = Fake::new("connect-failures");
        fake.answers.insert(command.into(), (1, said.into()));
        let share = if protocol == Protocol::Smb {
            "Backups"
        } else {
            "/export/backups"
        };
        let error = attempt(&fake, protocol, share).unwrap_err();
        assert!(error.contains(expected), "{said}: {error}");
        clean(&fake);
    }
    for (reach, expected) in [
        (Reach::Unknown, "Check the spelling"),
        (Reach::Refused, "is off or blocked"),
        (Reach::Silent, "switched on"),
    ] {
        let mut fake = Fake::new("connect-reach");
        fake.reach = reach;
        let error = attempt(&fake, Protocol::Smb, "Backups").unwrap_err();
        assert!(error.contains(expected), "{error}");
        assert_eq!(fake.ran("smbclient"), 0);
    }
}

const EXPORT: &str = "/export/backups";
const NOBODY: u32 = 65534;

fn open_top(tag: &str, others: &[(&str, (u32, u32))]) -> Fake {
    let mut fake = Fake::new(tag);
    fake.access = others
        .iter()
        .map(|(at, access)| (at.to_string(), *access))
        .collect();
    fake.access
        .insert(format!("nas.example:{EXPORT}"), (NOBODY, 0o777));
    fake
}

#[test]
fn an_open_share_is_used_through_a_folder_that_only_root_can_change() {
    for access in [(NOBODY, 0o755), (0, 0o777), (0, 0o775)] {
        let mut fake = open_top("connect-open", &[]);
        fake.access.insert(format!("nas.example:{EXPORT}"), access);
        let (mount, warnings) = attempt(&fake, Protocol::Nfs, EXPORT).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(mount.source, "nas.example:/export/backups/airgap");
        assert!(
            fake.mountinfo()
                .contains("nas.example:/export/backups/airgap")
        );
        let made = fake.root.join(format!("run/airgap-mount/{ID}/airgap"));
        // The host may remove read and search bits. Only the owner may write.
        let mode = fs::metadata(made).unwrap().permissions().mode();
        assert_eq!(mode & 0o722, 0o700);
        // A setup that stops now registers what is mounted, not the top folder.
        let kept = fs::read_to_string(
            fake.root
                .join("var/lib/airgap-console/connect-pending.json"),
        );
        assert!(kept.unwrap().contains("/export/backups/airgap"));
        mount::settle(&fake, ID).unwrap();
        let again = attempt(&fake, Protocol::Nfs, EXPORT).unwrap_err();
        assert!(again.contains("already one of your"), "{again}");
    }
    // A share that only root can change stays as it is.
    let fake = Fake::new("connect-closed");
    let (mount, _) = attempt(&fake, Protocol::Nfs, EXPORT).unwrap();
    assert_eq!(mount.source, "nas.example:/export/backups");
}

#[test]
fn a_share_that_restores_would_refuse_is_refused_at_setup() {
    let own = "nas.example:/export/backups/airgap";
    let squashed = open_top("connect-squash", &[(own, (NOBODY, 0o755))]);
    let error = attempt(&squashed, Protocol::Nfs, EXPORT).unwrap_err();
    assert!(error.contains("no_root_squash"), "{error}");
    assert!(
        !squashed
            .root
            .join(format!("run/airgap-mount/{ID}/airgap"))
            .exists()
    );
    clean(&squashed);

    // NFS 4 can show every owner as nobody when the names of the two servers do not match.
    let names = open_top(
        "connect-names",
        &[(&format!("{own} vers=4"), (NOBODY, 0o755))],
    );
    let (mount, warnings) = attempt(&names, Protocol::Nfs, EXPORT).unwrap();
    assert_eq!(
        (mount.source.as_str(), mount.options.as_str()),
        (own, "vers=3")
    );
    assert_eq!(warnings, [OLD_NFS]);
    let mut names = open_top("connect-names-only", &[(own, (NOBODY, 0o755))]);
    names.answers.insert(
        "vers=3".into(),
        (32, "mount.nfs: access denied by server".into()),
    );
    let error = attempt(&names, Protocol::Nfs, EXPORT).unwrap_err();
    assert!(error.contains("no_root_squash"), "{error}");

    let taken = open_top("connect-taken", &[(own, (1000, 0o755))]);
    let folder = taken.root.join(format!("run/airgap-mount/{ID}/airgap"));
    fs::create_dir_all(&folder).unwrap();
    let error = attempt(&taken, Protocol::Nfs, EXPORT).unwrap_err();
    assert!(
        error.contains("already has a folder named airgap"),
        "{error}"
    );
    assert!(folder.exists());

    let mut top_only = open_top("connect-top-only", &[]);
    top_only.answers.insert(
        format!("{own} "),
        (32, "mount.nfs: access denied by server".into()),
    );
    let error = attempt(&top_only, Protocol::Nfs, EXPORT).unwrap_err();
    assert!(error.contains("chown root"), "{error}");
    clean(&top_only);

    // Somebody swaps the folder between the test and the mount for good.
    let place = format!("/srv/airgap-destinations/{ID}");
    let swapped = open_top("connect-swapped", &[(&place, (1000, 0o755))]);
    let error = attempt(&swapped, Protocol::Nfs, EXPORT).unwrap_err();
    assert!(error.contains("another folder in its place"), "{error}");
    clean(&swapped);
}

#[test]
fn storage_that_cannot_hold_backups_is_explained() {
    let password = Zeroizing::new("x".to_string());
    for (protocol, step, code, expected) in [
        (Protocol::Nfs, Step::Create, libc::EACCES, "no_root_squash"),
        (Protocol::Smb, Step::Create, libc::EACCES, "not write to it"),
        (Protocol::Nfs, Step::Create, libc::EROFS, "read-only"),
        (Protocol::Smb, Step::Write, libc::ENOSPC, "is full"),
        (Protocol::Smb, Step::Link, libc::EOPNOTSUPP, "hard links"),
    ] {
        let request = UseShare {
            id: ID,
            name: "x",
            address: "nas",
            protocol,
            share: "Backups",
            login: Some(Login {
                username: "x",
                password: &password,
            }),
            registered: &[],
        };
        let failure = crate::probe::Failure {
            step,
            code: Some(code),
            message: "said".into(),
        };
        let text = storage_failure(Problem::Probe(failure), &request);
        assert!(text.contains(expected), "{text}");
    }
}

#[test]
fn typed_text_cannot_become_an_option_or_another_path() {
    for address in [
        "",
        "-oProxy",
        "nas/x",
        "nas share",
        "a..b",
        "1.2.3",
        "1.2.3.999",
        "nas,x",
        "[::1]",
    ] {
        assert!(check_address(address).is_err(), "{address}");
    }
    for address in ["nas", "NAS_1.local", "192.168.1.20"] {
        check_address(address).unwrap();
    }
    for share in ["", "a/b", "..", "a,b", "a\nb", " a", "a\"b"] {
        assert!(check_share(share).is_err(), "{share}");
    }
    for path in ["", "export", "/a/../b", "/a\nb", "/a\\", "/a "] {
        assert!(check_export(path).is_err(), "{path}");
    }
    let fake = Fake::new("connect-typed");
    assert!(attempt(&fake, Protocol::Smb, "a,b").is_err());
    assert!(attempt(&fake, Protocol::Nfs, "export").is_err());
    assert!(fake.log.borrow().is_empty());
    let good = Zeroizing::new("x".to_string());
    for (username, password) in [
        ("", "x"),
        ("a\nb", "x"),
        ("a", ""),
        ("a", "x\ny"),
        ("a", " x"),
    ] {
        let password = Zeroizing::new(password.to_string());
        assert!(
            Login {
                username,
                password: &password
            }
            .check()
            .is_err()
        );
    }
    Login {
        username: "a@b",
        password: &good,
    }
    .check()
    .unwrap();
}

#[test]
fn lists_keep_the_folders_a_person_can_choose() {
    let smb = smb_shares(
        "Disk|Backups|For servers\nDisk|C$|Default\nIPC|IPC$|IPC\nPrinter|hp|\nDisk|My Files|\n",
    );
    assert_eq!(
        smb.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        ["Backups", "My Files"]
    );
    let nfs = nfs_exports("/export/backups 10.0.0.0/24,192.168.1.2\n/export/my files *\n/open\n");
    assert_eq!(
        nfs.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        ["/export/backups", "/export/my files", "/open"]
    );
}

/// The power fails before every change in turn, and the next run starts clean.
#[test]
fn every_interrupted_share_can_be_repeated() {
    for (protocol, share) in [
        (Protocol::Smb, "Backups"),
        (Protocol::Nfs, "/export"),
        (Protocol::Nfs, EXPORT),
    ] {
        let mut points = 0;
        for power in 0..100 {
            let fake = open_top("connect-share-power", &[]);
            fake.power.set(power);
            if attempt(&fake, protocol, share).is_ok() {
                break;
            }
            points += 1;
            fake.power.set(usize::MAX);
            assert_eq!(
                mount::recover(&fake, &mount::exclusive(&fake).unwrap(), &[]).unwrap(),
                None
            );
            clean(&fake);
            let (mount, _) = attempt(&fake, protocol, share)
                .unwrap_or_else(|e| panic!("after {power} changes: {e}"));
            mount::remove(&fake, &mount::exclusive(&fake).unwrap(), &mount, &|| Ok(())).unwrap();
            clean(&fake);
        }
        assert!(points >= 7, "only {points} points were tried");
    }
}

#[test]
fn a_destination_that_was_away_at_the_start_is_mounted_again() {
    let mut fake = Fake::new("connect-again");
    let (mount, _) = attempt(&fake, Protocol::Nfs, "/export").unwrap();
    // The unit this setup wrote is the one that the shared code looks for.
    let saved = super::super::flow::entry(&mount).unwrap();
    let again = |fake: &Fake| reconnect::destination(&On(fake), ID, &saved);
    again(&fake).unwrap();
    assert_eq!(fake.ran("systemctl start"), 1);

    let away = "22 1 8:2 / / rw - ext4 /dev/sda2 rw\n";
    fs::write(fake.root.join("proc/self/mountinfo"), away).unwrap();
    again(&fake).unwrap();
    assert!(fake.mountinfo().contains("nas.example:/export"));

    fs::write(fake.root.join("proc/self/mountinfo"), away).unwrap();
    fake.reach = Reach::Silent;
    let started = fake.ran("systemctl start");
    let error = again(&fake).unwrap_err();
    assert!(error.contains("Office NAS is not connected"), "{error}");
    assert_eq!(fake.ran("systemctl start"), started);
}
