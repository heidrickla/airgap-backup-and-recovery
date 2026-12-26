use super::*;
use crate::enrolled::Mount;

const ID: &str = "dst-0a1b2c3d";
const AT: &str = "/srv/airgap-destinations/dst-0a1b2c3d";

fn smb() -> MountSource {
    MountSource::Smb {
        address: "nas.example".into(),
        share: "Backups".into(),
    }
}

fn enrolled(path: &str, from: MountSource) -> Enrolled {
    let mut all = Enrolled {
        revision: "1".repeat(32),
        ..Default::default()
    };
    let mount = Mount {
        name: "Office NAS".into(),
        path: path.into(),
        from,
    };
    all.mounts.insert(ID.into(), mount);
    all
}

/// A server with these mounts, where the disk 8:16 has the filesystem 0a1b.
struct Mounts(String);

impl Machine for Mounts {
    fn mounts(&self) -> Result<String, String> {
        Ok(self.0.clone())
    }
    fn known(&self, device: &str) -> Result<Option<String>, String> {
        Ok((device == "8:16").then(|| "E:ID_FS_UUID=0a1b\n".into()))
    }
    fn plugged(&self, _: &str) -> bool {
        unreachable!()
    }
    fn access(&self, _: &str) -> Result<(u32, u32), String> {
        Ok((0, 0o755))
    }
    fn unit(&self, _: &str) -> Result<Option<String>, String> {
        unreachable!()
    }
    fn systemctl(&self, _: &str, _: &str) -> Result<bool, String> {
        unreachable!()
    }
    fn answers(&self, _: &str, _: u16) -> bool {
        unreachable!()
    }
    fn lock(&self) -> Result<crate::operation_lock::OperationLock, String> {
        unreachable!()
    }
}

fn selected(location: &str) -> Selection {
    Selection {
        version: 1,
        id: "a".repeat(64),
        generation: "b".repeat(32),
        config_digest: "c".repeat(64),
        location: location.into(),
        extents: vec![],
    }
}

#[test]
fn a_server_that_connected_nothing_uses_the_backup_disk_as_before() {
    let choices = [
        None,
        Some(selected("/mnt/nas/airgap-store")),
        Some(selected("/var/lib/airgap-working")),
    ];
    for selection in choices {
        let place = Workspace::choose(&Enrolled::default(), selection.as_ref());
        assert_eq!(place, Workspace::standard());
    }
    let place = Workspace::standard();
    assert_eq!(place.restore(), Path::new("/var/backups/vmimages/restore"));
    assert_eq!(
        place.downloads(),
        Path::new("/var/backups/vmimages/airgap-downloads")
    );
    assert_eq!((place.closed, place.reserve().unwrap()), (0o077, 0));
}

#[test]
fn files_go_beside_the_working_store() {
    let store = selected(&format!("{AT}/airgap-store"));
    let nfs = MountSource::Nfs {
        address: "nas.example".into(),
        export: "/backups".into(),
    };
    for (from, closed) in [(smb(), 0o027), (nfs, 0o077)] {
        let place = Workspace::choose(&enrolled(AT, from), Some(&store));
        assert_eq!(place.restore(), Path::new(AT).join("restore"));
        assert_eq!(place.closed, closed);
        assert!(!place.is_standard() && !place.beside_other_data());
        // What is prepared inside a stage follows it. Any other folder has to be private.
        let inside = place.restore().join("native-1");
        assert_eq!(place.rules(&inside).unwrap(), (closed, 0));
        assert_eq!(place.rules(Path::new("/srv/spool")).unwrap(), (0o077, 0));
    }
    // A copy destination does not move them, and neither does a share someone mounted by hand.
    for location in [
        "/var/backups/vmimages/airgap-store.primary",
        "/mnt/nas/airgap-store",
    ] {
        let place = Workspace::choose(&enrolled(AT, smb()), Some(&selected(location)));
        assert!(place.is_standard());
    }
    assert!(Workspace::choose(&enrolled(AT, smb()), None).is_standard());
}

fn disk() -> MountSource {
    MountSource::Disk {
        filesystem: "ext4".into(),
        uuid: "0a1b".into(),
    }
}

/// A disk that the Console connected stays that disk at the standard path too, also while the
/// store is somewhere else.
#[test]
fn a_connected_disk_at_the_standard_path_is_no_plain_folder() {
    let all = enrolled(repository::LOCAL_MOUNT, disk());
    let elsewhere = selected("/mnt/nas/airgap-store");
    for selection in [None, Some(&elsewhere)] {
        let place = Workspace::choose(&all, selection);
        assert_eq!(place.base, Path::new(repository::LOCAL_MOUNT));
        assert_eq!(place.closed, 0o077);
        assert!(!place.is_standard());
        let at = |device: &str| {
            Mounts(format!(
                "90 22 {device} / /var/backups/vmimages rw - ext4 /dev/sdb rw\n"
            ))
        };
        place.check(&at("8:16")).unwrap();
        let other = place.check(&at("8:32")).unwrap_err();
        assert!(other.contains("different"), "{other}");
        let away = place.check(&Mounts(String::new())).unwrap_err();
        assert!(away.starts_with("Office NAS is not connected."), "{away}");
    }
}

#[test]
fn a_working_copy_beside_other_data_keeps_the_reserve_of_that_disk() {
    let all = Enrolled {
        revision: "1".repeat(32),
        ..Default::default()
    };
    let mut place = Workspace::choose(&all, Some(&selected("/var/lib/airgap-working")));
    assert_eq!(place.base, Path::new("/var/lib/airgap-working"));
    assert!(place.beside_other_data());
    place.base = std::env::temp_dir();
    let total = capacity::space_of(&fs::File::open(&place.base).unwrap()).unwrap();
    assert_eq!(place.reserve().unwrap(), capacity::shared_reserve(total.1));
}

#[test]
fn nothing_is_written_under_an_empty_mount_point() {
    let store = selected(&format!("{AT}/airgap-store"));
    let share = Workspace::choose(&enrolled(AT, smb()), Some(&store));
    let line = |at: &str| {
        Mounts(format!(
            "90 22 0:50 / {at} rw - cifs //nas.example/Backups rw\n"
        ))
    };
    share.check(&line(AT)).unwrap();
    let error = share.check(&line("/srv")).unwrap_err();
    assert!(error.starts_with("Office NAS is not connected."), "{error}");

    let disk = Workspace::standard();
    disk.check(&line("/var/backups/vmimages")).unwrap();
    let error = disk.check(&Mounts(String::new())).unwrap_err();
    assert!(error.contains("/var/backups/vmimages"), "{error}");

    let mut copy = share;
    copy.place = Place::Shared;
    copy.base = std::env::temp_dir();
    copy.check(&Mounts(String::new())).unwrap();
    copy.base.push("airgap-no-such-folder");
    let error = copy.check(&Mounts(String::new())).unwrap_err();
    assert!(error.contains("is missing"), "{error}");
}

#[test]
fn a_finished_file_or_folder_never_replaces_another() {
    let root = crate::testdir::TempDir::new("workspace-rename");
    let at = |name: &str| root.join(name);
    for rename in [rename_new, rename_in_steps] {
        fs::write(at("file"), "new").unwrap();
        fs::create_dir(at("folder")).unwrap();
        fs::write(at("folder/inside"), "new").unwrap();
        for taken in ["taken-file", "taken-empty", "taken-full"] {
            let _ = fs::remove_file(at(taken));
        }
        fs::write(at("taken-file"), "old").unwrap();
        fs::create_dir_all(at("taken-empty")).unwrap();
        fs::create_dir_all(at("taken-full/old")).unwrap();
        for source in ["file", "folder"] {
            for target in ["taken-file", "taken-empty", "taken-full"] {
                let error = rename(&at(source), &at(target)).unwrap_err();
                assert_eq!(
                    error.kind(),
                    io::ErrorKind::AlreadyExists,
                    "{source} {target}"
                );
            }
        }
        assert_eq!(fs::read_to_string(at("taken-file")).unwrap(), "old");
        assert!(at("taken-empty").is_dir() && at("taken-full/old").is_dir());

        rename(&at("file"), &at("file-done")).unwrap();
        rename(&at("folder"), &at("folder-done")).unwrap();
        assert!(!at("file").exists() && !at("folder").exists());
        assert_eq!(fs::read_to_string(at("folder-done/inside")).unwrap(), "new");
        fs::remove_file(at("file-done")).unwrap();
        fs::remove_dir_all(at("folder-done")).unwrap();
    }
}
