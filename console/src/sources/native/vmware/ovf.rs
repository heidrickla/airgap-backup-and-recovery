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
const MAX_META: u64 = 4 << 20;
const MAX_MEMBERS: usize = 128;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Shape {
    pub disks: usize,
    pub network: usize,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Header {
    lineage: Lineage,
    members: BTreeMap<String, u64>,
}

fn member_name(name: &str) -> bool {
    crate::validate::name_ok(name, 180)
        && (matches!(name, DESCRIPTOR | MANIFEST) || name.ends_with(".vmdk"))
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
            && (matches!(
                node.tag_name().name(),
                "Property" | "VirtualSystemCollection"
            ) || node
                .attributes()
                .any(|a| a.name() == "key" && a.value().starts_with("guestinfo."))
                || node.tag_name().name() == "ExtraConfig" && !supported_extra(node))
    }) {
        return Err("The OVF descriptor contains guest properties, extra configuration or multiple workloads".into());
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
    })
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
    )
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

pub(super) fn build(
    root: &Path,
    bundle: &Path,
    lineage: &Lineage,
    disk_count: usize,
    network_count: usize,
) -> Res<()> {
    let checksums = metadata(root, MANIFEST)?;
    let checksums = manifest(&checksums)?;
    let shape = inspect(&metadata(root, DESCRIPTOR)?, &checksums)?;
    if shape
        != (Shape {
            disks: disk_count,
            network: network_count,
        })
    {
        return Err(
            "The OVF descriptor does not preserve the selected VMware disks and adapters".into(),
        );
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
    let shape = inspect(&metadata(root, DESCRIPTOR)?, &checksums)?;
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
        assert!(build(&source, &bundle, &lineage, 3, 1).is_err());
        build(&source, &bundle, &lineage, 2, 1)?;
        let wrong = Lineage {
            source: "replacement".into(),
            ..lineage.clone()
        };
        assert!(extract(&bundle, &target, &wrong).is_err());
        assert_eq!(
            extract_replica(&bundle, &target, &lineage)?,
            Shape {
                disks: 2,
                network: 1
            }
        );
        for (name, content) in files {
            assert_eq!(fs::read(target.join(name)).unwrap(), content);
        }
        fs::write(source.join("workload-disk2.vmdk"), b"KDMV\0sector A").unwrap();
        assert!(build(&source, &temp.join("wrong.bundle"), &lineage, 2, 1).is_err());
        let nic = "<Item><rasd:ResourceType>10</rasd:ResourceType><rasd:Connection>isolated</rasd:Connection></Item>";
        let two_nics = XML.replace(nic, &nic.repeat(2));
        files[0].1 = two_nics.as_bytes();
        write_fixture(&source, &files);
        let historical = temp.join("two-nic.bundle");
        build(&source, &historical, &lineage, 2, 2)?;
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
    fn vmware_descriptor_rejects_unprotected_disks_and_guest_properties() {
        let files = BTreeSet::from(["workload-disk1.vmdk", "workload-disk2.vmdk"]);
        assert!(shape(XML, &files).is_ok());
        for altered in [
            XML.replace("workload-disk2.vmdk", "../other-workload.vmdk"),
            XML.replace("workload-disk2.vmdk", "workload-disk1.vmdk"),
            XML.replace("ovf:/disk/d2", "ovf:/disk/d1"),
            XML.replace("tools.syncTimeWithHost", "guestinfo.configuration"),
            XML.replace(
                "<Info>Fixture workload</Info>",
                "<ProductSection><Property ovf:key=\"instance.environment\"/></ProductSection>",
            ),
            format!("<!DOCTYPE Envelope [<!ENTITY entity SYSTEM 'file:///fixture'>]>{XML}"),
        ] {
            assert!(shape(&altered, &files).is_err());
        }
    }
}
