use super::*;
use std::cell::Cell;

const DATASET: &str = "tank/data";
const TAG: &str = "airgap-local-000000000000000000000000";

struct FakeZfs {
    dataset: Cell<u64>,
    snapshot: Cell<Option<u64>>,
    locally_owned: bool,
    create_error: bool,
    destroys: Cell<u8>,
}

impl Default for FakeZfs {
    fn default() -> Self {
        Self {
            dataset: Cell::new(11),
            snapshot: Cell::new(None),
            locally_owned: true,
            create_error: false,
            destroys: Cell::new(0),
        }
    }
}

impl FakeZfs {
    fn call(&self, args: &[&str]) -> Res<String> {
        let full = format!("{DATASET}@{TAG}");
        match args {
            [
                "list",
                "-Hp",
                "-o",
                "name,type,guid,mounted,mountpoint",
                DATASET,
            ] => Ok(format!(
                "{DATASET}\tfilesystem\t{}\tyes\t/private/data\n",
                self.dataset.get()
            )),
            ["snapshot", "-o", property, target] => {
                assert_eq!(*property, format!("{OWNER}={TAG}"));
                assert_eq!(*target, full);
                self.snapshot.set(Some(22));
                if self.create_error {
                    return Err("test create reply was lost".into());
                }
                Ok(String::new())
            }
            [
                "get",
                "-Hp",
                "-d",
                "1",
                "-t",
                "snapshot",
                "-o",
                "name,property,value,source",
                props,
                DATASET,
            ] => {
                assert_eq!(*props, format!("guid,{OWNER}"));
                let Some(id) = self.snapshot.get() else {
                    return Ok(String::new());
                };
                let source = if self.locally_owned {
                    "local"
                } else {
                    "inherited"
                };
                Ok(format!(
                    "{full}\tguid\t{id}\t-\n{full}\t{OWNER}\t{TAG}\t{source}\n"
                ))
            }
            ["destroy", target] => {
                assert_eq!(*target, full);
                self.destroys.set(self.destroys.get() + 1);
                self.snapshot.set(None);
                Ok(String::new())
            }
            _ => panic!("unexpected synthetic ZFS command"),
        }
    }

    fn run(&self, read: impl FnOnce(&str) -> Res<()>) -> Res<()> {
        with_snapshot(&|args| self.call(args), DATASET, "11", TAG, read)
    }
}

#[test]
fn normal_and_failed_captures_remove_only_the_owned_snapshot() {
    for success in [true, false] {
        let zfs = FakeZfs::default();
        let outcome = zfs.run(|id| {
            assert_eq!(id, "22");
            if success {
                Ok(())
            } else {
                Err("synthetic read failure".into())
            }
        });
        assert_eq!(outcome.is_ok(), success);
        assert_eq!(zfs.snapshot.get(), None);
        assert_eq!(zfs.destroys.get(), 1);
    }
}

#[test]
fn unknown_create_result_cleans_up_only_an_atomically_tagged_snapshot() {
    for locally_owned in [true, false] {
        let zfs = FakeZfs {
            create_error: true,
            locally_owned,
            ..FakeZfs::default()
        };
        assert!(
            zfs.run(|_| panic!("failed create proceeded to read"))
                .is_err()
        );
        assert_eq!(zfs.destroys.get(), u8::from(locally_owned));
        assert_eq!(zfs.snapshot.get(), (!locally_owned).then_some(22));
    }
}

#[test]
fn changed_dataset_or_snapshot_identity_refuses_destruction() {
    for change_dataset in [true, false] {
        let zfs = FakeZfs::default();
        let error = zfs
            .run(|_| {
                if change_dataset {
                    zfs.dataset.set(99);
                } else {
                    zfs.snapshot.set(Some(99));
                }
                Ok(())
            })
            .unwrap_err();
        assert!(error.contains("identity"), "{error}");
        assert_eq!(zfs.destroys.get(), 0);
    }
    let zfs = FakeZfs::default();
    zfs.dataset.set(99);
    assert!(
        zfs.run(|_| panic!("changed dataset proceeded to read"))
            .is_err()
    );
    assert_eq!(zfs.snapshot.get(), None);
}

#[test]
fn existing_snapshot_name_is_never_claimed() {
    let zfs = FakeZfs::default();
    zfs.snapshot.set(Some(77));
    assert!(
        zfs.run(|_| panic!("existing snapshot was claimed"))
            .is_err()
    );
    assert_eq!(zfs.snapshot.get(), Some(77));
    assert_eq!(zfs.destroys.get(), 0);
}

#[test]
fn mountinfo_must_name_the_read_only_snapshot_at_its_root() {
    let mounts = concat!(
        "44 32 0:39 / /data rw - zfs tank/data rw\n",
        "55 44 0:41 / /data/.zfs/snapshot/s ro - zfs tank/data@s ro\n",
        "56 44 0:41 /other /sub ro - zfs tank/data@s ro\n",
        "57 44 0:12 / /wrong ro - ext4 tank/data@s ro\n",
        "58 44 0:42 / /data/.zfs/snapshot/actual rw,relatime - zfs tank/data@actual ro,xattr\n",
        "59 44 0:43 / /data/.zfs/snapshot/writable rw - zfs tank/data@writable rw\n",
    );
    assert!(check_mount(mounts, "44", DATASET, false));
    assert!(check_mount(mounts, "55", "tank/data@s", true));
    assert!(!check_mount(mounts, "44", DATASET, true));
    assert!(!check_mount(mounts, "55", DATASET, true));
    assert!(!check_mount(mounts, "56", "tank/data@s", true));
    assert!(!check_mount(mounts, "57", "tank/data@s", true));
    assert!(check_mount(mounts, "58", "tank/data@actual", true));
    assert!(!check_mount(mounts, "59", "tank/data@writable", true));
}

#[test]
fn rejects_non_filesystem_and_argument_like_sources() {
    for name in [
        "-a",
        "tank/../data",
        "tank/data@prior",
        "tank///data",
        "tank/data\n",
    ] {
        assert!(!valid_dataset(name), "{name:?}");
    }
    let zvol = |_: &[&str]| Ok("tank/data\tvolume\t11\t-\t-\n".into());
    assert!(zfs_source(&zvol, DATASET).unwrap_err().contains("zvol"));
    assert!(capture("lvm", "name", "some/volume", "").is_err());
}
