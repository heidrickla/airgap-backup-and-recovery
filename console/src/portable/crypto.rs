use super::{MAX_PAYLOAD, Res};
use ring::{
    aead, hkdf,
    rand::{SecureRandom, SystemRandom},
};

const HEADER: &[u8] = b"AIRGAP-PORTABLE-1\n";
const KEY_HEADER: &[u8] = b"AIRGAP-RECOVERY-KEY-1\n";
const SALT_LEN: usize = 32;
const KEY_LEN: usize = 32;
pub const KEY_FILE_LEN: usize = KEY_HEADER.len() + KEY_LEN;
pub const MAX_ARCHIVE: usize = MAX_PAYLOAD + HEADER.len() + SALT_LEN + aead::MAX_TAG_LEN;

pub fn random<const N: usize>() -> Res<[u8; N]> {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "Cannot obtain secure random bytes.")?;
    Ok(bytes)
}

pub fn key_file() -> Res<Vec<u8>> {
    let mut out = KEY_HEADER.to_vec();
    out.extend(random::<KEY_LEN>()?);
    Ok(out)
}

pub fn key(file: &[u8]) -> Res<&[u8]> {
    file.strip_prefix(KEY_HEADER)
        .filter(|bytes| bytes.len() == KEY_LEN)
        .ok_or_else(|| "Choose a valid Airgap recovery key file.".into())
}

fn archive_key(key: &[u8], salt: &[u8]) -> Res<aead::LessSafeKey> {
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(key);
    let info = [b"Airgap portable configuration archive v1".as_slice()];
    let algorithm = &aead::CHACHA20_POLY1305;
    let mut material = [0; KEY_LEN];
    prk.expand(&info, algorithm)
        .and_then(|okm| okm.fill(&mut material))
        .map_err(|_| "Cannot derive the archive key.")?;
    aead::UnboundKey::new(algorithm, &material)
        .map(aead::LessSafeKey::new)
        .map_err(|_| "Cannot load the archive key.".into())
}

fn nonce() -> aead::Nonce {
    // The random salt derives a new key for each single-message archive.
    aead::Nonce::assume_unique_for_key([0; aead::NONCE_LEN])
}

pub fn seal(mut payload: Vec<u8>, key: &[u8]) -> Res<Vec<u8>> {
    if payload.len() > MAX_PAYLOAD {
        return Err("The configuration exceeds the portable archive size limit.".into());
    }
    let salt = random::<SALT_LEN>()?;
    let mut archive = HEADER.to_vec();
    archive.extend(salt);
    archive_key(key, &salt)?
        .seal_in_place_append_tag(nonce(), aead::Aad::from(&archive), &mut payload)
        .map_err(|_| "Cannot encrypt the configuration archive.")?;
    archive.append(&mut payload);
    Ok(archive)
}

pub fn open<'a>(archive: &'a mut [u8], key: &[u8]) -> Res<&'a [u8]> {
    let prefix_len = HEADER.len() + SALT_LEN;
    if archive.len() > MAX_ARCHIVE || archive.len() < prefix_len + aead::MAX_TAG_LEN {
        return Err("Invalid Airgap configuration archive length.".into());
    }
    let (prefix, ciphertext) = archive.split_at_mut(prefix_len);
    let salt = prefix
        .strip_prefix(HEADER)
        .ok_or("Unsupported Airgap archive format.")?;
    archive_key(key, salt)?
        .open_in_place(nonce(), aead::Aad::from(prefix), ciphertext)
        .map(|plaintext| &*plaintext)
        .map_err(|_| "The archive did not authenticate. Check the file and recovery key.".into())
}
