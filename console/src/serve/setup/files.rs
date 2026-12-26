//! Only the server administrator can stage a change. Save the old files before
//! publishing the first new one, so a power loss can be recovered on the next run.
use super::{
    Result,
    system::{self, Account},
};
use crate::{credentials, paths::*, site};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, Metadata, OpenOptions, Permissions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, chown},
    path::Path,
};
use tempfile::NamedTempFile;
use zeroize::Zeroizing;

const CONFIG: &str = "/etc/airgap-console";
const JOURNAL: &str = "/etc/airgap-console/.setup-pending";
const FILES: [&str; 5] = [
    site::SITE_DEFAULT,
    TLS_CERT,
    TLS_KEY,
    OIDC_ENV,
    system::RULE,
];
const MAX_BYTES: u64 = 2 * 1024 * 1024;

pub(super) fn metadata(path: &str) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("Cannot inspect {path}: {e}")),
    }
}

fn directory(path: &str, owner: u32) -> Result<Option<Metadata>> {
    let Some(m) = metadata(path)? else {
        return Ok(None);
    };
    if !m.is_dir() || (m.uid() != 0 && m.uid() != owner) || m.mode() & 0o022 != 0 {
        return Err(format!(
            "Check {path}. Setup needs a real directory owned by the expected account with no group or public write access."
        ));
    }
    Ok(Some(m))
}

fn protected(path: &str) -> Result<Option<Metadata>> {
    let Some(m) = metadata(path)? else {
        return Ok(None);
    };
    if !m.is_file()
        || m.uid() != 0
        || m.nlink() != 1
        || m.mode() & 0o022 != 0
        || m.len() > MAX_BYTES
    {
        return Err(format!(
            "Check {path}. Setup can only manage a regular file owned by root without links or group or public write access."
        ));
    }
    Ok(Some(m))
}

pub(super) fn read(path: &str) -> Result<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| format!("Cannot open {path}: {e}"))?;
    if !file
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= MAX_BYTES)
    {
        return Err(format!(
            "Choose a regular file of at most 2 MiB for {path}."
        ));
    }
    let mut text = String::new();
    file.take(MAX_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|_| format!("Cannot read {path} as text."))?;
    if text.len() > MAX_BYTES as usize {
        return Err(format!("{path} is too large."));
    }
    Ok(text)
}

pub(super) fn optional(path: &str) -> Result<Option<String>> {
    protected(path)?.map(|_| read(path)).transpose()
}

fn layout(account: Account) -> [(&'static str, u32, u32, u32); 10] {
    let Account { uid, gid } = account;
    [
        ("/etc/airgap", 0, gid, 0o750),
        (credentials::DIRECTORY, 0, 0, 0o700),
        (CONFIG, 0, gid, 0o750),
        (STATE_DIR, 0, gid, 0o750),
        (REQUESTS, uid, gid, 0o750),
        (RESULTS, 0, gid, 0o750),
        (DOWNLOADS, 0, gid, 0o750),
        (WORK, 0, 0, 0o700),
        ("/etc/backups", 0, 0, 0o700),
        ("/etc/airgap-engine", 0, 0, 0o700),
    ]
}

pub(super) fn inspect(account: Option<Account>) -> Result<()> {
    for p in [
        "/etc",
        "/var",
        "/var/lib",
        "/etc/polkit-1",
        "/etc/polkit-1/rules.d",
    ] {
        directory(p, 0)?;
    }
    for (p, uid, _, _) in layout(account.unwrap_or(Account { uid: 0, gid: 0 })) {
        directory(p, uid)?;
    }
    for p in FILES {
        protected(p)?;
    }
    if let Some(m) = metadata(CREDS_ENV)?
        && (!m.is_file() || m.uid() != 0 || m.nlink() != 1 || m.mode() & 0o022 != 0)
    {
        return Err(format!(
            "Check {CREDS_ENV}. Use a regular file owned by root without links or group or public write access."
        ));
    }
    Ok(())
}

fn matches(m: &Metadata, uid: u32, gid: u32, mode: u32) -> bool {
    m.uid() == uid && m.gid() == gid && m.mode() & 0o7777 == mode
}

/// A server installed before the folder of saved logins existed is complete without it: the first
/// saved login creates it.
fn settled(path: &str, found: Option<&Metadata>, uid: u32, gid: u32, mode: u32) -> bool {
    match found {
        Some(m) => matches(m, uid, gid, mode),
        None => path == credentials::DIRECTORY,
    }
}

pub(super) fn missing(account: Account) -> Result<Vec<&'static str>> {
    let mut needs = Vec::new();
    for (path, uid, gid, mode) in layout(account) {
        if !settled(path, directory(path, uid)?.as_ref(), uid, gid, mode) {
            needs.push(path);
        }
    }
    for p in FILES {
        if !protected(p)?.is_some_and(|m| p == system::RULE || matches(&m, 0, account.gid, 0o640)) {
            needs.push(p);
        }
    }
    if !metadata(CREDS_ENV)?.is_some_and(|m| m.mode() & 0o7777 == 0o600) {
        needs.push(CREDS_ENV)
    }
    Ok(needs)
}

fn prepare_dirs(account: Account) -> Result<()> {
    inspect(Some(account))?;
    for (path, uid, gid, mode) in layout(account) {
        if let Some(m) = directory(path, uid)? {
            if matches(&m, uid, gid, mode) {
                continue;
            }
        } else {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(path)
                .map_err(|e| format!("Cannot create {path}: {e}"))?;
        }
        chown(path, Some(uid), Some(gid))
            .and_then(|_| fs::set_permissions(path, Permissions::from_mode(mode)))
            .map_err(|e| format!("Cannot set access on {path}: {e}"))?;
    }
    if metadata(CREDS_ENV)?.is_none() {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(CREDS_ENV)
            .map_err(|e| format!("Cannot create {CREDS_ENV}: {e}"))?;
    } else {
        fs::set_permissions(CREDS_ENV, Permissions::from_mode(0o600))
            .map_err(|e| format!("Cannot secure {CREDS_ENV}: {e}"))?;
    }
    Ok(())
}

fn sync_dir(path: &Path) -> std::io::Result<()> {
    File::open(path)?.sync_all()
}

/// Replaces or creates `path` so that a reader, or a power loss, sees the old file or the whole
/// new one. It belongs to root and `gid`. Without `replace` an existing file is an error.
pub(crate) fn publish(
    path: &Path,
    data: &[u8],
    gid: u32,
    mode: u32,
    replace: bool,
) -> std::io::Result<()> {
    let dir = path.parent().ok_or(ErrorKind::InvalidInput)?;
    let mut temp = NamedTempFile::new_in(dir)?;
    temp.write_all(data)?;
    // A test runs as its own user, who can give a file only to itself.
    #[cfg(not(test))]
    chown(temp.path(), Some(0), Some(gid))?;
    #[cfg(test)]
    chown(temp.path(), None, Some(gid))?;
    temp.as_file()
        .set_permissions(Permissions::from_mode(mode))?;
    temp.as_file().sync_all()?;
    if replace {
        temp.persist(path)?;
    } else {
        temp.persist_noclobber(path)?;
    }
    sync_dir(dir)
}

#[derive(Serialize, Deserialize)]
struct Previous {
    index: usize,
    gid: u32,
    mode: u32,
    existed: bool,
}

#[derive(Serialize, Deserialize)]
struct Change {
    running: bool,
    enabled: bool,
    start_inventory: bool,
    entries: Vec<Previous>,
}

pub(super) fn pending() -> Result<bool> {
    Ok(protected(JOURNAL)?.is_some())
}

fn journal() -> Result<std::path::PathBuf> {
    let name = read(JOURNAL)?;
    if !name.starts_with("before-setup-")
        || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
    {
        return Err("Check the setup recovery directory.".into());
    }
    let dir = Path::new(CONFIG).join(&name);
    if !directory(dir.to_str().unwrap(), 0)?.is_some_and(|m| matches(&m, 0, 0, 0o700)) {
        return Err("Cannot verify the setup recovery directory.".into());
    }
    Ok(dir)
}

pub(super) fn restore() -> Result<()> {
    let dir = journal()?;
    let info = dir.join("previous.json");
    let change: Change = serde_json::from_str(&read(info.to_str().unwrap())?)
        .map_err(|_| "Cannot read the saved setup information.")?;
    if change.start_inventory {
        system::undo_inventory()?;
    }
    system::stop()?;
    for old in change.entries {
        let path = *FILES.get(old.index).ok_or("Invalid saved file number.")?;
        protected(path)?;
        if old.existed {
            let copy = dir.join(old.index.to_string());
            let data = Zeroizing::new(read(copy.to_str().unwrap())?);
            publish(Path::new(path), data.as_bytes(), old.gid, old.mode, true)
                .map_err(|e| format!("Cannot restore {path}: {e}"))?;
        } else if protected(path)?.is_some() {
            fs::remove_file(path).map_err(|e| format!("Cannot undo {path}: {e}"))?;
        }
    }
    if !change.enabled && system::enabled()? {
        system::disable()?;
    }
    if change.running {
        system::start()?
    }
    finish()
}

pub(super) fn finish() -> Result<()> {
    fs::remove_file(JOURNAL)
        .and_then(|_| sync_dir(Path::new(CONFIG)))
        .map_err(|e| format!("Cannot finish setup: {e}"))
}

pub(super) struct Plan {
    pub site: String,
    pub cert: String,
    pub key: Zeroizing<String>,
    pub login: Zeroizing<String>,
}

impl Plan {
    pub fn apply(
        &self,
        account: Account,
        running: bool,
        enabled: bool,
        start_inventory: bool,
    ) -> Result<()> {
        prepare_dirs(account)?;
        let policy = optional(system::RULE)?.unwrap_or(read(system::TEMPLATE)?);
        let data: [&str; 5] = [&self.site, &self.cert, &self.key, &self.login, &policy];
        let mut change = Change {
            running,
            enabled,
            start_inventory,
            entries: Vec::new(),
        };
        let dir = Path::new(CONFIG).join(format!(
            "before-setup-{}",
            super::super::auth::random_hex(8)
        ));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|e| format!("Cannot save the existing configuration: {e}"))?;
        for (index, path) in FILES.iter().enumerate() {
            let m = protected(path)?;
            let (gid, mode) = if let Some(m) = &m {
                let previous = Zeroizing::new(read(path)?);
                if *path == system::RULE
                    || (data[index] == *previous && matches(m, 0, account.gid, 0o640))
                {
                    continue;
                }
                publish(
                    &dir.join(index.to_string()),
                    previous.as_bytes(),
                    0,
                    0o600,
                    false,
                )
                .map_err(|e| e.to_string())?;
                (m.gid(), m.mode() & 0o777)
            } else {
                (0, 0)
            };
            change.entries.push(Previous {
                index,
                gid,
                mode,
                existed: m.is_some(),
            });
        }
        publish(
            &dir.join("previous.json"),
            &serde_json::to_vec(&change).map_err(|e| e.to_string())?,
            0,
            0o600,
            false,
        )
        .and_then(|_| {
            publish(
                Path::new(JOURNAL),
                dir.file_name().unwrap().as_encoded_bytes(),
                0,
                0o600,
                false,
            )
        })
        .map_err(|e| format!("Cannot record setup recovery information: {e}"))?;
        println!("Saved earlier files in {} (root only).", dir.display());
        system::stop()?;
        for entry in &change.entries {
            let path = FILES[entry.index];
            let (gid, mode) = if path == system::RULE {
                (0, 0o644)
            } else {
                (account.gid, 0o640)
            };
            publish(
                Path::new(path),
                data[entry.index].as_bytes(),
                gid,
                mode,
                entry.existed,
            )
            .map_err(|e| format!("Cannot install {path}: {e}"))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_of_saved_logins_may_be_absent_but_not_open_to_others() {
        let account = Account { uid: 990, gid: 990 };
        let logins = credentials::DIRECTORY;
        assert!(layout(account).contains(&(logins, 0, 0, 0o700)));
        assert!(settled(logins, None, 0, 0, 0o700));
        assert!(!settled(REQUESTS, None, 990, 990, 0o750));

        let d = crate::testdir::TempDir::new("setup-logins");
        let check = |mode| {
            fs::set_permissions(&*d, Permissions::from_mode(mode)).unwrap();
            let m = fs::metadata(&*d).unwrap();
            settled(logins, Some(&m), m.uid(), m.gid(), 0o700)
        };
        assert!(check(0o700));
        assert!(!check(0o750));
    }
}
