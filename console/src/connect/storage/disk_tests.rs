use super::super::fake::{Fake, SIZE};
use super::*;
use serde_json::json;

const ID: &str = "dst-0a1b2c3d";

#[test]
fn a_detached_recovery_filesystem_cannot_be_added_or_formatted() {
    let fake = server();
    fake.format("/dev/sdb", "ext4", "recovery");
    assert!(only(&fake).can_use);
    fs::create_dir_all(fake.root.join("etc")).unwrap();
    fs::write(
        fake.root.join("etc/fstab"),
        "UUID=recovery /srv/airgap-scratch ext4 nofail\n",
    )
    .unwrap();
    let disk = only(&fake);
    assert_eq!(disk.state, State::InUse);
    assert!(!disk.can_use && !disk.can_format);
    assert!(disk.reason.contains("instant VM recovery"));
}

fn request<'a>(identity: &'a str, format: bool, registered: &'a [String]) -> UseDisk<'a> {
    UseDisk {
        id: ID,
        name: "USB disk",
        device: "/dev/sdb",
        identity,
        format,
        confirm: "FORMAT sdb",
        registered,
    }
}

fn use_disk(fake: &Fake, request: &UseDisk) -> Res<Mount> {
    super::use_disk(fake, &mount::exclusive(fake)?, request)
}

fn remove(fake: &Fake, mount: &Mount) -> Res<()> {
    mount::remove(fake, &mount::exclusive(fake)?, mount, &|| Ok(()))
}

fn recover(fake: &Fake) -> Option<Mount> {
    mount::recover(fake, &mount::exclusive(fake).unwrap(), &[]).unwrap()
}

fn server() -> Fake {
    let mut fake = Fake::new("connect-disk");
    fake.disk("sdb", 16);
    fake
}

fn only(fake: &Fake) -> Disk {
    let rows = list(fake).unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    rows.into_iter().next().unwrap()
}

fn hardware() -> String {
    format!("ata-TEST_sdb@{SIZE}#-16")
}

fn filesystem(uuid: &str) -> String {
    format!("uuid-{uuid}@{SIZE}#-16")
}

#[test]
fn a_blank_disk_can_be_formatted_and_is_known_by_its_hardware() {
    let disk = only(&server());
    assert_eq!((disk.state, disk.can_format), (State::Empty, true));
    assert_eq!(disk.identity, hardware());
}

/// Everything that makes a disk someone else's. None may be offered or formatted.
#[test]
fn a_disk_with_anything_on_it_is_never_offered_for_formatting() {
    let mut cases: Vec<(&str, Fake, State)> = Vec::new();

    for kind in [
        "ext4",
        "vfat",
        "LVM2_member",
        "zfs_member",
        "crypto_LUKS",
        "gpt",
    ] {
        let fake = server();
        fake.format("/dev/sdb", kind, "1111-2222");
        cases.push((kind, fake, State::HasData));
    }
    let fake = server();
    fs::OpenOptions::new()
        .write(true)
        .open(fake.root.join("dev/sdb"))
        .unwrap()
        .write_all_at(b"x", SIZE / 256 * 100)
        .unwrap();
    cases.push(("unrecognized bytes", fake, State::HasData));

    let mut fake = server();
    fake.disks[0]["children"] = json!([{"kname": "sdb1", "path": "/dev/sdb1", "type": "part",
        "size": SIZE / 2, "ro": false, "maj:min": "8:17"}]);
    fs::File::create(fake.root.join("dev/sdb1"))
        .unwrap()
        .set_len(SIZE / 2)
        .unwrap();
    cases.push(("an empty partition", fake, State::HasData));

    let fake = server();
    fs::create_dir_all(fake.root.join("sys/class/block/sdb/holders/dm-0")).unwrap();
    cases.push(("a holder", fake, State::InUse));

    let fake = server();
    fs::write(
        fake.root.join("proc/swaps"),
        "Filename Type Size Used Priority\n/dev/sdb partition 1 0 -2\n",
    )
    .unwrap();
    cases.push(("swap", fake, State::InUse));

    let fake = server();
    fs::write(
        fake.root.join("proc/self/mountinfo"),
        "30 1 8:16 / /mnt/x rw - ext4 /dev/sdb rw\n",
    )
    .unwrap();
    cases.push(("a mount", fake, State::InUse));

    let mut fake = server();
    fake.holders.insert("8:16".into(), "qemu-system-x86".into());
    cases.push(("a program", fake, State::InUse));

    let mut fake = server();
    fake.disks[0]["ro"] = json!("1");
    cases.push(("a write lock", fake, State::InUse));

    for (what, fake, state) in cases {
        let disk = only(&fake);
        assert_eq!((disk.state, disk.can_format), (state, false), "{what}");
        assert!(disk.reason.ends_with('.'), "{what}: {}", disk.reason);
        let error = use_disk(&fake, &request(&hardware(), true, &[])).unwrap_err();
        assert!(!error.is_empty());
        assert_eq!(fake.ran("mkfs"), 0, "{what}");
        assert!(fake.units().is_empty(), "{what}");
    }
}

#[test]
fn other_devices_and_ambiguous_disks_are_left_alone() {
    let mut fake = Fake::new("connect-other");
    for name in [
        "zram0",
        "loop0",
        "zd0",
        "dm-0",
        "rbd0",
        "nbd0",
        "mmcblk0boot0",
    ] {
        fake.disk(name, 99);
    }
    assert!(list(&fake).unwrap().is_empty());

    let mut fake = server();
    fake.disk("sdc", 32);
    fs::remove_file(fake.root.join("dev/disk/by-id/ata-TEST_sdc")).unwrap();
    // Without a serial number or a place, nothing tells the disk apart later.
    let rows = list(&fake).unwrap();
    assert!(rows[0].can_format && !rows[1].can_format, "{rows:?}");
    let error = use_disk(&fake, &request("", true, &[])).unwrap_err();
    assert!(error.contains("no longer there"), "{error}");

    let mut fake = Fake::new("connect-twins");
    for (name, minor) in [("sdb", 16), ("sdc", 32)] {
        fake.disk(name, minor);
        fake.format(&format!("/dev/{name}"), "ext4", "same");
    }
    let ambiguous = |fake: &Fake| {
        let rows = list(fake).unwrap();
        rows.iter()
            .all(|row| !row.can_use && row.reason.contains("same identity"))
    };
    assert!(ambiguous(&fake));
    // The mount goes by the filesystem alone, so a copy on a larger disk is no better.
    fake.disks[1]["size"] = json!(SIZE * 2);
    assert!(ambiguous(&fake));

    // Neither is one that this server already uses in some other way.
    let mut fake = server();
    fake.format("/dev/sdb", "ext4", "same");
    assert!(only(&fake).can_use);
    fake.disks.push(
        json!({"kname": "dm-0", "path": "/dev/mapper/copy", "type": "lvm",
        "size": SIZE, "model": null, "ro": false, "maj:min": "253:0", "uuid": "same"}),
    );
    assert!(ambiguous(&fake));
}

/// Before every single step in turn, another blank disk of the same size takes the port and the
/// name of the chosen one. It must stay blank and unmounted.
#[test]
fn a_disk_that_takes_the_name_of_the_chosen_one_is_never_written() {
    let mut points = 0;
    for step in 0.. {
        assert!(step < 200, "it never succeeds");
        let fake = server();
        fake.port_only("sdb");
        let shown = only(&fake);
        assert!(shown.can_format);
        fake.swap.set(step);
        let result = use_disk(&fake, &request(&shown.identity, true, &[]));
        if !fake.root.join("dev/sdb-gone").exists() {
            result.unwrap();
            break;
        }
        points += 1;
        assert!(
            !fake.content.borrow().contains_key("/dev/sdb"),
            "formatted at step {step}"
        );
        assert!(
            !fake.mountinfo().contains("8:240"),
            "mounted at step {step}"
        );
        // What the person sees now is a disk that was never confirmed.
        let now = only(&fake);
        assert_ne!(now.identity, shown.identity);
    }
    assert!(points > 15, "only {points} points were tried");
}

#[test]
fn a_disk_with_the_number_of_another_is_not_the_chosen_one() {
    let mut fake = server();
    let shown = only(&fake);
    // The name led to one disk when it was opened and to another when the disks were read.
    fake.disks[0]["maj:min"] = json!("8:99");
    let error = use_disk(&fake, &request(&shown.identity, true, &[])).unwrap_err();
    assert_eq!(error, GONE);
    fake.format("/dev/sdb", "ext4", "aaaa-bbbb");
    let error = use_disk(&fake, &request(&filesystem("aaaa-bbbb"), false, &[])).unwrap_err();
    assert_eq!(error, GONE);
    assert_eq!(fake.ran("mkfs") + fake.ran("mount"), 0);
}

#[test]
fn data_that_appears_after_the_disk_was_read_stops_the_format() {
    for what in ["ext4", "bytes"] {
        let mut fake = server();
        // Only the disk that is open shows it.
        if what == "ext4" {
            let open = format!(
                "wipefs --no-act --parsable /proc/{}/fd/",
                std::process::id()
            );
            fake.answers.insert(open, (0, "0x438,1111,,ext4\n".into()));
        } else {
            fake.late_bytes = true;
        }
        let error = use_disk(&fake, &request(&hardware(), true, &[])).unwrap_err();
        assert_eq!(error, GONE, "{what}");
        assert_eq!(fake.ran("mkfs"), 0, "{what}");
    }
}

/// Traces of an unfinished format open a disk only while it is certainly the same one.
#[test]
fn a_disk_in_the_place_of_a_half_formatted_one_is_not_formatted_again() {
    let half = |port_only: bool| {
        let mut fake = server();
        if port_only {
            fake.port_only("sdb");
        }
        fake.half_format = true;
        let shown = only(&fake).identity;
        assert!(use_disk(&fake, &request(&shown, true, &[])).is_err());
        assert!(only(&fake).can_format);
        fake
    };
    let fake = half(true);
    fake.replace();
    fake.fill();
    let other = only(&fake);
    assert_eq!((other.state, other.can_format), (State::HasData, false));

    // After a restart only a serial number of its own says that it is the same disk.
    for (port_only, again) in [(true, false), (false, true)] {
        let fake = half(port_only);
        let boot = fake.root.join("proc/sys/kernel/random");
        fs::create_dir_all(&boot).unwrap();
        fs::write(boot.join("boot_id"), "0a1b2c3d-0000\n").unwrap();
        assert_eq!(only(&fake).can_format, again, "{port_only}");
    }

    // Kernels that do not count disks: the port alone is no proof.
    let mut fake = server();
    fake.port_only("sdb");
    fs::remove_file(fake.root.join("sys/class/block/sdb/diskseq")).unwrap();
    fake.half_format = true;
    let shown = only(&fake).identity;
    assert!(use_disk(&fake, &request(&shown, true, &[])).is_err());
    assert_eq!(fake.ran("mkfs"), 1);
    assert!(!only(&fake).can_format);
}

#[test]
fn only_a_serial_number_of_the_disk_itself_proves_an_unfinished_format() {
    for (link, own) in [
        ("wwn-0x5000c500a1b2c3d4", true),
        ("nvme-Samsung_SSD_980_S64DNX0", true),
        ("scsi-SATA_WDC_WD40EFRX_WD-WCC7K0", true),
        ("virtio-backup01", true),
        ("usb-JMicron_Generic_DISK00_0123456789ABCDEF-0:0", false),
        ("scsi-0QEMU_QEMU_HARDDISK_drive-scsi1", false),
        ("virtio-pci-0000:00:05.0", false),
        ("pci-0000:00:17.0-ata-2", false),
    ] {
        assert_eq!(own_serial(link), own, "{link}");
    }
}

#[test]
fn formatting_needs_the_typed_words_for_this_very_disk() {
    let fake = server();
    let mut wrong = request("", true, &[]);
    let identity = hardware();
    wrong.identity = &identity;
    wrong.confirm = "FORMAT sdc";
    let error = use_disk(&fake, &wrong).unwrap_err();
    assert_eq!(error, "Type FORMAT sdb to format this disk.");
    wrong.confirm = "FORMAT sdb";
    // Another disk took over the name the person chose.
    wrong.device = "/dev/sdc";
    assert!(use_disk(&fake, &wrong).is_err());
    wrong.device = "/dev/sdb";
    wrong.identity = "ata-TEST_sdb@1#-16";
    wrong.confirm = "FORMAT sdb";
    assert!(use_disk(&fake, &wrong).is_err());
    assert_eq!(fake.ran("mkfs"), 0);
}

#[test]
fn a_filesystem_is_mounted_as_it_is() {
    let fake = server();
    fake.format("/dev/sdb", "ext4", "aaaa-bbbb");
    let disk = only(&fake);
    assert_eq!((disk.can_use, disk.can_format), (true, false));
    let mount = use_disk(&fake, &request(&disk.identity, false, &[])).unwrap();
    assert_eq!(fake.ran("mkfs"), 0);
    // The first disk takes the standard path.
    assert_eq!(mount.path, "/var/backups/vmimages");
    let unit = fs::read_to_string(
        fake.root
            .join("etc/systemd/system/var-backups-vmimages.mount"),
    )
    .unwrap();
    for line in [
        "What=/dev/disk/by-uuid/aaaa-bbbb",
        "Options=nofail,nodev,nosuid,noexec",
    ] {
        assert!(unit.lines().any(|l| l == line), "{unit}");
    }
    // The next one gets a place of its own, and this one is taken.
    assert_eq!(only(&fake).state, State::InUse);
    assert_eq!(
        Mount::place(&fake, "dst-00000002", Kind::Ext4).unwrap(),
        "/srv/airgap-destinations/dst-00000002"
    );
}

/// The power fails before every single change in turn. The next run must finish the job
/// without formatting a disk that holds a filesystem, and leave nothing extra behind.
#[test]
fn every_interrupted_format_can_be_repeated() {
    let mut points = 0;
    for power in 0.. {
        assert!(power < 200, "it never succeeds");
        let fake = server();
        fake.power.set(power);
        let identity = hardware();
        let first = use_disk(&fake, &request(&identity, true, &[]));
        if first.is_ok() {
            break;
        }
        points += 1;
        fake.power.set(usize::MAX);
        assert_eq!(recover(&fake), None);
        let disk = only(&fake);
        let again = use_disk(&fake, &request(&disk.identity, disk.can_format, &[]));
        let mount = again.unwrap_or_else(|e| panic!("after {power} changes: {e}"));
        assert_eq!(fake.units(), ["var-backups-vmimages.mount"]);
        assert_eq!(fake.mountinfo().matches("by-uuid").count(), 1);
        assert!(formatting(&fake).unwrap().is_empty());
        mount::settle(&fake, &mount.id).unwrap();
        remove(&fake, &mount).unwrap();
        assert!(fake.units().is_empty());
        assert!(!fake.mountinfo().contains("by-uuid"));
    }
    assert!(points > 15, "only {points} points were tried");
}

#[test]
fn a_format_that_stopped_inside_or_just_after_is_finished_later() {
    let mut fake = server();
    fake.half_format = true;
    let identity = hardware();
    assert!(use_disk(&fake, &request(&identity, true, &[])).is_err());
    assert!(only(&fake).reason.contains("stopped before it finished"));
    fake.half_format = false;
    use_disk(&fake, &request(&identity, true, &[])).unwrap();

    // The whole filesystem was written, and the person repeats the same request.
    let fake = server();
    let finished = |fake: &Fake, device: &str| {
        let entry = Unfinished {
            uuid: "done".into(),
            started: now(),
        };
        let key = format!("ata-TEST_sdb@{SIZE}");
        save_formatting(fake, &Formats::from([(key, entry)])).unwrap();
        fake.format(device, "ext4", "done");
    };
    finished(&fake, "/dev/sdb");
    let mount = use_disk(&fake, &request(&identity, true, &[])).unwrap();
    assert_eq!(mount.source, "/dev/disk/by-uuid/done");
    assert_eq!(fake.ran("mkfs"), 0);

    // That filesystem on another disk is not what the person chose.
    let mut fake = server();
    fake.disk("sdc", 32);
    finished(&fake, "/dev/sdc");
    let mount = use_disk(&fake, &request(&identity, true, &[])).unwrap();
    assert_ne!(mount.source, "/dev/disk/by-uuid/done");
}

/// Traces of our own unfinished format do not lock the disk away, for a day.
#[test]
fn a_half_written_format_can_be_repeated_only_while_it_is_recent() {
    let fake = server();
    fs::OpenOptions::new()
        .write(true)
        .open(fake.root.join("dev/sdb"))
        .unwrap()
        .write_all_at(b"half an inode table", 1024)
        .unwrap();
    assert!(!only(&fake).can_format);
    for (age, allowed) in [(60, true), (FORMAT_RETRY_S + 1, false), (-60, false)] {
        let entry = Unfinished {
            uuid: "planned".into(),
            started: now() - age,
        };
        let key = format!("ata-TEST_sdb@{SIZE}");
        save_formatting(&fake, &Formats::from([(key, entry)])).unwrap();
        assert_eq!(only(&fake).can_format, allowed, "{age}");
    }
}

#[test]
fn removal_keeps_a_disk_that_holds_the_working_store() {
    let fake = server();
    let identity = hardware();
    let mount = use_disk(&fake, &request(&identity, true, &[])).unwrap();
    let selection = json!({"version": 1, "id": "local", "generation": "a".repeat(32),
        "config_digest": "b".repeat(64), "location": format!("{}/airgap-store.primary", mount.path)});
    let path = fake.root.join("var/lib/airgap-console/primary.json");
    fs::write(&path, selection.to_string()).unwrap();
    let error = remove(&fake, &mount).unwrap_err();
    assert!(error.contains("working backups"), "{error}");
    assert_eq!(fake.units().len(), 1);
    // An unregistered one is offered for registration and not taken down.
    assert_eq!(recover(&fake), Some(mount.clone()));
    fs::remove_file(&path).unwrap();

    // A store made by the terminal setup has no selection.
    let legacy = fake.root.join("var/backups/vmimages/airgap-store");
    fs::create_dir_all(legacy.join("packs")).unwrap();
    assert!(remove(&fake, &mount).is_err());
    fs::remove_dir_all(&legacy).unwrap();

    fs::create_dir_all(fake.root.join("run/airgap-engine")).unwrap();
    let lock = fs::File::create(fake.root.join("run/airgap-engine/engine.lock")).unwrap();
    let lock = crate::operation_lock::OperationLock::of(lock);
    lock.lock().unwrap();
    let error = remove(&fake, &mount).unwrap_err();
    assert!(error.contains("backup or restore is running"), "{error}");
    drop(lock);

    // Someone saved a job that uses it while the removal looked at the storage.
    let used = || Err("Nightly sends its copies there.".to_string());
    let held = mount::exclusive(&fake).unwrap();
    let error = mount::remove(&fake, &held, &mount, &used).unwrap_err();
    drop(held);
    assert!(error.contains("Nightly"), "{error}");
    assert_eq!((fake.units().len(), fake.ran("systemctl stop")), (1, 0));

    fs::write(fake.root.join("var/backups/vmimages/keep"), "data").unwrap();
    remove(&fake, &mount).unwrap();
    assert!(fake.root.join("var/backups/vmimages/keep").exists());
    assert_eq!(fake.ran("wipefs --all"), 0);
}

/// What another administrator set up on this server stays as it is.
#[test]
fn mounts_and_units_of_others_are_never_taken_over() {
    let unit = "etc/systemd/system/srv-airgap\\x2ddestinations-dst\\x2d0a1b2c3d.mount";
    let ready = || {
        let fake = server();
        fake.format("/dev/sdb", "ext4", "aaaa-bbbb");
        fs::create_dir_all(fake.root.join("var/backups/vmimages/restore/job")).unwrap();
        fake
    };
    let identity = filesystem("aaaa-bbbb");

    let fake = ready();
    fs::write(fake.root.join(unit), "[Mount]\nWhere=/srv/x\n").unwrap();
    let error = use_disk(&fake, &request(&identity, false, &[])).unwrap_err();
    assert!(error.contains("its own mount unit"), "{error}");
    assert!(
        fs::read_to_string(fake.root.join(unit))
            .unwrap()
            .contains("Where=/srv/x")
    );
    assert_eq!(fake.ran("systemctl stop"), 0);

    // A folder with files in the standard place sends the disk to a place of its own.
    let fake = ready();
    let mount = use_disk(&fake, &request(&identity, false, &[])).unwrap();
    assert_eq!(mount.path, format!("/srv/airgap-destinations/{ID}"));

    let fake = ready();
    let table = fake.mountinfo()
        + &format!("40 22 0:60 / /srv/airgap-destinations/{ID} rw - ext4 /dev/sdz rw\n");
    fs::write(fake.root.join("proc/self/mountinfo"), &table).unwrap();
    let error = use_disk(&fake, &request(&identity, false, &[])).unwrap_err();
    assert!(error.contains("Something else is mounted"), "{error}");
    assert_eq!(fake.mountinfo(), table);
}

#[test]
fn a_mount_counts_only_when_the_kernel_shows_this_very_disk() {
    let mut fake = server();
    fake.format("/dev/sdb", "ext4", "aaaa-bbbb");
    // The unit starts, and nothing is mounted.
    fake.answers
        .insert("systemctl start".into(), (0, String::new()));
    let identity = filesystem("aaaa-bbbb");
    let error = use_disk(&fake, &request(&identity, false, &[])).unwrap_err();
    assert!(error.contains("was not mounted"), "{error}");
    assert!(fake.units().is_empty());

    let mut fake = server();
    fake.format("/dev/sdb", "ext4", "aaaa-bbbb");
    fake.mounts_as = Some("8:99".into());
    // Also when that is an exact copy of it.
    for known in [None, Some("E:ID_FS_UUID=aaaa-bbbb\n")] {
        if let Some(known) = known {
            fs::write(fake.root.join("run/udev/data/b8:99"), known).unwrap();
        }
        let error = use_disk(&fake, &request(&identity, false, &[])).unwrap_err();
        assert!(error.contains("A different or read-only"), "{error}");
        assert!(fake.units().is_empty());
    }
}

#[test]
fn a_busy_disk_stays_connected_and_setups_wait_for_each_other() {
    let mut fake = server();
    fake.format("/dev/sdb", "ext4", "aaaa-bbbb");
    let identity = filesystem("aaaa-bbbb");
    let lock = mount::exclusive(&fake).unwrap();
    let error = use_disk(&fake, &request(&identity, false, &[])).unwrap_err();
    assert!(error.contains("Another destination"), "{error}");
    drop(lock);

    let mount = use_disk(&fake, &request(&identity, false, &[])).unwrap();
    fake.answers
        .insert("systemctl stop".into(), (1, "target is busy".into()));
    let error = remove(&fake, &mount).unwrap_err();
    assert!(error.contains("still in use"), "{error}");
    assert_eq!(fake.units().len(), 1);
}

#[test]
fn a_disk_whose_top_folder_others_can_change_is_refused() {
    for access in [(1000, 0o755), (0, 0o777), (0, 0o775)] {
        let mut fake = server();
        fake.format("/dev/sdb", "ext4", "aaaa-bbbb");
        let source = "/dev/disk/by-uuid/aaaa-bbbb".to_string();
        fake.access.insert(source.clone(), access);
        let identity = only(&fake).identity;
        let error = use_disk(&fake, &request(&identity, false, &[])).unwrap_err();
        assert!(error.contains("chown root:root"), "{error}");
        assert!(fake.units().is_empty());
        assert_eq!(fake.mountinfo().lines().count(), 1);
        fake.access.insert(source, (0, 0o755));
        use_disk(&fake, &request(&identity, false, &[])).unwrap();
    }
}
