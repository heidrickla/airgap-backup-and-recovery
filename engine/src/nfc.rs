//! NBDSSL: our own NFC-over-TLS client, reading a snapshot's disk straight from its ESXi host on
//! port 902. It is the read transport for a host whose proxy cannot run. The wire layout follows
//! OpenVDDK (Apache-2.0), whose notice is in NOTICE; the code is ours.
//!
//! Sequence: a ticket from vCenter (`RetrieveInternalContent` for the NfcService, then
//! `NfcGetVmFiles` for the VM); TCP to the host, a `220 ` greeting, TLS pinned to the ticket's
//! thumbprint, the text commands `SESSION`, `BANNER`, `THUMBPRINT`, `PROXY vpxa-nfcssl`, then a
//! second TLS session on the same socket. Classic 264-byte frames carry the handshake; AIO frames
//! (magic `0xA100DA7A`) carry open, read and close. Integers are little-endian.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};

use crate::util::Res;

const MAGIC: u32 = 0xA100_DA7A;
const CLASSIC: usize = 264;
const T_ERROR: u32 = 1;
const T_OPEN_SESSION: u32 = 2;
const T_CLOSE_SESSION: u32 = 3;
const T_OPEN_FILE: u32 = 4;
const T_CLOSE_FILE: u32 = 5;
const T_IO: u32 = 7;
const T_SOCK_OPTS: u32 = 9;
const T_RESOURCE_POOL: u32 = 22;
/// Read-only open of a disk.
const OPEN_READ_ONLY: u32 = 0x800e;
const FILE_DISK: u32 = 2;
pub const MAX_IO: u32 = 16 << 20;
/// Reads in flight on one session.
const IN_FLIGHT: usize = 8;

/// The host, port, pin and session an NFC connection needs, from vCenter.
#[derive(Debug, Clone, PartialEq)]
pub struct Ticket {
    pub host: String,
    pub port: u16,
    pub thumbprint: String,
    pub service: String,
    pub session: String,
}

/// The NfcService moref from a `RetrieveInternalContent` reply.
pub fn parse_nfc_service(xml: &str) -> Option<String> {
    let i = xml.find("<nfcService")?;
    let rest = &xml[i..];
    let gt = rest.find('>')? + 1;
    let end = rest[gt..].find('<')? + gt;
    Some(rest[gt..end].trim().to_string())
}

/// The ticket fields from an `NfcGetVmFiles` reply.
pub fn parse_ticket(xml: &str) -> Res<Ticket> {
    let rv = crate::vadp::tag(xml, "returnval").ok_or("no returnval in the NFC ticket reply")?;
    let get = |k: &str| crate::vadp::tag(rv, k).map(|s| s.trim().to_string());
    Ok(Ticket {
        host: get("host").unwrap_or_default(),
        port: get("port").and_then(|p| p.parse().ok()).unwrap_or(902),
        thumbprint: get("sslThumbprint").ok_or("the ticket has no sslThumbprint")?,
        service: get("service").unwrap_or_else(|| "vpxa-nfc".into()),
        session: get("sessionId").ok_or("the ticket has no sessionId")?,
    })
}

/// `AB:CD:...` to bytes.
pub fn thumb_bytes(t: &str) -> Res<Vec<u8>> {
    let h: String = t.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    let b = crate::store::crypto::from_hex(&h.to_ascii_lowercase()).ok_or("bad thumbprint")?;
    if b.len() != 20 && b.len() != 32 {
        return Err(format!("a thumbprint of {} bytes", b.len()));
    }
    Ok(b)
}

/// Accepts exactly the certificate whose SHA-1 or SHA-256 equals the ticket's thumbprint, and
/// checks the handshake signatures with it.
#[derive(Debug)]
struct Pinned {
    want: Vec<u8>,
    algs: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let alg = if self.want.len() == 20 {
            &ring::digest::SHA1_FOR_LEGACY_USE_ONLY
        } else {
            &ring::digest::SHA256
        };
        if ring::digest::digest(alg, end_entity.as_ref()).as_ref() == self.want.as_slice() {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "the host certificate does not match the ticket's thumbprint".into(),
            ))
        }
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, d, &self.algs)
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.algs)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

fn tls_config(thumb: &str) -> Res<Arc<ClientConfig>> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let v = Pinned {
        want: thumb_bytes(thumb)?,
        algs: provider.signature_verification_algorithms,
    };
    let cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("tls: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(v))
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

fn tls(
    sock: TcpStream,
    cfg: &Arc<ClientConfig>,
    host: &str,
) -> Res<StreamOwned<ClientConnection, TcpStream>> {
    let name = ServerName::try_from(host.to_string()).map_err(|e| format!("{host}: {e}"))?;
    let mut c = ClientConnection::new(cfg.clone(), name).map_err(|e| format!("tls: {e}"))?;
    let mut sock = sock;
    while c.is_handshaking() {
        c.complete_io(&mut sock)
            .map_err(|e| format!("tls handshake: {e}"))?;
    }
    Ok(StreamOwned::new(c, sock))
}

fn io(e: std::io::Error) -> String {
    e.to_string()
}

/// One line from a stream, byte by byte, so nothing past it is consumed.
fn read_line(r: &mut impl Read) -> Res<String> {
    let mut v = Vec::new();
    let mut b = [0u8; 1];
    while v.len() < 1024 {
        r.read_exact(&mut b).map_err(io)?;
        if b[0] == b'\n' {
            break;
        }
        v.push(b[0]);
    }
    Ok(String::from_utf8_lossy(&v).trim_end().to_string())
}

pub fn classic(kind: u32, fields: &[(usize, u32)], text: Option<(usize, &[u8])>) -> Vec<u8> {
    let mut f = vec![0u8; CLASSIC];
    f[..4].copy_from_slice(&kind.to_le_bytes());
    for (at, v) in fields {
        f[*at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    if let Some((at, t)) = text {
        f[at..at + t.len()].copy_from_slice(t);
    }
    f
}

pub fn aio_header(kind: u32, size: u32, op: u32) -> [u8; 16] {
    let mut h = [0u8; 16];
    h[..4].copy_from_slice(&MAGIC.to_le_bytes());
    h[4..8].copy_from_slice(&kind.to_le_bytes());
    h[8..12].copy_from_slice(&size.to_le_bytes());
    h[12..].copy_from_slice(&op.to_le_bytes());
    h
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}
fn le64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}

/// The IO read request payload: 44 bytes.
pub fn io_read_payload(handle: u64, offset: u64, len: u32) -> [u8; 44] {
    let mut p = [0u8; 44];
    p[..8].copy_from_slice(&handle.to_le_bytes());
    p[8..12].copy_from_slice(&1u32.to_le_bytes());
    p[16..24].copy_from_slice(&offset.to_le_bytes());
    p[24..28].copy_from_slice(&len.to_le_bytes());
    p[32..36].copy_from_slice(&len.to_le_bytes());
    p[36..40].copy_from_slice(&len.to_le_bytes());
    p
}

/// Places one IO reply piece into its request's buffer: code 0 is raw bytes, code 3 is runs of
/// (offset, length, bytes) over zeros. Returns the piece's length.
pub fn place_piece(buf: &mut [u8], payload: &[u8], data: &[u8]) -> Res<u32> {
    let code = le32(payload, 12);
    let at = le32(payload, 28) as usize;
    let len = le32(payload, 32) as usize;
    if len == 0 || !at.is_multiple_of(512) || !len.is_multiple_of(512) || at + len > buf.len() {
        return Err(format!(
            "IO piece {at}+{len} outside a {}-byte read",
            buf.len()
        ));
    }
    let dst = &mut buf[at..at + len];
    match code {
        0 => {
            if data.len() != len {
                return Err(format!("raw piece of {} bytes, {len} expected", data.len()));
            }
            dst.copy_from_slice(data);
        }
        3 => {
            if data.len() < 8 || le32(data, 0) as usize != len {
                return Err("bad zero-skip piece header".into());
            }
            dst.fill(0);
            let mut i = 8;
            let mut last = 0usize;
            while i < data.len() {
                if i + 8 > data.len() {
                    return Err("truncated zero-skip run".into());
                }
                let (o, l) = (le32(data, i) as usize, le32(data, i + 4) as usize);
                i += 8;
                if l == 0 || o < last || o + l > len || i + l > data.len() {
                    return Err("bad zero-skip run".into());
                }
                dst[o..o + l].copy_from_slice(&data[i..i + l]);
                i += l;
                last = o + l;
            }
        }
        c => return Err(format!("unknown IO encoding {c}")),
    }
    Ok(len as u32)
}

pub struct Nfc {
    s: StreamOwned<ClientConnection, TcpStream>,
    op: u32,
    pub host_version: u32,
}

impl Nfc {
    /// Connects and completes the handshake for an NBDSSL session.
    pub fn connect(t: &Ticket, fallback_host: &str) -> Res<Self> {
        let host = if t.host.is_empty() {
            fallback_host
        } else {
            &t.host
        };
        let addr = (host, t.port)
            .to_socket_addrs()
            .map_err(|e| format!("{host}: {e}"))?
            .next()
            .ok_or_else(|| format!("{host}: no address"))?;
        let mut sock = TcpStream::connect_timeout(&addr, Duration::from_secs(10))
            .map_err(|e| format!("{addr}: {e}"))?;
        sock.set_read_timeout(Some(Duration::from_secs(60)))
            .map_err(io)?;
        sock.set_nodelay(true).map_err(io)?;
        let greet = read_line(&mut sock)?;
        if !greet.starts_with("220 ") {
            return Err(format!("NFC greeting {greet:?}"));
        }
        let sha2 = greet.contains("SHA256 supported");
        let cfg = tls_config(&t.thumbprint)?;
        let mut s1 = tls(sock, &cfg, host)?;
        let mut cmd = |line: &str, want: Option<&str>| -> Res<()> {
            s1.write_all(format!("{line}\r\n").as_bytes()).map_err(io)?;
            s1.flush().map_err(io)?;
            if let Some(w) = want {
                let r = read_line(&mut s1)?;
                if !r.starts_with(w) {
                    return Err(format!("NFC {line:?} answered {r:?}"));
                }
            }
            Ok(())
        };
        cmd(&format!("SESSION {}", t.session), None)?;
        cmd("BANNER ", Some("220"))?;
        cmd(
            if sha2 {
                "THUMBPRINT_SHA2 PlainText"
            } else {
                "THUMBPRINT PlainText"
            },
            Some("200"),
        )?;
        let svc = if t.service.ends_with("ssl") {
            t.service.clone()
        } else {
            format!("{}ssl", t.service)
        };
        cmd(&format!("PROXY {svc}"), Some("200"))?;
        // The data session is a second TLS session on the same socket, not inside the first.
        let (_, sock) = s1.into_parts();
        let s = tls(sock, &cfg, host)?;
        let mut n = Nfc {
            s,
            op: 0,
            host_version: 0,
        };
        n.handshake()?;
        Ok(n)
    }

    fn send(&mut self, b: &[u8]) -> Res<()> {
        self.s.write_all(b).map_err(io)?;
        self.s.flush().map_err(io)
    }

    fn read_classic(&mut self, want: u32) -> Res<Vec<u8>> {
        let mut f = vec![0u8; CLASSIC];
        self.s.read_exact(&mut f).map_err(io)?;
        let k = le32(&f, 0);
        if k != want {
            return Err(format!("NFC frame {k}, {want} expected"));
        }
        Ok(f)
    }

    fn handshake(&mut self) -> Res<()> {
        self.send(&classic(43, &[], Some((4, b"PlainText"))))?;
        self.send(&classic(33, &[], None))?;
        self.read_classic(36)?;
        self.send(&classic(51, &[(4, 11)], None))?;
        let v = le32(&self.read_classic(51)?, 4);
        if v < 2 {
            return Err(format!("NFC host version {v}"));
        }
        self.host_version = v;
        if v >= 3 {
            let (client, opname) = (b"airgap-engine".as_slice(), b"nbdmode".as_slice());
            self.send(&classic(
                54,
                &[(4, client.len() as u32), (8, opname.len() as u32)],
                None,
            ))?;
            self.send(client)?;
            self.send(opname)?;
            self.send(&classic(55, &[(4, 3)], None))?;
        }
        self.send(&classic(52, &[], None))?;
        self.read_classic(52)?;
        // Zero buffer size and count: the host's defaults.
        self.call(T_OPEN_SESSION, &[0u8; 16], None, 16)?;
        self.call(T_SOCK_OPTS, &[0u8; 12], None, 12)?;
        if v >= 3 {
            self.call(T_RESOURCE_POOL, &1u32.to_le_bytes(), None, 4)?;
        }
        Ok(())
    }

    /// One request and its single reply: (reply payload).
    fn call(&mut self, kind: u32, payload: &[u8], extra: Option<&[u8]>, max: u32) -> Res<Vec<u8>> {
        let op = self.op;
        self.op += 1;
        let mut b = aio_header(kind, payload.len() as u32, op).to_vec();
        b.extend_from_slice(payload);
        self.send(&b)?;
        if let Some(x) = extra {
            self.send(x)?;
        }
        let (k, rop, p) = self.read_aio()?;
        if rop != op {
            return Err(format!("NFC reply for op {rop}, {op} expected"));
        }
        if k == T_ERROR {
            return Err(format!(
                "NFC error for request {kind}: {}",
                crate::store::crypto::to_hex(&p[..p.len().min(32)])
            ));
        }
        if k != kind || p.len() as u32 > max.max(4096) {
            return Err(format!(
                "NFC reply {k} ({} bytes) to request {kind}",
                p.len()
            ));
        }
        Ok(p)
    }

    fn read_aio(&mut self) -> Res<(u32, u32, Vec<u8>)> {
        let mut h = [0u8; 16];
        self.s.read_exact(&mut h).map_err(io)?;
        if le32(&h, 0) != MAGIC {
            return Err("NFC reply without the AIO magic".into());
        }
        let n = le32(&h, 8);
        if n > 4096 {
            return Err(format!("NFC reply payload of {n} bytes"));
        }
        let mut p = vec![0u8; n as usize];
        self.s.read_exact(&mut p).map_err(io)?;
        Ok((le32(&h, 4), le32(&h, 12), p))
    }

    /// Opens a disk read-only by its datastore path; returns the handle.
    pub fn open(&mut self, path: &str) -> Res<u64> {
        let mut p = [0u8; 60];
        p[..4].copy_from_slice(&(path.len() as u32).to_le_bytes());
        p[16..20].copy_from_slice(&FILE_DISK.to_le_bytes());
        p[20..24].copy_from_slice(&OPEN_READ_ONLY.to_le_bytes());
        let r = self.call(T_OPEN_FILE, &p, Some(path.as_bytes()), 4096)?;
        if r.len() < 24 || le32(&r, 16) != FILE_DISK {
            return Err(format!("NFC open of {path}: unexpected reply"));
        }
        Ok(le64(&r, 8))
    }

    /// Reads runs `(offset, len)`, up to `IN_FLIGHT` at once; `got(i, bytes)` receives run `i`
    /// complete, in the order runs finish.
    pub fn read_runs(
        &mut self,
        handle: u64,
        runs: &[(u64, u32)],
        got: &mut dyn FnMut(usize, Vec<u8>) -> Res<()>,
    ) -> Res<()> {
        // op -> (run index, buffer, bytes still due)
        let mut pending: BTreeMap<u32, (usize, Vec<u8>, u32)> = BTreeMap::new();
        let mut next = 0usize;
        while next < runs.len() || !pending.is_empty() {
            while next < runs.len() && pending.len() < IN_FLIGHT {
                let (off, len) = runs[next];
                if len == 0 || len > MAX_IO || off % 512 != 0 || len % 512 != 0 {
                    return Err(format!("NFC read {off}+{len} is not sector-aligned"));
                }
                let op = self.op;
                self.op += 1;
                let mut b = aio_header(T_IO, 44, op).to_vec();
                b.extend_from_slice(&io_read_payload(handle, off, len));
                self.send(&b)?;
                pending.insert(op, (next, vec![0u8; len as usize], len));
                next += 1;
            }
            let mut h = [0u8; 16];
            self.s.read_exact(&mut h).map_err(io)?;
            if le32(&h, 0) != MAGIC {
                return Err("NFC IO reply without the AIO magic".into());
            }
            let (k, n, op) = (le32(&h, 4), le32(&h, 8), le32(&h, 12));
            let mut p = vec![0u8; n.min(4096) as usize];
            self.s.read_exact(&mut p).map_err(io)?;
            if k == T_ERROR {
                return Err(format!(
                    "NFC read error: {}",
                    crate::store::crypto::to_hex(&p[..p.len().min(32)])
                ));
            }
            if k != T_IO || p.len() != 44 {
                return Err(format!("NFC IO reply {k} with {} bytes", p.len()));
            }
            let wire = le32(&p, 36) as usize;
            if wire > (2 * MAX_IO + 8) as usize {
                return Err("NFC IO piece too large".into());
            }
            let mut data = vec![0u8; wire];
            self.s.read_exact(&mut data).map_err(io)?;
            let e = pending
                .get_mut(&op)
                .ok_or_else(|| format!("NFC IO reply for unknown op {op}"))?;
            let placed = place_piece(&mut e.1, &p, &data)?;
            e.2 =
                e.2.checked_sub(placed)
                    .ok_or("NFC sent more than was asked")?;
            if e.2 == 0 {
                let (i, buf, _) = pending.remove(&op).expect("pending");
                got(i, buf)?;
            }
        }
        Ok(())
    }

    pub fn close_file(&mut self, handle: u64) -> Res<()> {
        self.call(T_CLOSE_FILE, &handle.to_le_bytes(), None, 4096)
            .map(|_| ())
    }

    pub fn close(mut self) {
        let _ = self.call(T_CLOSE_SESSION, &[0u8; 4], None, 4096);
        let _ = self.send(&classic(4, &[], None));
        self.s.conn.send_close_notify();
        let _ = self.s.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tls_prefers_hybrid_and_keeps_esxi_classical_fallback() {
        let config = tls_config(&"ab".repeat(32)).unwrap();
        let groups = &config.crypto_provider().kx_groups;
        assert_eq!(groups[0].name(), rustls::NamedGroup::X25519MLKEM768);
        assert!(
            groups
                .iter()
                .any(|group| group.name() == rustls::NamedGroup::secp256r1)
        );
    }

    #[test]
    fn frames() {
        let f = classic(51, &[(4, 11)], None);
        assert_eq!(f.len(), 264);
        assert_eq!(&f[..8], &[51, 0, 0, 0, 11, 0, 0, 0]);
        let t = classic(43, &[], Some((4, b"PlainText")));
        assert_eq!(&t[4..13], b"PlainText");
        assert_eq!(
            aio_header(7, 44, 3),
            [0x7A, 0xDA, 0x00, 0xA1, 7, 0, 0, 0, 44, 0, 0, 0, 3, 0, 0, 0]
        );
        let p = io_read_payload(9, 1 << 20, 1 << 20);
        assert_eq!(le64(&p, 0), 9);
        assert_eq!(le64(&p, 16), 1 << 20);
        assert_eq!(
            (le32(&p, 24), le32(&p, 32), le32(&p, 36)),
            (1 << 20, 1 << 20, 1 << 20)
        );
    }

    fn piece(code: u32, at: u32, len: u32) -> Vec<u8> {
        let mut p = vec![0u8; 44];
        p[12..16].copy_from_slice(&code.to_le_bytes());
        p[28..32].copy_from_slice(&at.to_le_bytes());
        p[32..36].copy_from_slice(&len.to_le_bytes());
        p
    }

    #[test]
    fn pieces_raw_and_zero_skip() {
        let mut buf = vec![9u8; 2048];
        place_piece(&mut buf, &piece(0, 1024, 1024), &[7u8; 1024]).unwrap();
        assert!(buf[1024..].iter().all(|b| *b == 7));
        // Zero-skip: one run of 16 bytes at 64 in a 1024-byte piece at 0.
        let mut z = Vec::new();
        z.extend_from_slice(&1024u32.to_le_bytes());
        z.extend_from_slice(&0u32.to_le_bytes());
        z.extend_from_slice(&64u32.to_le_bytes());
        z.extend_from_slice(&16u32.to_le_bytes());
        z.extend_from_slice(&[5u8; 16]);
        place_piece(&mut buf, &piece(3, 0, 1024), &z).unwrap();
        assert!(buf[..64].iter().all(|b| *b == 0));
        assert!(buf[64..80].iter().all(|b| *b == 5));
        assert!(buf[80..1024].iter().all(|b| *b == 0));
        assert!(place_piece(&mut buf, &piece(0, 1536, 1024), &[0u8; 1024]).is_err());
        assert!(place_piece(&mut buf, &piece(0, 100, 512), &[0u8; 512]).is_err());
    }

    #[test]
    fn ticket_and_thumbprint() {
        let x = "<returnval><host>192.0.2.13</host><port>902</port>\
                 <sslThumbprint>AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01</sslThumbprint>\
                 <service>vpxa-nfc</service><sessionId>52a1-x</sessionId></returnval>";
        let t = parse_ticket(x).unwrap();
        assert_eq!(
            (t.host.as_str(), t.port, t.service.as_str()),
            ("192.0.2.13", 902, "vpxa-nfc")
        );
        assert_eq!(thumb_bytes(&t.thumbprint).unwrap().len(), 20);
        assert!(thumb_bytes("AB:CD").is_err());
        assert_eq!(
            parse_nfc_service(
                "<returnval><nfcService type=\"NfcService\">nfcService</nfcService></returnval>"
            )
            .as_deref(),
            Some("nfcService")
        );
    }
}
