//! The repository key and the sealed-blob format: zstd, then XChaCha20-Poly1305 with a random
//! 24-byte nonce and associated data that binds each blob to its place (a chunk's ID, a pack's
//! index, a snapshot's name), so a blob moved or swapped fails authentication.

use std::fs;
use std::path::Path;

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};

use crate::util::Res;

pub const NONCE: usize = 24;
pub const TAG: usize = 16;
const ENC_CONTEXT: &str = "airgap-store 2026-11-15 blob encryption";

/// The 32-byte master key from its hex file. Missing, unreadable or malformed is refused.
pub fn load_key(path: &Path) -> Res<[u8; 32]> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("store key {} unreadable: {e}", path.display()))?;
    parse_key(text.trim())
        .ok_or_else(|| format!("store key {} is not 64 hex digits", path.display()))
}

pub fn parse_key(hex: &str) -> Option<[u8; 32]> {
    let v = from_hex(hex)?;
    v.try_into().ok()
}

pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("the OS random source failed");
    b
}

pub struct Keys {
    cipher: XChaCha20Poly1305,
}

impl Keys {
    pub fn new(master: &[u8; 32]) -> Self {
        let k = blake3::derive_key(ENC_CONTEXT, master);
        Keys {
            cipher: XChaCha20Poly1305::new((&k).into()),
        }
    }

    /// nonce || ciphertext+tag of `plain`, which the caller has already compressed if it should be.
    pub fn seal(&self, plain: &[u8], aad: &[u8]) -> Vec<u8> {
        let nonce: [u8; NONCE] = random();
        let ct = self
            .cipher
            .encrypt(XNonce::from_slice(&nonce), Payload { msg: plain, aad })
            .expect("XChaCha20-Poly1305 encryption cannot fail for in-memory input");
        let mut out = Vec::with_capacity(NONCE + ct.len());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ct);
        out
    }

    pub fn open(&self, sealed: &[u8], aad: &[u8]) -> Res<Vec<u8>> {
        if sealed.len() < NONCE + TAG {
            return Err("sealed blob too short".into());
        }
        let (n, ct) = sealed.split_at(NONCE);
        self.cipher
            .decrypt(XNonce::from_slice(n), Payload { msg: ct, aad })
            .map_err(|_| "authentication failed (wrong key, or the data was altered)".to_string())
    }

    /// zstd then seal.
    pub fn seal_compressed(&self, plain: &[u8], aad: &[u8], level: i32) -> Res<Vec<u8>> {
        let z = zstd::bulk::compress(plain, level).map_err(|e| format!("zstd: {e}"))?;
        Ok(self.seal(&z, aad))
    }

    /// open then unzstd, refusing output larger than `max`.
    pub fn open_compressed(&self, sealed: &[u8], aad: &[u8], max: usize) -> Res<Vec<u8>> {
        let z = self.open(sealed, aad)?;
        zstd::bulk::decompress(&z, max).map_err(|e| format!("zstd: {e}"))
    }
}

pub fn to_hex(b: &[u8]) -> String {
    const D: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push(D[(x >> 4) as usize] as char);
        s.push(D[(x & 15) as usize] as char);
    }
    s
}

pub fn from_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_round_trip_and_tamper() {
        let k = Keys::new(&[7u8; 32]);
        let s = k.seal(b"hello", b"aad");
        assert_eq!(k.open(&s, b"aad").unwrap(), b"hello");
        assert!(k.open(&s, b"other aad").is_err());
        let mut t = s.clone();
        let last = t.len() - 1;
        t[last] ^= 1;
        assert!(k.open(&t, b"aad").is_err());
        assert!(Keys::new(&[8u8; 32]).open(&s, b"aad").is_err());
    }

    #[test]
    fn compressed_round_trip() {
        let k = Keys::new(&[1u8; 32]);
        let data = vec![0u8; 1 << 20];
        let s = k.seal_compressed(&data, b"x", 3).unwrap();
        assert!(s.len() < 1000);
        assert_eq!(k.open_compressed(&s, b"x", 1 << 20).unwrap(), data);
        assert!(k.open_compressed(&s, b"x", 1000).is_err());
    }

    #[test]
    fn hex() {
        assert_eq!(to_hex(&[0, 255, 16]), "00ff10");
        assert_eq!(from_hex("00ff10").unwrap(), vec![0, 255, 16]);
        assert!(from_hex("0g").is_none());
        assert!(parse_key(&"ab".repeat(32)).is_some());
        assert!(parse_key(&"ab".repeat(31)).is_none());
    }
}
