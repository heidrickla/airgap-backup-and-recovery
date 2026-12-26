//! The commands and files of the server being set up. Tests stand in for both.

use super::Res;
use crate::serve::setup::files;
use std::{
    fs,
    io::{ErrorKind, Write},
    net::{TcpStream, ToSocketAddrs},
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::PathBuf,
    process::Stdio,
    time::Duration,
};

pub(crate) struct Output {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }

    /// Everything the command said, for recognizing a known failure.
    pub fn text(&self) -> String {
        format!("{}\n{}", self.stdout, self.stderr)
    }

    pub fn first_line(&self) -> String {
        self.stderr
            .lines()
            .chain(self.stdout.lines())
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("no message")
            .chars()
            .take(300)
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    Answers,
    /// The name has no address.
    Unknown,
    Refused,
    Silent,
}

pub(crate) trait Host {
    /// Runs a program with a time limit in seconds. `input` reaches it on standard input only.
    fn run(&self, program: &str, args: &[&str], input: &[u8], limit: u32) -> Res<Output>;

    /// Where a system path is on this host.
    fn path(&self, path: &str) -> PathBuf {
        path.into()
    }

    /// Names of the programs that hold a block device open, by its major:minor number.
    fn openers(&self, device: &str) -> Vec<String>;

    /// The major:minor number of an open block device.
    fn number(&self, disk: &fs::File) -> Res<String>;

    /// Whether a server on the network accepts connections on a port.
    fn reach(&self, address: &str, port: u16) -> Reach;

    fn read(&self, path: &str) -> Res<Option<String>> {
        match fs::read_to_string(self.path(path)) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("Cannot read {path}: {e}")),
        }
    }

    fn write(&self, path: &str, data: &[u8], mode: u32) -> Res<()> {
        files::publish(&self.path(path), data, 0, mode, true)
            .map_err(|e| format!("Cannot write {path}: {e}"))
    }

    fn remove(&self, path: &str) -> Res<()> {
        let path = self.path(path);
        match fs::remove_file(&path) {
            Ok(()) => path
                .parent()
                .map_or(Ok(()), |dir| fs::File::open(dir)?.sync_all())
                .map_err(|e| format!("Cannot remove {}: {e}", path.display())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("Cannot remove {}: {e}", path.display())),
        }
    }

    /// Runs a program that has to succeed.
    fn must(&self, program: &str, args: &[&str]) -> Res<Output> {
        let output = self.run(program, args, b"", 120)?;
        if output.ok() {
            Ok(output)
        } else {
            Err(format!(
                "{program} {} failed: {}",
                args.first().unwrap_or(&""),
                output.first_line()
            ))
        }
    }

    /// The owner and permission bits of a folder. Anything else at `path` is an error.
    fn access(&self, path: &str) -> Res<(u32, u32)>;

    fn installed(&self, program: &str) -> bool {
        ["/usr/sbin", "/usr/bin", "/sbin", "/bin"]
            .iter()
            .any(|dir| self.path(&format!("{dir}/{program}")).is_file())
    }
}

/// `major:minor`, as the kernel writes it in its tables.
pub(super) fn device_number(dev: u64) -> String {
    format!("{}:{}", libc::major(dev), libc::minor(dev))
}

/// This server. Its commands inherit no environment, so no backup credential reaches them.
pub(crate) struct Server;

impl Host for Server {
    fn run(&self, program: &str, args: &[&str], input: &[u8], limit: u32) -> Res<Output> {
        let failed = |e: std::io::Error| format!("Cannot run {program}: {e}");
        let mut child = crate::sys::isolated_cmd("/usr/bin/timeout")
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .env("HOME", "/root")
            .env("DEBIAN_FRONTEND", "noninteractive")
            .args(["--kill-after=10s", &format!("{limit}s"), program])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(failed)?;
        if let Some(mut stdin) = child.stdin.take()
            && let Err(e) = stdin.write_all(input)
            && e.kind() != ErrorKind::BrokenPipe
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(failed(e));
        }
        let output = child.wait_with_output().map_err(failed)?;
        let code = output.status.code();
        let mut stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if matches!(code, Some(124 | 137)) {
            stderr.insert_str(0, "timed out\n");
        }
        Ok(Output {
            code,
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr,
        })
    }

    fn openers(&self, device: &str) -> Vec<String> {
        let own = std::process::id().to_string();
        let mut names = Vec::new();
        for process in fs::read_dir("/proc").into_iter().flatten().flatten() {
            let pid = process.file_name();
            if !pid.as_encoded_bytes().iter().all(u8::is_ascii_digit) || *pid == *own {
                continue;
            }
            let holds = fs::read_dir(process.path().join("fd"))
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|fd| fs::metadata(fd.path()).ok())
                .any(|m| m.file_type().is_block_device() && device_number(m.rdev()) == device);
            let name = fs::read_to_string(process.path().join("comm")).unwrap_or_default();
            // The device manager looks at every disk briefly and never keeps data on one.
            if holds && !name.contains("udev") {
                names.push(name.trim().to_string());
            }
        }
        names
    }

    fn access(&self, path: &str) -> Res<(u32, u32)> {
        crate::reconnect::access(path)
    }

    fn number(&self, disk: &fs::File) -> Res<String> {
        disk.metadata()
            .map(|m| device_number(m.rdev()))
            .map_err(|e| format!("Cannot check the disk: {e}"))
    }

    fn reach(&self, address: &str, port: u16) -> Reach {
        let found: Vec<_> = (address, port)
            .to_socket_addrs()
            .map(Iterator::collect)
            .unwrap_or_default();
        let mut result = if found.is_empty() {
            Reach::Unknown
        } else {
            Reach::Silent
        };
        for target in found {
            match TcpStream::connect_timeout(&target, Duration::from_secs(5)) {
                Ok(_) => return Reach::Answers,
                Err(e) if e.kind() == ErrorKind::ConnectionRefused => result = Reach::Refused,
                Err(_) => (),
            }
        }
        result
    }
}

/// The part of a host that mounting a destination again takes.
pub(super) struct On<'a>(pub &'a dyn Host);

impl crate::reconnect::Machine for On<'_> {
    fn mounts(&self) -> Res<String> {
        self.0
            .read("/proc/self/mountinfo")?
            .ok_or("Cannot read this server's mounts.".into())
    }

    fn unit(&self, path: &str) -> Res<Option<String>> {
        self.0.read(path)
    }

    fn systemctl(&self, verb: &str, unit: &str) -> Res<bool> {
        Ok(self.0.run("systemctl", &[verb, unit], b"", 180)?.ok())
    }

    fn known(&self, device: &str) -> Res<Option<String>> {
        self.0.read(&crate::reconnect::known_path(device))
    }

    fn plugged(&self, uuid: &str) -> bool {
        crate::reconnect::plugged(&self.0.path(crate::reconnect::KNOWN), uuid)
    }

    fn access(&self, path: &str) -> Res<(u32, u32)> {
        self.0.access(path)
    }

    fn answers(&self, address: &str, port: u16) -> bool {
        self.0.reach(address, port) == Reach::Answers
    }

    fn lock(&self) -> Res<crate::operation_lock::OperationLock> {
        fs::File::create(self.0.path(crate::reconnect::LOCK))
            .map(crate::operation_lock::OperationLock::of)
            .map_err(|e| e.to_string())
    }
}
