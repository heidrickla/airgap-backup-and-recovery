//! The proxy protocol: `airgap-engine proxy-serve` on an `airgap-proxy-<host>` VM, reached over
//! ssh with a per-proxy key whose `authorized_keys` line forces that one command.
//!
//! The proxy reads and writes only disks the engine hot-added to it. It hashes and compresses
//! what it reads, so only zstd frames cross the network; it holds no repository key, and nothing
//! it handles touches its own disk. Integers are little-endian; a string is `u16 len, bytes`.
//!
//! - `S`: status. Reply `ok, u32 len, JSON {version, hostname, devices: [..]}`.
//! - `C`: rescan the SCSI buses for hot-added disks. Reply `ok`.
//! - `R dev, u64 offset, u32 len, u32 block`: read `len` bytes in `block`-sized pieces. Reply
//!   `ok, u32 n`, then per piece `id[32], u32 plain_len, u32 zlen, zstd[zlen]`.
//! - `W dev, u32 n, (u64 offset, u32 plain_len, id[32], u32 zlen, zstd[zlen]){n}`: write. Each
//!   frame is decompressed and checked against its id before it is written. Reply `ok, u32 n`.
//! - `F dev`: fdatasync, then drop the device's cached pages so later reads come from the disk.
//! - `H dev, u32 n, (u64 offset, u32 len){n}`: BLAKE3 of each range. Reply `ok, id[32]{n}`.
//! - `U u32 len, bytes, id[32]`: replace the proxy's own binary, checked by its BLAKE3.
//! - `Q`: quit.
//!
//! Every reply starts with a status byte: 0 ok, 1 error followed by `u32 len, message`.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use rayon::prelude::*;
use serde_json::{Value, json};

use crate::hash::{Id, cpu_hash};
use crate::util::Res;

/// zstd level for blocks a proxy reads: the store's own level, so a frame can be sealed as is.
pub const ZSTD_LEVEL: i32 = 3;
const MAX_READ: u32 = 64 << 20;
const MAX_PIECE: u32 = 16 << 20;
const MAX_N: u32 = 1 << 16;
/// Requests in flight per stream: enough to keep the proxy busy across a round trip, few
/// enough that a reader that stops never leaves the sender blocked on a full pipe.
const WINDOW: usize = 4;
pub const PROXY_BIN: &str = "/usr/bin/airgap-engine";

/// Older proxies still start the engine from their original forced command.
/// Update that executable until the proxy is rebuilt with a new seed.
pub fn proxy_update_path(exe: &Path) -> Res<&Path> {
    if exe == Path::new(PROXY_BIN) || exe == Path::new("/usr/local/bin/airgap-engine") {
        Ok(exe)
    } else {
        Err("Unknown proxy executable location".into())
    }
}

fn io(e: std::io::Error) -> String {
    e.to_string()
}

fn r_u8(r: &mut impl Read) -> Res<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b).map_err(io)?;
    Ok(b[0])
}
fn r_u16(r: &mut impl Read) -> Res<u16> {
    let mut b = [0u8; 2];
    r.read_exact(&mut b).map_err(io)?;
    Ok(u16::from_le_bytes(b))
}
fn r_u32(r: &mut impl Read) -> Res<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).map_err(io)?;
    Ok(u32::from_le_bytes(b))
}
fn r_u64(r: &mut impl Read) -> Res<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b).map_err(io)?;
    Ok(u64::from_le_bytes(b))
}
fn r_id(r: &mut impl Read) -> Res<Id> {
    let mut b = [0u8; 32];
    r.read_exact(&mut b).map_err(io)?;
    Ok(b)
}
fn r_bytes(r: &mut impl Read, n: usize) -> Res<Vec<u8>> {
    let mut b = vec![0u8; n];
    r.read_exact(&mut b).map_err(io)?;
    Ok(b)
}
fn r_str(r: &mut impl Read) -> Res<String> {
    let n = r_u16(r)? as usize;
    if n > 256 {
        return Err("string too long".into());
    }
    String::from_utf8(r_bytes(r, n)?).map_err(|_| "string is not UTF-8".to_string())
}
fn w_str(w: &mut impl Write, s: &str) -> Res<()> {
    w.write_all(&(s.len() as u16).to_le_bytes()).map_err(io)?;
    w.write_all(s.as_bytes()).map_err(io)
}

/// Reads the status byte of a reply; an error reply becomes `Err(message)`.
fn r_status(r: &mut impl Read) -> Res<()> {
    match r_u8(r)? {
        0 => Ok(()),
        1 => {
            let n = r_u32(r)? as usize;
            let m = r_bytes(r, n.min(1 << 16))?;
            Err(format!("proxy: {}", String::from_utf8_lossy(&m)))
        }
        b => Err(format!("proxy protocol: status byte {b}")),
    }
}

/// A uuid or WWN in one shape: lowercase hex digits only, without a `naa.` prefix.
pub fn norm_id(s: &str) -> String {
    let s = s.trim().to_ascii_lowercase();
    let s = s.strip_prefix("naa.").unwrap_or(&s);
    s.chars().filter(char::is_ascii_hexdigit).collect()
}

// ---------------------------------------------------------------- the proxy's side

/// The block devices a proxy may serve. The real one reads /sys; tests use files.
pub trait Devices {
    fn list(&self) -> Vec<Value>;
    /// Opens the device whose WWN is `id`, refusing one that is in use (mounted, or held by a
    /// device mapper): the proxy's own disk is never served.
    fn open(&self, id: &str, write: bool) -> Res<File>;
    fn rescan(&self) -> Res<()>;
}

pub struct SysBlock;

/// Keeps the proxy's own system from claiming a hot-added disk: LVM's udev autoactivation would
/// activate the guest's volume groups on it, and multipathd would map it, and either holds the
/// device. Run at every `proxy-serve` start, before any disk is attached; idempotent.
pub fn harden() {
    // Ubuntu ships the autoactivation rule as 69-lvm.rules, upstream as 69-dm-lvm.rules; an
    // empty file of the same name in /etc masks either.
    let mut changed = false;
    for name in ["69-lvm.rules", "69-dm-lvm.rules"] {
        let rule = Path::new("/etc/udev/rules.d").join(name);
        if std::fs::metadata(&rule)
            .map(|m| m.len() != 0)
            .unwrap_or(true)
            && std::fs::write(&rule, b"").is_ok()
        {
            changed = true;
        }
    }
    if changed {
        let _ = std::process::Command::new("udevadm")
            .args(["control", "--reload"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    let marker = Path::new("/etc/airgap-proxy-multipath-off");
    if !marker.exists() {
        let ok = std::process::Command::new("systemctl")
            .args([
                "disable",
                "--now",
                "multipathd.service",
                "multipathd.socket",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            let _ = std::fs::write(marker, b"");
        }
    }
}

/// The NAA designator (logical unit association) of a VPD page 0x83, as lowercase hex. With
/// `disk.EnableUUID=TRUE`, ESXi puts the vmdk's `backing.uuid` there.
pub fn vpd83_naa(page: &[u8]) -> Option<String> {
    if page.len() < 4 || page[1] != 0x83 {
        return None;
    }
    let end = (4 + u16::from_be_bytes([page[2], page[3]]) as usize).min(page.len());
    let mut at = 4;
    while at + 4 <= end {
        let (assoc, kind, len) = ((page[at + 1] >> 4) & 3, page[at + 1] & 0xf, page[at + 3]);
        let id = page.get(at + 4..at + 4 + len as usize)?;
        if kind == 3 && assoc == 0 {
            return Some(id.iter().map(|b| format!("{b:02x}")).collect());
        }
        at += 4 + len as usize;
    }
    None
}

/// INQUIRY for VPD page 0x83 through SG_IO. The kernel does not read VPD pages of a device that
/// reports an old SCSI level, which leaves sysfs `wwid` empty for ESXi's virtual disks.
fn sg_inquiry_83(dev: &Path) -> Option<Vec<u8>> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    #[repr(C)]
    struct SgIoHdr {
        interface_id: i32,
        dxfer_direction: i32,
        cmd_len: u8,
        mx_sb_len: u8,
        iovec_count: u16,
        dxfer_len: u32,
        dxferp: *mut u8,
        cmdp: *const u8,
        sbp: *mut u8,
        timeout: u32,
        flags: u32,
        pack_id: i32,
        usr_ptr: *mut u8,
        status: u8,
        masked_status: u8,
        msg_status: u8,
        sb_len_wr: u8,
        host_status: u16,
        driver_status: u16,
        resid: i32,
        duration: u32,
        info: u32,
    }
    const SG_IO: libc::c_ulong = 0x2285;
    const SG_DXFER_FROM_DEV: i32 = -3;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(dev)
        .ok()?;
    let cdb = [0x12u8, 0x01, 0x83, 0x00, 0xff, 0x00];
    let mut buf = [0u8; 255];
    let mut sense = [0u8; 32];
    let mut h = SgIoHdr {
        interface_id: b'S' as i32,
        dxfer_direction: SG_DXFER_FROM_DEV,
        cmd_len: cdb.len() as u8,
        mx_sb_len: sense.len() as u8,
        iovec_count: 0,
        dxfer_len: buf.len() as u32,
        dxferp: buf.as_mut_ptr(),
        cmdp: cdb.as_ptr(),
        sbp: sense.as_mut_ptr(),
        timeout: 5000,
        flags: 0,
        pack_id: 0,
        usr_ptr: std::ptr::null_mut(),
        status: 0,
        masked_status: 0,
        msg_status: 0,
        sb_len_wr: 0,
        host_status: 0,
        driver_status: 0,
        resid: 0,
        duration: 0,
        info: 0,
    };
    // SAFETY: every pointer in `h` refers to a live local buffer of the stated length.
    let rc = unsafe { libc::ioctl(f.as_raw_fd(), SG_IO as _, &mut h as *mut SgIoHdr) };
    if rc != 0 || h.status != 0 || h.host_status != 0 || h.driver_status != 0 {
        return None;
    }
    let got = buf.len().saturating_sub(h.resid.max(0) as usize);
    Some(buf[..got].to_vec())
}

impl SysBlock {
    fn read(p: &Path) -> String {
        std::fs::read_to_string(p)
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }

    /// (name, wwid, size, what holds it) of every SCSI disk.
    fn disks(&self) -> Vec<(String, String, u64, Vec<String>)> {
        let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();
        let mut out = Vec::new();
        let Ok(rd) = std::fs::read_dir("/sys/block") else {
            return out;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with("sd") {
                continue;
            }
            let base = e.path();
            // sysfs first; the raw VPD page, or an INQUIRY of our own, when the kernel skipped it.
            let mut wwid = Self::read(&base.join("device/wwid"));
            if norm_id(&wwid).is_empty() {
                wwid = std::fs::read(base.join("device/vpd_pg83"))
                    .ok()
                    .and_then(|p| vpd83_naa(&p))
                    .or_else(|| {
                        sg_inquiry_83(&Path::new("/dev").join(&name)).and_then(|p| vpd83_naa(&p))
                    })
                    .unwrap_or_default();
            }
            let size = Self::read(&base.join("size")).parse::<u64>().unwrap_or(0) * 512;
            // What holds it: a mount of the disk or a partition, or a holder (dm, LVM, md).
            let mut held_by: Vec<String> = mounts
                .lines()
                .filter_map(|l| {
                    let mut f = l.split_whitespace();
                    let (d, at) = (f.next()?, f.next()?);
                    d.starts_with(&format!("/dev/{name}"))
                        .then(|| format!("mount {d} at {at}"))
                })
                .collect();
            let mut dirs = vec![base.join("holders")];
            if let Ok(parts) = std::fs::read_dir(&base) {
                for p in parts.flatten() {
                    if p.file_name().to_string_lossy().starts_with(&name) {
                        dirs.push(p.path().join("holders"));
                    }
                }
            }
            for d in dirs {
                if let Ok(h) = std::fs::read_dir(&d) {
                    for x in h.flatten() {
                        let part = d
                            .parent()
                            .and_then(|p| p.file_name())
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        held_by.push(format!(
                            "{part} held by {}",
                            x.file_name().to_string_lossy()
                        ));
                    }
                }
            }
            out.push((name, wwid, size, held_by));
        }
        out.sort();
        out
    }
}

impl Devices for SysBlock {
    fn list(&self) -> Vec<Value> {
        self.disks()
            .into_iter()
            .map(|(n, w, s, h)| {
                json!({"name": n, "wwid": w, "id": norm_id(&w), "size": s,
                       "in_use": !h.is_empty(), "held_by": h})
            })
            .collect()
    }

    fn open(&self, id: &str, write: bool) -> Res<File> {
        let want = norm_id(id);
        if want.len() < 16 {
            return Err(format!("device id {id:?} is too short"));
        }
        let found: Vec<_> = self
            .disks()
            .into_iter()
            .filter(|d| norm_id(&d.1) == want)
            .collect();
        match found.as_slice() {
            [] => Err(format!("no disk with WWN {want}")),
            [(n, _, _, h)] if !h.is_empty() => Err(format!(
                "/dev/{n} is in use on the proxy ({}); refused",
                h.join(", ")
            )),
            [(n, _, _, _)] => std::fs::OpenOptions::new()
                .read(true)
                .write(write)
                .open(format!("/dev/{n}"))
                .map_err(|e| format!("/dev/{n}: {e}")),
            _ => Err(format!("more than one disk has WWN {want}; refused")),
        }
    }

    fn rescan(&self) -> Res<()> {
        for e in std::fs::read_dir("/sys/class/scsi_host")
            .map_err(io)?
            .flatten()
        {
            let _ = std::fs::write(e.path().join("scan"), "- - -");
        }
        let _ = Command::new("udevadm")
            .args(["settle", "-t", "10"])
            .status();
        Ok(())
    }
}

/// BLAKE3 of the running binary: the proxy's version, compared with the engine's own.
pub fn self_version() -> String {
    std::fs::read("/proc/self/exe")
        .map(|b| crate::store::crypto::to_hex(&cpu_hash(&b)))
        .unwrap_or_default()
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

struct Served<'a> {
    devs: &'a dyn Devices,
    open: BTreeMap<(String, bool), File>,
    bin: PathBuf,
}

impl Served<'_> {
    fn dev(&mut self, id: &str, write: bool) -> Res<&File> {
        let k = (norm_id(id), write);
        if !self.open.contains_key(&k) {
            let f = self.devs.open(id, write)?;
            self.open.insert(k.clone(), f);
        }
        Ok(&self.open[&k])
    }
}

fn ok(w: &mut impl Write) -> Res<()> {
    w.write_all(&[0]).map_err(io)
}

fn err(w: &mut impl Write, m: &str) -> Res<()> {
    w.write_all(&[1]).map_err(io)?;
    w.write_all(&(m.len() as u32).to_le_bytes()).map_err(io)?;
    w.write_all(m.as_bytes()).map_err(io)?;
    w.flush().map_err(io)
}

/// Compresses and hashes pieces in parallel: (id, plain_len, zstd).
pub fn pack_pieces(data: &[u8], piece: usize) -> Res<Vec<(Id, u32, Vec<u8>)>> {
    data.par_chunks(piece)
        .map(|c| {
            let z = zstd::bulk::compress(c, ZSTD_LEVEL).map_err(|e| format!("zstd: {e}"))?;
            Ok((cpu_hash(c), c.len() as u32, z))
        })
        .collect()
}

/// Decompresses a frame and checks it against its id and length.
pub fn unpack(id: &Id, plain_len: u32, z: &[u8]) -> Res<Vec<u8>> {
    let p = zstd::bulk::decompress(z, plain_len as usize).map_err(|e| format!("zstd: {e}"))?;
    if p.len() != plain_len as usize || cpu_hash(&p) != *id {
        return Err(format!(
            "a block does not match its id {}",
            crate::store::crypto::to_hex(&id[..8])
        ));
    }
    Ok(p)
}

/// The proxy's loop on stdin and stdout until `Q` or end of input.
pub fn serve(devs: &dyn Devices, bin: &Path, r: impl Read, w: impl Write) -> Res<()> {
    let mut r = BufReader::with_capacity(4 << 20, r);
    let mut w = BufWriter::with_capacity(4 << 20, w);
    let mut s = Served {
        devs,
        open: BTreeMap::new(),
        bin: bin.to_path_buf(),
    };
    loop {
        let mut op = [0u8; 1];
        match r.read(&mut op).map_err(io)? {
            0 => return Ok(()),
            _ if op[0] == b'Q' => return Ok(()),
            _ => {}
        }
        // A request is read whole before anything runs, so an error reply never desyncs.
        match op[0] {
            b'S' => {
                let body = serde_json::to_vec(&json!({
                    "version": self_version(), "hostname": hostname(), "devices": devs.list(),
                }))
                .map_err(|e| e.to_string())?;
                ok(&mut w)?;
                w.write_all(&(body.len() as u32).to_le_bytes())
                    .map_err(io)?;
                w.write_all(&body).map_err(io)?;
            }
            b'C' => match devs.rescan() {
                Ok(()) => ok(&mut w)?,
                Err(e) => err(&mut w, &e)?,
            },
            b'R' => {
                let id = r_str(&mut r)?;
                let off = r_u64(&mut r)?;
                let len = r_u32(&mut r)?;
                let piece = r_u32(&mut r)?;
                let res = (|| {
                    if len == 0 || len > MAX_READ || piece == 0 || piece > MAX_PIECE {
                        return Err(format!("bad read size {len}/{piece}"));
                    }
                    let f = s.dev(&id, false)?;
                    let mut buf = vec![0u8; len as usize];
                    f.read_exact_at(&mut buf, off)
                        .map_err(|e| format!("read at {off}+{len}: {e}"))?;
                    pack_pieces(&buf, piece as usize)
                })();
                match res {
                    Ok(pieces) => {
                        ok(&mut w)?;
                        w.write_all(&(pieces.len() as u32).to_le_bytes())
                            .map_err(io)?;
                        for (id, n, z) in pieces {
                            w.write_all(&id).map_err(io)?;
                            w.write_all(&n.to_le_bytes()).map_err(io)?;
                            w.write_all(&(z.len() as u32).to_le_bytes()).map_err(io)?;
                            w.write_all(&z).map_err(io)?;
                        }
                    }
                    Err(e) => err(&mut w, &e)?,
                }
            }
            b'W' => {
                let id = r_str(&mut r)?;
                let n = r_u32(&mut r)?;
                if n > MAX_N {
                    return Err("too many blocks in one write".into());
                }
                let mut frames = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    let off = r_u64(&mut r)?;
                    let plain = r_u32(&mut r)?;
                    let bid = r_id(&mut r)?;
                    let zl = r_u32(&mut r)?;
                    if plain > MAX_PIECE || zl > MAX_PIECE + (1 << 20) {
                        return Err("write frame too large".into());
                    }
                    frames.push((off, plain, bid, r_bytes(&mut r, zl as usize)?));
                }
                let res = (|| {
                    let plain: Vec<(u64, Vec<u8>)> = frames
                        .par_iter()
                        .map(|(off, n, bid, z)| unpack(bid, *n, z).map(|p| (*off, p)))
                        .collect::<Res<_>>()?;
                    let f = s.dev(&id, true)?;
                    for (off, p) in &plain {
                        f.write_all_at(p, *off)
                            .map_err(|e| format!("write at {off}: {e}"))?;
                    }
                    Ok::<u32, String>(plain.len() as u32)
                })();
                match res {
                    Ok(k) => {
                        ok(&mut w)?;
                        w.write_all(&k.to_le_bytes()).map_err(io)?;
                    }
                    Err(e) => err(&mut w, &e)?,
                }
            }
            b'F' => {
                let id = r_str(&mut r)?;
                let res = (|| {
                    let f = s.dev(&id, true)?;
                    f.sync_data().map_err(|e| format!("fdatasync: {e}"))?;
                    drop_cache(f);
                    if let Some(rf) = s.open.get(&(norm_id(&id), false)) {
                        drop_cache(rf);
                    }
                    Ok::<(), String>(())
                })();
                match res {
                    Ok(()) => ok(&mut w)?,
                    Err(e) => err(&mut w, &e)?,
                }
            }
            b'H' => {
                let id = r_str(&mut r)?;
                let n = r_u32(&mut r)?;
                if n > MAX_N {
                    return Err("too many ranges in one hash request".into());
                }
                let mut ranges = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    ranges.push((r_u64(&mut r)?, r_u32(&mut r)?));
                }
                let res = (|| {
                    let f = s.dev(&id, false)?;
                    ranges
                        .par_iter()
                        .map(|(off, len)| {
                            if *len > MAX_PIECE {
                                return Err("hash range too large".to_string());
                            }
                            let mut b = vec![0u8; *len as usize];
                            f.read_exact_at(&mut b, *off)
                                .map_err(|e| format!("read at {off}: {e}"))?;
                            Ok(cpu_hash(&b))
                        })
                        .collect::<Res<Vec<Id>>>()
                })();
                match res {
                    Ok(ids) => {
                        ok(&mut w)?;
                        for i in ids {
                            w.write_all(&i).map_err(io)?;
                        }
                    }
                    Err(e) => err(&mut w, &e)?,
                }
            }
            b'U' => {
                let n = r_u32(&mut r)?;
                if n > 64 << 20 {
                    return Err("binary too large".into());
                }
                let body = r_bytes(&mut r, n as usize)?;
                let want = r_id(&mut r)?;
                let res = (|| {
                    if cpu_hash(&body) != want {
                        return Err("the binary does not match its hash".to_string());
                    }
                    let tmp = s.bin.with_extension("new");
                    std::fs::write(&tmp, &body).map_err(|e| format!("{}: {e}", tmp.display()))?;
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))
                        .map_err(io)?;
                    std::fs::rename(&tmp, &s.bin).map_err(io)
                })();
                match res {
                    Ok(()) => ok(&mut w)?,
                    Err(e) => err(&mut w, &e)?,
                }
            }
            b => {
                err(&mut w, &format!("unknown request {b}"))?;
                return Err(format!("unknown request {b}"));
            }
        }
        w.flush().map_err(io)?;
    }
}

pub(crate) fn drop_cache(f: &File) {
    use std::os::fd::AsRawFd;
    // SAFETY: posix_fadvise on an open descriptor we own; it only advises the page cache.
    unsafe {
        libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
    }
}

// ---------------------------------------------------------------- the engine's side

/// One block the engine writes: where, how long, its id and its zstd frame.
pub struct WBlock {
    pub offset: u64,
    pub plain_len: u32,
    pub id: Id,
    pub z: Vec<u8>,
}

/// A client over any pair of streams; `ProxyConn` puts it on an ssh session.
pub struct Client<R: Read, W: Write> {
    pub r: BufReader<R>,
    pub w: BufWriter<W>,
}

/// A run read back: its request index and the pieces in order.
pub type Pieces = Vec<(Id, u32, Vec<u8>)>;

impl<R: Read + Send, W: Write + Send> Client<R, W> {
    pub fn new(r: R, w: W) -> Self {
        Client {
            r: BufReader::with_capacity(4 << 20, r),
            w: BufWriter::with_capacity(4 << 20, w),
        }
    }

    pub fn status(&mut self) -> Res<Value> {
        self.w.write_all(b"S").map_err(io)?;
        self.w.flush().map_err(io)?;
        r_status(&mut self.r)?;
        let n = r_u32(&mut self.r)? as usize;
        if n > 1 << 20 {
            return Err("status reply too large".into());
        }
        serde_json::from_slice(&r_bytes(&mut self.r, n)?).map_err(|e| format!("status: {e}"))
    }

    pub fn rescan(&mut self) -> Res<()> {
        self.w.write_all(b"C").map_err(io)?;
        self.w.flush().map_err(io)?;
        r_status(&mut self.r)
    }

    pub fn update(&mut self, bin: &[u8]) -> Res<()> {
        self.w.write_all(b"U").map_err(io)?;
        self.w
            .write_all(&(bin.len() as u32).to_le_bytes())
            .map_err(io)?;
        self.w.write_all(bin).map_err(io)?;
        self.w.write_all(&cpu_hash(bin)).map_err(io)?;
        self.w.flush().map_err(io)?;
        r_status(&mut self.r)
    }

    pub fn flush_dev(&mut self, dev: &str) -> Res<()> {
        self.w.write_all(b"F").map_err(io)?;
        w_str(&mut self.w, dev)?;
        self.w.flush().map_err(io)?;
        r_status(&mut self.r)
    }

    /// Reads runs `(offset, len)` in `piece`-sized pieces. Requests stream out on a second
    /// thread while replies come back, so the proxy never waits on a round trip.
    /// `got(i, pieces)` receives run `i`'s pieces in request order.
    pub fn read_runs(
        &mut self,
        dev: &str,
        runs: &[(u64, u32)],
        piece: u32,
        got: &mut dyn FnMut(usize, Pieces) -> Res<()>,
    ) -> Res<()> {
        let (r, w) = (&mut self.r, &mut self.w);
        let (credit, credits) = std::sync::mpsc::sync_channel::<()>(WINDOW);
        std::thread::scope(|s| {
            let sender = s.spawn(move || -> Res<()> {
                for (off, len) in runs {
                    // At most WINDOW runs in flight; a reader that stops ends the sender here.
                    credit
                        .send(())
                        .map_err(|_| "proxy reply reader stopped".to_string())?;
                    w.write_all(b"R").map_err(io)?;
                    w_str(w, dev)?;
                    w.write_all(&off.to_le_bytes()).map_err(io)?;
                    w.write_all(&len.to_le_bytes()).map_err(io)?;
                    w.write_all(&piece.to_le_bytes()).map_err(io)?;
                    w.flush().map_err(io)?;
                }
                Ok(())
            });
            let mut res = Ok(());
            for (i, (_, len)) in runs.iter().enumerate() {
                let one = (|| {
                    credits
                        .recv()
                        .map_err(|_| "proxy request sender stopped".to_string())?;
                    r_status(r)?;
                    let n = r_u32(r)?;
                    if n != len.div_ceil(piece) {
                        return Err(format!("proxy returned {n} pieces for a {len}-byte run"));
                    }
                    let mut v = Vec::with_capacity(n as usize);
                    for _ in 0..n {
                        let id = r_id(r)?;
                        let pl = r_u32(r)?;
                        let zl = r_u32(r)?;
                        if pl > piece || zl > MAX_PIECE + (1 << 20) {
                            return Err("proxy piece too large".to_string());
                        }
                        v.push((id, pl, r_bytes(r, zl as usize)?));
                    }
                    got(i, v)
                })();
                if let Err(e) = one {
                    res = Err(e);
                    break;
                }
            }
            drop(credits);
            let sent = sender
                .join()
                .map_err(|_| "proxy sender panicked".to_string())?;
            res.and(sent)
        })
    }

    /// Writes batches of blocks, pipelined like `read_runs`. Returns blocks written.
    pub fn write_batches(
        &mut self,
        dev: &str,
        batches: &mut (dyn Iterator<Item = Res<Vec<WBlock>>> + Send),
    ) -> Res<u64> {
        let (r, w) = (&mut self.r, &mut self.w);
        let (tx, rx) = std::sync::mpsc::sync_channel::<u32>(WINDOW);
        std::thread::scope(|s| {
            let sender = s.spawn(move || -> Res<()> {
                for b in batches {
                    let b = b?;
                    if b.is_empty() {
                        continue;
                    }
                    w.write_all(b"W").map_err(io)?;
                    w_str(w, dev)?;
                    w.write_all(&(b.len() as u32).to_le_bytes()).map_err(io)?;
                    for x in &b {
                        w.write_all(&x.offset.to_le_bytes()).map_err(io)?;
                        w.write_all(&x.plain_len.to_le_bytes()).map_err(io)?;
                        w.write_all(&x.id).map_err(io)?;
                        w.write_all(&(x.z.len() as u32).to_le_bytes()).map_err(io)?;
                        w.write_all(&x.z).map_err(io)?;
                    }
                    w.flush().map_err(io)?;
                    if tx.send(b.len() as u32).is_err() {
                        return Err("proxy reply reader stopped".into());
                    }
                }
                Ok(())
            });
            let mut written = 0u64;
            let mut res = Ok(());
            for n in rx.iter() {
                let one = r_status(r).and_then(|_| r_u32(r));
                match one {
                    Ok(k) if k == n => written += u64::from(k),
                    Ok(k) => {
                        res = Err(format!("proxy wrote {k} of {n} blocks"));
                        break;
                    }
                    Err(e) => {
                        res = Err(e);
                        break;
                    }
                }
            }
            drop(rx);
            let sent = sender
                .join()
                .map_err(|_| "proxy sender panicked".to_string())?;
            res.and(sent).map(|_| written)
        })
    }

    /// BLAKE3 of each range, read from the disk on the proxy.
    pub fn hash_ranges(&mut self, dev: &str, ranges: &[(u64, u32)]) -> Res<Vec<Id>> {
        const BATCH: usize = 512;
        let (r, w) = (&mut self.r, &mut self.w);
        let (credit, credits) = std::sync::mpsc::sync_channel::<()>(WINDOW);
        std::thread::scope(|s| {
            let sender = s.spawn(move || -> Res<()> {
                for b in ranges.chunks(BATCH) {
                    credit
                        .send(())
                        .map_err(|_| "proxy reply reader stopped".to_string())?;
                    w.write_all(b"H").map_err(io)?;
                    w_str(w, dev)?;
                    w.write_all(&(b.len() as u32).to_le_bytes()).map_err(io)?;
                    for (o, l) in b {
                        w.write_all(&o.to_le_bytes()).map_err(io)?;
                        w.write_all(&l.to_le_bytes()).map_err(io)?;
                    }
                    w.flush().map_err(io)?;
                }
                Ok(())
            });
            let mut out = Vec::with_capacity(ranges.len());
            let mut res = Ok(());
            for b in ranges.chunks(BATCH) {
                let one = (|| {
                    credits
                        .recv()
                        .map_err(|_| "proxy request sender stopped".to_string())?;
                    r_status(r)?;
                    for _ in b {
                        out.push(r_id(r)?);
                    }
                    Ok::<(), String>(())
                })();
                if let Err(e) = one {
                    res = Err(e);
                    break;
                }
            }
            drop(credits);
            let sent = sender
                .join()
                .map_err(|_| "proxy sender panicked".to_string())?;
            res.and(sent).map(|_| out)
        })
    }

    pub fn quit(&mut self) {
        let _ = self.w.write_all(b"Q");
        let _ = self.w.flush();
    }
}

/// An ssh session to a proxy's forced command, the host key pinned from deploy.
pub struct ProxyConn {
    pub c: Client<ChildStdout, ChildStdin>,
    child: Child,
}

impl ProxyConn {
    pub fn connect(ip: &str, key: &Path, known_hosts: &Path) -> Res<Self> {
        let mut child = Command::new("ssh")
            .arg("-i")
            .arg(key)
            .args([
                "-o",
                "BatchMode=yes",
                "-o",
                "IdentitiesOnly=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
            ])
            .arg(format!("UserKnownHostsFile={}", known_hosts.display()))
            .args(["-T", &format!("root@{ip}")])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("ssh: {e}"))?;
        let si = child.stdin.take().ok_or("ssh stdin")?;
        let so = child.stdout.take().ok_or("ssh stdout")?;
        Ok(ProxyConn {
            c: Client::new(so, si),
            child,
        })
    }

    pub fn close(mut self) {
        self.c.quit();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ProxyConn {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[test]
    fn updates_stay_at_the_proxy_install_location() {
        for bin in ["/usr/bin/airgap-engine", "/usr/local/bin/airgap-engine"] {
            let path = Path::new(bin);
            assert_eq!(proxy_update_path(path).unwrap(), path);
        }
        for bin in [
            "airgap-engine",
            "/tmp/airgap-engine",
            "/usr/bin/airgap-console",
        ] {
            assert!(proxy_update_path(Path::new(bin)).is_err());
        }
    }

    #[test]
    fn vpd_page_83_gives_the_naa_id() {
        // A T10 vendor id first, then the NAA 6 designator ESXi gives with disk.EnableUUID.
        let mut p = vec![0x00, 0x83, 0x00, 0x00];
        p.extend([0x02, 0x01, 0x00, 0x04]);
        p.extend(b"VMwa");
        p.extend([0x01, 0x03, 0x00, 0x10]);
        p.extend([
            0x60, 0x00, 0xc2, 0x95, 0xbc, 0x0e, 0xe5, 0xbb, 0x22, 0x40, 0x77, 0x03, 0xfb, 0x17,
            0x9a, 0x1e,
        ]);
        let n = (p.len() - 4) as u16;
        p[2..4].copy_from_slice(&n.to_be_bytes());
        assert_eq!(
            vpd83_naa(&p).as_deref(),
            Some("6000c295bc0ee5bb22407703fb179a1e")
        );
        assert_eq!(
            vpd83_naa(&p),
            Some(norm_id("6000C295-bc0e-e5bb-2240-7703fb179a1e"))
        );
        assert_eq!(vpd83_naa(&p[..20]), None);
        assert_eq!(vpd83_naa(&[0, 0x80, 0, 0]), None);
    }
    use crate::hash::pseudo_random;
    use std::os::unix::net::UnixStream;

    /// Files in a directory stand in for disks; `ROOT` is the proxy's own disk, always in use.
    pub struct FileDevs(pub PathBuf);

    impl Devices for FileDevs {
        fn list(&self) -> Vec<Value> {
            vec![json!({"name": "test"})]
        }
        fn open(&self, id: &str, write: bool) -> Res<File> {
            let id = norm_id(id);
            if id == norm_id("00000000000000000000000000000001") {
                return Err("in use on the proxy; refused".into());
            }
            std::fs::OpenOptions::new()
                .read(true)
                .write(write)
                .open(self.0.join(&id))
                .map_err(|e| e.to_string())
        }
        fn rescan(&self) -> Res<()> {
            Ok(())
        }
    }

    /// A proxy served on a socket pair in a thread, and the client side.
    pub fn pair(dir: &Path) -> (Client<UnixStream, UnixStream>, std::thread::JoinHandle<()>) {
        let (a, b) = UnixStream::pair().unwrap();
        let d = dir.to_path_buf();
        let h = std::thread::spawn(move || {
            let r = b.try_clone().unwrap();
            serve(&FileDevs(d.clone()), &d.join("bin"), r, b).unwrap();
        });
        (Client::new(a.try_clone().unwrap(), a), h)
    }

    #[test]
    fn ids_normalise() {
        assert_eq!(
            norm_id("6000C298-1A2b-3c4d-5e6f-708192a3b4c5"),
            "6000c2981a2b3c4d5e6f708192a3b4c5"
        );
        assert_eq!(norm_id("naa.6000c2981a2b"), "6000c2981a2b");
    }

    #[test]
    fn read_write_hash_round_trip() {
        let t = crate::testdir::TempDir::new("proxyproto");
        let dev = "6000c2981a2b3c4d5e6f708192a3b4c5";
        let img = pseudo_random(7, 5 << 20);
        std::fs::write(t.0.join(dev), &img).unwrap();
        let (mut c, h) = pair(&t.0);
        assert!(c.status().unwrap()["devices"].is_array());
        // Reads come back as checked pieces.
        let mut got = Vec::new();
        c.read_runs(
            dev,
            &[(0, 3 << 20), (4 << 20, 1 << 20)],
            1 << 20,
            &mut |i, p| {
                for (id, n, z) in p {
                    got.push((i, unpack(&id, n, &z)?));
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(got.len(), 4);
        assert_eq!(got[3].1, img[4 << 20..5 << 20]);
        // Writes land, and hashes are read back from the file.
        let new = pseudo_random(8, 1 << 20);
        let z = zstd::bulk::compress(&new, 3).unwrap();
        let mut it = vec![Ok(vec![WBlock {
            offset: 1 << 20,
            plain_len: 1 << 20,
            id: cpu_hash(&new),
            z,
        }])]
        .into_iter();
        assert_eq!(c.write_batches(dev, &mut it).unwrap(), 1);
        c.flush_dev(dev).unwrap();
        let ids = c.hash_ranges(dev, &[(1 << 20, 1 << 20), (0, 100)]).unwrap();
        assert_eq!(ids, vec![cpu_hash(&new), cpu_hash(&img[..100])]);
        // A frame whose content does not match its id is refused and nothing is written.
        let mut bad = vec![Ok(vec![WBlock {
            offset: 0,
            plain_len: 1 << 20,
            id: [9; 32],
            z: zstd::bulk::compress(&new, 3).unwrap(),
        }])]
        .into_iter();
        assert!(c.write_batches(dev, &mut bad).is_err());
        assert_eq!(std::fs::read(t.0.join(dev)).unwrap()[..100], img[..100]);
        // The proxy's own disk is never served.
        assert!(
            c.hash_ranges("00000000000000000000000000000001", &[(0, 1)])
                .is_err()
        );
        c.quit();
        h.join().unwrap();
    }
}
