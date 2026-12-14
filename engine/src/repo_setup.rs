//! Inspect or prepare an inactive repository under an explicitly provisioned workspace.
use crate::{
    repository,
    store::{Repo, crypto, pack},
    util::Res,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    ffi::CString,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
};

const WORKSPACE: &str = "airgap-repository-setup";
const STORE: &str = "repository";
const CONSOLE_KEY: &str = "/var/lib/airgap-repo/setup.key";
const WORKSPACE_ACCESS: libc::c_int = libc::W_OK | libc::X_OK;
const KEY_OPEN_FLAGS: libc::c_int = libc::O_NOFOLLOW | libc::O_NONBLOCK;
const MIN_WORKSPACE_FREE: u64 = 1 << 20;

fn restricted_identity(uid: u32, gid: u32) -> bool {
    uid != 0 && gid != 0
}

fn private_workspace(metadata: &fs::Metadata, uid: u32, gid: u32) -> bool {
    metadata.uid() == uid && metadata.gid() == gid && metadata.mode() & 0o777 == 0o700
}

fn workspace_writable(path: &Path) -> Res<bool> {
    let access =
        CString::new(path.as_os_str().as_bytes()).map_err(|_| "Invalid workspace path.")?;
    // The check uses the credentials that will prepare the workspace.
    Ok(unsafe {
        libc::faccessat(
            libc::AT_FDCWD,
            access.as_ptr(),
            WORKSPACE_ACCESS,
            libc::AT_EACCESS,
        )
    } == 0)
}

struct MountOptions {
    read_only: bool,
    nosuid: bool,
    nodev: bool,
    noexec: bool,
}

impl MountOptions {
    fn from_flags(flags: u64) -> Self {
        Self {
            read_only: flags & libc::ST_RDONLY != 0,
            nosuid: flags & libc::ST_NOSUID != 0,
            nodev: flags & libc::ST_NODEV != 0,
            noexec: flags & libc::ST_NOEXEC != 0,
        }
    }
}

struct SetupPolicy {
    restricted: bool,
    private: bool,
    writable: bool,
    read_only: bool,
    free_bytes: u64,
    occupied: bool,
}

impl SetupPolicy {
    fn ready(&self) -> bool {
        self.restricted
            && self.private
            && self.writable
            && !self.read_only
            && self.free_bytes >= MIN_WORKSPACE_FREE
            && !self.occupied
    }
}

fn destination_occupied(destination: &Path) -> Res<bool> {
    match fs::symlink_metadata(destination) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(_) => Err("Cannot determine whether the repository destination is empty.".into()),
    }
}

#[derive(Serialize)]
struct Identity {
    path: PathBuf,
    device: u64,
    inode: u64,
    uid: u32,
    gid: u32,
    mode: u32,
    mount_id: String,
    mount_flags: u64,
    key_device: u64,
    key_inode: u64,
    key_modified: (i64, i64),
}

struct Workspace {
    path: PathBuf,
    dir: File,
    io: PathBuf,
}

impl Workspace {
    fn open(path: &Path) -> Res<Self> {
        let path = std::path::absolute(path).map_err(|_| "Invalid repository workspace path.")?;
        if path.parent().is_none()
            || path.starts_with("/proc")
            || path.starts_with("/sys")
            || path.starts_with("/dev") && !path.starts_with("/dev/shm")
        {
            return Err("Choose a dedicated repository workspace directory.".into());
        }
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(&path)
            .map_err(|_| "The repository workspace is missing or inaccessible to the writer.")?;
        let io = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
        if fs::read_link(&io).ok().as_deref() != Some(path.as_path()) {
            return Err("The repository workspace must resolve to its real directory.".into());
        }
        Ok(Self { path, dir, io })
    }

    fn inspect(&self, key: &Path) -> Res<Value> {
        let metadata = self
            .dir
            .metadata()
            .map_err(|_| "Cannot inspect repository workspace ownership.")?;
        let current = Self::open(&self.path)?;
        let live = current
            .dir
            .metadata()
            .map_err(|_| "Cannot inspect the live workspace.")?;
        let mount_id = repository::mount_id(self.dir.as_raw_fd())?;
        if (metadata.dev(), metadata.ino()) != (live.dev(), live.ino())
            || repository::mount_id(current.dir.as_raw_fd())? != mount_id
        {
            return Err("The inspected workspace changed or was remounted.".into());
        }
        // The effective credentials are the same credentials that will prepare the directory.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        let uid_isolated = restricted_identity(uid, gid);
        let writable = workspace_writable(&self.io)?;
        let private = private_workspace(&metadata, uid, gid);
        let mut status: libc::statvfs = unsafe { std::mem::zeroed() };
        // fstatvfs only reads capacity and mount flags for the open workspace.
        if unsafe { libc::fstatvfs(self.dir.as_raw_fd(), &mut status) } != 0 {
            return Err("Cannot read repository capacity and mount flags.".into());
        }
        let free_bytes = status.f_bavail.saturating_mul(status.f_frsize);
        let size_bytes = status.f_blocks.saturating_mul(status.f_frsize);
        let mount = MountOptions::from_flags(status.f_flag);
        let occupied = destination_occupied(&self.io.join(STORE))?;
        let key = key_file(key, uid, metadata.dev()).ok();
        let policy = SetupPolicy {
            restricted: uid_isolated,
            private,
            writable,
            read_only: mount.read_only,
            free_bytes,
            occupied,
        };
        let review = match (policy.ready(), &key) {
            (true, Some((_, key))) => {
                let identity = Identity {
                    path: self.path.clone(),
                    device: metadata.dev(),
                    inode: metadata.ino(),
                    uid,
                    gid,
                    mode: metadata.mode(),
                    mount_id,
                    mount_flags: status.f_flag,
                    key_device: key.dev(),
                    key_inode: key.ino(),
                    key_modified: (key.mtime(), key.mtime_nsec()),
                };
                Some(repository::checksum(
                    &serde_json::to_vec(&identity).map_err(|_| "Cannot encode setup review.")?,
                ))
            }
            _ => None,
        };
        Ok(json!({
            "workspace": self.path,
            "destination": self.path.join(STORE),
            "uid": uid, "gid": gid, "restricted_identity": uid_isolated,
            "private_workspace": private, "writable": writable, "read_only_mount": mount.read_only,
            "nosuid": mount.nosuid, "nodev": mount.nodev, "noexec": mount.noexec,
            "free_bytes": free_bytes, "capacity_bytes": size_bytes,
            "occupied": occupied, "separate_key_ready": key.is_some(), "review": review,
            "immutability": "unverified", "retention": "not-configured", "verified": false,
        }))
    }

    fn prepare(&self, key_path: &Path, expected: &str) -> Res<Value> {
        let report = self.inspect(key_path)?;
        if report["review"].as_str() != Some(expected) {
            return Err("Repository setup conditions changed or prerequisites are incomplete. Review again.".into());
        }
        let key = load_key(key_path, self)?;
        let pending = self.io.join(format!(
            ".airgap-setup-{}",
            crypto::to_hex(&crypto::random::<16>())
        ));
        DirBuilder::new()
            .mode(0o700)
            .create(&pending)
            .map_err(|_| "Cannot reserve a private repository directory.")?;
        let result = (|| {
            Repo::init(&pending, &key, 1 << 20, pack::default_pack_target())?;
            verify_repository(&pending, &key)?;
            if self.inspect(key_path)?["review"].as_str() != Some(expected) {
                return Err("Repository setup conditions changed during initialization.".into());
            }
            publish(&pending, &self.io.join(STORE))?;
            self.dir
                .sync_all()
                .map_err(|_| "Repository created but its directory could not be synced.")?;
            let mut report = self.inspect(key_path)?;
            report["verified"] = json!(true);
            Ok(report)
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(&pending);
        }
        result
    }

    fn verify(&self, key: &Path) -> Res<Value> {
        let path = self.path.join(STORE);
        let pinned = Self::open(&path)?;
        if self
            .dir
            .metadata()
            .map_err(|_| "Cannot inspect workspace identity.")?
            .dev()
            != pinned
                .dir
                .metadata()
                .map_err(|_| "Cannot inspect repository identity.")?
                .dev()
        {
            return Err("The staged repository is on a different filesystem.".into());
        }
        verify_repository(&pinned.io, &load_key(key, self)?)?;
        let mut report = self.inspect(key)?;
        report["verified"] = json!(true);
        Ok(report)
    }
}

fn key_file(path: &Path, uid: u32, workspace_device: u64) -> Res<(File, fs::Metadata)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(KEY_OPEN_FLAGS)
        .open(path)
        .map_err(|_| "The separate repository key file is unavailable.")?;
    let metadata = file
        .metadata()
        .map_err(|_| "Cannot inspect the repository key file.")?;
    if !metadata.is_file()
        || metadata.uid() != uid
        || metadata.mode() & 0o777 != 0o600
        || metadata.dev() == workspace_device
        || metadata.len() != 65
    {
        return Err("The key must be a private file on a different filesystem from the repository workspace.".into());
    }
    Ok((file, metadata))
}

fn load_key(path: &Path, workspace: &Workspace) -> Res<[u8; 32]> {
    // The workspace and key are read using the restricted writer account.
    let uid = unsafe { libc::geteuid() };
    let dev = workspace
        .dir
        .metadata()
        .map_err(|_| "Cannot inspect repository workspace.")?
        .dev();
    let (file, _) = key_file(path, uid, dev)?;
    let mut text = String::new();
    file.take(65)
        .read_to_string(&mut text)
        .map_err(|_| "Cannot read the repository key.")?;
    crypto::parse_key(text.trim()).ok_or_else(|| "Invalid repository key format.".into())
}

fn keygen(path: &Path) -> Res<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|_| "Cannot create a new private repository key file.")?;
    let key = crypto::to_hex(&crypto::random::<32>());
    if writeln!(file, "{key}")
        .and_then(|()| file.sync_all())
        .is_err()
    {
        let _ = fs::remove_file(path);
        return Err("Cannot write the new repository key.".into());
    }
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    File::open(parent)
        .and_then(|dir| dir.sync_all())
        .map_err(|_| "The key was created but its directory could not be synced.".into())
}

fn verify_repository(root: &Path, key: &[u8; 32]) -> Res<()> {
    let report = Repo::open(root, key)?.verify();
    if report.errors.is_empty() {
        Ok(())
    } else {
        Err("The isolated repository did not verify.".into())
    }
}

fn publish(src: &Path, dst: &Path) -> Res<()> {
    let src = CString::new(src.as_os_str().as_bytes()).map_err(|_| "Invalid staging path.")?;
    let dst = CString::new(dst.as_os_str().as_bytes()).map_err(|_| "Invalid repository path.")?;
    // RENAME_NOREPLACE preserves any directory or link created after review.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            src.as_ptr(),
            libc::AT_FDCWD,
            dst.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(format!(
            "Cannot publish the new repository without replacing an existing path: {}",
            std::io::Error::last_os_error()
        ))
    }
}

fn nominated(target: &str) -> Res<Workspace> {
    let mount = repository::find_for(target, repository::Purpose::Setup)?.pin_for_inspection()?;
    let dir = mount.directory(WORKSPACE)?;
    let pinned =
        File::open(dir.io_path()).map_err(|_| "Cannot open the pinned setup workspace.")?;
    let io = PathBuf::from(format!("/proc/self/fd/{}", pinned.as_raw_fd()));
    Ok(Workspace {
        path: dir.path.clone(),
        dir: pinned,
        io,
    })
}

pub fn run(args: &[&str]) -> Res<Value> {
    run_with_target(args, Path::new(CONSOLE_KEY), nominated)
}

fn run_with_target(
    args: &[&str],
    setup_key: &Path,
    open_target: impl Fn(&str) -> Res<Workspace>,
) -> Res<Value> {
    match args {
        ["keygen", path] => {
            keygen(Path::new(path))?;
            Ok(json!({"key_created":true}))
        }
        ["inspect", path, key] => Workspace::open(Path::new(path))?.inspect(Path::new(key)),
        ["prepare", path, key, review] => Workspace::open(Path::new(path))?.prepare(Path::new(key), review),
        ["verify", path, key] => Workspace::open(Path::new(path))?.verify(Path::new(key)),
        ["inspect-target", id] => open_target(id)?.inspect(setup_key),
        ["prepare-target", id, review] => open_target(id)?.prepare(setup_key, review),
        _ => Err("Usage: repository-setup keygen KEY | inspect WORKSPACE KEY | prepare WORKSPACE KEY REVIEW | verify WORKSPACE KEY".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn alternate_keys() -> TempDir {
        let nonce = crypto::to_hex(&crypto::random::<8>());
        let root = std::env::var_os("AIRGAP_REPO_SETUP_TEST_KEYS")
            .map_or_else(|| PathBuf::from("/dev/shm"), PathBuf::from);
        let path = root.join(format!("airgap-test-isolated-key-{nonce}"));
        DirBuilder::new().mode(0o700).create(&path).unwrap();
        TempDir(path)
    }

    #[test]
    fn setup_is_read_only_until_review_then_verifies_a_separate_repository() {
        let workspace = TempDir::new("repository-setup");
        let keys = alternate_keys();
        fs::set_permissions(&*workspace, fs::Permissions::from_mode(0o700)).unwrap();
        let absolute = workspace.canonicalize().unwrap();
        let root = absolute.to_str().unwrap();
        let key = keys.join("recovery.key");
        let key = key.to_str().unwrap();
        let open_target = |id: &str| {
            if id == "fixture-target" {
                Workspace::open(&absolute)
            } else {
                Err("fixture target unavailable".into())
            }
        };
        assert_eq!(run(&["keygen", key]).unwrap()["key_created"], true);
        assert!(run(&["keygen", key]).is_err());
        let mut inspected = run(&["inspect", root, key]).unwrap();
        assert_eq!(inspected["private_workspace"], true);
        assert_eq!(inspected["separate_key_ready"], true);
        assert_eq!(inspected["immutability"], "unverified");
        let mut targeted = run_with_target(
            &["inspect-target", "fixture-target"],
            Path::new(key),
            open_target,
        )
        .unwrap();
        for report in [&mut inspected, &mut targeted] {
            let capacity = report["capacity_bytes"].as_u64().unwrap();
            let free = report
                .as_object_mut()
                .unwrap()
                .remove("free_bytes")
                .unwrap()
                .as_u64()
                .unwrap();
            assert!(
                free <= capacity,
                "{free} free bytes exceeds {capacity} bytes"
            );
        }
        assert_eq!(targeted, inspected);
        assert_eq!(
            run_with_target(
                &["inspect-target", "unavailable"],
                Path::new(key),
                open_target
            )
            .unwrap_err(),
            "fixture target unavailable"
        );
        assert_eq!(
            run_with_target(
                &["prepare-target", "unavailable", "review"],
                Path::new(key),
                open_target
            )
            .unwrap_err(),
            "fixture target unavailable"
        );
        assert_eq!(fs::read_dir(&workspace).unwrap().count(), 0);
        if !inspected["restricted_identity"].as_bool().unwrap() {
            assert!(inspected["review"].is_null());
            assert!(run(&["prepare", root, key, "unreviewed"]).is_err());
            return;
        }
        let review = inspected["review"].as_str().unwrap();
        assert!(run(&["prepare", root, key, "changed"]).is_err());
        assert_eq!(fs::read_dir(&workspace).unwrap().count(), 0);
        fs::create_dir(workspace.join(STORE)).unwrap();
        fs::write(workspace.join(STORE).join("existing"), b"preserve").unwrap();
        assert!(run(&["prepare", root, key, review]).is_err());
        assert_eq!(
            fs::read(workspace.join(STORE).join("existing")).unwrap(),
            b"preserve"
        );
        fs::remove_file(workspace.join(STORE).join("existing")).unwrap();
        fs::remove_dir(workspace.join(STORE)).unwrap();
        let prepared = run_with_target(
            &["prepare-target", "fixture-target", review],
            Path::new(key),
            open_target,
        )
        .unwrap();
        assert_eq!(prepared["verified"], true);
        assert_eq!(fs::read_dir(&workspace).unwrap().count(), 1);
        assert_eq!(
            fs::metadata(workspace.join(STORE)).unwrap().mode() & 0o777,
            0o700
        );
        let config: crate::store::Config =
            serde_json::from_slice(&fs::read(workspace.join(STORE).join("config.json")).unwrap())
                .unwrap();
        assert_eq!(config.chunk_min, 256 << 10);
        assert_eq!(config.chunk_avg, 1 << 20);
        assert_eq!(config.chunk_max, 4 << 20);
        assert_eq!(config.pack_target, 256 << 20);
        assert_eq!(run(&["verify", root, key]).unwrap()["verified"], true);
        let other = keys.join("other.key");
        let other = other.to_str().unwrap();
        run(&["keygen", other]).unwrap();
        assert!(run(&["verify", root, other]).is_err());
        assert!(run(&["prepare", root, key, review]).is_err());
    }

    #[test]
    fn direct_prepare_publishes_a_reviewed_repository_with_the_default_pack_target() {
        let workspace = TempDir::new("repository-setup-direct");
        let keys = alternate_keys();
        fs::set_permissions(&*workspace, fs::Permissions::from_mode(0o700)).unwrap();
        let absolute = workspace.canonicalize().unwrap();
        let root = absolute.to_str().unwrap();
        let key = keys.join("recovery.key");
        let key = key.to_str().unwrap();
        run(&["keygen", key]).unwrap();

        let inspected = run(&["inspect", root, key]).unwrap();
        if !inspected["restricted_identity"].as_bool().unwrap() {
            assert!(inspected["review"].is_null());
            return;
        }
        let review = inspected["review"].as_str().unwrap();
        let prepared = run(&["prepare", root, key, review]).unwrap();
        assert_eq!(prepared["verified"], true);
        let config: crate::store::Config =
            serde_json::from_slice(&fs::read(workspace.join(STORE).join("config.json")).unwrap())
                .unwrap();
        assert_eq!(config.pack_target, 256 << 20);
        assert_eq!(run(&["verify", root, key]).unwrap()["verified"], true);
    }

    #[test]
    fn inspection_rejects_a_replaced_workspace_on_the_same_mount() {
        let scratch = TempDir::new("replaced-workspace");
        let path = scratch.canonicalize().unwrap().join("current");
        fs::create_dir(&path).unwrap();
        let pinned = Workspace::open(&path).unwrap();
        fs::rename(&path, scratch.join("previous")).unwrap();
        fs::create_dir(&path).unwrap();
        let current = Workspace::open(&path).unwrap();
        assert_eq!(
            repository::mount_id(pinned.dir.as_raw_fd()).unwrap(),
            repository::mount_id(current.dir.as_raw_fd()).unwrap()
        );
        assert_eq!(
            pinned.inspect(&scratch.join("irrelevant")).unwrap_err(),
            "The inspected workspace changed or was remounted."
        );
    }

    #[test]
    fn restricted_credentials_and_a_private_workspace_need_both_uid_and_gid() {
        assert!(restricted_identity(1000, 1000));
        assert!(!restricted_identity(0, 1000));
        assert!(!restricted_identity(1000, 0));
        assert!(!restricted_identity(0, 0));

        let workspace = TempDir::new("workspace-ownership");
        fs::set_permissions(&*workspace, fs::Permissions::from_mode(0o700)).unwrap();
        let owned = fs::metadata(&*workspace).unwrap();
        let (uid, gid) = (owned.uid(), owned.gid());
        assert!(private_workspace(&owned, uid, gid));
        assert!(!private_workspace(&owned, uid ^ 1, gid));
        assert!(!private_workspace(&owned, uid, gid ^ 1));
        fs::set_permissions(&*workspace, fs::Permissions::from_mode(0o750)).unwrap();
        assert!(!private_workspace(
            &fs::metadata(&*workspace).unwrap(),
            uid,
            gid
        ));
    }

    #[test]
    fn writer_requires_both_write_and_search_permissions() {
        assert_eq!(WORKSPACE_ACCESS, libc::W_OK | libc::X_OK);
        let workspace = TempDir::new("workspace-access");
        let pinned = Workspace::open(&workspace.canonicalize().unwrap()).unwrap();
        fs::set_permissions(&*workspace, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(workspace_writable(&pinned.io).unwrap());
        // Root can bypass directory permissions on Linux.
        if unsafe { libc::geteuid() } != 0 {
            for mode in [0o500, 0o600] {
                fs::set_permissions(&*workspace, fs::Permissions::from_mode(mode)).unwrap();
                assert!(!workspace_writable(&pinned.io).unwrap(), "mode {mode:o}");
            }
            fs::set_permissions(&*workspace, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    #[test]
    fn mount_flags_are_reported_independently() {
        for (flag, expected) in [
            (0, [false, false, false, false]),
            (libc::ST_RDONLY, [true, false, false, false]),
            (libc::ST_NOSUID, [false, true, false, false]),
            (libc::ST_NODEV, [false, false, true, false]),
            (libc::ST_NOEXEC, [false, false, false, true]),
            (
                libc::ST_RDONLY | libc::ST_NOSUID | libc::ST_NODEV | libc::ST_NOEXEC,
                [true; 4],
            ),
        ] {
            let flags = MountOptions::from_flags(flag);
            assert_eq!(
                [flags.read_only, flags.nosuid, flags.nodev, flags.noexec],
                expected
            );
        }
    }

    #[test]
    fn readiness_requires_each_policy_condition_and_the_exact_space_boundary() {
        let ready = SetupPolicy {
            restricted: true,
            private: true,
            writable: true,
            read_only: false,
            free_bytes: 1 << 20,
            occupied: false,
        };
        assert!(ready.ready());
        assert!(
            SetupPolicy {
                free_bytes: (1 << 20) + 1,
                ..ready
            }
            .ready()
        );
        for blocked in [
            SetupPolicy {
                restricted: false,
                ..ready
            },
            SetupPolicy {
                private: false,
                ..ready
            },
            SetupPolicy {
                writable: false,
                ..ready
            },
            SetupPolicy {
                read_only: true,
                ..ready
            },
            SetupPolicy {
                free_bytes: (1 << 20) - 1,
                ..ready
            },
            SetupPolicy {
                occupied: true,
                ..ready
            },
        ] {
            assert!(!blocked.ready());
        }
    }

    #[test]
    fn destination_absence_is_distinct_from_an_occupied_path_or_failed_probe() {
        let workspace = TempDir::new("destination-probe");
        let destination = workspace.join(STORE);
        assert!(!destination_occupied(&destination).unwrap());
        symlink("missing", &destination).unwrap();
        assert!(destination_occupied(&destination).unwrap());
        let not_directory = workspace.join("file");
        fs::write(&not_directory, b"fixture").unwrap();
        assert_eq!(
            destination_occupied(&not_directory.join(STORE)).unwrap_err(),
            "Cannot determine whether the repository destination is empty."
        );
    }

    #[test]
    fn setup_keys_refuse_symlinks_and_check_metadata_independently() {
        let scratch = TempDir::new("setup-key");
        let key = scratch.join("key");
        keygen(&key).unwrap();
        let metadata = fs::metadata(&key).unwrap();
        let (uid, dev) = (metadata.uid(), metadata.dev());
        let different_device = dev ^ 1;
        let (opened, _) = key_file(&key, uid, different_device).unwrap();
        let flags = unsafe { libc::fcntl(opened.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0 && flags & libc::O_NONBLOCK != 0);
        let alias = scratch.join("alias");
        symlink(&key, &alias).unwrap();
        assert!(key_file(&alias, uid, different_device).is_err());
        assert!(key_file(&key, uid ^ 1, different_device).is_err());
        assert!(key_file(&key, uid, dev).is_err());

        fs::set_permissions(&key, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(key_file(&key, uid, different_device).is_err());
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
        drop(opened);
        for len in [64, 66] {
            OpenOptions::new()
                .write(true)
                .open(&key)
                .unwrap()
                .set_len(len)
                .unwrap();
            assert!(key_file(&key, uid, different_device).is_err());
        }
    }

    #[test]
    fn workspace_symlinks_and_same_filesystem_keys_are_refused() {
        let workspace = TempDir::new("repository-separation");
        fs::set_permissions(&*workspace, fs::Permissions::from_mode(0o700)).unwrap();
        let key = workspace.join("same-device.key");
        keygen(&key).unwrap();
        let inspection = Workspace::open(&workspace.canonicalize().unwrap())
            .unwrap()
            .inspect(&key)
            .unwrap();
        assert_eq!(inspection["separate_key_ready"], false);
        assert!(inspection["review"].is_null());
        let alternate = alternate_keys();
        let alias = alternate.join("link");
        symlink(&*workspace, &alias).unwrap();
        assert!(Workspace::open(&alias).is_err());
    }
}
