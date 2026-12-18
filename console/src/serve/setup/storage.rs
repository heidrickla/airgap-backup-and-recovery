//! The server wizard and the confirmed Console action use the same disk
//! checks. Only a matching pair of receipts can resume an interrupted setup.
use super::{Result, files, prompt, system};
use crate::{
    paths::*,
    repository::{self, Pinned, SETUP_STAGE},
};
use std::{
    fs,
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, chown},
    path::Path,
};

const KEY: &str = "/etc/airgap-engine/store.key";
const RECEIPT: &str = "/etc/airgap-engine/.setup-disk";

fn key_present() -> Result<bool> {
    let Some(m) = files::metadata(KEY)? else {
        return Ok(false);
    };
    if !m.is_file() || m.uid() != 0 || m.nlink() != 1 || m.mode() & 0o777 != 0o600 {
        return Err("Check that the original key is a private file owned by root.".into());
    }
    Ok(true)
}

fn unused(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(true),
        Ok(_) => Ok(false),
        Err(e) => Err(e.to_string()),
    }
}

fn check_space(free: u64, reserve: u64) -> Result<()> {
    if free.saturating_sub(reserve) < repository::DEFAULT_PACK_BYTES {
        return Err(format!(
            "Choose a larger disk. At least {:.2} GB must be free for one data file and the engine's free-space reserve.",
            (reserve + repository::DEFAULT_PACK_BYTES) as f64 / 1e9
        ));
    }
    Ok(())
}

#[derive(PartialEq)]
enum Setup {
    New,
    // Power may fail after creating the private folder or writing its receipt,
    // before we write the matching server receipt and start the engine.
    Unpaired(Option<String>),
    Resume,
}

fn inspect(mount: &Pinned) -> Result<Setup> {
    if files::metadata(repository::SELECTION_PATH)?.is_some() {
        return Err(
            "A primary destination is already selected. Check Storage before continuing.".into(),
        );
    }
    let disk = fs::metadata(mount.io_path()).map_err(|e| e.to_string())?;
    let system = fs::metadata("/").map_err(|e| e.to_string())?;
    if disk.dev() == system.dev() || disk.uid() != 0 || disk.mode() & 0o022 != 0 {
        return Err(
            "Choose a dedicated filesystem mounted by root without group or public write access."
                .into(),
        );
    }
    let stage = mount.io_path().join(SETUP_STAGE);
    let has_key = key_present()?;
    let occupied = !unused(&mount.io_path().join("airgap-store"))?;
    let pending = files::optional(RECEIPT)?;
    let state = if !unused(&stage)? {
        let dir = mount.directory(SETUP_STAGE)?;
        let m = fs::metadata(dir.io_path()).map_err(|e| e.to_string())?;
        if m.uid() != 0 || m.mode() & 0o077 != 0 {
            return Err("Cannot verify the private storage setup folder.".into());
        }
        let id = dir.io_path().join("review");
        let review = files::optional(id.to_str().unwrap())?;
        if review
            .as_ref()
            .is_some_and(|v| v.len() != 32 || !v.bytes().all(|c| c.is_ascii_hexdigit()))
        {
            return Err("Cannot verify the disk setup receipt.".into());
        }
        if pending.is_some() && pending == review {
            if occupied && !has_key {
                return Err("The original storage key is missing. Recover the original key before continuing.".into());
            }
            Setup::Resume
        } else if pending.is_none()
            && !has_key
            && !occupied
            && fs::read_dir(dir.io_path())
                .map_err(|e| e.to_string())?
                .all(|entry| entry.is_ok_and(|e| e.file_name() == "review"))
        {
            Setup::Unpaired(review)
        } else {
            return Err(
                "The setup receipts do not match. Reconnect the original backup disk.".into(),
            );
        }
    } else if pending.is_some() || occupied || has_key {
        return Err("A key, backup folder or earlier setup already exists. Check the original disk and key in Storage. Nothing changed.".into());
    } else {
        Setup::New
    };
    if !occupied {
        check_space(repository::capacity::space(mount)?.0, mount.reserve_bytes)?;
    }
    Ok(state)
}

fn same_mount(mount: &Pinned) -> Result<()> {
    let live = repository::find(repository::LOCAL_ID)?.pin_mount()?;
    if live.mount_id != mount.mount_id {
        return Err("The disk changed. Reconnect the original disk and run setup again.".into());
    }
    Ok(())
}

pub(super) fn setup(interactive: bool) -> Result<String> {
    let account =
        system::account()?.ok_or("Run sudo airgap-console setup before preparing storage.")?;
    if !files::missing(account)?.is_empty() {
        return Err("Complete sudo airgap-console setup first.".into());
    }
    let mount = repository::find(repository::LOCAL_ID)
        .map_err(|_| format!("Mount a dedicated local backup disk at {BACKUP_DISK}, then run sudo airgap-console setup --storage again. Nothing changed."))?
        .pin_mount()?;
    let state = inspect(&mount)?;
    if interactive {
        let info = system::command("findmnt")
            .args([
                "--mountpoint",
                BACKUP_DISK,
                "--output",
                "TARGET,SOURCE,FSTYPE,SIZE,AVAIL",
            ])
            .output()
            .map_err(|e| format!("Cannot identify the backup disk: {e}"))?;
        if !info.status.success() {
            return Err("Could not confirm the mounted backup disk.".into());
        }
        println!(
            "Check the disk and available space\n{}",
            String::from_utf8_lossy(&info.stdout)
        );
        println!(
            "Airgap keeps backup files at {} and a separate encryption key at {KEY}. It will not format the disk.",
            repository::DEFAULT_ROOT
        );
        let question = if state != Setup::New {
            "Resume setup of this backup disk?"
        } else {
            "Create an empty backup store on this disk?"
        };
        if !prompt::confirm(question)? {
            return Ok("Cancelled. No changes made.".into());
        }
    }
    same_mount(&mount)?;
    if inspect(&mount)? != state {
        return Err("The storage settings changed. Start setup again.".into());
    }
    let path = mount.io_path().join(SETUP_STAGE);
    if state == Setup::New {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|e| e.to_string())?;
    }
    if state != Setup::Resume {
        let token = if let Setup::Unpaired(Some(token)) = state {
            token
        } else {
            let token = super::super::auth::random_hex(16);
            files::publish(&path.join("review"), token.as_bytes(), 0, 0o600, false)
                .map_err(|e| format!("Could not save the disk setup receipt: {e}"))?;
            token
        };
        fs::File::open(mount.io_path())
            .and_then(|d| d.sync_all())
            .and_then(|_| files::publish(Path::new(RECEIPT), token.as_bytes(), 0, 0o600, false))
            .map_err(|e| format!("Could not save the disk setup receipt: {e}"))?;
    }
    let stage = mount.directory(SETUP_STAGE)?;
    chown(stage.io_path(), Some(0), Some(account.gid))
        .and_then(|_| fs::set_permissions(stage.io_path(), fs::Permissions::from_mode(0o2700)))
        .map_err(|e| format!("Cannot prepare the backup folder: {e}"))?;
    let id = mount
        .mount_id
        .as_deref()
        .ok_or("Cannot identify the backup mount.")?;
    let mut child = system::command(ENGINE_BIN);
    child.args(["init", "--mount-id", id]);
    // Set the child mask without changing other threads in the calling process.
    use std::os::unix::process::CommandExt;
    unsafe {
        child.pre_exec(|| {
            libc::umask(0o027);
            Ok(())
        });
    }
    if !child.status().is_ok_and(|s| s.success()) {
        return Err("Initialization did not finish. Keep the disk and key together. Run sudo airgap-console setup --storage to resume.".into());
    }
    same_mount(&mount)?;
    if !key_present()? {
        return Err("The encryption key is missing. Do not start a backup.".into());
    }
    let root = mount.directory("airgap-store")?;
    repository::config_digest(&root.io_path())?;
    // Only the nonsecret format settings are visible to the Console.
    let config = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.io_path().join("config.json"))
        .map_err(|e| e.to_string())?;
    let meta = config.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.uid() != 0 || meta.gid() != account.gid || meta.nlink() != 1 {
        return Err(
            "The new storage settings do not belong to the expected group. No access granted."
                .into(),
        );
    }
    config
        .set_permissions(fs::Permissions::from_mode(0o640))
        .map_err(|e| e.to_string())?;
    config.sync_all().map_err(|e| e.to_string())?;
    let status = system::command("runuser")
        .args([
            "-u",
            GROUP,
            "--",
            "test",
            "-r",
            &format!("{}/config.json", repository::DEFAULT_ROOT),
        ])
        .status()
        .map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(
            "The Console cannot read the new backup settings. Keep the original key.".into(),
        );
    }
    fs::remove_file(RECEIPT)
        .and_then(|_| fs::File::open("/etc/airgap-engine")?.sync_all())
        .map_err(|e| e.to_string())?;
    fs::remove_file(stage.io_path().join("review")).map_err(|e| e.to_string())?;
    // Do not delete private staging files left by an interrupted run.
    let _ = fs::remove_dir(path);
    Ok(format!(
        "Storage is ready. Keep a secure, separate copy of {KEY}. You need it to recover your backups. In the Console, open Inventory and add a system."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn checks_the_reserve_plus_a_full_pack_before_creating_a_key() {
        let reserve = 15_000_000_000;
        assert!(check_space(0, reserve).is_err());
        assert!(check_space(reserve + repository::DEFAULT_PACK_BYTES - 1, reserve).is_err());
        check_space(reserve + repository::DEFAULT_PACK_BYTES, reserve).unwrap();
    }
}
