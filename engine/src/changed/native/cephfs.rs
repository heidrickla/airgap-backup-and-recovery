use super::cleanup_result;
use crate::util::Res;
use std::{
    ffi::CString,
    fs::{self, DirBuilder, File},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt},
        },
    },
    path::{Path, PathBuf},
    ptr,
};

const RUN_ROOT: &str = "/run/airgap-engine";

enum Snapshot {
    Absent,
    Created,
    Identified((u64, u64)),
}

pub(super) fn probe(target: &str) -> Res<String> {
    Live::open(target).map(|source| source.identity)
}

pub(super) fn capture(name: &str, target: &str, expected: &str, attempt: &str) -> Res<()> {
    if probe(target)? != expected {
        return Err("registered CephFS subtree identity changed".into());
    }
    private_mount_namespace()?;
    let source = Live::open(target)?;
    if source.identity != expected {
        return Err("registered CephFS subtree identity changed".into());
    }
    let snapdir = pin(Some(&source.dir), ".snap")?;
    let stage = stage_directory(attempt)?;
    let mut view = false;
    let mut snapshot = Snapshot::Absent;
    let hint = format!(
        "Inspect {target}/.snap/{attempt}. Remove only this attempt's snapshot after verifying its identity and that it is unused. Private view directory: {}.",
        stage.display()
    );
    let result = (|| {
        eprintln!("Temporary CephFS snapshot planned: {target}/.snap/{attempt} ({expected})");
        mkdir(&snapdir, attempt).map_err(|e| format!("{e}. {hint}"))?;
        snapshot = Snapshot::Created;
        let captured = pin(Some(&snapdir), attempt)?;
        let captured_id = inode(&captured)?;
        if captured_id.0 == inode(&source.dir)?.0 {
            return Err("CephFS did not return a distinct snapshot view".into());
        }
        snapshot = Snapshot::Identified(captured_id);
        bind(&source.dir, &stage)?;
        view = true;
        read_only(&stage)?;
        let frozen = stage.join(".snap").join(attempt);
        let through_view = pin(None, frozen.to_str().ok_or("invalid CephFS stage path")?)?;
        if inode(&through_view)? != captured_id {
            return Err("read-only view does not match the new CephFS snapshot".into());
        }
        drop(through_view);
        drop(captured);
        super::super::cephfs::backup(name, &frozen)
    })();
    let cleanup = clean(
        view,
        snapshot,
        || unmount(&stage),
        || fs::remove_dir(&stage).map_err(|_| "cannot remove private CephFS view directory".into()),
        |id| {
            if inode(&pin(Some(&snapdir), attempt)?)? != id {
                return Err("CephFS snapshot identity changed".into());
            }
            rmdir(&snapdir, attempt)
        },
    );
    cleanup_result(result, cleanup, &hint, "Backup committed and verified")
}

fn clean(
    view: bool,
    snapshot: Snapshot,
    unmount: impl FnOnce() -> Res<()>,
    remove_stage: impl FnOnce() -> Res<()>,
    remove_snapshot: impl FnOnce((u64, u64)) -> Res<()>,
) -> Res<()> {
    if view {
        unmount()?;
    }
    let stage = remove_stage();
    let snapshot = match snapshot {
        Snapshot::Absent => Ok(()),
        Snapshot::Created => Err("cannot prove the identity of the created CephFS snapshot".into()),
        Snapshot::Identified(id) => remove_snapshot(id),
    };
    match (stage, snapshot) {
        (Err(stage), Err(snapshot)) => Err(format!("{stage}. {snapshot}")),
        (Err(stage), Ok(())) => Err(stage),
        (_, result) => result,
    }
}

struct Live {
    dir: File,
    identity: String,
}

impl Live {
    fn open(target: &str) -> Res<Self> {
        if !live_path(target) {
            return Err(
                "use an absolute live CephFS directory path with no .snap component".into(),
            );
        }
        let dir = pin(None, target)?;
        let fdinfo = fs::read_to_string(format!("/proc/self/fdinfo/{}", dir.as_raw_fd()))
            .map_err(|_| "cannot read the CephFS mount ID")?;
        let mount_id = fdinfo
            .lines()
            .find_map(|line| line.strip_prefix("mnt_id:"))
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or("missing CephFS mount ID")?;
        let mounts = fs::read_to_string("/proc/self/mountinfo")
            .map_err(|_| "cannot read local mount information")?;
        let scope = filesystem_scope(&mounts, mount_id)?;
        let identity = format!("cephfs:{}:{}", scope_digest(&dir, &scope)?, inode(&dir)?.1);
        Ok(Self { dir, identity })
    }
}

fn scope_digest(dir: &File, scope: &str) -> Res<String> {
    let mut status = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // fstatfs fills the buffer for this pinned directory, not a replacement at its path.
    check(
        unsafe { libc::fstatfs(dir.as_raw_fd(), status.as_mut_ptr()) },
        "identify CephFS filesystem",
    )?;
    // Successful fstatfs initializes the statfs result.
    let status = unsafe { status.assume_init() };
    if status.f_type != 0x00c36400 {
        return Err("need a kernel CephFS filesystem identity".into());
    }
    // Linux fsid_t contains two 32-bit filesystem identity words.
    let words: [i32; 2] = unsafe { std::mem::transmute(status.f_fsid) };
    let mut digest = blake3::Hasher::new();
    digest.update(scope.as_bytes());
    for word in words {
        digest.update(&word.to_le_bytes());
    }
    Ok(digest.finalize().to_hex().to_string())
}

fn filesystem_scope(mounts: &str, id: &str) -> Res<String> {
    let mount = mounts
        .lines()
        .find(|line| line.split_ascii_whitespace().next() == Some(id))
        .ok_or("CephFS mount was replaced")?;
    let (left, right) = mount
        .split_once(" - ")
        .ok_or("invalid CephFS mount record")?;
    let mut left = left.split_ascii_whitespace();
    let root = left.nth(3).ok_or("missing CephFS mount root")?;
    let options = left.nth(1).ok_or("missing CephFS mount options")?;
    let mut right = right.split_ascii_whitespace();
    if right.next() != Some("ceph")
        || !options.split(',').any(|option| option == "rw")
        || root.split('/').any(|part| part == ".snap")
    {
        return Err("need a live read-write kernel CephFS mount".into());
    }
    let source = right.next().ok_or("missing CephFS mount source")?;
    let options = right.next().ok_or("missing CephFS filesystem options")?;
    if options
        .split(',')
        .any(|option| option.starts_with("snapdirname=") && option != "snapdirname=.snap")
    {
        return Err("native CephFS capture requires the standard .snap directory".into());
    }
    if let Some((_, device)) = source.split_once('@')
        && let Some((scope, _)) = device.split_once('=')
        && let Some((uuid, name)) = scope.split_once('.')
        && (uuid.is_empty() || super::fsid_ok(uuid))
        && !name.is_empty()
    {
        return Ok(format!("{uuid}/{name}"));
    }
    // Legacy device syntax identifies the cluster by its configured monitor list.
    let namespace = options
        .split(',')
        .find_map(|option| option.strip_prefix("mds_namespace="))
        .unwrap_or_default();
    let (monitors, _) = source
        .split_once(":/")
        .ok_or("unrecognized CephFS mount source")?;
    if monitors.is_empty() {
        return Err("missing CephFS monitor identity".into());
    }
    Ok(format!("{monitors}/{namespace}"))
}

fn live_path(path: &str) -> bool {
    path.strip_prefix('/').is_some_and(|relative| {
        relative.len() < 4096
            && relative.split('/').all(|part| {
                !matches!(part, "" | "." | ".." | ".snap")
                    && !part.contains(['\\', ':'])
                    && !part.chars().any(char::is_control)
            })
    })
}

fn pin(parent: Option<&File>, path: &str) -> Res<File> {
    let path = CString::new(path).map_err(|_| "invalid CephFS directory")?;
    // Linux openat2 requires all unused fields to be zero.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_NO_SYMLINKS;
    if parent.is_some() {
        how.resolve |= libc::RESOLVE_BENEATH | libc::RESOLVE_NO_XDEV;
    }
    // The path, options and parent descriptor all remain live through the syscall.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            parent.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd),
            path.as_ptr(),
            &how,
            size_of::<libc::open_how>(),
        )
    };
    if fd < 0 {
        return Err(sys_error("pin CephFS directory"));
    }
    // A successful openat2 transferred a new descriptor.
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}

fn inode(directory: &File) -> Res<(u64, u64)> {
    directory
        .metadata()
        .map(|meta| (meta.dev(), meta.ino()))
        .map_err(|_| "cannot identify CephFS directory".into())
}

fn mkdir(parent: &File, name: &str) -> Res<()> {
    let name = CString::new(name).map_err(|_| "invalid CephFS snapshot name")?;
    // The name is one random path component relative to the pinned .snap directory.
    check(
        unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) },
        "create CephFS snapshot",
    )
}

fn rmdir(parent: &File, name: &str) -> Res<()> {
    let name = CString::new(name).map_err(|_| "invalid CephFS snapshot name")?;
    // Remove only one directory entry in the pinned .snap directory.
    check(
        unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) },
        "remove CephFS snapshot",
    )
}

fn stage_directory(attempt: &str) -> Res<PathBuf> {
    let root = Path::new(RUN_ROOT);
    for parent in root.ancestors().skip(1) {
        verify_parent(parent)?;
    }
    match DirBuilder::new().mode(0o755).create(root) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err("cannot create native Ceph runtime root".into()),
    }
    verify_parent(root)?;
    let stage = root.join(attempt);
    DirBuilder::new()
        .mode(0o700)
        .create(&stage)
        .map_err(|_| "cannot create private CephFS view directory")?;
    Ok(stage)
}

fn verify_parent(path: &Path) -> Res<()> {
    let m = fs::symlink_metadata(path).map_err(|_| "cannot verify native Ceph runtime root")?;
    if !m.is_dir() || m.uid() != 0 || m.mode() & 0o022 != 0 {
        return Err("native Ceph runtime root must have trusted directory owners".into());
    }
    Ok(())
}

fn private_mount_namespace() -> Res<()> {
    // The temporary view must never become visible in another process's mount namespace.
    check(
        unsafe { libc::unshare(libc::CLONE_NEWNS) },
        "create a private CephFS mount namespace",
    )?;
    mount(
        None,
        Path::new("/"),
        libc::MS_REC | libc::MS_PRIVATE,
        "isolate CephFS mounts",
    )
}

fn bind(source: &File, stage: &Path) -> Res<()> {
    let path = CString::new(format!("/proc/self/fd/{}", source.as_raw_fd()))
        .map_err(|_| "invalid pinned CephFS directory")?;
    mount(Some(&path), stage, libc::MS_BIND, "bind the CephFS view")
}

fn read_only(stage: &Path) -> Res<()> {
    mount(
        None,
        stage,
        libc::MS_BIND
            | libc::MS_REMOUNT
            | libc::MS_RDONLY
            | libc::MS_NOSUID
            | libc::MS_NODEV
            | libc::MS_NOEXEC,
        "make the CephFS view read only",
    )
}

fn mount(source: Option<&CString>, target: &Path, flags: libc::c_ulong, what: &str) -> Res<()> {
    let target = CString::new(target.as_os_str().as_bytes()).map_err(|_| "invalid mount target")?;
    // A bind operation has no filesystem type or filesystem-specific data.
    check(
        unsafe {
            libc::mount(
                source.map_or(ptr::null(), |path| path.as_ptr()),
                target.as_ptr(),
                ptr::null(),
                flags,
                ptr::null(),
            )
        },
        what,
    )
}

fn unmount(target: &Path) -> Res<()> {
    let target =
        CString::new(target.as_os_str().as_bytes()).map_err(|_| "invalid unmount target")?;
    // A normal unmount exposes busy readers instead of silently detaching their view.
    check(
        unsafe { libc::umount2(target.as_ptr(), 0) },
        "unmount the private CephFS view",
    )
}

fn check(status: i32, what: &str) -> Res<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(sys_error(what))
    }
}

fn sys_error(what: &str) -> String {
    format!("{what}: {}", io::Error::last_os_error())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    const MOUNT: &str = "31 29 0:40 / /mnt/ceph rw,relatime - ceph client.airgap@02000000-0000-0000-0000-000000000003.cephfs=/ rw,name=airgap";
    #[test]
    fn subtree_identity_uses_kernel_filesystem_scope_without_mount_credentials() {
        assert_eq!(
            filesystem_scope(MOUNT, "31").unwrap(),
            "02000000-0000-0000-0000-000000000003/cephfs"
        );
        assert!(filesystem_scope(&MOUNT.replace("rw,relatime", "ro,relatime"), "31").is_err());
        assert!(filesystem_scope(&MOUNT.replace(" - ceph ", " - fuse.ceph "), "31").is_err());
        assert!(
            filesystem_scope(
                &MOUNT.replace("rw,name=airgap", "rw,snapdirname=.special"),
                "31"
            )
            .is_err()
        );
        assert!(filesystem_scope(&MOUNT.replace("0:40 / ", "0:40 /.snap/user "), "31").is_err());
        assert!(filesystem_scope(MOUNT, "99").is_err());
    }
    #[test]
    fn target_is_a_live_absolute_subtree() {
        assert!(live_path("/mnt/cephfs/ISO and templates"));
        for path in [
            "/",
            "iso",
            "/mnt/../ceph",
            "/mnt/ceph/.snap/user",
            "/mnt//ceph",
        ] {
            assert!(!live_path(path), "{path}");
        }
    }

    #[test]
    fn cleanup_unmounts_first_and_keeps_unproven_snapshots() {
        let steps = RefCell::new(Vec::new());
        let result = clean(
            true,
            Snapshot::Identified((3, 5)),
            || {
                steps.borrow_mut().push("unmount");
                Ok(())
            },
            || {
                steps.borrow_mut().push("stage");
                Ok(())
            },
            |id| {
                assert_eq!(id, (3, 5));
                steps.borrow_mut().push("snapshot");
                Ok(())
            },
        );
        assert_eq!(result, Ok(()));
        assert_eq!(*steps.borrow(), ["unmount", "stage", "snapshot"]);
        assert_eq!(
            clean(
                true,
                Snapshot::Identified((3, 5)),
                || Err("busy".into()),
                || panic!("preserve the private view"),
                |_| panic!("preserve the snapshot")
            ),
            Err("busy".into())
        );
        assert!(
            clean(
                false,
                Snapshot::Created,
                || panic!("no mount"),
                || Ok(()),
                |_| panic!("snapshot identity is unproven")
            )
            .unwrap_err()
            .contains("identity")
        );
    }
}
