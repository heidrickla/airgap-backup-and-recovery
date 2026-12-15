use super::*;
use ring::rand::{SecureRandom, SystemRandom};
use std::{
    os::fd::AsRawFd,
    process::{ExitCode, Stdio},
};

pub(super) struct Temp(pub(super) PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(super) fn temp(dir: &Path) -> Res<(Temp, File)> {
    let mut random = [0; 16];
    SystemRandom::new()
        .fill(&mut random)
        .map_err(|_| "Cannot allocate private export")?;
    let path = dir.join(format!(".airgap-{}", crate::repository::checksum(&random)));
    let file = new_file(&path)?;
    Ok((Temp(path), file))
}

pub(super) fn sync(dir: &Path) -> Res<()> {
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|_| "Cannot sync recovery directory".into())
}

/// Publish payload before pointer. A concurrent backup reads either complete
/// generation. Producers keep old payloads until all active imports finish.
pub(super) fn publish(config: &Config, id: &str, captured: i64, input: &Path) -> Res<String> {
    config.check()?;
    let a = config
        .workloads
        .iter()
        .find(|a| a.id == id && a.mount.is_none() && a.postgresql.is_none())
        .ok_or("Choose a workload registered for file import")?;
    let spool = config.spool()?;
    let t = now();
    if captured <= 0 || captured > t || t - captured > config.max_age_seconds {
        return Err("Export capture time is outside policy".into());
    }
    if config.requires_kubernetes_pin(a) {
        return Err("Enroll a Kubernetes projection before registering this workload".into());
    }
    let projected = if a.kubernetes.is_some() {
        Some(kubernetes::prepare(config, a, captured, input, spool)?)
    } else {
        None
    };
    let input = projected.as_ref().map_or(input, |file| file.0.as_path());
    let (mut data, bytes) = source(input)?;
    let before = data.metadata().map_err(|_| "Cannot inspect source")?;
    let (tmp, mut file) = temp(spool)?;
    let (n, sha256) = hash_copy(&mut data, &mut file, bytes)?;
    let after = data.metadata().map_err(|_| "Cannot inspect source")?;
    if n != bytes
        || before.ctime() != after.ctime()
        || before.ctime_nsec() != after.ctime_nsec()
        || after.len() != bytes
    {
        return Err("Export changed during publication".into());
    }
    file.sync_all().map_err(|_| "Cannot persist export")?;
    drop(file);
    if let Some(ova) = &a.ovirt_ova {
        ova.verify(&a.identity, &mut source(&tmp.0)?.0)?;
    }
    let m = Manifest {
        schema: 1,
        scope: config.scope(),
        id: a.id.clone(),
        identity: a.lineage_identity(),
        format: a.format.clone(),
        captured,
        bytes,
        sha256,
    };
    let dest = spool.join(m.filename());
    // Serialize only the final pointer change for producers sharing this spool.
    let lock = File::open(spool).map_err(|_| "Cannot open spool")?;
    lock.lock().map_err(|_| "Cannot lock export spool")?;
    if let Ok((previous, _)) = config.manifest(a, t)
        && (previous.captured > captured
            || (previous.captured == captured && previous.sha256 != m.sha256))
    {
        return Err("A newer or conflicting export is already registered".into());
    }
    fs::rename(&tmp.0, dest).map_err(|_| "Cannot publish export data")?;
    sync(spool)?;
    let (temp, mut pointer) = temp(spool)?;
    serde_json::to_writer(&mut pointer, &m).map_err(|_| "Cannot encode export manifest")?;
    pointer
        .sync_all()
        .map_err(|_| "Cannot persist export manifest")?;
    fs::rename(&temp.0, spool.join(format!("{id}.json")))
        .map_err(|_| "Cannot publish export manifest")?;
    sync(spool)?;
    Ok(format!(
        "Registered {} bytes for {id} captured {}. Run its backup job to commit the export.",
        bytes,
        crate::timefmt::iso(captured)
    ))
}

fn publish_args(args: &[String]) -> Res<String> {
    let [connection, id, iso, input] = args else {
        return Err(
            "usage: airgap-console register-export CONNECTION OBJECT CAPTURED_AT FILE".into(),
        );
    };
    let profiles = super::super::profiles()?;
    let profile = profiles
        .get(connection)
        .ok_or("Unknown export connection")?;
    profile.check()?;
    let config = profile
        .native
        .as_ref()
        .and_then(|n| n.export.as_ref())
        .ok_or("Choose an export connection")?;
    private(config.spool()?)?;
    let t =
        crate::timefmt::provider_time(iso).ok_or("Supply a capture timestamp with time zone")?;
    publish(config, id, t, Path::new(input))
}

pub(crate) fn command(args: &[String]) -> ExitCode {
    match publish_args(args) {
        Ok(s) => {
            println!("{s}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

impl Mount {
    // Match the open directory descriptor's mount id, not merely a directory
    // that might have been left behind by a failed automount.
    fn matches(&self, provider: &str, id: &str, mounts: &str) -> bool {
        mounts.lines().any(|line| {
            let Some((attrs, filesystem)) = line.split_once(" - ") else {
                return false;
            };
            let mut a = attrs.split_whitespace();
            let mut b = filesystem.split_whitespace();
            a.next() == Some(id)
                && a.nth(3) == self.directory.to_str()
                && a.next()
                    .is_some_and(|opts| opts.split(',').any(|f| f == "ro"))
                && matches!(
                    (provider, b.next()),
                    ("nfs", Some("nfs4" | "nfs")) | ("smb", Some("cifs" | "smb3"))
                )
                && b.next() == Some(self.remote.as_str())
        })
    }
    fn open(&self, provider: &str) -> Res<File> {
        let fd = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&self.directory)
            .map_err(|_| "Share mount is unavailable")?;
        let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd()))
            .map_err(|_| "Cannot identify mounted share")?;
        let id = info
            .lines()
            .find_map(|l| l.strip_prefix("mnt_id:"))
            .ok_or("Missing mount id")?
            .trim();
        let mounts = fs::read_to_string("/proc/self/mountinfo")
            .map_err(|_| "Cannot verify mounted share")?;
        if !self.matches(provider, id, &mounts) {
            return Err("Mount the enrolled read-only share at its configured location".into());
        }
        Ok(fd)
    }
    pub(super) fn check(&self, provider: &str) -> Res<()> {
        self.open(provider).map(drop)
    }
    pub(super) fn capture(&self, provider: &str, path: &Path, capacity: u64) -> Res<()> {
        let root = self.open(provider)?;
        let dir = format!("/proc/self/fd/{}", root.as_raw_fd());
        archive(Path::new(&dir), path, capacity)?;
        self.check(provider)
    }
}

fn archive(dir: &Path, path: &Path, capacity: u64) -> Res<()> {
    let mut out = new_file(path)?;
    let mut child = crate::sys::isolated_cmd("/usr/bin/timeout")
        .current_dir(dir)
        .args([
            "--kill-after=30s",
            "4h",
            "/usr/bin/tar",
            "--create",
            "--file=-",
            "--format=posix",
            "--sparse",
            "--numeric-owner",
            "--xattrs",
            "--acls",
            "--one-file-system",
            "--",
            ".",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| "Cannot start share capture. Install GNU tar and coreutils.")?;
    let stdout = child.stdout.take().ok_or("No share stream")?;
    let stderr = child.stderr.take().ok_or("No share diagnostics")?;
    // Refuse skipped members, including sockets. Never log private path names.
    let diagnostics = std::thread::spawn(move || io::copy(&mut { stderr }, &mut io::sink()));
    let written = hash_copy(stdout, &mut out, capacity);
    let result = child.wait().map_err(|_| "Cannot wait for share capture")?;
    let clean = matches!(diagnostics.join(), Ok(Ok(0)));
    written?;
    if !result.success() || !clean {
        return Err("Share changed or some entries could not be protected".into());
    }
    out.sync_all()
        .map_err(|_| "Cannot persist share capture".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;
    #[test]
    fn mount_requires_descriptor_id_read_only_share_and_exact_remote() {
        let disk = Mount {
            directory: "/mnt/finance".into(),
            remote: "files:/finance".into(),
        };
        let sample = "12 4 0:50 / /mnt/finance ro,nosuid,nodev - nfs4 files:/finance rw";
        assert!(disk.matches("nfs", "12", sample));
        assert!(!disk.matches("smb", "12", sample));
        assert!(!disk.matches("nfs", "13", sample));
        assert!(!disk.matches("nfs", "12", &sample.replace("ro,", "rw,")));
        assert!(!disk.matches("nfs", "12", &sample.replace("files:", "other:")));
        assert!(
            Mount {
                remote: "//files/finance".into(),
                ..disk
            }
            .matches("smb", "12", &sample.replace("nfs4 files:", "cifs //files"))
        );
    }
    #[test]
    fn commit_pointer_preserves_old_readers_refuses_regression() -> Res<()> {
        let root = TempDir::new("publisher");
        let cfg = super::super::tests::config(&root);
        let path = root.join("input");
        let t = now() - 10;
        let mut file = new_file(&path)?;
        file.write_all(b"first").unwrap();
        publish(&cfg, "accounting", t, &path)?;
        let (old, reader) = cfg.manifest(&cfg.workloads[0], now())?;
        file.write_all(b"-new").unwrap();
        assert!(publish(&cfg, "accounting", t, &path).is_err());
        publish(&cfg, "accounting", t + 1, &path)?;
        assert!(publish(&cfg, "accounting", t, &path).is_err());
        old.copy(reader, &root.join("old"), 10)?;
        assert_eq!(fs::read(root.join("old")).unwrap(), b"first");
        let (manifest, data) = cfg.manifest(&cfg.workloads[0], now())?;
        assert!(manifest.copy(data, &root.join("short"), 8).is_err());
        assert!(!root.join("short").exists());
        Ok(())
    }
    #[test]
    fn share_stream_contains_bytes_skips_no_entries_or_errors() -> Res<()> {
        let root = TempDir::new("share");
        let dir = root.join("data");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("账.txt"), b"hello").unwrap();
        let target = root.join("backup");
        archive(&dir, &target, 1 << 20)?;
        let mut tar = tar::Archive::new(File::open(target).unwrap());
        let mut found = false;
        for item in tar.entries().unwrap() {
            let mut item = item.unwrap();
            if item.header().entry_type().is_file() {
                let mut buf = Vec::new();
                item.read_to_end(&mut buf).unwrap();
                assert_eq!(buf, b"hello");
                found = true;
            }
        }
        assert!(found);
        assert!(archive(&dir, &root.join("small"), 2).is_err());
        let _socket = std::os::unix::net::UnixListener::bind(dir.join("worker")).unwrap();
        assert!(archive(&dir, &root.join("socket"), 1 << 20).is_err());
        Ok(())
    }
}
