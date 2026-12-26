//! Gets govc, the program Airgap reaches VMware with. No distribution has a package for it, so
//! Airgap fetches the official release of one version, known by its checksum. A govc that is
//! there already is used as it is.
use super::{Context, Res, https};
use crate::{
    sys,
    tools::{self, GOVC_ADDRESS, GOVC_PLACE},
};
use std::{
    fs::{self, File, Permissions},
    io::{self, Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
};

pub(super) struct Source {
    address: String,
    size: u64,
    sha256: String,
    place: PathBuf,
    /// Where a program is looked for.
    path: Vec<PathBuf>,
    /// More arguments for curl. Only tests have any, to trust a server of their own.
    curl: Vec<String>,
}

impl Source {
    pub(super) fn published() -> Self {
        let path = std::env::var_os("PATH").unwrap_or_default();
        Self {
            address: GOVC_ADDRESS.into(),
            size: 18_495_292,
            sha256: "8274a8c9062903c182ca2bf39bbd2c52c5407b827d154b998486c08836d8afb9".into(),
            place: GOVC_PLACE.into(),
            path: std::env::split_paths(&path).collect(),
            curl: Vec::new(),
        }
    }

    /// Makes sure that this server has govc.
    pub(super) fn ready(&self, ctx: &mut Context) -> Res<()> {
        if self.found() {
            return Ok(());
        }
        let place = self.place.display();
        if self.place.symlink_metadata().is_ok() {
            return Err(format!(
                "{place} is there but does not run, and Airgap does not replace it. Look what it is and remove it, then try again."
            ));
        }
        // The page shows this step by the start of its line.
        ctx.say(&format!(
            "Installing what this server needs for it: govc, the program Airgap reaches VMware with, {} MB from {}.",
            self.size / 1_000_000,
            self.address
        ));
        self.install().map_err(|why| {
            format!(
                "This server could not get govc, the program Airgap reaches VMware with ({why}). Try again, or {}",
                tools::govc_by_hand()
            )
        })
    }

    fn found(&self) -> bool {
        self.path.iter().any(|dir| {
            fs::metadata(dir.join("govc"))
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
    }

    fn install(&self) -> Res<()> {
        let archive = self.fetch()?;
        let dir = self.place.parent().unwrap_or(Path::new("/"));
        let failed = |e: io::Error| format!("cannot write {}: {e}", self.place.display());
        let mut new = tempfile::Builder::new()
            .prefix(".govc-")
            .tempfile_in(dir)
            .map_err(failed)?;
        unpack(&archive, new.as_file_mut())?;
        let file = new.as_file();
        file.set_permissions(Permissions::from_mode(0o755))
            .and_then(|()| file.sync_all())
            .map_err(failed)?;
        match new.persist_noclobber(&self.place) {
            Ok(_) => File::open(dir).and_then(|d| d.sync_all()).map_err(failed),
            // Someone put one there meanwhile, and it stays.
            Err(_) if self.found() => Ok(()),
            Err(e) => Err(failed(e.error)),
        }
    }

    /// The archive, once it is known to be the right one.
    fn fetch(&self) -> Res<Vec<u8>> {
        let failed = |e: io::Error| {
            tools::missing("curl", &e).unwrap_or_else(|| format!("curl does not run: {e}"))
        };
        let mut child = sys::cmd("curl")?
            // First, so that no settings of root's own count.
            .arg("--disable")
            .args(["--silent", "--show-error", "--fail", "--location"])
            // Holds for every address it is sent on to as well.
            .args(["--proto", "=https"])
            .args(["--connect-timeout", "20", "--max-time", "1800"])
            .args(["--speed-limit", "1024", "--speed-time", "60"])
            .args(["--max-filesize", &self.size.to_string()])
            .args(&self.curl)
            .arg(&self.address)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(failed)?;
        let mut bytes = Vec::new();
        let read = child
            .stdout
            .take()
            .expect("piped")
            .take(self.size + 1)
            .read_to_end(&mut bytes);
        // A longer answer ends here: curl cannot write on.
        let done = child.wait_with_output().map_err(failed)?;
        read.map_err(|e| format!("the download broke off: {e}"))?;
        if bytes.len() as u64 > self.size {
            return Err("the file there is larger than the one Airgap knows".into());
        }
        if !done.status.success() {
            let said = String::from_utf8_lossy(&done.stderr);
            let first = said.lines().next().unwrap_or("curl failed");
            return Err(first.chars().take(200).collect());
        }
        if https::fingerprint(&bytes) != self.sha256 {
            return Err("the file there is not the one Airgap knows by its checksum".into());
        }
        Ok(bytes)
    }
}

/// Copies the one regular file named govc out of the archive. No name in it becomes a path.
fn unpack(archive: &[u8], to: &mut File) -> Res<()> {
    let failed = |e: io::Error| format!("cannot unpack it: {e}");
    let mut gzip = sys::cmd("gzip")?
        .arg("-dc")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(failed)?;
    let mut input = gzip.stdin.take().expect("piped");
    let output = gzip.stdout.take().expect("piped");
    let copied = std::thread::scope(|s| {
        s.spawn(move || {
            // Refused once the file is found and nobody reads the rest.
            let _ = input.write_all(archive);
        });
        let mut tar = tar::Archive::new(output);
        for entry in tar.entries()? {
            let mut entry = entry?;
            if entry.header().entry_type().is_file() && *entry.path_bytes() == *b"govc" {
                let size = entry.size();
                return Ok(io::copy(&mut entry, to)? == size && size > 0);
            }
        }
        Ok(false)
    });
    let _ = gzip.wait();
    if copied.map_err(failed)? {
        Ok(())
    } else {
        Err("there is no complete govc in it".into())
    }
}

#[cfg(test)]
#[path = "govc_tests.rs"]
pub(super) mod tests;
