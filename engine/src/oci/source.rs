use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::run_tool;
use crate::bootcheck::hardware;
use crate::offsite::digest::{self, FileDigest};
use crate::store::{
    Repo,
    snapshot::{FileEntry, Snapshot},
};
use crate::util::Res;

pub(super) struct Source<'a> {
    pub manifest: String,
    pub disk: &'a FileEntry,
}

pub(super) struct Staged {
    pub image: PathBuf,
    pub proof: FileDigest,
}

impl<'a> Source<'a> {
    pub fn check(snapshot: &'a Snapshot, selected: &str, max_bytes: u64) -> Res<Self> {
        if snapshot.name() != selected {
            return Err("The recovered manifest belongs to a different VM or run".into());
        }
        let hw = hardware(&snapshot.meta)
            .map_err(|_| "The recovery point has no valid VM hardware metadata")?;
        if !hw.firmware.eq_ignore_ascii_case("bios")
            || hw.secure_boot
            || crate::kvm::is_windows(&hw)
        {
            return Err("OCI direct restore requires a BIOS-booted x86-64 Linux guest".into());
        }
        let [boot] = hw.disks.as_slice() else {
            return Err(
                "OCI direct restore requires exactly one boot disk in the recovery point".into(),
            );
        };
        if !boot
            .part
            .strip_prefix("disk")
            .is_some_and(|n| (1..=2).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
        {
            return Err("The source boot disk identifier is invalid".into());
        }
        let mut files = snapshot
            .files
            .iter()
            .filter(|file| file.name.ends_with(".raw"));
        let disk = files
            .next()
            .ok_or("The recovery point has no raw boot disk")?;
        if disk.name != format!("{}.raw", boot.part)
            || disk.size != boot.capacity
            || !(512..=max_bytes).contains(&disk.size)
            || !disk.size.is_multiple_of(512)
            || files.next().is_some()
        {
            return Err(
                "The boot disk layout or size is unsupported for OCI direct restore".into(),
            );
        }
        let manifest = crate::oci_restore::digest(&snapshot.encode()?);
        Ok(Self { manifest, disk })
    }

    pub fn stage(
        &self,
        repo: &Repo,
        snapshot: &Snapshot,
        dir: &Path,
        max_bytes: u64,
    ) -> Res<Staged> {
        let needed = self.disk.size.saturating_mul(2).saturating_add(1 << 30);
        if crate::space::free_bytes(dir)? < needed {
            return Err(
                "OCI restore workspace needs room for two disk images and temporary overhead"
                    .into(),
            );
        }
        let raw = dir.join("boot.raw");
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&raw)
            .map_err(|_| "Cannot create the private OCI boot staging file")?;
        let written = crate::backup::restore_checked(repo, snapshot, self.disk, &mut out)
            .map_err(|_| "The authenticated backup could not reconstruct the boot disk")?;
        if written.bytes != self.disk.size || out.sync_all().is_err() {
            return Err("The restored boot disk is incomplete".into());
        }
        drop(out);
        let mut file = File::open(&raw).map_err(|_| "Cannot read back the staged disk")?;
        let mut boot = [0; 512];
        file.read_exact(&mut boot)
            .map_err(|_| "The boot sector is incomplete")?;
        mbr(&boot, self.disk.size)?;
        readback(
            File::open(&raw).map_err(|_| "Cannot read back the staged disk")?,
            self.disk,
        )?;
        let raw_path = raw.to_str().ok_or("Invalid OCI scratch path")?;
        let xml = run_tool(
            "virt-inspector",
            &[
                "--no-applications",
                "--no-icon",
                "--format=raw",
                "-a",
                raw_path,
            ],
            Duration::from_secs(300),
            dir,
        )?;
        inspect(&xml)?;

        let image = dir.join("boot.qcow2");
        let image_path = image.to_str().ok_or("Invalid OCI scratch path")?;
        let limit = Duration::from_secs(90 * 60);
        run_tool(
            "qemu-img",
            &[
                "convert",
                "-f",
                "raw",
                "-O",
                "qcow2",
                "-o",
                "compat=1.1,lazy_refcounts=off",
                raw_path,
                image_path,
            ],
            limit,
            dir,
        )?;
        run_tool(
            "qemu-img",
            &["check", "-f", "qcow2", image_path],
            limit,
            dir,
        )?;
        run_tool(
            "qemu-img",
            &["compare", "-f", "raw", "-F", "qcow2", raw_path, image_path],
            limit,
            dir,
        )?;
        let info = run_tool(
            "qemu-img",
            &["info", "-f", "qcow2", "--output=json", image_path],
            Duration::from_secs(30),
            dir,
        )?;
        let info: serde_json::Value =
            serde_json::from_slice(&info).map_err(|_| "Invalid QCOW2 image metadata")?;
        if info["format"] != "qcow2"
            || info["virtual-size"] != self.disk.size
            || !info["backing-filename"].is_null()
            || info["encrypted"]
                .as_bool()
                .is_some_and(|encrypted| encrypted)
        {
            return Err("QCOW2 export has an unexpected size, backing file, or encryption".into());
        }
        let proof = image_digest(&image)?;
        if proof.size == 0 || proof.size > max_bytes {
            return Err("The QCOW2 export exceeds the configured OCI upload limit".into());
        }
        fs::remove_file(raw).map_err(|_| "Cannot release the private raw boot staging file")?;
        Ok(Staged { image, proof })
    }
}

pub(super) fn image_digest(file: &Path) -> Res<FileDigest> {
    let image = File::open(file).map_err(|_| "Cannot reopen the private OCI staging file")?;
    digest::reader(image).map_err(|_| "Cannot verify the private OCI staging file".into())
}

fn readback(input: impl Read, file: &FileEntry) -> Res<()> {
    let mut input = BufReader::new(input);
    let mut buffer = Vec::new();
    let mut bytes = 0u64;
    for (id, length) in &file.chunks {
        if *length == 0 || *length > 16 * 1024 * 1024 {
            return Err("Invalid boot-disk chunk length".into());
        }
        buffer.resize(*length as usize, 0);
        input
            .read_exact(&mut buffer)
            .map_err(|_| "A staged boot-disk chunk is incomplete")?;
        if crate::hash::cpu_hash(&buffer) != *id {
            return Err(
                "Staged boot-disk bytes differ from the authenticated recovery point".into(),
            );
        }
        bytes += u64::from(*length);
    }
    if bytes != file.size
        || input
            .read(&mut [0])
            .map_err(|_| "Cannot check boot-disk size")?
            != 0
    {
        return Err("Staged boot-disk size differs from the recovery point".into());
    }
    Ok(())
}

fn mbr(sector: &[u8; 512], size: u64) -> Res<()> {
    if sector[510..] != [0x55, 0xaa] || sector[..440].iter().all(|b| *b == 0) {
        return Err("OCI Linux boot disk has no valid BIOS master boot record".into());
    }
    let mut active = 0;
    for part in sector[446..510].as_chunks::<16>().0 {
        if part[4] == 0 {
            continue;
        }
        let start = u32::from_le_bytes(part[8..12].try_into().expect("partition start field"));
        let sectors = u32::from_le_bytes(part[12..16].try_into().expect("partition length field"));
        if !matches!(part[0], 0 | 0x80)
            || part[4] == 0xee
            || start == 0
            || sectors == 0
            || u64::from(start) + u64::from(sectors) > size / 512
        {
            return Err("OCI Linux boot disk has an unsupported partition table".into());
        }
        active += u8::from(part[0] == 0x80);
    }
    if active != 1 {
        return Err("OCI Linux boot disk requires one active MBR partition".into());
    }
    Ok(())
}

fn inspect(xml: &[u8]) -> Res<()> {
    let text = std::str::from_utf8(xml).map_err(|_| "Invalid OCI guest inspection output")?;
    let doc =
        roxmltree::Document::parse(text).map_err(|_| "Invalid OCI guest inspection output")?;
    let root = doc.root_element();
    let mut systems = root
        .children()
        .filter(|node| node.has_tag_name("operatingsystem"));
    let system = systems
        .next()
        .ok_or("No inspectable operating system on the OCI boot disk")?;
    let value = |name: &str| {
        system
            .children()
            .find(|node| node.has_tag_name(name))
            .and_then(|node| node.text())
    };
    let boot_device = value("root").filter(|name| name.starts_with("/dev/"));
    let mut filesystems = system
        .children()
        .filter(|node| node.has_tag_name("filesystems"))
        .flat_map(|node| node.children())
        .filter(|node| node.has_tag_name("filesystem"));
    let root_readable = filesystems.clone().any(|node| {
        node.attribute("dev") == boot_device
            && node.children().any(|entry| {
                entry.has_tag_name("type")
                    && matches!(
                        entry.text(),
                        Some("ext2" | "ext3" | "ext4" | "xfs" | "btrfs")
                    )
            })
    });
    let encrypted = filesystems.any(|node| {
        node.children().any(|entry| {
            entry.has_tag_name("type")
                && matches!(entry.text(), Some("crypto_LUKS" | "crypto" | "BitLocker"))
        })
    });
    if !root.has_tag_name("operatingsystems")
        || systems.next().is_some()
        || value("name") != Some("linux")
        || value("arch") != Some("x86_64")
        || boot_device.is_none()
        || !root_readable
        || encrypted
        || !matches!(
            value("distro"),
            Some("ubuntu" | "debian" | "rhel" | "centos" | "oraclelinux" | "rocky" | "almalinux")
        )
        || !system
            .children()
            .filter(|node| node.has_tag_name("mountpoints"))
            .flat_map(|node| node.children())
            .any(|node| {
                node.has_tag_name("mountpoint")
                    && node.text() == Some("/")
                    && node.attribute("dev") == boot_device
            })
    {
        return Err(
            "OCI direct restore requires one installed, readable x86-64 Linux guest".into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_changed_readback_and_unsuitable_guest() {
        let data = [7u8; 512];
        let file = FileEntry {
            name: "disk0.raw".into(),
            size: 512,
            chunks: vec![(crate::hash::cpu_hash(&data), 512)],
        };
        assert!(readback(&data[..], &file).is_ok());
        assert!(readback(&[0u8; 512][..], &file).is_err());
        assert!(readback(&data[..511], &file).is_err());
        let xml = r#"<operatingsystems><operatingsystem><root>/dev/sda1</root><name>linux</name><arch>x86_64</arch><distro>debian</distro><major_version>13</major_version><minor_version>0</minor_version><mountpoints><mountpoint dev="/dev/sda1">/</mountpoint></mountpoints><filesystems><filesystem dev="/dev/sda1"><type>ext4</type></filesystem></filesystems></operatingsystem></operatingsystems>"#;
        assert!(inspect(xml.as_bytes()).is_ok());
        assert!(inspect(xml.replace("x86_64", "aarch64").as_bytes()).is_err());
        assert!(inspect(xml.replace("linux", "windows").as_bytes()).is_err());
        assert!(inspect(xml.replace("ext4", "crypto_LUKS").as_bytes()).is_err());
        let mut sector = [0; 512];
        sector[0] = 1;
        sector[446] = 0x80;
        sector[450] = 0x83;
        sector[454] = 1;
        sector[458] = 1;
        sector[510..].copy_from_slice(&[0x55, 0xaa]);
        assert!(mbr(&sector, 1024).is_ok());
        sector[450] = 0xee;
        assert!(mbr(&sector, 1024).is_err());
    }
}
