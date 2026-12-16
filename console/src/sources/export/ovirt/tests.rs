use super::*;
use crate::sources::{Profile, Source, native};
use crate::testdir::TempDir;
use serde_json::json;

const VM: &str = "10000000-1111-2222-3333-444444444444";
const DISK_A: &str = "20000000-1111-2222-3333-444444444444";
const DISK_B: &str = "20000000-1111-2222-3333-555555555555";
const VOL_A: &str = "30000000-1111-2222-3333-444444444444";
const VOL_B: &str = "30000000-1111-2222-3333-555555555555";
const NVRAM: &[u8] = b"test efi variables";

fn descriptor_xml(vm: &str, disks: &[(&str, &str, u64)], firmware: bool) -> String {
    let mut refs = String::new();
    let mut disk_section = String::new();
    let mut attachments = String::new();
    for (disk, volume, size) in disks {
        refs += &format!(r#"<File ovf:href="{volume}" ovf:id="{volume}" ovf:size="{size}"/>"#);
        disk_section += &format!(
            r#"<Disk ovf:fileRef="{volume}" ovf:diskId="{disk}" ovf:parentRef="" ovf:disk_storage_type="IMAGE" ovf:volume-format="COW" ovf:capacity="1" ovf:capacityAllocationUnits="byte * 2^30"/>"#
        );
        attachments += &format!(
            "<Item><rasd:ResourceType>17</rasd:ResourceType><rasd:HostResource>ovf:/disk/{disk}</rasd:HostResource></Item>"
        );
    }
    if firmware {
        refs += &format!(
            r#"<File ovf:href="nvram.dat" ovf:id="nvram.dat" ovf:size="{}"/>"#,
            NVRAM.len()
        );
    }
    format!(
        r#"<ovf:Envelope xmlns="{OVF}" xmlns:ovf="{OVF}" xmlns:rasd="{RASD}">
            <References>{refs}</References>
            <DiskSection>{disk_section}</DiskSection>
            <VirtualSystem ovf:id="{vm}">
                <Name>Example VM</Name>
                <OperatingSystemSection ovf:id="36"/>
                <VirtualHardwareSection>{attachments}</VirtualHardwareSection>
            </VirtualSystem>
        </ovf:Envelope>"#
    )
}

fn disk_header() -> Vec<u8> {
    let mut data = vec![0; 2048];
    for (offset, bytes) in [
        (0, b"QFI\xfb".as_slice()),
        (4, &3u32.to_be_bytes()),
        (20, &9u32.to_be_bytes()),
        (24, &2048u64.to_be_bytes()),
        (36, &1u32.to_be_bytes()),
        (40, &1024u64.to_be_bytes()),
        (48, &512u64.to_be_bytes()),
        (56, &1u32.to_be_bytes()),
        (96, &4u32.to_be_bytes()),
        (100, &104u32.to_be_bytes()),
    ] {
        data[offset..offset + bytes.len()].copy_from_slice(bytes);
    }
    data
}

fn header(name: &str, bytes: u64) -> tar::Header {
    let mut h = tar::Header::new_gnu();
    // The tests also need to generate names the tar writer refuses to construct.
    h.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
    h.set_mode(0o600);
    h.set_size(bytes);
    h.set_cksum();
    h
}

fn member(builder: &mut tar::Builder<Vec<u8>>, name: &str, data: &[u8]) {
    builder
        .append(&header(name, data.len() as u64), data)
        .unwrap();
}

fn package(xml: &str, disks: &[(&str, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    builder
        .append_pax_extensions([("mtime", &b"1797336000.25"[..])])
        .unwrap();
    member(&mut builder, "vm.ovf", xml.as_bytes());
    member(&mut builder, "nvram.dat", NVRAM);
    for (name, data) in disks {
        member(&mut builder, "pad", &[0; 512]);
        member(&mut builder, name, data);
    }
    builder.into_inner().unwrap()
}

#[test]
fn appliance_rejects_wrong_identity_ambiguous_graph_and_unexpected_members() {
    let root = TempDir::new("ova-negative");
    let path = root.join("test.ova");
    let disk = disk_header();
    let valid_xml = descriptor_xml(VM, &[(DISK_A, VOL_A, disk.len() as u64)], true);
    let valid = package(&valid_xml, &[(VOL_A, &disk)]);
    let expected = BTreeSet::from([DISK_A.to_owned()]);
    let check = |bytes: &[u8]| {
        fs::write(&path, bytes).unwrap();
        verify(&mut File::open(&path).unwrap(), VM, Some(&expected))
    };
    assert!(check(&valid).is_ok());
    for invalid in [
        package(&valid_xml.replace(VM, DISK_B), &[(VOL_A, &disk)]),
        package(&valid_xml.replace(DISK_A, DISK_B), &[(VOL_A, &disk)]),
        package(&valid_xml.replace("IMAGE", "LUN"), &[(VOL_A, &disk)]),
        package(&valid_xml.replace("COW", "RAW"), &[(VOL_A, &disk)]),
        package(
            &valid_xml.replace("size=\"2048\"", "size=\"512\""),
            &[(VOL_A, &disk)],
        ),
        package(
            &valid_xml.replace("ResourceType>17", "ResourceType>15"),
            &[(VOL_A, &disk)],
        ),
        package(
            &valid_xml.replace("parentRef=\"\"", &format!("parentRef=\"{VOL_B}\"")),
            &[(VOL_A, &disk)],
        ),
        package(
            &valid_xml.replace(
                "<Name>",
                "<kernel_url>https://example.test/kernel</kernel_url><Name>",
            ),
            &[(VOL_A, &disk)],
        ),
        package(&valid_xml, &[]),
        package(&valid_xml, &[(VOL_A, &disk), (VOL_B, &disk)]),
        package(&valid_xml, &[(VOL_A, &disk), (VOL_A, &disk)]),
        package(&valid_xml, &[(VOL_A, &disk), ("../nvram.dat", &disk)]),
        package(&valid_xml, &[(VOL_A, &disk[..512])]),
        valid[..valid.len() - 512].to_vec(),
        [valid.as_slice(), &[42; 512]].concat(),
    ] {
        assert!(check(&invalid).is_err());
    }
    for offset in [8, 16, 32, 60, 76] {
        let mut dependent = disk.clone();
        dependent[offset] = 1;
        assert!(
            check(&package(&valid_xml, &[(VOL_A, &dependent)])).is_err(),
            "{offset}"
        );
    }
    let mut builder = tar::Builder::new(Vec::new());
    builder
        .append_pax_extensions([("path", &b"../vm.ovf"[..])])
        .unwrap();
    member(&mut builder, "vm.ovf", valid_xml.as_bytes());
    member(&mut builder, VOL_A, &disk);
    assert!(check(&builder.into_inner().unwrap()).is_err());
}

#[test]
fn descriptor_walks_a_sparse_large_pax_member_without_reading_its_payload() -> Res<()> {
    let root = TempDir::new("ova-sparse");
    let path = root.join("test.ova");
    let mut prefix = tar::Builder::new(Vec::new());
    let size = 9u64 << 30;
    let xml = descriptor_xml(VM, &[(DISK_A, VOL_A, size)], false);
    member(&mut prefix, "vm.ovf", xml.as_bytes());
    let pax_size = size.to_string();
    prefix
        .append_pax_extensions([("size", pax_size.as_bytes())])
        .unwrap();
    let mut out = new_file(&path)?;
    let mut prefix = prefix.into_inner().unwrap();
    prefix.truncate(prefix.len() - 1024);
    out.write_all(&prefix).unwrap();
    out.write_all(header(VOL_A, 0).as_bytes()).unwrap();
    out.write_all(&disk_header()).unwrap();
    out.seek(SeekFrom::Start(prefix.len() as u64 + 512 + size))
        .unwrap();
    out.write_all(&[0; 1024]).unwrap();
    assert!(out.metadata().unwrap().blocks() < 128);
    drop(out);
    verify(&mut source(&path)?.0, VM, None)?;
    Ok(())
}

fn profile() -> Profile {
    let doc = include_str!("../../../../../docs/OVIRT.md");
    let json = doc
        .split_once("```json\n")
        .unwrap()
        .1
        .split_once("\n```")
        .unwrap()
        .0;
    serde_json::from_str(json).unwrap()
}

fn config(spool: &Path, provider: &str) -> Config {
    let mut config = profile().native.unwrap().export.unwrap();
    config.provider = provider.into();
    config.spool = Some(spool.into());
    config.recovery = Some(spool.parent().unwrap().join("restore"));
    config
}

#[test]
fn console_labels_native_appliances_and_checks_the_enrolled_scope() -> Res<()> {
    let profile = profile();
    profile.check()?;
    let config = profile.native.as_ref().unwrap().export.as_ref().unwrap();
    let scan = config.enroll()?;
    let mut source: Source = serde_json::from_value(json!({
        "id": "engineering",
        "connection": "engineering",
        "platform": "export",
        "address": "manager.example.test",
        "label": "Lab",
        "instance": scan.instance,
        "scanned": 1,
        "attempted": 1,
        "objects": scan.objects,
        "previous_slots": [],
    }))
    .unwrap();
    let target = native::Target::new(&source, &source.objects[0], &profile).unwrap();
    assert_eq!(target.platform_label(), "Encrypted oVirt appliance backup");
    assert!(target.ovirt_appliance());
    source.instance = Some("another-manager".into());
    assert!(native::Target::new(&source, &source.objects[0], &profile).is_none());
    Ok(())
}

#[test]
fn registered_appliance_stages_the_same_bytes_for_each_manager_family() -> Res<()> {
    let root = TempDir::new("ova-register");
    let input = root.join("input.ova");
    let restore = root.join("restore");
    fs::create_dir(&restore).unwrap();
    let disk = disk_header();
    let n = disk.len() as u64;
    let xml = descriptor_xml(VM, &[(DISK_A, VOL_A, n), (DISK_B, VOL_B, n)], true);
    let ova = package(&xml, &[(VOL_A, &disk), (VOL_B, &disk)]);
    new_file(&input)?.write_all(&ova).unwrap();
    let captured = now() - 2;
    for provider in ["ovirt", "rhv", "oracle-linux-virtualization"] {
        let spool = root.join(provider);
        fs::create_dir(&spool).unwrap();
        let config = config(&spool, provider);
        let object = config.scan()?.objects.remove(0);
        let asset = config.asset(&object)?;
        assert_eq!(object.kind, "vm");
        assert!(config.ovirt_appliance(&object));
        publish::publish(&config, &asset.id, captured, &input)?;
        let (m, file) = config.registered(asset)?;
        assert_eq!(m.captured, captured);
        let staged = spool.join("stage");
        m.copy(file, &staged, 1 << 20)?;
        let origin = Origin {
            kind: "vm".into(),
            format: OVIRT_FORMAT.into(),
            captured: m.captured,
        };
        assert!(
            config
                .restore_label(&object, Some(&origin))?
                .contains("oVirt appliance")
        );
        let result = config.restore_into(&restore, &object, &staged, provider, Some(&origin))?;
        assert!(result.contains(&m.sha256) && result.contains(".ova"));
        assert_eq!(
            fs::read(restore.join(format!("{provider}.ova"))).unwrap(),
            ova
        );
        assert!(
            config
                .restore_into(&restore, &object, &staged, provider, Some(&origin))
                .is_err()
        );
        let legacy_origin = Origin {
            format: "ova".into(),
            ..origin.clone()
        };
        assert!(
            config
                .restore_into(&restore, &object, &staged, "legacy", Some(&legacy_origin))
                .is_err()
        );
        assert!(!restore.join("legacy.bundle").exists());
        let mut legacy = config.clone();
        legacy.workloads[0].format = legacy_origin.format.clone();
        legacy.workloads[0].ovirt_ova = None;
        assert!(
            legacy
                .restore_into(&restore, &object, &staged, "legacy", Some(&origin))
                .is_err()
        );
        let legacy_name = format!("{provider}-legacy");
        legacy.restore_into(
            &restore,
            &object,
            &staged,
            &legacy_name,
            Some(&legacy_origin),
        )?;
        assert_eq!(
            fs::read(restore.join(format!("{legacy_name}.bundle"))).unwrap(),
            ova
        );
        let wrong = spool.join("snapshot.ova");
        let wrong_bytes = package(&xml.replace(VM, DISK_B), &[(VOL_A, &disk), (VOL_B, &disk)]);
        new_file(&wrong)?.write_all(&wrong_bytes).unwrap();
        assert!(publish::publish(&config, &asset.id, captured + 1, &wrong).is_err());
        assert_eq!(config.registered(asset)?.0.sha256, m.sha256);
        assert!(
            config
                .restore_into(&restore, &object, &wrong, "wrong", Some(&origin))
                .is_err()
        );
        assert!(!restore.join("wrong.ova").exists());
        let mut changed = ova.clone();
        let header = changed.windows(4).position(|w| w == b"QFI\xfb").unwrap();
        changed[header + 128] = 1;
        fs::write(spool.join(m.filename()), changed).unwrap();
        let (same_manifest, changed_file) = config.registered(asset)?;
        let error = same_manifest
            .copy(changed_file, &spool.join("corrupted"), 1 << 20)
            .unwrap_err();
        assert!(error.contains("checksum changed"));
        fs::write(
            spool.join(m.filename()),
            [&ova[..ova.len() - 1024], &[0; 1023], &[1]].concat(),
        )
        .unwrap();
        assert!(config.registered(asset).is_err());
    }
    Ok(())
}

#[test]
#[ignore = "requires qemu-img, qemu-system-x86_64 and timeout"]
fn recovered_appliance_disks_are_readable_and_the_boot_disk_starts() -> Res<()> {
    let root = TempDir::new("ova-qemu");
    let qemu = |args: &[&str]| {
        let result = crate::sys::isolated_cmd("/usr/bin/qemu-img")
            .current_dir(&*root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    };
    let mut originals = Vec::new();
    let mut disks = Vec::new();
    for (index, name) in [VOL_A, VOL_B].into_iter().enumerate() {
        let mut original = vec![0u8; 3 << 20];
        original[1024..524288].fill(index as u8 + 32);
        original[(2 << 20)..].fill(index as u8 + 85);
        if index == 0 {
            // BIOS boot sector prints on the debug port and exits the emulator.
            let mut code = Vec::new();
            for &byte in b"AIRGAP-OVA" {
                code.extend([0xb0, byte, 0xe6, 0xe9]);
            }
            code.extend([0xb0, 0x10, 0xe6, 0xf4, 0xf4]);
            original[..code.len()].copy_from_slice(&code);
            original[510..512].copy_from_slice(&[0x55, 0xaa]);
        }
        fs::write(root.join("original.raw"), &original).unwrap();
        qemu(&["convert", "-f", "raw", "-O", "qcow2", "original.raw", name]);
        originals.push(original);
        disks.push(fs::read(root.join(name)).unwrap());
    }
    let xml = descriptor_xml(
        VM,
        &[
            (DISK_A, VOL_A, disks[0].len() as u64),
            (DISK_B, VOL_B, disks[1].len() as u64),
        ],
        true,
    );
    let bytes = package(&xml, &[(VOL_A, &disks[0]), (VOL_B, &disks[1])]);
    let input = root.join("synthetic.ova");
    let spool = root.join("spool");
    let restore = root.join("restore");
    fs::create_dir(&spool).unwrap();
    fs::create_dir(&restore).unwrap();
    new_file(&input)?.write_all(&bytes).unwrap();
    let config = config(&spool, "ovirt");
    let asset = &config.workloads[0];
    publish::publish(&config, &asset.id, now() - 1, &input)?;
    let (m, file) = config.registered(asset)?;
    let staged = root.join("verified");
    m.copy(file, &staged, 16 << 20)?;
    let object = config.scan()?.objects.remove(0);
    let origin = Origin {
        kind: "vm".into(),
        format: OVIRT_FORMAT.into(),
        captured: m.captured,
    };
    config.restore_into(&restore, &object, &staged, "rehearsal", Some(&origin))?;
    let restored = restore.join("rehearsal.ova");
    assert_eq!(fs::read(&restored).unwrap(), bytes);
    let mut archive = tar::Archive::new(File::open(restored).unwrap());
    let mut recovered = BTreeSet::new();
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let name = entry.path().unwrap().to_string_lossy().into_owned();
        if let Some(i) = [VOL_A, VOL_B].iter().position(|&id| id == name) {
            assert!(recovered.insert(i));
            io::copy(&mut entry, &mut new_file(&root.join("recovered.qcow2"))?).unwrap();
            qemu(&["check", "-f", "qcow2", "recovered.qcow2"]);
            qemu(&[
                "convert",
                "-f",
                "qcow2",
                "-O",
                "raw",
                "recovered.qcow2",
                "recovered.raw",
            ]);
            assert_eq!(fs::read(root.join("recovered.raw")).unwrap(), originals[i]);
            if i == 0 {
                let boot = crate::sys::isolated_cmd("/usr/bin/timeout")
                    .current_dir(&*root)
                    .env("TMPDIR", &*root)
                    .args([
                        "20",
                        "/usr/bin/qemu-system-x86_64",
                        "-no-user-config",
                        "-machine",
                        "pc,accel=tcg",
                        "-m",
                        "32",
                        "-nodefaults",
                        "-display",
                        "none",
                        "-serial",
                        "none",
                        "-monitor",
                        "none",
                        "-nic",
                        "none",
                        "-no-reboot",
                        "-boot",
                        "c",
                        "-drive",
                        "file=recovered.qcow2,format=qcow2,snapshot=on",
                        "-debugcon",
                        "stdio",
                        "-device",
                        "isa-debug-exit,iobase=0xf4,iosize=0x04",
                    ])
                    .output()
                    .unwrap();
                assert_eq!(
                    boot.status.code(),
                    Some(33),
                    "{}",
                    String::from_utf8_lossy(&boot.stderr)
                );
                assert_eq!(boot.stdout, b"AIRGAP-OVA");
            }
            fs::remove_file(root.join("recovered.qcow2")).unwrap();
        }
    }
    assert_eq!(recovered.len(), originals.len());
    Ok(())
}
