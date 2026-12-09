use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use crate::store::crypto::{self, Keys};
use crate::util::Res;

pub struct StoreKey([u8; 32]);

impl StoreKey {
    #[cfg(test)]
    pub fn fixture(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
    pub fn load(path: &Path) -> Res<Self> {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .map_err(|e| format!("workstation key unreadable: {e}"))?;
        let m = f.metadata().map_err(|e| e.to_string())?;
        if !m.is_file() || m.uid() != 0 || m.mode() & 0o777 != 0o600 {
            return Err("workstation key must be root owned and mode 0600".into());
        }
        let mut text = String::new();
        f.take(66)
            .read_to_string(&mut text)
            .map_err(|e| e.to_string())?;
        let key = crypto::parse_key(text.trim()).ok_or("workstation key is not 64 hex digits")?;
        Ok(Self(key))
    }

    pub fn keys(&self) -> Keys {
        Keys::new(&self.0)
    }
}
