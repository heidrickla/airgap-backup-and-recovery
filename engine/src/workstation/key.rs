use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::store::crypto::{self, Keys};
use crate::util::Res;

pub struct StoreKey([u8; 32]);

pub const APP_CREDENTIAL: &str = "airgap-workstation-b2.json";
pub const STORE_CREDENTIAL: &str = "airgap-workstation-store-key";

pub fn credential_path(configured: &Path, name: &str) -> PathBuf {
    let directory = std::env::var_os("CREDENTIALS_DIRECTORY");
    select_credential_path(configured, name, directory.as_deref().map(Path::new))
}

fn select_credential_path(configured: &Path, name: &str, directory: Option<&Path>) -> PathBuf {
    if configured.as_os_str().is_empty() {
        return directory
            .filter(|directory| directory.is_absolute())
            .map(|directory| directory.join(name))
            .unwrap_or_default();
    }
    configured.to_path_buf()
}

fn private_mode(uid: u32, mode: u32) -> bool {
    uid == 0 && matches!(mode & 0o7777, 0o400 | 0o600)
}

pub fn read_private(path: &Path, name: &str, limit: usize) -> Res<String> {
    if !path.is_absolute() {
        return Err(format!(
            "workstation {name} needs a systemd credential or an absolute path"
        ));
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("workstation {name} unreadable: {e}"))?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() || !private_mode(metadata.uid(), metadata.mode()) {
        return Err(format!(
            "workstation {name} must be a root-owned file with mode 0400 or 0600"
        ));
    }
    let mut text = String::new();
    file.take(limit as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|_| format!("workstation {name} is not readable UTF-8"))?;
    if text.len() > limit {
        return Err(format!("workstation {name} exceeds its size limit"));
    }
    Ok(text)
}

impl StoreKey {
    #[cfg(test)]
    pub fn fixture(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
    pub fn load(path: &Path) -> Res<Self> {
        let text = read_private(path, "store key", 66)?;
        let key = crypto::parse_key(text.trim()).ok_or("workstation key is not 64 hex digits")?;
        Ok(Self(key))
    }

    pub fn keys(&self) -> Keys {
        Keys::new(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_uses_runtime_credentials_and_manual_restore_keeps_explicit_paths() {
        let runtime = Path::new("/run/credentials/workstation-backup.service");
        let explicit = Path::new("/recovery/key");
        assert_eq!(
            select_credential_path(Path::new(""), STORE_CREDENTIAL, Some(runtime)),
            runtime.join(STORE_CREDENTIAL)
        );
        assert_eq!(
            select_credential_path(explicit, STORE_CREDENTIAL, Some(runtime)),
            explicit
        );
        assert!(
            select_credential_path(Path::new(""), STORE_CREDENTIAL, Some(Path::new("relative")))
                .as_os_str()
                .is_empty()
        );
        assert!(
            select_credential_path(Path::new(""), STORE_CREDENTIAL, None)
                .as_os_str()
                .is_empty()
        );
    }

    #[test]
    fn only_private_root_modes_are_admitted() {
        assert!(private_mode(0, 0o100400));
        assert!(private_mode(0, 0o100600));
        assert!(!private_mode(1000, 0o100400));
        for mode in [0o100440, 0o100604, 0o100640, 0o100644, 0o100700, 0o104400] {
            assert!(!private_mode(0, mode));
        }
    }

    #[test]
    fn private_reader_accepts_read_only_credentials() {
        use std::fs;
        use std::os::unix::fs::{PermissionsExt, symlink};

        if std::env::var_os("AIRGAP_TEST_SYSTEMD_CREDENTIAL").is_some() {
            let path = credential_path(Path::new(""), STORE_CREDENTIAL);
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o400);
            assert_eq!(StoreKey::load(&path).unwrap().0, [0x33; 32]);
            return;
        }
        let scratch = crate::testdir::TempDir::new("workstation-private-credential");
        let path = scratch.join("key");
        fs::write(&path, "33".repeat(32)).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
        if unsafe { libc::geteuid() } == 0 {
            assert_eq!(StoreKey::load(&path).unwrap().0, [0x33; 32]);
        } else {
            assert!(StoreKey::load(&path).is_err());
        }
        let link = scratch.join("link");
        symlink(&path, &link).unwrap();
        assert!(StoreKey::load(&link).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(StoreKey::load(&path).is_err());
    }
}
