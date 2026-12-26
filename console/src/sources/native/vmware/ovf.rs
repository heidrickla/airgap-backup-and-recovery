//! Seal a closed OVF export. Restore opens only the member names the bundle declared.
use super::{Res, wire};
use crate::native_point::Lineage;
use ring::digest;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{Read, Write},
    path::Path,
};

const MAGIC: &[u8] = b"AIRGAP-OVF-1\n";
const OVF: &str = "http://schemas.dmtf.org/ovf/envelope/1";
const DESCRIPTOR: &str = "workload.ovf";
const MANIFEST: &str = "workload.mf";
/// Where a UEFI machine keeps its boot entries and Secure Boot keys. OVF has no place for it.
pub(super) const NVRAM: &str = "workload.nvram";
const MAX_META: u64 = 4 << 20;
const MAX_MEMBERS: usize = 128;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Shape {
    pub disks: usize,
    pub network: usize,
    /// How a UEFI machine starts. None for BIOS.
    pub uefi: Option<Uefi>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Uefi {
    pub secure_boot: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Header {
    lineage: Lineage,
    members: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    uefi: Option<Uefi>,
}

fn member_name(name: &str) -> bool {
    crate::validate::name_ok(name, 180)
        && (matches!(name, DESCRIPTOR | MANIFEST | NVRAM) || name.ends_with(".vmdk"))
}

fn open(path: &Path) -> Res<(File, u64)> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| "Cannot open a VMware export member")?;
    let metadata = file
        .metadata()
        .map_err(|_| "Cannot inspect a VMware export member")?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err("VMware export members must be nonempty regular files".into());
    }
    Ok((file, metadata.len()))
}

fn metadata(root: &Path, name: &str) -> Res<String> {
    let (file, bytes) = open(&root.join(name))?;
    if bytes > MAX_META {
        return Err("VMware export metadata exceeds its size limit".into());
    }
    let mut data = String::new();
    file.take(MAX_META + 1)
        .read_to_string(&mut data)
        .map_err(|_| "Invalid VMware export metadata")?;
    if data.len() as u64 != bytes {
        return Err("VMware export metadata changed while reading".into());
    }
    Ok(data)
}

fn manifest(text: &str) -> Res<BTreeMap<&str, &str>> {
    let mut items = BTreeMap::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let (name, sha) = line
            .trim()
            .strip_prefix("SHA256(")
            .and_then(|v| v.split_once(")="))
            .ok_or("Invalid VMware SHA-256 manifest")?;
        let sha = sha.trim();
        if !member_name(name)
            || name == MANIFEST
            || sha.len() != 64
            || !sha.bytes().all(|b| b.is_ascii_hexdigit())
            || items.insert(name, sha).is_some()
        {
            return Err("Ambiguous VMware manifest member or digest".into());
        }
    }
    if !items.contains_key(DESCRIPTOR) || items.len() < 2 || items.len() >= MAX_MEMBERS {
        return Err("The VMware manifest must cover the descriptor and every disk".into());
    }
    Ok(items)
}

fn shape(xml: &str, disks: &BTreeSet<&str>) -> Res<Shape> {
    let doc = roxmltree::Document::parse(xml).map_err(|_| "Invalid VMware OVF descriptor")?;
    let ovf = doc.root_element();
    if !ovf.has_tag_name((OVF, "Envelope")) {
        return Err("Expected a VMware OVF envelope".into());
    }
    if ovf.descendants().any(|node| {
        node.is_element()
            && (node.tag_name().name() == "VirtualSystemCollection"
                || node.tag_name().name() == "ExtraConfig" && !supported_extra(node))
    }) {
        return Err("The OVF descriptor contains extra configuration or multiple workloads".into());
    }
    let section = |name| -> Res<_> {
        let mut nodes = ovf
            .children()
            .filter(|child| child.has_tag_name((OVF, name)));
        let first = nodes.next().ok_or("Missing VMware OVF section")?;
        if nodes.next().is_some() {
            return Err("Duplicate VMware OVF section".into());
        }
        Ok(first)
    };
    let references = section("References")?;
    let mut files = BTreeMap::new();
    for file in references
        .children()
        .filter(|child| child.has_tag_name((OVF, "File")))
    {
        let id = file
            .attribute((OVF, "id"))
            .filter(|v| !v.is_empty())
            .ok_or("Missing OVF file ID")?;
        let href = file
            .attribute((OVF, "href"))
            .filter(|v| disks.contains(v))
            .ok_or("An OVF disk refers to an absent or external file")?;
        if files.insert(id, href).is_some() {
            return Err("Duplicate VMware OVF file ID".into());
        }
    }
    let files_named: BTreeSet<_> = files.values().copied().collect();
    if files_named != *disks || files.len() != disks.len() {
        return Err("The VMware OVF file list and archive disks differ".into());
    }
    let mut disk_ids = BTreeMap::new();
    for disk in section("DiskSection")?
        .children()
        .filter(|child| child.has_tag_name((OVF, "Disk")))
    {
        let id = disk
            .attribute((OVF, "diskId"))
            .filter(|v| !v.is_empty())
            .ok_or("Missing OVF disk ID")?;
        let file = disk
            .attribute((OVF, "fileRef"))
            .filter(|v| files.contains_key(v))
            .ok_or("An OVF disk is missing its captured file")?;
        if disk.attribute((OVF, "parentRef")).is_some() || disk_ids.insert(id, file).is_some() {
            return Err(
                "The VMware OVF disk graph is not a set of independent exported disks".into(),
            );
        }
    }
    if disk_ids.len() != disks.len()
        || disk_ids.values().copied().collect::<BTreeSet<_>>().len() != disks.len()
    {
        return Err("The VMware OVF descriptor omits or duplicates a disk".into());
    }
    let mut connected_disks = BTreeSet::new();
    let mut network = 0;
    let vm = section("VirtualSystem")?;
    for item in vm.descendants().filter(|v| v.has_tag_name((OVF, "Item"))) {
        let field = |k| {
            item.children()
                .find(|n| n.is_element() && n.tag_name().name() == k)
                .and_then(|v| v.text())
                .map(str::trim)
        };
        match field("ResourceType") {
            Some("10") => network += 1,
            Some("17") => {
                let id = field("HostResource")
                    .and_then(|v| v.strip_prefix("ovf:/disk/"))
                    .filter(|v| disk_ids.contains_key(v))
                    .ok_or("Invalid VMware OVF disk attachment")?;
                if !connected_disks.insert(id) {
                    return Err("A VMware OVF disk is attached more than once".into());
                }
            }
            _ => {}
        }
    }
    if connected_disks.len() != disks.len() {
        return Err("The VMware OVF hardware omits an exported disk".into());
    }
    Ok(Shape {
        disks: disks.len(),
        network,
        uefi: None,
    })
}

/// Takes the settings a restored machine must not get out of a fresh export. vCenter writes some
/// for every machine, such as the name of its settings file (`nvram`), and a new version may
/// add more. A drive with a disc image stays, empty: vCenter looks for the image on the new
/// datastore and drops the whole machine when it is not there.
pub(super) fn tidy(root: &Path) -> Res<()> {
    let xml = metadata(root, DESCRIPTOR)?;
    let doc = roxmltree::Document::parse(&xml).map_err(|_| "Invalid VMware OVF descriptor")?;
    let mut kept = String::with_capacity(xml.len());
    let mut from = 0;
    for node in doc.descendants() {
        let (range, instead) = if node.is_text()
            && node
                .parent()
                .is_some_and(|p| p.tag_name().name() == "ResourceSubType")
        {
            match node.text().and_then(without_image) {
                Some(empty) => (node.range(), empty),
                None => continue,
            }
        } else if node.tag_name().name() == "ExtraConfig" && !supported_extra(node) {
            (node.range(), "")
        } else {
            continue;
        };
        if range.start < from {
            return Err("Invalid VMware OVF descriptor".into());
        }
        kept.push_str(&xml[from..range.start]);
        kept.push_str(instead);
        from = range.end;
    }
    if from == 0 {
        return Ok(());
    }
    kept.push_str(&xml[from..]);
    let listed = metadata(root, MANIFEST)?;
    let before = manifest(&listed)?[DESCRIPTOR];
    if !before.eq_ignore_ascii_case(&crate::repository::checksum(xml.as_bytes())) {
        return Err("VMware bundle member does not match its SHA-256 manifest".into());
    }
    let listed = listed.replace(before, &crate::repository::checksum(kept.as_bytes()));
    fs::write(root.join(DESCRIPTOR), kept)
        .and_then(|()| fs::write(root.join(MANIFEST), listed))
        .map_err(|_| "Cannot store the VMware OVF descriptor".into())
}

/// Puts the boot settings of a UEFI machine beside its exported disks, under the same manifest.
pub(super) fn add_nvram(root: &Path, nvram: &[u8]) -> Res<()> {
    let failed = |_| "Cannot store the UEFI settings of the VMware export".to_string();
    wire::new_file(&root.join(NVRAM))?
        .write_all(nvram)
        .map_err(failed)?;
    let line = format!("SHA256({NVRAM})= {}\n", crate::repository::checksum(nvram));
    fs::OpenOptions::new()
        .append(true)
        .open(root.join(MANIFEST))
        .and_then(|mut file| file.write_all(line.as_bytes()))
        .map_err(failed)
}

/// How much room the disks of an extracted machine take on a thin datastore: what the
/// descriptor says is in use, or a careful guess from the size of the compressed copy.
pub(super) fn needs(root: &Path, compressed: u64) -> Res<u64> {
    let xml = metadata(root, DESCRIPTOR)?;
    let document = roxmltree::Document::parse(&xml).map_err(|_| "Invalid VMware OVF descriptor")?;
    let used: Option<u64> = document
        .descendants()
        .filter(|n| n.has_tag_name((OVF, "Disk")))
        .map(|n| n.attribute((OVF, "populatedSize"))?.parse::<u64>().ok())
        .try_fold(0u64, |sum, size| sum.checked_add(size?));
    Ok(used
        .unwrap_or_else(|| compressed.saturating_mul(2))
        .max(compressed))
}

fn supported_extra(node: roxmltree::Node<'_, '_>) -> bool {
    let attr = |name| {
        node.attributes()
            .find(|v| v.name() == name)
            .map(|v| v.value())
    };
    matches!(
        (attr("key"), attr("value")),
        (
            Some("tools.syncTimeWithHost" | "disk.EnableUUID"),
            Some("true" | "false" | "TRUE" | "FALSE"),
        ) | (
            Some("tools.toolsUpgradePolicy"),
            Some("manual" | "upgradeAtPowerCycle")
        )
    ) || attr("key").is_some_and(bridge)
}

/// The empty drive to put in place of a drive that holds a disc image.
fn without_image(kind: &str) -> Option<&'static str> {
    match kind.trim() {
        "vmware.cdrom.iso" => Some("vmware.cdrom.remotepassthrough"),
        kind if kind.starts_with("vmware.floppy.") && !kind.ends_with("device") => {
            Some("vmware.floppy.remotedevice")
        }
        _ => None,
    }
}

/// The layout of the machine's PCI bridges, which vCenter writes for every machine:
/// `pciBridge0.present` or `pciBridge1:0.pxm`.
fn bridge(key: &str) -> bool {
    let number = |v: &str| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit());
    key.strip_prefix("pciBridge")
        .and_then(|rest| rest.split_once('.'))
        .is_some_and(|(at, field)| {
            at.split(':').count() <= 2
                && at.split(':').all(number)
                && matches!(
                    field,
                    "present" | "virtualDev" | "functions" | "pciSlotNumber" | "pxm"
                )
        })
}

fn inspect(xml: &str, sha: &BTreeMap<&str, &str>) -> Res<Shape> {
    shape(
        xml,
        &sha.keys()
            .copied()
            .filter(|v| v.ends_with(".vmdk"))
            .collect(),
    )
}

fn transfer(
    input: &mut impl Read,
    out: &mut impl Write,
    mut bytes: u64,
    expected: Option<&str>,
) -> Res<()> {
    let mut hash = digest::Context::new(&digest::SHA256);
    let mut buffer = [0; 64 << 10];
    while bytes > 0 {
        let len = bytes.min(buffer.len() as u64) as usize;
        let chunk = &mut buffer[..len];
        input
            .read_exact(chunk)
            .map_err(|_| "Incomplete VMware bundle member")?;
        out.write_all(chunk)
            .map_err(|_| "Cannot write VMware bundle member")?;
        if expected.is_some() {
            hash.update(chunk);
        }
        bytes -= len as u64;
    }
    if let Some(sha) = expected {
        let actual = hash
            .finish()
            .as_ref()
            .iter()
            .map(|v| format!("{v:02x}"))
            .collect::<String>();
        if !actual.eq_ignore_ascii_case(sha) {
            return Err("VMware bundle member does not match its SHA-256 manifest".into());
        }
    }
    Ok(())
}

pub(super) fn build(root: &Path, bundle: &Path, lineage: &Lineage, expected: &Shape) -> Res<()> {
    let checksums = metadata(root, MANIFEST)?;
    let checksums = manifest(&checksums)?;
    let shape = inspect(&metadata(root, DESCRIPTOR)?, &checksums)?;
    if (shape.disks, shape.network) != (expected.disks, expected.network) {
        return Err(
            "The OVF descriptor does not preserve the selected VMware disks and adapters".into(),
        );
    }
    if expected.uefi.is_some() != checksums.contains_key(NVRAM) {
        return Err("The VMware export is missing the UEFI settings of the machine".into());
    }
    let mut members = BTreeMap::new();
    for item in fs::read_dir(root).map_err(|_| "Missing VMware export directory")? {
        let item = item.map_err(|_| "Cannot list a VMware export entry")?;
        let name = item
            .file_name()
            .into_string()
            .map_err(|_| "Invalid VMware export file name")?;
        if name != MANIFEST && !checksums.contains_key(name.as_str()) {
            return Err("The VMware export contains an unlisted member".into());
        }
        members.insert(name, open(&item.path())?.1);
    }
    let header = Header {
        lineage: lineage.clone(),
        members,
        uefi: expected.uefi,
    };
    let serialized =
        serde_json::to_vec(&header).map_err(|_| "Cannot write VMware bundle metadata")?;
    if header.members.len() != checksums.len() + 1 || serialized.len() as u64 > MAX_META {
        return Err("The VMware export is missing a manifest member".into());
    }
    let mut file = wire::new_file(bundle)?;
    file.write_all(MAGIC)
        .and_then(|()| file.write_all(&(serialized.len() as u32).to_be_bytes()))
        .and_then(|()| file.write_all(&serialized))
        .map_err(|_| "Cannot write VMware bundle header")?;
    for (name, bytes) in header.members {
        let (mut source, _) = open(&root.join(&name))?;
        transfer(
            &mut source,
            &mut file,
            bytes,
            checksums.get(name.as_str()).copied(),
        )?;
        wire::no_extra(&mut source)?;
    }
    file.sync_all()
        .map_err(|_| "Cannot sync VMware bundle".into())
}

pub(super) fn extract(bundle: &Path, root: &Path, lineage: &Lineage) -> Res<Shape> {
    let (mut source, total) = open(bundle)?;
    let mut magic = [0; MAGIC.len()];
    let mut bytes = [0; 4];
    source
        .read_exact(&mut magic)
        .and_then(|()| source.read_exact(&mut bytes))
        .map_err(|_| "Incomplete VMware bundle")?;
    let length = u32::from_be_bytes(bytes) as u64;
    if magic != MAGIC || length > MAX_META {
        return Err("Unsupported VMware bundle format".into());
    }
    let mut metadata_bytes = vec![0; length as usize];
    source
        .read_exact(&mut metadata_bytes)
        .map_err(|_| "Incomplete VMware bundle metadata")?;
    let header: Header =
        serde_json::from_slice(&metadata_bytes).map_err(|_| "Invalid VMware bundle metadata")?;
    if header.lineage != *lineage
        || header.members.len() > MAX_MEMBERS
        || header.members.keys().any(|name| !member_name(name))
        || !header.members.contains_key(DESCRIPTOR)
        || !header.members.contains_key(MANIFEST)
        || header.members.contains_key(NVRAM) != header.uefi.is_some()
    {
        return Err("The VMware bundle has invalid members or belongs to another workload".into());
    }
    let min = (MAGIC.len() + bytes.len()) as u64 + length;
    let size = header
        .members
        .values()
        .try_fold(min, |sum, len| sum.checked_add(*len));
    if size != Some(total) || header.members.values().any(|len| *len == 0) {
        return Err("The VMware archive member sizes are incomplete".into());
    }
    for (name, bytes) in &header.members {
        let mut out = wire::new_file(&root.join(name))?;
        transfer(&mut source, &mut out, *bytes, None)?;
    }
    wire::no_extra(&mut source)?;
    let checksums = metadata(root, MANIFEST)?;
    let checksums = manifest(&checksums)?;
    let shape = Shape {
        uefi: header.uefi,
        ..inspect(&metadata(root, DESCRIPTOR)?, &checksums)?
    };
    if header
        .members
        .keys()
        .filter(|name| name.as_str() != MANIFEST)
        .map(String::as_str)
        .collect::<BTreeSet<_>>()
        != checksums.keys().copied().collect()
    {
        return Err("The VMware restore archive and provider manifest differ".into());
    }
    for (name, sha) in checksums {
        let (mut file, size) = open(&root.join(name))?;
        transfer(&mut file, &mut std::io::sink(), size, Some(sha))?;
    }
    Ok(shape)
}

pub(super) fn extract_replica(bundle: &Path, root: &Path, lineage: &Lineage) -> Res<Shape> {
    let shape = extract(bundle, root, lineage)?;
    if shape.network != 1 {
        return Err("VMware replication requires a recovery point with one virtual NIC".into());
    }
    if shape.uefi.is_some() {
        return Err("VMware replication requires a machine that starts with BIOS".into());
    }
    Ok(shape)
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = r#"
<Envelope xmlns="http://schemas.dmtf.org/ovf/envelope/1"
 xmlns:ovf="http://schemas.dmtf.org/ovf/envelope/1"
 xmlns:rasd="http://schemas.dmtf.org/wbem/wscim/1/cim-schema/2/CIM_ResourceAllocationSettingData"
 xmlns:vmw="http://www.vmware.com/schema/ovf">
 <References><File ovf:id="f1" ovf:href="workload-disk1.vmdk"/><File ovf:id="f2" ovf:href="workload-disk2.vmdk"/></References>
 <DiskSection>
  <Disk ovf:diskId="d1" ovf:fileRef="f1" ovf:capacity="1048576"/>
  <Disk ovf:diskId="d2" ovf:fileRef="f2" ovf:capacity="2097152"/>
 </DiskSection>
 <NetworkSection><Network ovf:name="isolated"/></NetworkSection>
 <VirtualSystem ovf:id="guest">
  <Info>Fixture workload</Info>
  <VirtualHardwareSection>
   <Item><rasd:ResourceType>17</rasd:ResourceType><rasd:HostResource>ovf:/disk/d1</rasd:HostResource></Item>
   <Item><rasd:ResourceType>17</rasd:ResourceType><rasd:HostResource>ovf:/disk/d2</rasd:HostResource></Item>
   <Item><rasd:ResourceType>10</rasd:ResourceType><rasd:Connection>isolated</rasd:Connection></Item>
   <vmw:ExtraConfig vmw:key="tools.syncTimeWithHost" vmw:value="false"/>
  </VirtualHardwareSection>
 </VirtualSystem>
</Envelope>"#;

    fn bios(disks: usize, network: usize) -> Shape {
        Shape {
            disks,
            network,
            uefi: None,
        }
    }

    fn sha(bytes: &[u8]) -> String {
        crate::repository::checksum(bytes)
    }

    fn test_lineage() -> Lineage {
        Lineage {
            source: "fixture-source".into(),
            platform: "esxi".into(),
            instance: Some("fixture-host".into()),
            object: "vm-12".into(),
            identity: "72b63402-5903-4af0-b556-bc8ff8eea4be".into(),
        }
    }

    fn write_fixture(source: &Path, files: &[(&str, &[u8])]) {
        let hashes = files
            .iter()
            .map(|(name, content)| format!("SHA256({name})= {}\n", sha(content)))
            .collect::<String>();
        for (name, content) in files {
            fs::write(source.join(name), content).unwrap();
        }
        fs::write(source.join(MANIFEST), hashes).unwrap();
    }

    #[test]
    fn cleanroom_vmware_archive_keeps_all_disks_and_requires_one_nic() -> Res<()> {
        let temp = crate::testdir::TempDir::new("ovf-wire");
        let source = temp.join("source");
        let target = temp.join("target");
        let bundle = temp.join("workload.bundle");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        let mut files: [(&str, &[u8]); 3] = [
            (DESCRIPTOR, XML.as_bytes()),
            ("workload-disk1.vmdk", b"KDMV\0sector 1"),
            ("workload-disk2.vmdk", b"KDMV\0sector 2"),
        ];
        write_fixture(&source, &files);
        let lineage = test_lineage();
        assert!(build(&source, &bundle, &lineage, &bios(3, 1)).is_err());
        build(&source, &bundle, &lineage, &bios(2, 1))?;
        let wrong = Lineage {
            source: "replacement".into(),
            ..lineage.clone()
        };
        assert!(extract(&bundle, &target, &wrong).is_err());
        assert_eq!(extract_replica(&bundle, &target, &lineage)?, bios(2, 1));
        for (name, content) in files {
            assert_eq!(fs::read(target.join(name)).unwrap(), content);
        }
        fs::write(source.join("workload-disk2.vmdk"), b"KDMV\0sector A").unwrap();
        assert!(build(&source, &temp.join("wrong.bundle"), &lineage, &bios(2, 1)).is_err());
        let nic = "<Item><rasd:ResourceType>10</rasd:ResourceType><rasd:Connection>isolated</rasd:Connection></Item>";
        let two_nics = XML.replace(nic, &nic.repeat(2));
        files[0].1 = two_nics.as_bytes();
        write_fixture(&source, &files);
        let historical = temp.join("two-nic.bundle");
        build(&source, &historical, &lineage, &bios(2, 2))?;
        let generic = temp.join("generic");
        let replica = temp.join("replica");
        fs::create_dir(&generic).unwrap();
        fs::create_dir(&replica).unwrap();
        assert_eq!(extract(&historical, &generic, &lineage)?.network, 2);
        assert!(
            extract_replica(&historical, &replica, &lineage)
                .unwrap_err()
                .contains("one virtual NIC")
        );
        Ok(())
    }

    #[test]
    fn a_uefi_machine_keeps_its_boot_settings_and_a_bios_bundle_is_unchanged() -> Res<()> {
        let temp = crate::testdir::TempDir::new("ovf-uefi");
        let folder = |name: &str| {
            fs::create_dir(temp.join(name)).unwrap();
            temp.join(name)
        };
        let source = folder("source");
        write_fixture(
            &source,
            &[
                (DESCRIPTOR, XML.as_bytes()),
                ("workload-disk1.vmdk", b"KDMV\0sector 1"),
                ("workload-disk2.vmdk", b"KDMV\0sector 2"),
            ],
        );
        let lineage = test_lineage();
        let plain = temp.join("bios.bundle");
        build(&source, &plain, &lineage, &bios(2, 1))?;
        // Points made before UEFI was supported have no such word in their header.
        assert!(!String::from_utf8_lossy(&fs::read(&plain).unwrap()).contains("uefi"));

        let uefi = Shape {
            uefi: Some(Uefi { secure_boot: true }),
            ..bios(2, 1)
        };
        let bundle = temp.join("uefi.bundle");
        // Without the settings the copy might not start, so there is no such point.
        assert!(build(&source, &bundle, &lineage, &uefi).is_err());
        add_nvram(&source, b"boot entries")?;
        assert!(build(&source, &temp.join("lost"), &lineage, &bios(2, 1)).is_err());
        build(&source, &bundle, &lineage, &uefi)?;
        let target = folder("target");
        assert_eq!(extract(&bundle, &target, &lineage)?, uefi);
        assert_eq!(fs::read(target.join(NVRAM)).unwrap(), b"boot entries");
        // A header that hides the settings would restore a machine that does not start.
        let mut bytes = fs::read(&bundle).unwrap();
        let start = MAGIC.len() + 4;
        let end = start + u32::from_be_bytes(bytes[start - 4..start].try_into().unwrap()) as usize;
        let mut header: serde_json::Value = serde_json::from_slice(&bytes[start..end]).unwrap();
        assert!(header.as_object_mut().unwrap().remove("uefi").is_some());
        let header = serde_json::to_vec(&header).unwrap();
        let length = (header.len() as u32).to_be_bytes();
        bytes.splice(start - 4..end, length.into_iter().chain(header));
        let hidden = temp.join("hidden.bundle");
        fs::write(&hidden, bytes).unwrap();
        assert!(extract(&hidden, &folder("hidden"), &lineage).is_err());
        assert!(
            extract_replica(&bundle, &folder("replica"), &lineage)
                .unwrap_err()
                .contains("BIOS")
        );

        // The descriptor above does not say what is in use.
        assert_eq!(needs(&target, 100)?, 200);
        let used = XML
            .replace("ovf:capacity=\"1048576\"", "ovf:populatedSize=\"700\"")
            .replace("ovf:capacity=\"2097152\"", "ovf:populatedSize=\"300\"");
        fs::write(target.join(DESCRIPTOR), used).unwrap();
        assert_eq!((needs(&target, 100)?, needs(&target, 5000)?), (1000, 5000));
        Ok(())
    }

    #[test]
    fn a_descriptor_as_vcenter_writes_it_is_taken_without_the_name_of_the_settings_file() -> Res<()>
    {
        let extra = |key: &str, value: &str| {
            format!(
                r#"<vmw:ExtraConfig ovf:required="false" vmw:key="{key}" vmw:value="{value}"/>"#
            )
        };
        let xml = XML
            .replace(
                r#"<vmw:ExtraConfig vmw:key="tools.syncTimeWithHost" vmw:value="false"/>"#,
                &[
                    extra("nvram", "web01.nvram"),
                    extra("pciBridge0.present", "TRUE"),
                    extra("pciBridge0.pxm", "-1"),
                    extra("pciBridge1:0.pxm", "0"),
                    extra("guestinfo.fixture", "x"),
                ]
                .join("\n"),
            )
            .replace(
                "<Info>Fixture workload</Info>",
                r#"<ProductSection><Property ovf:key="hostname" ovf:value="web01"/></ProductSection>"#,
            )
            .replace(
                "   <Item><rasd:ResourceType>10<",
                "   <Item><rasd:ResourceSubType>vmware.cdrom.iso</rasd:ResourceSubType><rasd:ResourceType>15</rasd:ResourceType></Item>\n   <Item><rasd:ResourceType>10<",
            );
        let temp = crate::testdir::TempDir::new("ovf-tidy");
        let work = temp.join("export");
        fs::create_dir(&work).unwrap();
        let list = |xml: &str| {
            format!(
                "SHA256(workload-disk1.vmdk)= {}\nSHA256({DESCRIPTOR})= {}\n",
                sha(b"d"),
                sha(xml.as_bytes())
            )
        };
        fs::write(work.join(DESCRIPTOR), &xml).unwrap();
        fs::write(work.join(MANIFEST), list(&xml)).unwrap();
        tidy(&work)?;
        let after = metadata(&work, DESCRIPTOR)?;
        assert!(!after.contains("nvram") && !after.contains("guestinfo"));
        assert_eq!(after.matches("pciBridge").count(), 3);
        assert!(after.contains(r#"ovf:value="web01""#));
        assert!(after.contains(">vmware.cdrom.remotepassthrough<") && !after.contains(".iso<"));
        assert_eq!(metadata(&work, MANIFEST)?, list(&after));
        let files = BTreeSet::from(["workload-disk1.vmdk", "workload-disk2.vmdk"]);
        assert!(shape(&xml, &files).is_err());
        assert_eq!(shape(&after, &files)?, bios(2, 1));
        // A descriptor that is not the one VMware listed is not made valid.
        fs::write(work.join(DESCRIPTOR), &xml).unwrap();
        assert!(tidy(&work).is_err());
        Ok(())
    }

    #[test]
    fn vmware_descriptor_rejects_unprotected_disks_and_extra_settings() {
        let files = BTreeSet::from(["workload-disk1.vmdk", "workload-disk2.vmdk"]);
        assert!(shape(XML, &files).is_ok());
        for altered in [
            XML.replace("workload-disk2.vmdk", "../other-workload.vmdk"),
            XML.replace("workload-disk2.vmdk", "workload-disk1.vmdk"),
            XML.replace("ovf:/disk/d2", "ovf:/disk/d1"),
            XML.replace("tools.syncTimeWithHost", "guestinfo.configuration"),
            XML.replace("tools.syncTimeWithHost", "nvram"),
            XML.replace("tools.syncTimeWithHost", "pciBridge.present"),
            XML.replace("tools.syncTimeWithHost", "pciBridge0:1:2.present"),
            format!("<!DOCTYPE Envelope [<!ENTITY entity SYSTEM 'file:///fixture'>]>{XML}"),
        ] {
            assert!(shape(&altered, &files).is_err());
        }
    }
}
