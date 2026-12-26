use super::*;
use ring::rand::{SecureRandom, SystemRandom};
use std::{
    ffi::OsStr,
    os::fd::AsRawFd,
    os::unix::ffi::OsStrExt,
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
    let lock = crate::operation_lock::OperationLock::of(lock);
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

// Mountinfo quotes these bytes in paths and sources. Decode once so a literal
// backslash followed by digits stays literal.
fn mount_field(field: &[u8]) -> Option<Vec<u8>> {
    let mut decoded = Vec::with_capacity(field.len());
    let mut field = field;
    while let Some((&first, rest)) = field.split_first() {
        if first != b'\\' {
            decoded.push(first);
            field = rest;
            continue;
        }
        let (quoted, rest) = rest.split_at_checked(3)?;
        decoded.push(match quoted {
            b"040" => b' ',
            b"011" => b'\t',
            b"012" => b'\n',
            b"134" => b'\\',
            _ => return None,
        });
        field = rest;
    }
    Some(decoded)
}

impl Mount {
    pub(super) fn valid_remote(&self, provider: &str) -> bool {
        let address = match provider {
            "nfs" => self
                .remote
                .split_once(":/")
                .filter(|(_, path)| !path.starts_with('/'))
                .map(|(host, _)| host),
            "smb" => self
                .remote
                .strip_prefix("//")
                .and_then(|s| s.split_once('/'))
                .filter(|(_, path)| !path.is_empty() && !path.starts_with('/'))
                .map(|(host, _)| host),
            _ => None,
        };
        bounded(&self.remote, 512)
            && address.is_some_and(|host| {
                !host.is_empty()
                    && !host.contains(['@', '\\', '/'])
                    && !host.chars().any(char::is_whitespace)
            })
    }

    fn verify_mount(
        &self,
        provider: &str,
        id: &str,
        expected: Option<&str>,
        mounts: &[u8],
    ) -> Res<()> {
        if expected.is_some_and(|expected| id != expected) {
            return Err("Mounted share was replaced during capture".into());
        }
        let mut matched = false;
        for line in mounts.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
            let mut fields = line.split(|&b| b == b' ');
            let (Some(mount_id), Some(point), Some(options)) =
                (fields.next(), fields.nth(3), fields.next())
            else {
                return Err("Cannot verify mounted share".into());
            };
            let point = mount_field(point).ok_or("Cannot decode mount location")?;
            let point = Path::new(OsStr::from_bytes(&point));
            if point != self.directory && point.starts_with(&self.directory) {
                return Err("Enroll nested mounts as separate shares outside this mount".into());
            }
            if mount_id == id.as_bytes() && point == self.directory {
                let mut fs = fields.skip_while(|f| *f != b"-").skip(1);
                matched = options.split(|&b| b == b',').any(|opt| opt == b"ro")
                    && matches!(
                        (provider, fs.next()),
                        ("nfs", Some(b"nfs4" | b"nfs")) | ("smb", Some(b"cifs" | b"smb3"))
                    )
                    && fs.next().and_then(mount_field).as_deref() == Some(self.remote.as_bytes());
            }
        }
        if !matched {
            return Err("Mount the enrolled read-only share at its configured location".into());
        }
        Ok(())
    }

    fn open(&self, provider: &str, expected: Option<&str>) -> Res<(File, String)> {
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
        let mounts = fs::read("/proc/self/mountinfo").map_err(|_| "Cannot verify mounted share")?;
        self.verify_mount(provider, id, expected, &mounts)?;
        Ok((fd, id.into()))
    }
    pub(super) fn check(&self, provider: &str) -> Res<()> {
        self.open(provider, None).map(drop)
    }
    pub(super) fn capture(&self, provider: &str, path: &Path, capacity: u64) -> Res<()> {
        let (root, id) = self.open(provider, None)?;
        let dir = format!("/proc/self/fd/{}", root.as_raw_fd());
        archive(Path::new(&dir), path, capacity)?;
        // Keep the original mount alive while checking the configured path.
        self.open(provider, Some(&id)).map(drop)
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
    fn share_requires_descriptor_id_read_only_share_and_exact_remote() {
        let disk = Mount {
            directory: "/mnt/finance".into(),
            remote: "files:/finance".into(),
        };
        let sample = "12 4 0:50 / /mnt/finance ro,nosuid,nodev - nfs4 files:/finance rw";
        let check = |provider, id, expected, table: &str| {
            disk.verify_mount(provider, id, expected, table.as_bytes())
        };
        assert!(check("nfs", "12", None, sample).is_ok());
        assert!(check("nfs", "12", Some("12"), sample).is_ok());
        assert!(check("smb", "12", None, sample).is_err());
        assert!(check("nfs", "13", None, sample).is_err());
        assert!(check("nfs", "12", Some("12"), "").is_err());
        assert!(check("nfs", "12", None, &sample.replace("ro,", "rw,")).is_err());
        assert!(check("nfs", "12", None, &sample.replace("files:", "other:")).is_err());

        let replaced = sample.replacen("12 ", "13 ", 1);
        assert!(check("nfs", "13", None, &replaced).is_ok());
        assert!(check("nfs", "13", Some("12"), &replaced).is_err());
    }

    #[test]
    fn share_decodes_mapped_paths_and_refuses_submounts_even_on_the_same_device() -> Res<()> {
        let root = TempDir::new("share-config");
        let mut config = super::super::tests::config(&root);
        config.provider = "smb".into();
        config.workloads[0].format = "posix-tar".into();
        let share = Mount {
            directory: "/mnt/Team Files".into(),
            remote: r"//files/Team Files/Archive\040@2026".into(),
        };
        config.workloads[0].mount = Some(share.clone());
        config.check()?;
        let sample = br"12 4 0:50 / /mnt/Team\040Files ro shared:1 - cifs //files/Team\040Files/Archive\134040@2026 rw";
        share.verify_mount("smb", "12", None, sample)?;
        let mut table = sample.to_vec();
        table.extend_from_slice(
            b"\n13 4 0:50 / /mnt/Team\\040Files-other ro - cifs //files/other rw",
        );
        share.verify_mount("smb", "12", Some("12"), &table)?;
        table.extend_from_slice(
            b"\n14 12 0:50 /elsewhere /mnt/Team\\040Files/sep\\011arate\\012\xff ro - cifs //files/other rw",
        );
        assert!(share.verify_mount("smb", "12", Some("12"), &table).is_err());
        for invalid in ["//user@files/share", "//files/", "//files /share"] {
            let mount = config.workloads[0].mount.as_mut().unwrap();
            mount.remote = invalid.into();
            assert!(config.check().is_err());
        }
        let nfs = Mount {
            remote: "files:/Team Files".into(),
            ..share
        };
        assert!(nfs.valid_remote("nfs"));
        assert!(
            !Mount {
                remote: "nfs://user@files/Team Files".into(),
                ..nfs.clone()
            }
            .valid_remote("nfs")
        );
        nfs.verify_mount(
            "nfs",
            "12",
            None,
            br"12 4 0:50 / /mnt/Team\040Files ro - nfs4 files:/Team\040Files rw",
        )?;
        Ok(())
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
    fn share_stream_recovers_pinned_contents_and_refuses_errors() -> Res<()> {
        let root = TempDir::new("share");
        let dir = root.join("Source Files");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("账.txt"), b"hello").unwrap();
        fs::hard_link(dir.join("账.txt"), dir.join("Same file.txt")).unwrap();
        std::os::unix::fs::symlink("账.txt", dir.join("shortcut")).unwrap();
        let captured = File::open(&dir).unwrap();
        fs::rename(&dir, root.join("original")).unwrap();
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("replacement"), b"wrong share").unwrap();
        let share = Mount {
            directory: dir.clone(),
            remote: "files:/source".into(),
        };
        assert!(share.check("nfs").is_err());
        let pinned = format!("/proc/self/fd/{}", captured.as_raw_fd());
        let pinned = Path::new(&pinned);
        let target = root.join("backup");
        archive(pinned, &target, 1 << 20)?;
        let restored = root.join("recovery");
        fs::create_dir(&restored).unwrap();
        let result = crate::sys::isolated_cmd("/usr/bin/tar")
            .current_dir(&restored)
            .args([
                "--extract",
                "--acls",
                "--xattrs",
                "--no-same-owner",
                "--file",
            ])
            .arg(target)
            .output()
            .unwrap();
        assert!(result.status.success() && result.stderr.is_empty());
        assert_eq!(fs::read(restored.join("账.txt")).unwrap(), b"hello");
        assert_eq!(
            fs::metadata(restored.join("账.txt")).unwrap().ino(),
            fs::metadata(restored.join("Same file.txt")).unwrap().ino()
        );
        assert_eq!(
            fs::read_link(restored.join("shortcut")).unwrap(),
            Path::new("账.txt")
        );
        assert!(!restored.join("replacement").exists());
        assert!(archive(pinned, &root.join("small"), 2).is_err());
        let _socket = std::os::unix::net::UnixListener::bind(root.join("original/worker")).unwrap();
        assert!(archive(pinned, &root.join("socket"), 1 << 20).is_err());
        Ok(())
    }
}
