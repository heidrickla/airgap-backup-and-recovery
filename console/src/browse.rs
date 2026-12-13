//! Reading a guest file system that libguestfs has opened read-only under
//! `/run/airgap-engine/guest/<vm>/<run>/<disk>`, as root, for the file browser.
//!
//! A guest is untrusted data. Its symbolic links name paths in the guest, but the kernel would
//! resolve an absolute or climbing link against the backups VM's own root, so a link to
//! `/etc/shadow` would read the host's. Every component is therefore checked with lstat and a
//! link is never followed: the listing shows where it points, and the page opens the target.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const O_NOFOLLOW: i32 = 0o400000;
/// A listing stops here; the page says it was cut.
pub const MAX_ENTRIES: usize = 5000;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct GuestEntry {
    pub name: String,
    /// d directory, f regular file, l symbolic link, o anything else.
    pub kind: char,
    pub size: u64,
    pub mtime: i64,
    /// The link's text, never followed.
    pub target: Option<String>,
    /// The name was not UTF-8; it is shown but cannot be opened from the page.
    pub lossy: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Listing {
    pub snapshot: String,
    pub disk: String,
    pub path: String,
    pub entries: Vec<GuestEntry>,
    pub truncated: bool,
}

/// A guest path the browser accepts: absolute, plain components, no `.` or `..`, no control
/// characters. `/` is the guest's root.
pub fn guest_path_ok(p: &str) -> bool {
    if p == "/" {
        return true;
    }
    p.len() <= 4096
        && p.starts_with('/')
        && !p.ends_with('/')
        && p[1..].split('/').all(|c| {
            !c.is_empty()
                && c != "."
                && c != ".."
                && c.len() <= 255
                && !c.chars().any(char::is_control)
        })
}

/// The host path of a guest path inside `root`, refusing anything that would leave it.
pub fn resolve(root: &Path, guest: &str) -> Result<PathBuf, String> {
    if !guest_path_ok(guest) {
        return Err(format!("{guest:?} is not a plain absolute guest path"));
    }
    let mut cur = root.to_path_buf();
    let mut shown = String::new();
    for c in guest.split('/').filter(|c| !c.is_empty()) {
        // Opening a directory needs execute on it only; lstat sees the entry itself.
        let md = fs::symlink_metadata(&cur).map_err(|e| format!("{}: {e}", or_root(&shown)))?;
        if md.file_type().is_symlink() {
            return Err(link_refusal(&cur, &shown));
        }
        if !md.is_dir() {
            return Err(format!("{} is not a directory", or_root(&shown)));
        }
        cur.push(c);
        shown.push('/');
        shown.push_str(c);
    }
    let md = fs::symlink_metadata(&cur).map_err(|e| format!("{}: {e}", or_root(&shown)))?;
    if md.file_type().is_symlink() {
        return Err(link_refusal(&cur, &shown));
    }
    // Belt and braces: the resolved path still lies under the root.
    let real = fs::canonicalize(&cur).map_err(|e| format!("{shown}: {e}"))?;
    let base = fs::canonicalize(root).map_err(|e| format!("guest root: {e}"))?;
    if !real.starts_with(&base) {
        return Err(format!("{shown} leaves the guest file system"));
    }
    Ok(cur)
}

fn or_root(s: &str) -> &str {
    if s.is_empty() { "/" } else { s }
}

fn link_refusal(p: &Path, shown: &str) -> String {
    let to = fs::read_link(p)
        .map(|t| t.to_string_lossy().into_owned())
        .unwrap_or_default();
    format!("{shown} is a symbolic link to {to}; open the target in the guest instead")
}

/// One directory of the guest, sorted with directories first.
pub fn list(root: &Path, guest: &str) -> Result<(Vec<GuestEntry>, bool), String> {
    let dir = resolve(root, guest)?;
    if !fs::symlink_metadata(&dir)
        .map(|m| m.is_dir())
        .unwrap_or(false)
    {
        return Err(format!("{guest} is not a directory"));
    }
    let mut out = Vec::new();
    let mut truncated = false;
    for e in fs::read_dir(&dir).map_err(|e| format!("cannot list {guest}: {e}"))? {
        let Ok(e) = e else { continue };
        if out.len() >= MAX_ENTRIES {
            truncated = true;
            break;
        }
        let os = e.file_name();
        let name = os.to_string_lossy().into_owned();
        let md = fs::symlink_metadata(e.path()).ok();
        let ft = md.as_ref().map(|m| m.file_type());
        let kind = match ft {
            Some(t) if t.is_dir() => 'd',
            Some(t) if t.is_file() => 'f',
            Some(t) if t.is_symlink() => 'l',
            _ => 'o',
        };
        out.push(GuestEntry {
            lossy: os.to_str().is_none(),
            target: (kind == 'l')
                .then(|| {
                    fs::read_link(e.path())
                        .ok()
                        .map(|t| t.to_string_lossy().into_owned())
                })
                .flatten(),
            size: md.as_ref().map(|m| m.len()).unwrap_or(0),
            mtime: md.as_ref().map(|m| m.mtime()).unwrap_or(0),
            kind,
            name,
        });
    }
    out.sort_by(|a, b| {
        (a.kind != 'd')
            .cmp(&(b.kind != 'd'))
            .then(a.name.cmp(&b.name))
    });
    Ok((out, truncated))
}

/// Copies one regular file of the guest to `dest` (created new, mode 0640). Refuses links,
/// devices and anything larger than `max` bytes.
pub fn copy_out(root: &Path, guest: &str, dest: &Path, max: u64) -> Result<u64, String> {
    let src = resolve(root, guest)?;
    let mut f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&src)
        .map_err(|e| format!("{guest}: {e}"))?;
    let md = f.metadata().map_err(|e| e.to_string())?;
    if !md.is_file() {
        return Err(format!("{guest} is not a regular file"));
    }
    if md.len() > max {
        return Err(format!(
            "{guest} is {} bytes; downloads stop at {max} bytes here",
            md.len()
        ));
    }
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o640)
        .open(dest)
        .map_err(|e| format!("{}: {e}", dest.display()))?;
    let result = (|| {
        let n = std::io::copy(&mut (&mut f).take(max + 1), &mut out).map_err(|e| e.to_string())?;
        if n > max {
            return Err(format!("{guest} grew past {max} bytes while copying"));
        }
        out.sync_all().map_err(|e| e.to_string())?;
        Ok(n)
    })();
    if result.is_err() {
        let _ = fs::remove_file(dest);
    }
    result
}

/// The file name a download is offered under.
pub fn base_name(guest: &str) -> String {
    let n: String = guest
        .rsplit('/')
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "._-".contains(*c))
        .collect();
    if n.is_empty() || n.chars().all(|c| c == '.') {
        "guest-file".into()
    } else {
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// root/ is the guest; outside/ is the backups VM's own files beside it.
    fn tree(tag: &str) -> (crate::testdir::TempDir, PathBuf) {
        let base = crate::testdir::TempDir::new(&format!("browse-{tag}"));
        let root = base.join("root");
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::create_dir_all(root.join("usr/lib")).unwrap();
        fs::write(root.join("etc/hostname"), "certmanager\n").unwrap();
        fs::write(root.join("usr/lib/os-release"), "ID=ubuntu\n").unwrap();
        fs::create_dir_all(base.join("outside")).unwrap();
        fs::write(base.join("outside/shadow"), "host secret\n").unwrap();
        // A link inside the guest that the kernel would resolve against the host.
        symlink(base.join("outside"), root.join("etc/evil")).unwrap();
        symlink("../../outside/shadow", root.join("etc/climb")).unwrap();
        symlink("usr/lib", root.join("lib")).unwrap();
        (base, root)
    }

    #[test]
    fn browse_refuses_traversal() {
        let (t, root) = tree("trav");
        let out = t.0.join("out");
        // Plain reads work.
        let (e, _) = list(&root, "/etc").unwrap();
        let names: Vec<&str> = e.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, ["climb", "evil", "hostname"]);
        assert_eq!(e[1].kind, 'l');
        assert_eq!(
            e[1].target.as_deref(),
            Some(t.0.join("outside").to_str().unwrap())
        );
        assert_eq!(copy_out(&root, "/etc/hostname", &out, 1 << 20).unwrap(), 12);
        // Climbing by name is refused before anything is touched.
        for bad in [
            "/../outside",
            "/etc/../../outside/shadow",
            "etc/hostname",
            "/etc/",
            "/etc//x",
            "/./etc",
        ] {
            assert!(resolve(&root, bad).is_err(), "{bad}");
        }
        // Links are never followed, as a directory on the way or as the file itself.
        assert!(list(&root, "/etc/evil").is_err());
        let o2 = t.0.join("out2");
        assert!(copy_out(&root, "/etc/evil/shadow", &o2, 1 << 20).is_err());
        assert!(copy_out(&root, "/etc/climb", &o2, 1 << 20).is_err());
        assert!(!o2.exists(), "nothing of the host was copied");
        // A relative link inside the guest is refused too; its target is opened instead.
        let err = list(&root, "/lib").unwrap_err();
        assert!(err.contains("symbolic link to usr/lib"), "{err}");
        assert!(list(&root, "/usr/lib").is_ok());
    }

    #[test]
    fn copy_refuses_directories_and_size() {
        let (t, root) = tree("copy");
        assert!(copy_out(&root, "/etc", &t.0.join("a"), 1 << 20).is_err());
        assert!(copy_out(&root, "/etc/hostname", &t.0.join("b"), 4).is_err());
        assert!(!t.0.join("b").exists());
        let o = t.0.join("c");
        copy_out(&root, "/etc/hostname", &o, 1 << 20).unwrap();
        assert!(
            copy_out(&root, "/etc/hostname", &o, 1 << 20).is_err(),
            "never overwrites"
        );
    }

    #[test]
    fn paths_and_names() {
        assert!(guest_path_ok("/"));
        assert!(guest_path_ok("/etc/ssl/private key.pem"));
        for bad in [
            "", "etc", "/etc/", "//", "/a/../b", "/a/./b", "/a\nb", "/a\0b",
        ] {
            assert!(!guest_path_ok(bad), "{bad:?}");
        }
        assert_eq!(base_name("/etc/hostname"), "hostname");
        assert_eq!(base_name("/x/\"; rm"), "rm");
        assert_eq!(base_name("/x/.."), "guest-file");
    }
}
