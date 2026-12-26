use super::*;
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
};

const ID: &str = "dst-0a1b2c3d";
const AT: &str = "/srv/airgap-destinations/dst-0a1b2c3d";
const LINE: &str =
    "90 22 0:50 / /srv/airgap-destinations/dst-0a1b2c3d rw - nfs4 nas.example:/back\\040ups rw\n";

/// A server whose units mount what `mounts` says when they start.
struct Fake {
    mounted: RefCell<String>,
    mounts: String,
    /// Mounted by someone else while this one waits for the lock.
    meanwhile: Option<String>,
    unit: Option<String>,
    /// systemd forgot that the unit failed before.
    reset: Cell<bool>,
    starts: Cell<usize>,
    waits: Cell<usize>,
    asked: Cell<usize>,
    works: bool,
    answers: bool,
    /// The number of the disk that has the saved UUID.
    device: &'static str,
    /// The disk with the saved UUID is connected.
    plugged: bool,
    /// The owner and mode of the mounted folder.
    access: (u32, u32),
}

impl Fake {
    fn away() -> Self {
        Self {
            mounted: RefCell::default(),
            mounts: LINE.into(),
            meanwhile: None,
            unit: Some(format!("{MARK}{ID}\n[Mount]\n")),
            reset: Cell::new(false),
            starts: Cell::new(0),
            waits: Cell::new(0),
            asked: Cell::new(0),
            works: true,
            answers: true,
            device: "8:16",
            plugged: true,
            access: (0, 0o755),
        }
    }

    fn mounted() -> Self {
        let fake = Self::away();
        fake.mounted.replace(LINE.into());
        fake
    }
}

impl Machine for Fake {
    fn mounts(&self) -> Res<String> {
        Ok(self.mounted.borrow().clone())
    }

    fn unit(&self, path: &str) -> Res<Option<String>> {
        assert_eq!(
            path,
            "/etc/systemd/system/srv-airgap\\x2ddestinations-dst\\x2d0a1b2c3d.mount"
        );
        Ok(self.unit.clone())
    }

    fn systemctl(&self, verb: &str, unit: &str) -> Res<bool> {
        assert_eq!(unit, "srv-airgap\\x2ddestinations-dst\\x2d0a1b2c3d.mount");
        if verb == "start" {
            assert!(
                self.reset.get(),
                "a unit that failed often refuses to start"
            );
            self.starts.set(self.starts.get() + 1);
            if self.works {
                self.mounted.replace(self.mounts.clone());
            }
            return Ok(self.works);
        }
        assert_eq!(verb, "reset-failed");
        self.reset.set(true);
        Ok(true)
    }

    fn known(&self, device: &str) -> Res<Option<String>> {
        // The other disk was never read by the device manager.
        Ok(match device {
            "8:99" => None,
            d if d == self.device => {
                Some("S:disk/by-uuid/0a1b\nE:ID_FS_TYPE=ext4\nE:ID_FS_UUID=0a1b\n".into())
            }
            _ => Some("E:ID_FS_UUID=0a1b2c\nE:ID_FS_UUID_ENC=0a1b\n".into()),
        })
    }

    fn plugged(&self, uuid: &str) -> bool {
        assert_eq!(uuid, "0a1b");
        self.plugged
    }

    fn access(&self, path: &str) -> Res<(u32, u32)> {
        assert_eq!(path, AT);
        Ok(self.access)
    }

    fn answers(&self, address: &str, port: u16) -> bool {
        assert_eq!((address, port), ("nas.example", NFS_PORT));
        self.asked.set(self.asked.get() + 1);
        self.answers
    }

    fn lock(&self) -> Res<OperationLock> {
        self.waits.set(self.waits.get() + 1);
        if let Some(line) = &self.meanwhile {
            self.mounted.replace(line.clone());
        }
        fs::File::open("/dev/null")
            .map(OperationLock::of)
            .map_err(|e| e.to_string())
    }
}

fn nas() -> Saved {
    Saved {
        name: "Office NAS".into(),
        path: AT.into(),
        from: MountSource::Nfs {
            address: "nas.example".into(),
            export: "/back ups".into(),
        },
    }
}

fn enrolled(saved: Saved) -> Enrolled {
    let mut all = Enrolled::default();
    all.mounts.insert(ID.into(), saved);
    all
}

fn selected(location: &str) -> Selection {
    Selection {
        version: 1,
        id: "a".repeat(64),
        generation: "b".repeat(32),
        config_digest: "c".repeat(64),
        location: PathBuf::from(location),
        extents: vec![],
    }
}

#[test]
fn a_nas_that_started_after_the_server_is_mounted_before_its_first_use() {
    let fake = Fake::away();
    let store = selected(&format!("{AT}/airgap-store"));
    store_on(&fake, &enrolled(nas()), Some(&store)).unwrap();
    assert_eq!(fake.starts.get(), 1);
    store_on(&fake, &enrolled(nas()), Some(&store)).unwrap();
    assert_eq!(fake.starts.get(), 1);
    // Someone who sets up another destination now does not hold up a backup to this one.
    assert_eq!(fake.waits.get(), 1);
}

#[test]
fn a_server_without_a_destination_of_the_console_is_left_alone() {
    let fake = Fake::away();
    store_on(&fake, &Enrolled::default(), None).unwrap();
    // Neither is one whose store is somewhere else.
    for location in [
        "/mnt/nas/airgap-store",
        "/srv/airgap-destinations/dst-0a1b2c3",
    ] {
        store_on(&fake, &enrolled(nas()), Some(&selected(location))).unwrap();
    }
    store_on(&fake, &enrolled(nas()), None).unwrap();
    assert_eq!(fake.starts.get(), 0);
}

#[test]
fn the_first_disk_holds_the_store_without_a_selection() {
    let mut disk = nas();
    disk.path = repository::LOCAL_MOUNT.into();
    let all = enrolled(disk);
    assert_eq!(working(&all, None).unwrap().0, ID);
}

#[test]
fn a_nas_that_is_still_away_is_named_and_nothing_waits_for_it() {
    for fake in [Fake::away(), Fake::mounted()] {
        let fake = Fake {
            answers: false,
            ..fake
        };
        let error = destination(&fake, ID, &nas()).unwrap_err();
        assert!(
            error.starts_with("Office NAS is not connected: nas.example does not answer."),
            "{error}"
        );
        assert_eq!(fake.starts.get(), 0);
    }
}

#[test]
fn a_server_that_is_off_is_not_asked_again_at_once() {
    let mut off = Fake {
        answers: false,
        ..Fake::away()
    };
    let mut asked = Silent::new();
    let error = awake_on(&off, &mut asked, "nas.example", NFS_PORT).unwrap_err();
    assert!(error.starts_with("nas.example does not answer."), "{error}");
    off.answers = true;
    assert!(awake_on(&off, &mut asked, "nas.example", NFS_PORT).is_err());
    for at in asked.values_mut() {
        *at -= SILENT;
    }
    awake_on(&off, &mut asked, "nas.example", NFS_PORT).unwrap();
    awake_on(&off, &mut asked, "nas.example", NFS_PORT).unwrap();
    // One that answers is asked each time, so the page notices when it goes away.
    off.answers = false;
    assert!(awake_on(&off, &mut asked, "nas.example", NFS_PORT).is_err());
}

#[test]
fn a_share_that_does_not_mount_is_reported() {
    let fake = Fake {
        works: false,
        ..Fake::away()
    };
    let error = destination(&fake, ID, &nas()).unwrap_err();
    assert!(error.starts_with("Office NAS is not connected."), "{error}");
}

#[test]
fn only_the_unit_of_this_destination_is_started() {
    for unit in [
        None,
        Some("[Mount]\n".to_string()),
        Some(format!("{MARK}dst-ffffffff\n")),
    ] {
        let fake = Fake {
            unit,
            ..Fake::away()
        };
        let error = destination(&fake, ID, &nas()).unwrap_err();
        assert!(error.contains("lost its mount unit"), "{error}");
        assert_eq!(fake.starts.get(), 0);
    }
}

#[test]
fn two_backups_that_wait_for_one_nas_mount_it_once() {
    let fake = Fake {
        meanwhile: Some(LINE.into()),
        ..Fake::away()
    };
    destination(&fake, ID, &nas()).unwrap();
    assert_eq!(fake.starts.get(), 0);
}

#[test]
fn other_or_read_only_storage_in_its_place_is_refused() {
    for line in [
        LINE.replace("nas.example", "other.example"),
        LINE.replace(" rw\n", " ro\n"),
        LINE.replace(" rw - ", " ro - "),
    ] {
        let fake = Fake {
            mounts: line,
            ..Fake::away()
        };
        let error = destination(&fake, ID, &nas()).unwrap_err();
        assert!(error.contains("different or read-only"), "{error}");
    }
}

#[test]
fn a_disk_is_known_by_the_filesystem_that_is_mounted() {
    let mut disk = nas();
    disk.from = MountSource::Disk {
        filesystem: "ext4".into(),
        uuid: "0a1b".into(),
    };
    let line = |device: &str| format!("90 22 {device} / {AT} rw - ext4 /dev/sdb rw\n");
    let with = |device: &str| Fake {
        mounts: line(device),
        // Nothing on the network is asked for a disk.
        answers: false,
        ..Fake::away()
    };
    destination(&with("8:16"), ID, &disk).unwrap();
    // Another disk, one that nobody knows, and the right one without write access.
    let read_only = Fake {
        mounts: line("8:16").replace(" rw\n", " ro\n"),
        ..with("8:16")
    };
    for fake in [with("8:32"), with("8:99"), read_only] {
        let error = destination(&fake, ID, &disk).unwrap_err();
        assert!(error.contains("different or read-only"), "{error}");
        // It is refused just the same when it was mounted before.
        assert!(destination(&fake, ID, &disk).is_err());
        assert_eq!(fake.starts.get(), 1);
    }
}

#[test]
fn a_volume_that_extends_the_store_is_mounted_too_and_an_unrelated_one_may_stay_away() {
    let mut store = selected("/mnt/nas/airgap-store");
    store.version = 2;
    store.extents = vec![repository::capacity::Extent {
        id: "d".repeat(64),
        generation: "e".repeat(32),
        enabled: true,
        reserve_gib: 15,
    }];
    let fake = Fake::away();
    store_on(&fake, &enrolled(nas()), Some(&store)).unwrap();
    assert_eq!(fake.starts.get(), 1);
    let gone = Fake {
        answers: false,
        ..Fake::away()
    };
    store_on(&gone, &enrolled(nas()), Some(&store)).unwrap();
}

#[test]
fn warnings_call_the_storage_by_its_name_in_the_console() {
    let mut all = Enrolled::default();
    let store = Path::new(AT).join("airgap-store/one");
    let plain = format!("store disk {AT}/airgap-store/one");
    assert_eq!(named(&all, &store), plain);
    let nas = Saved {
        name: "Office NAS".into(),
        path: AT.into(),
        from: MountSource::Nfs {
            address: "nas.example".into(),
            export: "/backups".into(),
        },
    };
    all.mounts.insert(ID.into(), nas);
    assert_eq!(named(&all, &store), "backup storage Office NAS");
    // A folder beside the share's is not on it.
    let other = named(&all, Path::new("/srv/airgap-destinations/dst-0a1b2c3d4/x"));
    assert!(other.starts_with("store disk "));
}

#[test]
fn storage_that_restores_would_refuse_takes_no_backups_either() {
    for (access, fine) in [
        ((0, 0o755), true),
        ((0, 0o750), true),
        ((1000, 0o755), false),
        ((0, 0o777), false),
        ((0, 0o775), false),
    ] {
        let fake = Fake {
            access,
            ..Fake::away()
        };
        let found = destination(&fake, ID, &nas());
        assert_eq!(found.is_ok(), fine, "{access:?}");
        if let Err(error) = found {
            assert!(error.contains("another folder in its place"), "{error}");
        }
    }
}

#[test]
fn a_disk_that_is_not_there_is_named_at_once() {
    let mut disk = nas();
    disk.name = "Backup disk".into();
    disk.from = MountSource::Disk {
        filesystem: "ext4".into(),
        uuid: "0a1b".into(),
    };
    // Also while its mount is still being taken down.
    for fake in [Fake::away(), Fake::mounted()] {
        let fake = Fake {
            plugged: false,
            ..fake
        };
        let error = destination(&fake, ID, &disk).unwrap_err();
        assert!(
            error.starts_with("Backup disk is not connected. Check that the disk is plugged in"),
            "{error}"
        );
        assert_eq!((fake.starts.get(), fake.waits.get()), (0, 0));
    }
}

#[test]
fn a_disk_is_there_while_the_device_manager_has_a_record_of_it() {
    let records = crate::testdir::TempDir::new("reconnect-plugged");
    let write = |name: &str, uuid: &str| {
        let text = format!("S:disk/by-uuid/{uuid}\nE:ID_FS_UUID={uuid}\nE:ID_FS_TYPE=ext4\n");
        fs::write(records.join(name), text).unwrap();
    };
    write("b8:32", "0a1b2c");
    // Not a disk.
    write("n3", "0a1b");
    assert!(!plugged(&records, "0a1b"));
    write("b8:16", "0a1b");
    assert!(plugged(&records, "0a1b"));
    assert!(plugged(&records.join("none"), "0a1b"), "nobody can tell");
}

#[test]
fn a_place_for_copies_that_came_back_is_mounted_again() {
    let fake = Fake::away();
    let all = enrolled(nas());
    // The working store is not this one's business.
    let store = selected(&format!("{AT}/airgap-store"));
    rest_on(&fake, &all, Some(&store)).unwrap();
    assert_eq!(fake.starts.get(), 0);
    let elsewhere = selected("/mnt/nas/airgap-store");
    rest_on(&fake, &all, Some(&elsewhere)).unwrap();
    assert_eq!(fake.starts.get(), 1);
    // Once it is there the inventory does not wait for its server.
    let there = Fake {
        answers: false,
        ..Fake::mounted()
    };
    rest_on(&there, &all, Some(&elsewhere)).unwrap();
    assert_eq!(there.asked.get(), 0);
    // One that is still away is no error, and one that is being removed stays unmounted.
    let away = Fake {
        answers: false,
        ..Fake::away()
    };
    rest_on(&away, &all, Some(&elsewhere)).unwrap();
    let mut leaving = all;
    leaving.removing.insert(ID.into());
    let fake = Fake::away();
    rest_on(&fake, &leaving, Some(&elsewhere)).unwrap();
    assert_eq!(fake.starts.get(), 0);
}
