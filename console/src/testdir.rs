//! Test scratch: a folder per test that removes itself on drop, panics included, and the one
//! way tests make an executable stub.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

/// A fresh folder under the system temp dir, removed with everything in it when dropped.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> Self {
        Self::under(&std::env::temp_dir(), tag)
    }

    /// For a test that binds a Unix socket: its path may have 107 bytes, and the system temp dir
    /// of a build can be longer than that by itself.
    pub fn short(tag: &str) -> Self {
        Self::under(Path::new("/tmp"), tag)
    }

    fn under(base: &Path, tag: &str) -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let p = base.join(format!(
            "airgap-console-test-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
}

impl std::ops::Deref for TempDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Writes `body` to `path` as an executable stub, by a child process. A file this process
/// opened for writing cannot be run while any child forked by another test thread still holds
/// the descriptor (between its fork and its exec: ETXTBSY), and renaming keeps the same inode,
/// so this process never opens the stub for writing at all.
pub fn stub(path: &Path, body: &str) {
    use std::io::Write;
    use std::process::Stdio;
    let mut c = crate::sys::cmd("/bin/sh")
        .unwrap()
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "stub"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(body.as_bytes()).unwrap();
    assert!(
        c.wait().unwrap().success(),
        "writing the stub {}",
        path.display()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The folder and everything in it go when its test panics, not only when it passes.
    #[test]
    fn the_folder_goes_even_when_its_test_panics() {
        let mut path = None;
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let d = TempDir::new("panic");
            std::fs::write(d.join("f"), "x").unwrap();
            path = Some(d.0.clone());
            panic!("a failing test");
        }));
        assert!(r.is_err());
        assert!(!path.unwrap().exists());
    }

    #[test]
    fn a_stub_runs_as_soon_as_it_is_written() {
        let d = TempDir::new("stub");
        let p = d.join("s");
        stub(&p, "#!/bin/sh\necho ran\n");
        let o = crate::sys::cmd(p.to_str().unwrap())
            .unwrap()
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&o.stdout), "ran\n");
    }
}
