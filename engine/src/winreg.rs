//! A read-only parser for Windows registry hive files (the regf format), enough to walk keys by
//! name and read their values. Every offset a hive holds is bounds-checked against the file, so
//! a malformed or hostile hive is an error, never a panic or a read outside the buffer.

use crate::util::Res;

/// The largest hive read. SYSTEM hives run from about 10 MB to a few hundred on busy servers.
pub const MAX_HIVE: u64 = 256 << 20;
/// Hive bins start after the 4 KiB base block; every cell offset is relative to this.
const BASE: usize = 4096;
const NK_NAME: usize = 76;
const VK_NAME: usize = 20;
/// From hive version 1.4 on, value data longer than this sits in a big-data (`db`) record,
/// which no value read here (Start, ImagePath, Current) ever needs.
const BIG_DATA: usize = 16344;

pub const REG_SZ: u32 = 1;
pub const REG_EXPAND_SZ: u32 = 2;
pub const REG_DWORD: u32 = 4;

#[derive(Debug, Clone, PartialEq)]
pub enum Data {
    Dword(u32),
    Str(String),
    Other { kind: u32, len: usize },
}

impl Data {
    pub fn dword(&self) -> Option<u32> {
        match self {
            Data::Dword(v) => Some(*v),
            _ => None,
        }
    }
    pub fn string(self) -> Option<String> {
        match self {
            Data::Str(s) => Some(s),
            _ => None,
        }
    }
}

/// A key in a hive: the offset of its `nk` cell.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Key(u32);

pub struct Hive {
    data: Vec<u8>,
    root: Key,
    minor: u32,
    /// The base block's two sequence numbers differ: the hive has changes still in its
    /// .LOG1/.LOG2 files, so values read from it alone can be older than the guest's.
    pub dirty: bool,
}

pub fn check_size(len: u64) -> Res<()> {
    if len > MAX_HIVE {
        return Err(format!(
            "the hive is {len} bytes, over the {MAX_HIVE}-byte limit"
        ));
    }
    Ok(())
}

fn bytes(b: &[u8], at: usize, len: usize) -> Res<&[u8]> {
    at.checked_add(len)
        .and_then(|end| b.get(at..end))
        .ok_or_else(|| format!("a field at {at:#x} runs past its cell"))
}

fn rd16(b: &[u8], at: usize) -> Res<u16> {
    Ok(u16::from_le_bytes(
        bytes(b, at, 2)?.try_into().map_err(|_| "u16")?,
    ))
}

fn rd32(b: &[u8], at: usize) -> Res<u32> {
    Ok(u32::from_le_bytes(
        bytes(b, at, 4)?.try_into().map_err(|_| "u32")?,
    ))
}

fn utf16(b: &[u8]) -> String {
    let units: Vec<u16> = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .take_while(|&u| u != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

/// A key or value name: Latin-1 when the hive stored it compressed, otherwise UTF-16LE.
fn name_of(b: &[u8], compressed: bool) -> String {
    if compressed {
        b.iter().map(|&c| char::from(c)).collect()
    } else {
        utf16(b)
    }
}

/// Registry names compare without regard to case.
fn same(a: &str, b: &str) -> bool {
    a.to_uppercase() == b.to_uppercase()
}

/// The base block's checksum: the XOR of its first 127 dwords, with 0 and -1 remapped.
fn checksum(base: &[u8]) -> Res<u32> {
    let x = (0..127).try_fold(0u32, |x, i| rd32(base, i * 4).map(|v| x ^ v))?;
    Ok(match x {
        0 => 1,
        0xFFFF_FFFF => 0xFFFF_FFFE,
        x => x,
    })
}

impl Hive {
    pub fn parse(mut data: Vec<u8>) -> Res<Hive> {
        check_size(data.len() as u64)?;
        if data.len() < BASE || data.get(..4) != Some(b"regf".as_slice()) {
            return Err("not a registry hive: no regf base block".into());
        }
        if checksum(&data)? != rd32(&data, 0x1FC)? {
            return Err("the hive's base block checksum does not match".into());
        }
        let (major, minor) = (rd32(&data, 0x14)?, rd32(&data, 0x18)?);
        if major != 1 {
            return Err(format!("hive format {major}.{minor} is not supported"));
        }
        let dirty = rd32(&data, 4)? != rd32(&data, 8)?;
        let root = Key(rd32(&data, 0x24)?);
        let bins = rd32(&data, 0x28)? as usize;
        let end = BASE
            .checked_add(bins)
            .filter(|&e| bins > 0 && e <= data.len())
            .ok_or("the hive's bins run past the end of the file")?;
        if data.get(BASE..BASE + 4) != Some(b"hbin".as_slice()) {
            return Err("the hive has no first hbin".into());
        }
        data.truncate(end);
        let h = Hive {
            data,
            root,
            minor,
            dirty,
        };
        h.nk(h.root)?;
        Ok(h)
    }

    /// The body of the allocated cell at `off`, checked to lie inside the hive bins.
    fn cell(&self, off: u32) -> Res<&[u8]> {
        let at = BASE
            .checked_add(off as usize)
            .ok_or("a cell offset overflows")?;
        let size = rd32(&self.data, at)
            .map_err(|_| format!("cell {off:#x} lies outside the hive"))? as i32;
        if size >= 0 {
            return Err(format!("cell {off:#x} is not allocated"));
        }
        let len = size.unsigned_abs() as usize;
        if len < 8 {
            return Err(format!("cell {off:#x} is shorter than a cell header"));
        }
        let end = at
            .checked_add(len)
            .filter(|&e| e <= self.data.len())
            .ok_or_else(|| format!("cell {off:#x} runs past the end of the hive"))?;
        Ok(&self.data[at + 4..end])
    }

    fn signed(&self, off: u32, sig: &[u8; 2], what: &str) -> Res<&[u8]> {
        let c = self.cell(off)?;
        if c.get(..2) != Some(sig.as_slice()) {
            return Err(format!("cell {off:#x} is not {what}"));
        }
        Ok(c)
    }

    fn nk(&self, k: Key) -> Res<&[u8]> {
        self.signed(k.0, b"nk", "a key")
    }

    pub fn name(&self, k: Key) -> Res<String> {
        let c = self.nk(k)?;
        let flags = rd16(c, 2)?;
        let len = rd16(c, 72)? as usize;
        Ok(name_of(bytes(c, NK_NAME, len)?, flags & 0x20 != 0))
    }

    pub fn subkeys(&self, k: Key) -> Res<Vec<Key>> {
        let c = self.nk(k)?;
        let mut out = Vec::new();
        if rd32(c, 20)? != 0 {
            self.list(rd32(c, 28)?, true, &mut out)?;
        }
        Ok(out)
    }

    /// A subkey list: `lf`/`lh` (offset and hash pairs), `li` (offsets), or `ri`, a list of those
    /// lists one level deep; an `ri` inside an `ri` is refused, so no list can recurse.
    fn list(&self, off: u32, top: bool, out: &mut Vec<Key>) -> Res<()> {
        let c = self.cell(off)?;
        let n = rd16(c, 2)? as usize;
        match c.get(..2) {
            Some(b"lf" | b"lh") => {
                for i in 0..n {
                    out.push(Key(rd32(c, 4 + i * 8)?));
                }
            }
            Some(b"li") => {
                for i in 0..n {
                    out.push(Key(rd32(c, 4 + i * 4)?));
                }
            }
            Some(b"ri") if top => {
                for i in 0..n {
                    self.list(rd32(c, 4 + i * 4)?, false, out)?;
                }
            }
            _ => return Err(format!("cell {off:#x} is not a subkey list")),
        }
        Ok(())
    }

    pub fn subkey(&self, k: Key, name: &str) -> Res<Option<Key>> {
        for s in self.subkeys(k)? {
            if same(&self.name(s)?, name) {
                return Ok(Some(s));
            }
        }
        Ok(None)
    }

    /// The key at a backslash-separated path below the root, or None if any part is absent.
    pub fn open(&self, path: &str) -> Res<Option<Key>> {
        let mut k = self.root;
        for part in path.split('\\').filter(|p| !p.is_empty()) {
            match self.subkey(k, part)? {
                Some(s) => k = s,
                None => return Ok(None),
            }
        }
        Ok(Some(k))
    }

    pub fn value(&self, k: Key, name: &str) -> Res<Option<Data>> {
        let c = self.nk(k)?;
        let n = rd32(c, 36)? as usize;
        if n == 0 {
            return Ok(None);
        }
        let list = self.cell(rd32(c, 40)?)?;
        for i in 0..n {
            let at = i.checked_mul(4).ok_or("value count overflows")?;
            let vk = self.signed(rd32(list, at)?, b"vk", "a value")?;
            let flags = rd16(vk, 16)?;
            let len = rd16(vk, 2)? as usize;
            if same(&name_of(bytes(vk, VK_NAME, len)?, flags & 1 != 0), name) {
                return self.data_of(vk).map(Some);
            }
        }
        Ok(None)
    }

    fn data_of(&self, vk: &[u8]) -> Res<Data> {
        let raw = rd32(vk, 4)?;
        let off = rd32(vk, 8)?;
        let kind = rd32(vk, 12)?;
        let len = (raw & 0x7FFF_FFFF) as usize;
        if !matches!(kind, REG_SZ | REG_EXPAND_SZ | REG_DWORD) {
            return Ok(Data::Other { kind, len });
        }
        // The top bit marks data of up to four bytes kept in the offset field itself.
        let inline = off.to_le_bytes();
        let buf = if raw & 0x8000_0000 != 0 {
            bytes(&inline, 0, len)?
        } else if len > BIG_DATA && self.minor >= 4 {
            return Err(format!(
                "a value of {len} bytes (big-data record) is not read"
            ));
        } else {
            bytes(self.cell(off)?, 0, len)?
        };
        Ok(match kind {
            REG_DWORD if len >= 4 => Data::Dword(rd32(buf, 0)?),
            REG_DWORD => Data::Other { kind, len },
            _ => Data::Str(utf16(buf)),
        })
    }
}

/// Hives built in memory for the tests: keys with compressed names, DWORDs inline, strings in
/// their own cells, subkeys in an `lh` list, or split over two `li` lists under an `ri`.
#[cfg(test)]
pub mod build {
    pub enum Val {
        Dword(u32),
        Sz(String),
        Bin(Vec<u8>),
    }

    pub struct K {
        pub name: String,
        pub values: Vec<(String, Val)>,
        pub subs: Vec<K>,
    }

    impl K {
        pub fn new(name: &str) -> K {
            K {
                name: name.into(),
                values: vec![],
                subs: vec![],
            }
        }
        pub fn dword(mut self, n: &str, v: u32) -> K {
            self.values.push((n.into(), Val::Dword(v)));
            self
        }
        pub fn sz(mut self, n: &str, v: &str) -> K {
            self.values.push((n.into(), Val::Sz(v.into())));
            self
        }
        pub fn bin(mut self, n: &str, v: &[u8]) -> K {
            self.values.push((n.into(), Val::Bin(v.to_vec())));
            self
        }
        pub fn sub(mut self, k: K) -> K {
            self.subs.push(k);
            self
        }
    }

    fn cell(bins: &mut Vec<u8>, body: &[u8]) -> u32 {
        let off = bins.len();
        let len = (body.len() + 4).div_ceil(8) * 8;
        bins.extend((-(len as i32)).to_le_bytes());
        bins.extend(body);
        bins.resize(off + len, 0);
        off as u32
    }

    fn offsets(sig: &[u8; 2], offs: &[u32], hashes: bool) -> Vec<u8> {
        let mut b = sig.to_vec();
        b.extend((offs.len() as u16).to_le_bytes());
        for o in offs {
            b.extend(o.to_le_bytes());
            if hashes {
                b.extend(0u32.to_le_bytes());
            }
        }
        b
    }

    fn key(bins: &mut Vec<u8>, k: &K, ri: bool) -> u32 {
        let mut vks = Vec::new();
        for (n, v) in &k.values {
            let (size, off, kind) = match v {
                Val::Dword(d) => (0x8000_0004u32, *d, 4u32),
                Val::Sz(s) => {
                    let b: Vec<u8> = s
                        .encode_utf16()
                        .chain([0])
                        .flat_map(u16::to_le_bytes)
                        .collect();
                    (b.len() as u32, cell(bins, &b), 1)
                }
                Val::Bin(b) => (b.len() as u32, cell(bins, b), 3),
            };
            let mut vk = b"vk".to_vec();
            vk.extend((n.len() as u16).to_le_bytes());
            vk.extend(size.to_le_bytes());
            vk.extend(off.to_le_bytes());
            vk.extend(kind.to_le_bytes());
            vk.extend(1u16.to_le_bytes());
            vk.extend(0u16.to_le_bytes());
            vk.extend(n.as_bytes());
            vks.push(cell(bins, &vk));
        }
        let vlist = if vks.is_empty() {
            u32::MAX
        } else {
            let b: Vec<u8> = vks.iter().flat_map(|o| o.to_le_bytes()).collect();
            cell(bins, &b)
        };
        let subs: Vec<u32> = k.subs.iter().map(|s| key(bins, s, ri)).collect();
        let slist = if subs.is_empty() {
            u32::MAX
        } else if ri && subs.len() > 1 {
            let (a, b) = subs.split_at(subs.len() / 2);
            let la = cell(bins, &offsets(b"li", a, false));
            let lb = cell(bins, &offsets(b"li", b, false));
            cell(bins, &offsets(b"ri", &[la, lb], false))
        } else {
            cell(bins, &offsets(b"lh", &subs, true))
        };
        let mut nk = b"nk".to_vec();
        nk.extend(0x20u16.to_le_bytes());
        nk.extend([0u8; 12]);
        nk.extend(0u32.to_le_bytes());
        nk.extend((subs.len() as u32).to_le_bytes());
        nk.extend(0u32.to_le_bytes());
        nk.extend(slist.to_le_bytes());
        nk.extend(u32::MAX.to_le_bytes());
        nk.extend((vks.len() as u32).to_le_bytes());
        nk.extend(vlist.to_le_bytes());
        nk.extend(u32::MAX.to_le_bytes());
        nk.extend(u32::MAX.to_le_bytes());
        nk.extend([0u8; 20]);
        nk.extend((k.name.len() as u16).to_le_bytes());
        nk.extend(0u16.to_le_bytes());
        nk.extend(k.name.as_bytes());
        cell(bins, &nk)
    }

    pub fn fix_checksum(h: &mut [u8]) {
        let sum = super::checksum(h).unwrap();
        h[0x1FC..0x200].copy_from_slice(&sum.to_le_bytes());
    }

    pub fn hive(root: &K) -> Vec<u8> {
        hive_with(root, false, false)
    }

    pub fn hive_with(root: &K, ri: bool, dirty: bool) -> Vec<u8> {
        let mut bins = vec![0u8; 32];
        let root_off = key(&mut bins, root, ri);
        let size = bins.len().div_ceil(4096) * 4096;
        if size > bins.len() {
            // The rest of the bin is one free cell, as in a real hive.
            let pad = (size - bins.len()) as i32;
            bins.extend(pad.to_le_bytes());
            bins.resize(size, 0);
        }
        bins[..4].copy_from_slice(b"hbin");
        bins[8..12].copy_from_slice(&(size as u32).to_le_bytes());
        let mut h = vec![0u8; 4096];
        let put =
            |h: &mut Vec<u8>, at: usize, v: u32| h[at..at + 4].copy_from_slice(&v.to_le_bytes());
        h[..4].copy_from_slice(b"regf");
        put(&mut h, 4, 1);
        put(&mut h, 8, if dirty { 2 } else { 1 });
        put(&mut h, 0x14, 1);
        put(&mut h, 0x18, 5);
        put(&mut h, 0x20, 1);
        put(&mut h, 0x24, root_off);
        put(&mut h, 0x28, size as u32);
        put(&mut h, 0x2C, 1);
        fix_checksum(&mut h);
        h.extend(bins);
        h
    }
}

#[cfg(test)]
mod tests {
    use super::build::{K, fix_checksum, hive, hive_with};
    use super::*;

    fn sample() -> K {
        K::new("ROOT")
            .sub(K::new("Select").dword("Current", 1))
            .sub(
                K::new("ControlSet001").sub(
                    K::new("Services")
                        .sub(
                            K::new("viostor")
                                .dword("Start", 0)
                                .sz("ImagePath", "\\SystemRoot\\System32\\drivers\\viostor.sys")
                                .bin("Blob", &[1, 2, 3]),
                        )
                        .sub(K::new("netkvm").dword("Start", 3))
                        .sub(K::new("Tcpip")),
                ),
            )
    }

    #[test]
    fn keys_and_values_by_name_ignoring_case() {
        for ri in [false, true] {
            let h = Hive::parse(hive_with(&sample(), ri, false)).unwrap();
            assert!(!h.dirty);
            assert_eq!(h.name(h.root).unwrap(), "ROOT");
            let k = h.open("controlset001\\SERVICES\\VioStor").unwrap().unwrap();
            assert_eq!(h.name(k).unwrap(), "viostor");
            assert_eq!(h.value(k, "start").unwrap(), Some(Data::Dword(0)));
            assert_eq!(
                h.value(k, "ImagePath")
                    .unwrap()
                    .and_then(Data::string)
                    .as_deref(),
                Some("\\SystemRoot\\System32\\drivers\\viostor.sys")
            );
            assert_eq!(
                h.value(k, "Blob").unwrap(),
                Some(Data::Other { kind: 3, len: 3 })
            );
            assert_eq!(h.value(k, "Group").unwrap(), None);
            assert_eq!(h.open("ControlSet001\\Services\\vioscsi").unwrap(), None);
            assert_eq!(h.open("ControlSet002\\Services").unwrap(), None);
            let s = h.open("ControlSet001\\Services").unwrap().unwrap();
            assert_eq!(h.subkeys(s).unwrap().len(), 3, "ri={ri}");
            assert_eq!(h.open("").unwrap(), Some(h.root));
        }
    }

    fn refused(b: Vec<u8>) -> String {
        Hive::parse(b).err().expect("refused")
    }

    #[test]
    fn a_dirty_hive_says_so() {
        assert!(
            Hive::parse(hive_with(&sample(), false, true))
                .unwrap()
                .dirty
        );
    }

    #[test]
    fn malformed_hives_are_refused() {
        let good = hive(&sample());
        assert!(Hive::parse(vec![]).is_err());
        assert!(Hive::parse(good[..4096].to_vec()).is_err());
        let mut b = good.clone();
        b[0] = b'x';
        assert!(refused(b).contains("regf"));
        let mut b = good.clone();
        b[0x30] ^= 1;
        assert!(refused(b).contains("checksum"));
        let mut b = good.clone();
        b[0x28..0x2C].copy_from_slice(&u32::MAX.to_le_bytes());
        fix_checksum(&mut b);
        assert!(refused(b).contains("past the end"));
        let mut b = good.clone();
        b[0x24..0x28].copy_from_slice(&0x7000_0000u32.to_le_bytes());
        fix_checksum(&mut b);
        assert!(refused(b).contains("outside"));
        let mut b = good.clone();
        b[0x24..0x28].copy_from_slice(&0u32.to_le_bytes());
        fix_checksum(&mut b);
        assert!(Hive::parse(b).is_err(), "the hbin header is no key");
        assert!(check_size(MAX_HIVE).is_ok());
        assert!(check_size(MAX_HIVE + 1).unwrap_err().contains("limit"));
    }

    #[test]
    fn big_data_values_are_refused_not_misread() {
        let long = "x".repeat(BIG_DATA);
        let h = Hive::parse(hive(&K::new("R").sz("Long", &long))).unwrap();
        let e = h.value(h.root, "Long").unwrap_err();
        assert!(e.contains("big-data"), "{e}");
    }

    /// Every key and value reachable from the root, to a fixed depth (a corrupted list can
    /// point back at an ancestor).
    fn walk(h: &Hive, k: Key, depth: usize) {
        let _ = h.name(k);
        for v in ["Start", "ImagePath", "Current", "absent"] {
            let _ = h.value(k, v);
        }
        if depth < 6
            && let Ok(subs) = h.subkeys(k)
        {
            for s in subs {
                walk(h, s, depth + 1);
            }
        }
    }

    /// The guard test: a hive cut short anywhere, or with any byte corrupted, is read or refused
    /// with an error, never a panic; every offset it holds is checked against the buffer.
    #[test]
    fn no_corruption_or_truncation_panics() {
        let good = hive_with(&sample(), true, false);
        for cut in 0..good.len() {
            if let Ok(h) = Hive::parse(good[..cut].to_vec()) {
                walk(&h, h.root, 0);
            }
        }
        for at in 0..good.len() {
            for v in [0x00, 0x7F, 0x80, 0xFF] {
                let mut b = good.clone();
                b[at] = v;
                if at < 0x1FC {
                    fix_checksum(&mut b);
                }
                if let Ok(h) = Hive::parse(b) {
                    walk(&h, h.root, 0);
                }
            }
        }
    }
}
