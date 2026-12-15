//! Read the native oVirt appliance without extracting it or opening a guest disk.
use super::*;
use roxmltree::{Document, Node};
use std::collections::BTreeMap;
use std::io::{Seek, SeekFrom};

#[cfg(test)]
mod tests;

const OVF: &str = "http://schemas.dmtf.org/ovf/envelope/1";
const RASD: &str =
    "http://schemas.dmtf.org/wbem/wscim/1/cim-schema/2/CIM_ResourceAllocationSettingData";
const MAX_DISKS: usize = 128;
const MAX_METADATA: u64 = 4 << 20;
const TAR_BLOCK: u64 = 512;
const NIL: &str = "00000000-0000-0000-0000-000000000000";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Appliance {
    disk_ids: BTreeSet<String>,
}

fn uuid(s: &str) -> bool {
    s.len() == 36
        && s != NIL
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_digit() || matches!(b, b'a'..=b'f'),
        })
}

impl Appliance {
    pub(super) fn check(&self, identity: &str) -> Res<()> {
        if !uuid(identity)
            || self.disk_ids.is_empty()
            || self.disk_ids.len() > MAX_DISKS
            || !self.disk_ids.iter().all(|id| uuid(id))
        {
            return Err("Set the VM UUID and all disk UUIDs in lowercase".into());
        }
        Ok(())
    }

    pub(super) fn verify(&self, identity: &str, input: &mut File) -> Res<()> {
        verify(input, identity, Some(&self.disk_ids))
    }
}

fn verify_container(input: &mut File) -> Res<(String, BTreeMap<String, u64>)> {
    let len = input
        .metadata()
        .map_err(|_| "Cannot inspect oVirt appliance")?
        .len();
    let mut xml = None;
    let mut members = BTreeMap::new();
    let mut end = 0u64;
    let mut pax = None;
    for count in 0.. {
        input
            .seek(SeekFrom::Start(end))
            .map_err(|_| "Cannot seek in oVirt appliance")?;
        let mut header_bytes = [0u8; TAR_BLOCK as usize];
        input
            .read_exact(&mut header_bytes)
            .map_err(|_| "The oVirt appliance archive is truncated")?;
        if header_bytes.iter().all(|b| *b == 0) {
            break;
        }
        if count >= (MAX_DISKS * 2 + 3) * 2 {
            return Err("Too many oVirt appliance archive members".into());
        }
        let header = tar::Header::from_byte_slice(&header_bytes);
        let checksum: u32 = header_bytes[..148]
            .iter()
            .chain(&header_bytes[156..])
            .map(|&b| u32::from(b))
            .sum::<u32>()
            + 8 * u32::from(b' ');
        if header.cksum().ok() != Some(checksum) {
            return Err("Invalid oVirt appliance archive header checksum".into());
        }
        let raw = header
            .entry_size()
            .map_err(|_| "Invalid oVirt archive member size")?;
        let kind = header.entry_type();
        let bytes = if kind.is_pax_local_extensions() && pax.is_none() {
            raw
        } else if kind.is_file() {
            let size = pax.take().flatten().unwrap_or(raw);
            if raw != 0 && size != raw {
                return Err("Conflicting oVirt archive member sizes".into());
            }
            size
        } else {
            return Err("Unsupported tar entry in the oVirt appliance".into());
        };
        end = bytes
            .div_ceil(TAR_BLOCK)
            .checked_add(1)
            .and_then(|n| n.checked_mul(TAR_BLOCK))
            .and_then(|n| end.checked_add(n))
            .filter(|n| *n <= len)
            .ok_or("The oVirt appliance archive is truncated")?;
        let mut entry = (&mut *input).take(bytes);
        if kind.is_pax_local_extensions() {
            pax = Some(pax_size(&mut entry, bytes)?);
            continue;
        }
        let name = header.path_bytes();
        let name = std::str::from_utf8(&name).map_err(|_| "Invalid oVirt archive member name")?;
        match name {
            "vm.ovf" if xml.is_none() && (1..=MAX_METADATA).contains(&bytes) => {
                let mut descriptor = String::new();
                entry
                    .read_to_string(&mut descriptor)
                    .map_err(|_| "Cannot read the oVirt VM descriptor")?;
                if descriptor.len() as u64 != bytes {
                    return Err("The oVirt VM descriptor is truncated".into());
                }
                xml = Some(descriptor);
            }
            "tpm.dat" | "nvram.dat"
                if (1..=MAX_METADATA).contains(&bytes)
                    && members.insert(name.to_owned(), bytes).is_none() => {}
            "pad" if bytes <= 3072 && bytes.is_multiple_of(TAR_BLOCK) => {
                zeroes(&mut entry, bytes)?;
            }
            _ if uuid(name) && members.insert(name.to_owned(), bytes).is_none() => {
                qcow2(&mut entry, bytes)?;
            }
            _ => return Err("Unexpected or duplicate member in the oVirt appliance".into()),
        }
    }
    let trailer = len.checked_sub(end).ok_or("Invalid oVirt archive length")?;
    if pax.is_some() || !(1024..=10240).contains(&trailer) || !trailer.is_multiple_of(TAR_BLOCK) {
        return Err("Missing or invalid oVirt archive terminator".into());
    }
    input
        .seek(SeekFrom::Start(end))
        .map_err(|_| "Cannot seek in oVirt appliance")?;
    zeroes(input, trailer)?;
    Ok((
        xml.ok_or("The oVirt appliance has no VM descriptor")?,
        members,
    ))
}

// Older producers can use a local PAX header for fractional mtime and large sizes.
// Allow only those keys so readers cannot disagree about member paths or types.
fn pax_size(mut input: impl Read, bytes: u64) -> Res<Option<u64>> {
    if !(1..=TAR_BLOCK).contains(&bytes) {
        return Err("Invalid oVirt appliance PAX header size".into());
    }
    let mut buf = [0u8; TAR_BLOCK as usize];
    let data = &mut buf[..bytes as usize];
    input
        .read_exact(data)
        .map_err(|_| "Truncated oVirt appliance PAX header")?;
    let mut size = None;
    let mut time = false;
    let mut count = 0;
    for field in tar::PaxExtensions::new(data) {
        let field = field.map_err(|_| "Malformed oVirt appliance PAX field")?;
        match field.key().ok() {
            Some("mtime")
                if !time
                    && field
                        .value()
                        .ok()
                        .and_then(|s| s.parse::<f64>().ok())
                        .is_some_and(f64::is_finite) =>
            {
                time = true;
            }
            Some("size") if size.is_none() => {
                size = Some(
                    field
                        .value()
                        .ok()
                        .and_then(|s| s.parse().ok())
                        .ok_or("Invalid oVirt appliance PAX member size")?,
                );
            }
            _ => return Err("Unsupported or duplicate oVirt appliance PAX field".into()),
        }
        count += 1;
    }
    if !data.ends_with(b"\n") || data.iter().filter(|&&b| b == b'\n').count() != count {
        return Err("Malformed oVirt appliance PAX data".into());
    }
    Ok(size)
}

fn zeroes(mut input: impl Read, size: u64) -> Res<()> {
    let mut buf = [0u8; 10240];
    let expected = &mut buf[..size as usize];
    input
        .read_exact(expected)
        .map_err(|_| "The oVirt appliance archive is truncated")?;
    if expected.iter().any(|b| *b != 0) {
        return Err(
            "The oVirt appliance has nonzero padding or data after its final member".into(),
        );
    }
    Ok(())
}

fn qcow2(mut input: impl Read, bytes: u64) -> Res<()> {
    let mut header = [0u8; 104];
    input
        .read_exact(&mut header[..72])
        .map_err(|_| "An oVirt disk is missing its QCOW2 header")?;
    let u32_at = |h: &[u8], n| u32::from_be_bytes(h[n..n + 4].try_into().unwrap());
    let u64_at = |h: &[u8], n| u64::from_be_bytes(h[n..n + 8].try_into().unwrap());
    let version = u32_at(&header, 4);
    let bits = u32_at(&header, 20);
    if &header[..4] != b"QFI\xfb"
        || !matches!(version, 2 | 3)
        || !(9..=21).contains(&bits)
        || u64_at(&header, 8) != 0
        || u32_at(&header, 16) != 0
        || u64_at(&header, 24) == 0
        || u32_at(&header, 32) != 0
        || u32_at(&header, 60) != 0
        || u64_at(&header, 64) != 0
    {
        return Err("An oVirt disk is not a standalone, unencrypted QCOW2 image".into());
    }
    let cluster = 1u64 << bits;
    if version == 3 {
        input
            .read_exact(&mut header[72..])
            .map_err(|_| "An oVirt disk has a truncated QCOW2 header")?;
        let header_size = u64::from(u32_at(&header, 100));
        if u64_at(&header, 72) != 0
            || u32_at(&header, 96) > 6
            || !(104..=cluster).contains(&header_size)
            || !header_size.is_multiple_of(8)
        {
            return Err("An oVirt disk has incompatible QCOW2 features".into());
        }
    }
    let l1 = u64::from(u32_at(&header, 36));
    let table_in_member = |offset: u64, length| {
        offset >= cluster
            && offset.is_multiple_of(cluster)
            && length > 0
            && length <= bytes.saturating_sub(offset)
    };
    if l1 < u64_at(&header, 24).div_ceil(cluster * (cluster / 8))
        || !table_in_member(u64_at(&header, 40), l1 * 8)
        || !table_in_member(
            u64_at(&header, 48),
            u64::from(u32_at(&header, 56)) * cluster,
        )
    {
        return Err("An oVirt disk has missing or truncated QCOW2 tables".into());
    }
    Ok(())
}

fn unique<'a, 'i>(mut nodes: impl Iterator<Item = Node<'a, 'i>>) -> Res<Node<'a, 'i>> {
    let node = nodes
        .next()
        .ok_or("Missing required oVirt descriptor section")?;
    if nodes.next().is_some() {
        return Err("Duplicate required oVirt descriptor section".into());
    }
    Ok(node)
}

fn children<'a, 'i>(node: Node<'a, 'i>, name: &'static str) -> impl Iterator<Item = Node<'a, 'i>> {
    node.children().filter(move |n| n.has_tag_name((OVF, name)))
}

// The native OVA writer assigns distinct IDs to a VM disk and to its exported
// volume. The archive entry is named for the volume, while hardware uses the disk ID.
fn descriptor(
    xml: &str,
    vm: &str,
    archived: &BTreeMap<String, u64>,
    expected: Option<&BTreeSet<String>>,
) -> Res<()> {
    let doc = Document::parse(xml).map_err(|_| "Invalid oVirt OVF descriptor")?;
    let root = doc.root_element();
    if !root.has_tag_name((OVF, "Envelope")) {
        return Err("Expected an oVirt OVF envelope".into());
    }
    let vm_node = unique(
        root.descendants()
            .filter(|n| n.has_tag_name((OVF, "VirtualSystem"))),
    )?;
    if vm_node.parent() != Some(root) || vm_node.attribute((OVF, "id")) != Some(vm) {
        return Err("The appliance VM UUID does not match the enrolled source".into());
    }
    unique(children(vm_node, "OperatingSystemSection"))?;
    if vm_node
        .children()
        .any(|n| matches!(n.tag_name().name(), "kernel_url" | "initrd_url"))
    {
        return Err("The oVirt appliance requires external boot files".into());
    }

    let mut refs = BTreeSet::new();
    for n in children(unique(children(root, "References"))?, "File") {
        let name = n
            .attribute((OVF, "href"))
            .ok_or("Missing oVirt file reference")?;
        let size = n
            .attribute((OVF, "size"))
            .and_then(|n| n.parse().ok())
            .ok_or("Missing oVirt archive file size")?;
        if n.attribute((OVF, "id")) != Some(name)
            || archived.get(name) != Some(&size)
            || !refs.insert(name)
        {
            return Err(
                "An oVirt file reference is missing, duplicated or has a different size".into(),
            );
        }
    }
    if refs.len() != archived.len() {
        return Err("The oVirt descriptor does not cover every archive file".into());
    }

    let mut disks = BTreeSet::new();
    let mut volumes = BTreeSet::new();
    for n in children(unique(children(root, "DiskSection"))?, "Disk") {
        let id = |key| {
            n.attribute((OVF, key))
                .filter(|s| uuid(s))
                .ok_or("Invalid oVirt disk or volume UUID")
        };
        let disk = id("diskId")?;
        let volume = id("fileRef")?;
        if n.attribute((OVF, "disk_storage_type"))
            .is_some_and(|s| s != "IMAGE")
            || n.attribute((OVF, "volume-format"))
                .is_some_and(|s| s != "COW")
            || n.attribute((OVF, "parentRef"))
                .is_some_and(|s| !s.is_empty())
            || !refs.contains(volume)
            || !disks.insert(disk)
            || !volumes.insert(volume)
        {
            return Err(
                "An oVirt disk is duplicated, incomplete or depends on another image".into(),
            );
        }
    }
    let mut attached = BTreeSet::new();
    for item in children(unique(children(vm_node, "VirtualHardwareSection"))?, "Item") {
        let fields = |name| {
            item.children()
                .filter(move |n| n.has_tag_name((RASD, name)))
        };
        let kind = unique(fields("ResourceType"))?;
        if kind.text() == Some("17") {
            let resource = unique(fields("HostResource"))?;
            let id = resource
                .text()
                .and_then(|s| s.strip_prefix("ovf:/disk/"))
                .filter(|id| disks.contains(id))
                .ok_or("Invalid oVirt disk attachment")?;
            if !attached.insert(id) {
                return Err("Duplicate oVirt disk attachment".into());
            }
        } else {
            for resource in fields("HostResource") {
                let name = resource.text().and_then(|s| s.strip_prefix("ovf:/file/"));
                if name != Some("tpm.dat") || !refs.contains("tpm.dat") {
                    return Err("The oVirt appliance refers to external hardware data".into());
                }
            }
        }
    }
    if disks.is_empty()
        || disks.len() > MAX_DISKS
        || disks != attached
        || !volumes
            .iter()
            .copied()
            .eq(refs.iter().copied().filter(|name| uuid(name)))
        || expected.is_some_and(|ids| !disks.iter().copied().eq(ids.iter().map(String::as_str)))
    {
        return Err(
            "The oVirt appliance does not contain exactly the expected attached disks".into(),
        );
    }
    Ok(())
}

pub(super) fn verify(input: &mut File, vm: &str, expected: Option<&BTreeSet<String>>) -> Res<()> {
    let (xml, disks) = verify_container(input)?;
    descriptor(&xml, vm, &disks, expected)?;
    input
        .rewind()
        .map_err(|_| "Cannot rewind oVirt appliance".into())
}
