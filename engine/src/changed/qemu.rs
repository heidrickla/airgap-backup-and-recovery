//! A frozen standalone qcow2 disk. One QEMU read lock covers bitmap lookup and all guest reads.
//! The caller supplies the checkpoint-specific name only for a proven base and continuous tracking.

use super::nbd::{dirty_ranges, negotiate, read_data};
use crate::exec;
use crate::store::crypto::{random, to_hex};
use crate::util::Res;
use serde_json::Value;
use std::fs::{self, File, Metadata};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub struct Image {
    pub size: u64,
    pub ranges: Vec<(u64, u64)>,
    stream: UnixStream,
    server: Server,
    source: File,
    original: Metadata,
    path: PathBuf,
}

fn io_error(e: io::Error) -> String {
    format!("qcow2 source: {e}")
}

// Refuse external files before QEMU can follow a path embedded in the image.
// qcow2 v3 header fields per docs/interop/qcow2.rst.
fn standalone(header: &[u8; 80]) -> Res<()> {
    if &header[..8] != b"QFI\xfb\0\0\0\x03"
        || header[8..20] != [0; 12]
        || header[32..36] != [0; 4]
        || header[79] & 7 != 0
    {
        return Err("need a clean standalone unencrypted qcow2 v3 image".into());
    }
    Ok(())
}

fn metadata(info: &Value, bitmap: Option<&str>) -> Res<u64> {
    let data = &info["format-specific"]["data"];
    let size = info["virtual-size"]
        .as_u64()
        .ok_or("missing qcow2 capacity")?;
    if size == 0
        || !size.is_multiple_of(512)
        || info["format"] != "qcow2"
        || info["dirty-flag"] != false
        || data["corrupt"] != false
        || info.get("backing-filename").is_some()
        || data.get("data-file").is_some()
    {
        return Err("unsupported or inconsistent qcow2 image".into());
    }
    if let Some(name) = bitmap {
        let maps = data["bitmaps"]
            .as_array()
            .ok_or("no persistent qcow2 bitmaps")?;
        let mut matches = maps.iter().filter(|m| m["name"] == name);
        let map = matches.next().ok_or("checkpoint bitmap missing")?;
        if name.is_empty()
            || name.len() > 1023
            || matches.next().is_some()
            || map["flags"] != serde_json::json!(["auto"])
            || !map["granularity"]
                .as_u64()
                .is_some_and(|n| n.is_power_of_two() && (512..=1 << 31).contains(&n))
        {
            return Err("need one consistent, enabled checkpoint bitmap".into());
        }
    }
    Ok(size)
}

impl Image {
    pub fn open(path: &Path, bitmap: Option<&str>) -> Res<Self> {
        let source = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(io_error)?;
        let original = source.metadata().map_err(io_error)?;
        if !original.is_file() {
            return Err("qcow2 source must be a regular file".into());
        }
        let mut header = [0; 80];
        source.read_exact_at(&mut header, 0).map_err(io_error)?;
        standalone(&header)?;
        // Both tools open the same inode even if the original path gets replaced.
        let opts = format!(
            "driver=qcow2,file.driver=file,file.locking=on,file.filename=/proc/{}/fd/{}",
            std::process::id(),
            source.as_raw_fd()
        );
        let (server, mut stream) = Server::open(&opts, bitmap, None).map_err(io_error)?;
        let raw = exec::run_once(
            Command::new("qemu-img").args(["info", "--output=json", "--image-opts", &opts]),
            None,
            &exec::Spec::read("qcow2 info", Duration::from_secs(60)),
        )?;
        if raw.code != Some(0) || raw.killed.is_some() {
            return Err("qemu-img refused the image, check the writer lock and format".into());
        }
        let size = metadata(
            &serde_json::from_slice(&raw.stdout)
                .map_err(|e| format!("invalid qemu-img info: {e}"))?,
            bitmap,
        )?;
        let context = negotiate(&mut stream, size, bitmap).map_err(io_error)?;
        let mut image = Self {
            source,
            original,
            server,
            stream,
            size,
            ranges: Vec::new(),
            path: path.into(),
        };
        image.check_frozen()?;
        image.ranges = match context {
            Some(id) => dirty_ranges(&mut image.stream, id, size).map_err(io_error)?,
            None => vec![(0, size)],
        };
        Ok(image)
    }

    fn check_frozen(&mut self) -> Res<()> {
        let m = self.source.metadata().map_err(io_error)?;
        let path = fs::symlink_metadata(&self.path).map_err(io_error)?;
        if path.dev() != m.dev()
            || path.ino() != m.ino()
            || m.len() != self.original.len()
            || m.ctime() != self.original.ctime()
            || m.ctime_nsec() != self.original.ctime_nsec()
            || self.server.child.try_wait().map_err(io_error)?.is_some()
        {
            return Err("qcow2 source changed or read lock lost".into());
        }
        Ok(())
    }

    pub fn read(&mut self, offset: u64, buf: &mut [u8]) -> Res<()> {
        if buf.is_empty()
            || buf.len() > 32 << 20
            || offset
                .checked_add(buf.len() as u64)
                .is_none_or(|end| end > self.size)
        {
            return Err("invalid qcow2 read range".into());
        }
        read_data(&mut self.stream, offset, buf).map_err(io_error)
    }

    pub fn finish(mut self) -> Res<()> {
        self.check_frozen()
    }
}

pub(super) struct Server {
    child: Child,
}

struct SocketDir(PathBuf);
impl Drop for SocketDir {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join("nbd"));
        let _ = fs::remove_dir(&self.0);
    }
}

impl Server {
    pub(super) fn open(
        opts: &str,
        bitmap: Option<&str>,
        name: Option<&str>,
    ) -> io::Result<(Self, UnixStream)> {
        let dir = std::env::temp_dir().join(format!("ag-{}", to_hex(&random::<8>())));
        let socket = dir.join("nbd");
        let mut cmd = Command::new("qemu-nbd");
        cmd.args(["--read-only", "--handshake-limit=90", "--socket"])
            .arg(&socket);
        if let Some(name) = bitmap {
            cmd.arg("--bitmap").arg(name);
        }
        if let Some(name) = name {
            cmd.arg("--export-name").arg(name);
        }
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let _dir = SocketDir(dir);
        // A crash before the first connection must not strand an exporter holding the lock.
        let parent = std::process::id();
        // SAFETY: the child calls only Linux syscalls before exec and shares no Rust state.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() as u32 != parent {
                    return Err(io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
        let child = cmd
            .arg("--image-opts")
            .arg(opts)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let mut server = Self { child };
        let start = Instant::now();
        let stream = loop {
            match UnixStream::connect(&socket) {
                Ok(s) => break s,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) && start.elapsed() < Duration::from_secs(30) =>
                {
                    if server.child.try_wait()?.is_some() {
                        return Err(io::Error::other(
                            "qemu-nbd refused the locked image or bitmap",
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(e),
            }
        };
        stream.set_read_timeout(Some(Duration::from_secs(120)))?;
        stream.set_write_timeout(Some(Duration::from_secs(120)))?;
        Ok((server, stream))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changed::nbd::append_extents;
    use crate::testdir::TempDir;
    use serde_json::json;

    #[test]
    fn only_one_enabled_consistent_checkpoint_is_eligible() {
        let mut info = json!({"virtual-size":4096,"format":"qcow2","dirty-flag":false,"format-specific":{"data":{"corrupt":false,"bitmaps":[{"name":"a","flags":["auto"],"granularity":65536}]}}});
        assert_eq!(metadata(&info, Some("a")).unwrap(), 4096);
        assert!(metadata(&info, Some("b")).is_err());
        let map = info["format-specific"]["data"]["bitmaps"][0].clone();
        for flags in [
            json!([]),
            json!(["in-use", "auto"]),
            json!(["auto", "inconsistent"]),
            json!(["busy"]),
            Value::Null,
        ] {
            info["format-specific"]["data"]["bitmaps"][0]["flags"] = flags;
            assert!(metadata(&info, Some("a")).is_err());
            assert_eq!(metadata(&info, None).unwrap(), 4096);
        }
        info["format-specific"]["data"]["bitmaps"] = json!([map, map]);
        assert!(metadata(&info, Some("a")).is_err());
        info["dirty-flag"] = json!(true);
        assert!(metadata(&info, None).is_err());
    }

    #[test]
    fn image_header_refuses_backing_files_encryption_and_external_data() {
        let mut header = [0; 80];
        header[..8].copy_from_slice(b"QFI\xfb\0\0\0\x03");
        standalone(&header).unwrap();
        for (idx, flag) in [
            (0, 1),
            (7, 1),
            (8, 1),
            (19, 1),
            (35, 1),
            (79, 1),
            (79, 2),
            (79, 4),
        ] {
            let mut bad = header;
            bad[idx] ^= flag;
            assert!(standalone(&bad).is_err());
        }
    }

    fn words(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_be_bytes()).collect()
    }

    #[test]
    fn status_must_advance_in_bounds_on_the_selected_context() {
        for invalid in [
            &[42][..],
            &[41, 512, 0],
            &[42, 0, 1],
            &[42, 513, 0],
            &[42, 512, 2],
            &[42, 512],
        ] {
            assert!(append_extents(&words(invalid), 42, 512, 1024, &mut vec![]).is_err());
        }
    }

    #[test]
    fn every_split_of_short_bitmap_runs_matches_the_individual_bits() {
        for mask in 0u32..256 {
            for split in 1..8 {
                let mut ranges = Vec::new();
                let mut pos = 0;
                for part in [0..split, split..8] {
                    let mut input = vec![42];
                    for bit in part {
                        input.extend([512, (mask >> bit) & 1]);
                    }
                    pos = append_extents(&words(&input), 42, pos, 4096, &mut ranges).unwrap();
                }
                assert_eq!(pos, 4096);
                let mut actual = 0;
                for (start, len) in ranges {
                    for bit in start / 512..(start + len) / 512 {
                        actual |= 1u32 << bit;
                    }
                }
                assert_eq!(actual, mask);
            }
        }
    }

    fn qemu(tool: &str, args: &[&str], path: &Path) -> bool {
        Command::new(tool)
            .args(args)
            .arg(path)
            .output()
            .unwrap()
            .status
            .success()
    }

    #[test]
    #[ignore = "requires qemu-img, qemu-io and qemu-nbd"]
    fn frozen_source_reads_guest_bytes_and_bitmap_under_one_lock() {
        let dir = TempDir::new("bitmap");
        let path = dir.join("disk.qcow2");
        assert!(qemu(
            "qemu-img",
            &["create", "-f", "qcow2", "-o", "size=5G"],
            &path
        ));
        assert!(qemu(
            "qemu-io",
            &["-f", "qcow2", "-c", "write -P 17 3M 64k"],
            &path
        ));
        let bitmap = |action: &str| {
            Command::new("qemu-img")
                .args(["bitmap", "-f", "qcow2", action])
                .arg(&path)
                .arg("check")
                .output()
                .unwrap()
                .status
                .success()
        };
        assert!(bitmap("--add"));
        assert!(qemu(
            "qemu-io",
            &[
                "-f",
                "qcow2",
                "-c",
                "write -P 90 1M 64k",
                "-c",
                "write -z 3M 64k",
                "-c",
                "write -P 33 4G 64k"
            ],
            &path
        ));
        let before = fs::read(&path).unwrap();
        assert!(Image::open(&path, Some("missing")).is_err());
        let mut image = Image::open(&path, Some("check")).unwrap();
        assert_eq!(
            image.ranges,
            [(1 << 20, 65536), (3 << 20, 65536), (4u64 << 30, 65536)]
        );
        assert!(!qemu(
            "qemu-io",
            &["-f", "qcow2", "-c", "read 0 512"],
            &path
        ));
        let mut buf = vec![255; 1 << 20];
        image.read(1 << 20, &mut buf).unwrap();
        assert!(buf[..65536].iter().all(|&x| x == 90));
        assert!(buf[65536..].iter().all(|&x| x == 0));
        image.read(4u64 << 30, &mut buf).unwrap();
        assert_eq!(buf[0], 33);
        image.read(3 << 20, &mut buf).unwrap();
        assert!(buf.iter().all(|&x| x == 0));
        assert!(image.read(u64::MAX, &mut buf).is_err());
        image.finish().unwrap();
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(bitmap("--disable"));
        assert!(Image::open(&path, Some("check")).is_err());
        let mut full = Image::open(&path, None).unwrap();
        assert_eq!(full.ranges, [(0, 5u64 << 30)]);
        full.read(1 << 20, &mut buf).unwrap();
        assert_eq!(buf[0], 90);
        fs::rename(&path, dir.join("moved")).unwrap();
        fs::write(&path, []).unwrap();
        assert!(full.finish().is_err());
    }

    #[test]
    #[ignore = "requires qemu-img, qemu-io and qemu-nbd"]
    fn full_image_proof_covers_guest_holes_discard_and_short_last_block() -> Res<()> {
        use crate::changed::{Source, disk_manifest, ingest_point};
        use crate::{backup::check_restore, store::Repo, vadp::BLOCK};

        struct OnePass(Image, u64);
        impl Source for OnePass {
            fn read(&mut self, offset: u64, bytes: &mut [u8]) -> Res<()> {
                assert_eq!(offset, self.1);
                self.0.read(offset, bytes)?;
                self.1 += bytes.len() as u64;
                Ok(())
            }

            fn finish(self) -> Res<()> {
                assert_eq!(self.1, self.0.size);
                self.0.finish()
            }
        }

        let dir = TempDir::new("qcow2-proof");
        let path = dir.join("disk.qcow2");
        let size = 5 * BLOCK + 512;
        assert!(qemu(
            "qemu-img",
            &["create", "-f", "qcow2", "-o", &format!("size={size}")],
            &path,
        ));
        assert!(qemu(
            "qemu-io",
            &[
                "-f",
                "qcow2",
                "-d",
                "unmap",
                "-c",
                "write -P 17 64k 64k",
                "-c",
                "write -P 88 2M 64k",
                "-c",
                "discard 2M 64k",
                "-c",
                "write -P 33 5M 512",
            ],
            &path,
        ));
        let expected_path = dir.join("expected.raw");
        assert!(
            Command::new("qemu-img")
                .args(["convert", "-f", "qcow2", "-O", "raw"])
                .arg(&path)
                .arg(&expected_path)
                .status()
                .unwrap()
                .success()
        );
        let mut expected = fs::read(&expected_path).unwrap();
        assert_eq!(expected.len() as u64, size);
        assert!(expected[..64 << 10].iter().all(|&b| b == 0));
        assert!(expected[64 << 10..128 << 10].iter().all(|&b| b == 17));
        assert!(expected[128 << 10..5 << 20].iter().all(|&b| b == 0));
        assert!(expected[5 << 20..].iter().all(|&b| b == 33));

        let root = dir.join("repo");
        Repo::init(&root, &[62; 32], 1 << 20, 8 << 20)?;
        let mut repo = Repo::open(&root, &[62; 32])?;
        let snapshot = disk_manifest(&repo, "qemu-proof".into(), "qemu")?;
        let name = snapshot.name();
        let image = Image::open(&path, None)?;
        let receipt = ingest_point(&mut repo, snapshot, OnePass(image, 0), size, None)?;
        assert_eq!(receipt["snapshot"], name);
        assert_eq!(receipt["read_bytes"], size);
        assert_eq!(receipt["reused_bytes"], 0);

        let snapshot = repo.load_snapshot(&name)?;
        let file = snapshot.file("disk.raw").unwrap();
        let mut restored = Vec::new();
        repo.restore_file(file, &mut restored)?;
        assert_eq!(restored, expected);
        assert_eq!(
            snapshot.meta["blake3"]["disk.raw"],
            blake3::hash(&expected).to_hex().as_str()
        );
        let report = check_restore(&repo, &name)?;
        assert_eq!(report.len(), 1);
        assert_eq!(report[0].bytes, size);
        assert!(report[0].compared);

        let bitmap = receipt["next_bitmap"].as_str().unwrap();
        assert!(
            Command::new("qemu-img")
                .args(["bitmap", "--add", "-f", "qcow2"])
                .arg(&path)
                .arg(bitmap)
                .status()
                .unwrap()
                .success()
        );
        assert!(qemu(
            "qemu-io",
            &["-f", "qcow2", "-c", "write -P 78 1M 64k"],
            &path,
        ));
        expected[BLOCK as usize..(BLOCK + (64 << 10)) as usize].fill(78);
        let mut image = Image::open(&path, Some(bitmap))?;
        let ranges = std::mem::take(&mut image.ranges);
        assert_eq!(ranges, [(BLOCK, 64 << 10)]);
        let t = crate::util::unix_now() + 1;
        let delta = crate::store::snapshot::Snapshot {
            vm: snapshot.vm.clone(),
            run: crate::util::stamp(t),
            time: crate::util::rfc3339(t),
            meta: json!({"source_kind":"qemu"}),
            files: vec![],
        };
        let delta_name = delta.name();
        let receipt = ingest_point(&mut repo, delta, image, size, Some((snapshot, ranges)))?;
        assert_eq!(receipt["read_bytes"], BLOCK);
        assert_eq!(receipt["reused_bytes"], size - BLOCK);
        let delta = repo.load_snapshot(&delta_name)?;
        assert!(delta.meta.get("blake3").is_none());
        restored.clear();
        repo.restore_file(delta.file("disk.raw").unwrap(), &mut restored)?;
        assert_eq!(restored, expected);
        assert!(!check_restore(&repo, &delta_name)?[0].compared);
        Ok(())
    }
}
