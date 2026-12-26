//! A server that exists only in a folder: its disks, units and mounts follow the commands
//! the code runs, and its power can fail before any change.

use super::{
    Res,
    host::{Host, Output, Reach},
};
use crate::testdir::TempDir;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    fs,
    os::unix::fs::{FileExt, MetadataExt, symlink},
    path::PathBuf,
};

#[derive(Clone, Default)]
pub(super) struct Filesystem {
    pub kind: String,
    pub uuid: String,
}

pub(super) struct Fake {
    pub root: TempDir,
    /// lsblk rows, as JSON.
    pub disks: Vec<serde_json::Value>,
    pub content: RefCell<BTreeMap<String, Vec<Filesystem>>>,
    pub holders: BTreeMap<String, String>,
    pub log: RefCell<Vec<String>>,
    /// Changes left before the power fails.
    pub power: Cell<usize>,
    /// Overrides an answer when the command line contains the key.
    pub answers: BTreeMap<String, (i32, String)>,
    pub reach: Reach,
    /// The owner and mode of folders, by their path or by what is mounted there, such as
    /// `nas:/export`. After a space, a mount option it takes.
    pub access: BTreeMap<String, (u32, u32)>,
    /// The device number every mount gets, instead of its disk's.
    pub mounts_as: Option<String>,
    /// The next format stops after its first writes.
    pub half_format: bool,
    /// Bytes appear on `sdb` when the open disk is looked at.
    pub late_bytes: bool,
    /// Changes left before another blank disk of the same size takes the name of `sdb`.
    pub swap: Cell<usize>,
    /// The device number of each disk by its file, which stays when its name goes to another.
    numbers: RefCell<BTreeMap<u64, String>>,
    /// Standard input the commands were given.
    pub inputs: RefCell<Vec<String>>,
}

pub(super) const SIZE: u64 = 40_000_000_000;

impl Fake {
    pub fn new(tag: &str) -> Self {
        let root = TempDir::new(tag);
        for dir in [
            "dev/disk/by-id",
            "dev/disk/by-path",
            "dev/disk/by-uuid",
            "etc/airgap",
            "etc/systemd/system",
            "proc/self",
            "run/udev/data",
            "sys/class/block",
            "usr/sbin",
            "var/lib/airgap-console",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        for tool in ["mkfs.ext4", "mount.cifs", "smbclient", "mount.nfs"] {
            fs::write(root.join("usr/sbin").join(tool), "").unwrap();
        }
        fs::write(
            root.join("proc/self/mountinfo"),
            "22 1 8:2 / / rw - ext4 /dev/sda2 rw\n",
        )
        .unwrap();
        fs::write(
            root.join("proc/swaps"),
            "Filename Type Size Used Priority\n",
        )
        .unwrap();
        Self {
            root,
            disks: Vec::new(),
            content: RefCell::default(),
            holders: BTreeMap::new(),
            log: RefCell::default(),
            power: Cell::new(usize::MAX),
            answers: BTreeMap::new(),
            reach: Reach::Answers,
            access: BTreeMap::new(),
            mounts_as: None,
            half_format: false,
            late_bytes: false,
            swap: Cell::new(usize::MAX),
            numbers: RefCell::default(),
            inputs: RefCell::default(),
        }
    }

    /// Adds a blank disk that the device manager knows by its serial number.
    pub fn disk(&mut self, name: &str, minor: u32) -> &mut serde_json::Value {
        self.connect(name, minor);
        symlink(
            format!("../../{name}"),
            self.root.join(format!("dev/disk/by-id/ata-TEST_{name}")),
        )
        .unwrap();
        self.disks.push(serde_json::json!({
            "kname": name, "path": format!("/dev/{name}"), "type": "disk", "size": SIZE,
            "model": "Test disk", "ro": false, "maj:min": format!("8:{minor}"),
        }));
        self.disks.last_mut().unwrap()
    }

    fn connect(&self, name: &str, minor: u32) {
        let device = fs::File::create_new(self.root.join("dev").join(name)).unwrap();
        device.set_len(SIZE).unwrap();
        let inode = device.metadata().unwrap().ino();
        let number = format!("8:{minor}");
        self.numbers.borrow_mut().insert(inode, number);
        let known = self.root.join("sys/class/block").join(name);
        fs::create_dir_all(&known).unwrap();
        fs::write(known.join("diskseq"), format!("{minor}\n")).unwrap();
    }

    /// Leaves the disk without a serial number, known only by its port.
    pub fn port_only(&self, name: &str) {
        let link = |path: &str| self.root.join("dev/disk").join(path);
        fs::rename(
            link(&format!("by-id/ata-TEST_{name}")),
            link("by-path/pci-0000:00:14.0-usb-0:2:1.0-scsi-0:0:0:0"),
        )
        .unwrap();
    }

    /// Writes something to `sdb` that no tool recognizes.
    pub fn fill(&self) {
        fs::OpenOptions::new()
            .write(true)
            .open(self.root.join("dev/sdb"))
            .unwrap()
            .write_all_at(b"an encrypted volume", 1024)
            .unwrap();
    }

    /// Unplugs `sdb` and puts another blank disk of the same size in its port.
    pub fn replace(&self) {
        let dev = self.root.join("dev");
        fs::rename(dev.join("sdb"), dev.join("sdb-gone")).unwrap();
        let mut content = self.content.borrow_mut();
        if let Some(old) = content.remove("/dev/sdb") {
            content.insert("/dev/sdb-gone".into(), old);
        }
        self.connect("sdb", 240);
    }

    pub fn format(&self, device: &str, kind: &str, uuid: &str) {
        self.content
            .borrow_mut()
            .entry(device.into())
            .or_default()
            .push(Filesystem {
                kind: kind.into(),
                uuid: uuid.into(),
            });
    }

    pub fn ran(&self, start: &str) -> usize {
        self.log
            .borrow()
            .iter()
            .filter(|line| line.starts_with(start))
            .count()
    }

    pub fn mountinfo(&self) -> String {
        fs::read_to_string(self.root.join("proc/self/mountinfo")).unwrap()
    }

    pub fn units(&self) -> Vec<String> {
        fs::read_dir(self.root.join("etc/systemd/system"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    fn spend(&self) -> Res<()> {
        let left = self.power.get();
        if left == 0 {
            return Err("the power failed".into());
        }
        self.power.set(left - 1);
        let swap = self.swap.get();
        self.swap.set(swap.saturating_sub(1));
        if swap == 0 {
            self.swap.set(usize::MAX);
            self.replace();
        }
        Ok(())
    }

    fn mount(&self, source: &str, kind: &str, target: &str) {
        let number = self
            .disks
            .iter()
            .find(|disk| {
                let path = disk["path"].as_str().unwrap();
                let uuid = source.rsplit('/').next().unwrap();
                self.content
                    .borrow()
                    .get(path)
                    .is_some_and(|all| all.iter().any(|f| f.uuid == uuid))
            })
            .map_or("0:50", |disk| disk["maj:min"].as_str().unwrap());
        let number = self.mounts_as.as_deref().unwrap_or(number);
        let line = format!(
            "90 22 {number} / {target} rw - {kind} {} rw\n",
            source.replace(' ', "\\040")
        );
        fs::write(
            self.root.join("proc/self/mountinfo"),
            self.mountinfo() + &line,
        )
        .unwrap();
    }

    fn unmount(&self, target: &str) {
        let kept: String = self
            .mountinfo()
            .lines()
            .filter(|line| !line.contains(&format!(" {target} rw")))
            .map(|line| format!("{line}\n"))
            .collect();
        fs::write(self.root.join("proc/self/mountinfo"), kept).unwrap();
    }

    fn unit_field(&self, unit: &str, field: &str) -> Option<String> {
        let text = fs::read_to_string(self.root.join("etc/systemd/system").join(unit)).ok()?;
        text.lines()
            .find_map(|line| line.strip_prefix(field)?.strip_prefix('='))
            .map(str::to_string)
    }

    fn answer(&self, program: &str, args: &[&str]) -> (i32, String) {
        let last = args.last().copied().unwrap_or_default();
        // An open disk is named by its descriptor, which follows the disk and not its name.
        let open = last.starts_with("/proc/").then(|| {
            let file = fs::read_link(last).unwrap();
            format!("/{}", file.strip_prefix(&self.root.0).unwrap().display())
        });
        let last = open.as_deref().unwrap_or(last);
        match (program, args.first().copied().unwrap_or_default()) {
            ("lsblk", _) => {
                let mut disks = self.disks.clone();
                if self.root.join("dev/sdb-gone").exists() {
                    disks[0]["maj:min"] = "8:240".into();
                }
                let listed = serde_json::json!({ "blockdevices": disks });
                (0, listed.to_string())
            }
            ("wipefs", _) => {
                if self.late_bytes && open.is_some() {
                    self.fill();
                }
                let mut text = "# offset,uuid,label,type\n".to_string();
                for f in self.content.borrow().get(last).into_iter().flatten() {
                    text += &format!("0x438,{},,{}\n", f.uuid, f.kind);
                }
                (0, text)
            }
            ("blkid", _) => match self.content.borrow().get(last).map(Vec::as_slice) {
                None | Some([]) => (2, String::new()),
                Some([f]) => (0, format!("UUID={}\nTYPE={}\n", f.uuid, f.kind)),
                Some(_) => (8, String::new()),
            },
            ("mkfs.ext4", _) => {
                assert!(
                    !self.content.borrow().contains_key(last),
                    "formatted a disk that holds a filesystem"
                );
                if last.ends_with("-gone") {
                    return (1, "No such device or address".into());
                }
                if self.half_format {
                    fs::OpenOptions::new()
                        .write(true)
                        .open(self.root.join(last.trim_start_matches('/')))
                        .unwrap()
                        .write_all_at(b"half an inode table", 1024)
                        .unwrap();
                    return (1, "stopped".into());
                }
                let uuid = args[args.iter().position(|a| *a == "-U").unwrap() + 1];
                self.format(last, "ext4", uuid);
                (0, String::new())
            }
            ("udevadm", "settle") => {
                for (device, all) in &*self.content.borrow() {
                    for f in all {
                        let _ = fs::write(self.root.join("dev/disk/by-uuid").join(&f.uuid), "");
                        let inode = fs::metadata(self.path(device)).unwrap().ino();
                        let known = format!("run/udev/data/b{}", self.numbers.borrow()[&inode]);
                        let text = format!("S:disk/by-uuid/x\nE:ID_FS_UUID={}\n", f.uuid);
                        fs::write(self.root.join(known), text).unwrap();
                    }
                }
                (0, String::new())
            }
            ("mount", _) => {
                self.mount(args[args.len() - 2], args[1], last);
                (0, String::new())
            }
            ("umount", _) => {
                self.unmount(last);
                (0, String::new())
            }
            ("systemctl", "show") => (
                0,
                if self.unit_field(last, "Where").is_some() {
                    "loaded\n".into()
                } else {
                    "not-found\n".into()
                },
            ),
            ("systemctl", "start") => {
                let field = |name| self.unit_field(last, name).unwrap();
                self.mount(&field("What"), &field("Type"), &field("Where"));
                (0, String::new())
            }
            ("systemctl", "stop") => {
                self.unmount(&self.unit_field(last, "Where").unwrap());
                (0, String::new())
            }
            _ => (0, String::new()),
        }
    }
}

impl Host for Fake {
    fn run(&self, program: &str, args: &[&str], input: &[u8], _limit: u32) -> Res<Output> {
        self.spend()?;
        let line = format!("{program} {}", args.join(" "));
        let forced = self
            .answers
            .iter()
            .find(|(key, _)| line.contains(key.as_str()))
            .map(|(_, answer)| answer.clone());
        self.log.borrow_mut().push(line);
        self.inputs
            .borrow_mut()
            .push(String::from_utf8(input.to_vec()).unwrap());
        let (code, text) = forced.unwrap_or_else(|| self.answer(program, args));
        Ok(Output {
            code: Some(code),
            stdout: if code == 0 {
                text.clone()
            } else {
                String::new()
            },
            stderr: if code == 0 { String::new() } else { text },
        })
    }

    fn path(&self, path: &str) -> PathBuf {
        self.root.join(path.trim_start_matches('/'))
    }

    fn openers(&self, device: &str) -> Vec<String> {
        self.holders.get(device).cloned().into_iter().collect()
    }

    fn access(&self, path: &str) -> Res<(u32, u32)> {
        let real = fs::symlink_metadata(self.path(path)).map_err(|e| e.to_string())?;
        assert!(real.is_dir(), "{path}");
        let mounted = crate::reconnect::table(&self.mountinfo())
            .iter()
            .rev()
            .find_map(|entry| {
                Some(format!(
                    "{}{}",
                    entry.source,
                    path.strip_prefix(&entry.target)?
                ))
            })
            .unwrap_or_default();
        let log = self.log.borrow();
        let command = log.iter().rfind(|line| line.starts_with("mount ")).unwrap();
        let found = self.access.iter().find(|(key, _)| {
            let (at, option) = key.split_once(' ').unwrap_or((key, ""));
            (at == path || at == mounted) && command.contains(option)
        });
        Ok(found.map_or((0, 0o755), |(_, access)| *access))
    }

    fn number(&self, disk: &fs::File) -> Res<String> {
        let inode = disk.metadata().unwrap().ino();
        Ok(self.numbers.borrow()[&inode].clone())
    }

    fn reach(&self, _address: &str, _port: u16) -> Reach {
        self.reach
    }

    fn write(&self, path: &str, data: &[u8], _mode: u32) -> Res<()> {
        self.spend()?;
        self.log.borrow_mut().push(format!("write {path}"));
        fs::write(self.path(path), data).map_err(|e| e.to_string())
    }

    fn remove(&self, path: &str) -> Res<()> {
        self.spend()?;
        match fs::remove_file(self.path(path)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
            _ => Ok(()),
        }
    }
}
