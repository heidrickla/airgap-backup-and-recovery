//! Single files out of a VM image: the image (a mounted snapshot's raw disk, or a VMDK from an OVF
//! export) is opened read-only with libguestfs (`guestmount --ro -i`), and the guest's file
//! system is read through that mount.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::paths::GUEST_DIR;
use crate::util::{Res, capture, checked, log};
use crate::workspace::Workspace;

/// A guest path must be absolute and plain: no `..`, so it cannot climb out of the mount.
pub fn guest_rel(path: &str) -> Res<PathBuf> {
    let p = Path::new(path);
    if !p.is_absolute() {
        return Err(format!("guest path {path:?} must be absolute"));
    }
    let mut rel = PathBuf::new();
    for c in p.components() {
        match c {
            Component::RootDir => {}
            Component::Normal(x) => rel.push(x),
            _ => return Err(format!("guest path {path:?} may not contain . or ..")),
        }
    }
    Ok(rel)
}

/// The host path of a guest path under `root`, checked one component at a time with lstat: a
/// symlink anywhere on the way is refused. A guest link resolves on this VM, not in the guest,
/// so following one (to `/etc/shadow`, say) would read the backups VM's own files.
pub fn resolve_in(root: &Path, guest_path: &str) -> Res<PathBuf> {
    resolve(root, guest_path, false)
}

/// `resolve_in` for a Windows guest: a component that is not there as written matches a
/// directory entry that differs only in ASCII case, as NTFS paths do under Windows.
pub fn resolve_in_ci(root: &Path, guest_path: &str) -> Res<PathBuf> {
    resolve(root, guest_path, true)
}

fn resolve(root: &Path, guest_path: &str, fold_case: bool) -> Res<PathBuf> {
    let rel = guest_rel(guest_path)?;
    let mut at = root.to_path_buf();
    for c in rel.components() {
        let exact = at.join(c);
        at = if fold_case && fs::symlink_metadata(&exact).is_err() {
            let want = c.as_os_str().to_string_lossy();
            fs::read_dir(&at)
                .map_err(|e| format!("{guest_path}: {e}"))?
                .flatten()
                .find(|e| e.file_name().to_string_lossy().eq_ignore_ascii_case(&want))
                .map(|e| e.path())
                .ok_or_else(|| format!("{guest_path}: not found"))?
        } else {
            exact
        };
        let md = fs::symlink_metadata(&at).map_err(|e| format!("{guest_path}: {e}"))?;
        if md.file_type().is_symlink() {
            return Err(format!(
                "{guest_path}: {} is a symbolic link; refused",
                at.strip_prefix(root).unwrap_or(&at).display()
            ));
        }
    }
    Ok(at)
}

/// Whether anything is mounted at `dir` (any file system type).
pub fn is_mounted(dir: &Path) -> bool {
    let text = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    text.lines()
        .filter_map(|l| l.split(' ').nth(4))
        .any(|mp| Path::new(mp) == dir)
}

/// Removes `dir` and its empty parents up to, not including, `stop`.
pub fn prune_empty(dir: &Path, stop: &Path) {
    let mut d = dir.to_path_buf();
    while d.starts_with(stop) && d != stop {
        if fs::remove_dir(&d).is_err() {
            break;
        }
        if !d.pop() {
            break;
        }
    }
}

/// `raw` for a snapshot's disk, `vmdk` for an OVF export's disk.
pub fn format_of(image: &Path) -> &'static str {
    match image.extension().and_then(|e| e.to_str()) {
        Some(e) if e.eq_ignore_ascii_case("vmdk") => "vmdk",
        _ => "raw",
    }
}

pub fn mount_image(image: &Path, dir: &Path) -> Res<()> {
    if is_mounted(dir) {
        return Ok(());
    }
    fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    log(&format!(
        "guestmount --ro -i {} ({}) -> {}",
        image.display(),
        format_of(image),
        dir.display()
    ));
    checked(
        Command::new("guestmount")
            .arg("--ro")
            .arg("-i")
            .arg(format!("--format={}", format_of(image)))
            .arg("-a")
            .arg(image)
            .arg(dir),
        "guestmount",
    )
    .map(|_| ())
}

pub fn unmount(dir: &Path) -> Res<()> {
    checked(Command::new("guestunmount").arg(dir), "guestunmount")?;
    // guestunmount returns once the FUSE mount is gone; give the qemu child a moment to exit
    // before the snapshot underneath is unmounted.
    std::thread::sleep(Duration::from_millis(500));
    prune_empty(dir, Path::new(GUEST_DIR));
    Ok(())
}

pub struct Entry {
    pub kind: char,
    pub size: u64,
    pub name: String,
}

pub fn list_dir(root: &Path, guest_path: &str) -> Res<Vec<Entry>> {
    let dir = resolve_in(root, guest_path)?;
    let mut out: Vec<Entry> = fs::read_dir(&dir)
        .map_err(|e| format!("cannot list {guest_path}: {e}"))?
        .flatten()
        .map(|e| {
            let md = fs::symlink_metadata(e.path()).ok();
            let ft = md.as_ref().map(|m| m.file_type());
            Entry {
                kind: match ft {
                    Some(t) if t.is_dir() => 'd',
                    Some(t) if t.is_symlink() => 'l',
                    Some(t) if t.is_file() => '-',
                    _ => '?',
                },
                size: md.map(|m| m.len()).unwrap_or(0),
                name: e.file_name().to_string_lossy().into_owned(),
            }
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Copies one regular file out of the guest into `dest_dir`; returns the new path.
pub fn copy_out(root: &Path, guest_path: &str, dest_dir: &Path) -> Res<PathBuf> {
    use std::os::unix::fs::OpenOptionsExt;
    let rel = guest_rel(guest_path)?;
    let src = resolve_in(root, guest_path)?;
    let md = fs::symlink_metadata(&src).map_err(|e| format!("{guest_path}: {e}"))?;
    if !md.file_type().is_file() {
        return Err(format!("{guest_path} is not a regular file"));
    }
    let name = rel.file_name().ok_or("no file name")?;
    fs::create_dir_all(dest_dir).map_err(|e| format!("mkdir {}: {e}", dest_dir.display()))?;
    let dst = dest_dir.join(name);
    // O_NOFOLLOW as well, so a link swapped in after the check is still refused.
    let mut from = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&src)
        .map_err(|e| format!("open {guest_path}: {e}"))?;
    let mut to = fs::File::create(&dst).map_err(|e| format!("{}: {e}", dst.display()))?;
    std::io::copy(&mut from, &mut to).map_err(|e| format!("copy {guest_path}: {e}"))?;
    Ok(dst)
}

/// The bytes of a regular file resolved by `resolve_in`/`resolve_in_ci`, refused when it holds
/// more than `max`; opened with O_NOFOLLOW, as `copy_out` is.
pub fn read_limited(path: &Path, max: u64) -> Res<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    let md = f
        .metadata()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !md.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    let mut out = Vec::new();
    f.take(max.saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    if out.len() as u64 > max {
        return Err(format!("{} is over {max} bytes", path.display()));
    }
    Ok(out)
}

fn print_entries(v: &[Entry]) {
    for e in v {
        println!("{} {:>12} {}", e.kind, e.size, e.name);
    }
}

/// What a guest command works on: a snapshot part of a VM, or an image file.
pub enum Source<'a> {
    Snapshot {
        vm: &'a str,
        run: &'a str,
        part: &'a str,
    },
    Image(&'a Path),
}

/// Mounts what is needed, runs `f` on the guest root, and unmounts what it mounted itself.
pub fn with_guest<T>(src: Source, keep: bool, f: impl FnOnce(&Path) -> Res<T>) -> Res<T> {
    match src {
        Source::Image(img) => {
            let tag: String = img
                .to_string_lossy()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect();
            let gdir = Path::new(GUEST_DIR).join("image").join(tag);
            let was = is_mounted(&gdir);
            mount_image(img, &gdir)?;
            let r = f(&gdir);
            if !was && !keep {
                unmount(&gdir)?;
            }
            r
        }
        Source::Snapshot { vm, run, part } => {
            let name = crate::mount::resolve(&crate::store::open_default()?, vm, run)?;
            let run = name
                .split_once('_')
                .map(|(r, _)| r.to_string())
                .unwrap_or_default();
            let snap_dir = crate::mount::dir_of(vm, &run);
            let already = crate::mount::is_mounted(&snap_dir);
            let dir = crate::mount::mount(vm, &run)?;
            let image = dir.join(format!("{part}.raw"));
            if !image.exists() {
                return Err(format!("{name} has no {part}.raw"));
            }
            let gdir = Path::new(GUEST_DIR).join(vm).join(&run).join(part);
            let was = is_mounted(&gdir);
            let r = mount_image(&image, &gdir).and_then(|_| f(&gdir));
            if !keep {
                if !was && is_mounted(&gdir) {
                    unmount(&gdir)?;
                }
                if !already {
                    crate::mount::unmount(vm, &run)?;
                }
            }
            r
        }
    }
}

pub fn cmd_ls(src: Source, guest_path: &str, keep: bool) -> Res<()> {
    let v = with_guest(src, keep, |root| list_dir(root, guest_path))?;
    print_entries(&v);
    Ok(())
}

pub fn cmd_cp(src: Source, guest_path: &str, dest: Option<&Path>, keep: bool) -> Res<()> {
    let dest = match dest {
        Some(dest) => dest.to_path_buf(),
        None => Workspace::in_place()?.base.join("airgap-engine/restore"),
    };
    let out = with_guest(src, keep, |root| copy_out(root, guest_path, &dest))?;
    let size = fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
    println!("{} ({size} bytes)", out.display());
    let _ = capture(&mut Command::new("sync"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_paths() {
        assert_eq!(
            guest_rel("/etc/hostname").unwrap(),
            PathBuf::from("etc/hostname")
        );
        assert_eq!(guest_rel("/").unwrap(), PathBuf::new());
        assert!(guest_rel("etc/hostname").is_err());
        assert!(guest_rel("/etc/../../root").is_err());
        assert!(guest_rel("/etc/./x").is_ok());
    }

    #[test]
    fn formats() {
        assert_eq!(format_of(Path::new("/x/disk0.raw")), "raw");
        assert_eq!(format_of(Path::new("/x/CertStore-disk-0.vmdk")), "vmdk");
    }

    #[test]
    fn copy_refuses_escape_and_non_files() {
        let base = crate::testdir::TempDir::new("guest");
        let root = base.join("root");
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::write(root.join("etc/hostname"), "certstore\n").unwrap();
        let dest = base.join("out");
        let p = copy_out(&root, "/etc/hostname", &dest).unwrap();
        assert_eq!(fs::read_to_string(p).unwrap(), "certstore\n");
        assert!(copy_out(&root, "/etc", &dest).is_err());
        assert!(copy_out(&root, "/../root/etc/hostname", &dest).is_err());
        let names: Vec<String> = list_dir(&root, "/etc")
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, ["hostname"]);
    }

    #[test]
    fn windows_paths_ignore_case_and_still_refuse_links() {
        let base = crate::testdir::TempDir::new("guest-ci");
        let root = base.join("root");
        fs::create_dir_all(root.join("Windows/System32/config")).unwrap();
        fs::write(root.join("Windows/System32/config/SYSTEM"), "hive").unwrap();
        std::os::unix::fs::symlink("/etc", root.join("Windows/Temp")).unwrap();
        let p = resolve_in_ci(&root, "/windows/system32/CONFIG/system").unwrap();
        assert_eq!(p, root.join("Windows/System32/config/SYSTEM"));
        assert!(resolve_in(&root, "/windows/system32/config/system").is_err());
        assert!(resolve_in_ci(&root, "/Windows/System32/config/SOFTWARE").is_err());
        assert!(resolve_in_ci(&root, "/WINDOWS/temp/passwd").is_err());
        assert_eq!(read_limited(&p, 4).unwrap(), b"hive");
        assert!(read_limited(&p, 3).unwrap_err().contains("over 3 bytes"));
        assert!(read_limited(&root.join("Windows"), 100).is_err());
        assert!(read_limited(&root.join("Windows/Temp"), 100).is_err());
    }

    /// The guard test: a guest symlink, as the file or as a directory on the way, is never
    /// followed onto this VM's own files.
    #[test]
    fn copy_refuses_guest_symlinks() {
        let base = crate::testdir::TempDir::new("guest-ln");
        let root = base.join("root");
        let host = base.join("host-secret");
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::create_dir_all(&host).unwrap();
        fs::write(host.join("shadow"), "root:secret\n").unwrap();
        std::os::unix::fs::symlink(host.join("shadow"), root.join("etc/shadow")).unwrap();
        std::os::unix::fs::symlink(&host, root.join("hostdir")).unwrap();
        let dest = base.join("out");
        let e = copy_out(&root, "/etc/shadow", &dest).unwrap_err();
        assert!(e.contains("symbolic link"), "{e}");
        assert!(copy_out(&root, "/hostdir/shadow", &dest).is_err());
        assert!(list_dir(&root, "/hostdir").is_err());
        assert!(!dest.join("shadow").exists());
        // The link itself is still listed, as a link.
        let kinds: Vec<char> = list_dir(&root, "/etc")
            .unwrap()
            .iter()
            .map(|e| e.kind)
            .collect();
        assert_eq!(kinds, ['l']);
    }
}
