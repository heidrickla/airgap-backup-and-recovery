//! What a filesystem must do before Airgap keeps backups on it: hold a synced file, rename it,
//! hard link it, and refuse to replace an existing name. The engine and the Console run the same
//! test, and the failed step says which of those the storage cannot do.

use ring::rand::{SecureRandom, SystemRandom};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Step {
    /// Creating a folder, the first write of any kind.
    Create,
    Write,
    Rename,
    Link,
    /// Removing the test files again.
    Clean,
}

#[derive(Debug)]
#[allow(dead_code)] // The engine reports only the message.
pub(crate) struct Failure {
    pub step: Step,
    /// The kernel's error number, absent when the storage answered wrongly instead of failing.
    pub code: Option<i32>,
    pub message: String,
}

impl Failure {
    fn new(step: Step, error: &io::Error) -> Self {
        Self {
            step,
            code: error.raw_os_error(),
            message: error.to_string(),
        }
    }

    fn said(step: Step, message: &str) -> Self {
        Self {
            step,
            code: None,
            message: message.into(),
        }
    }
}

fn random<const N: usize>() -> Result<[u8; N], Failure> {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| Failure::said(Step::Create, "no random numbers are available"))?;
    Ok(bytes)
}

fn exercise(probe: &Path) -> Result<(), Failure> {
    let (before, after, linked) = (
        probe.join("before"),
        probe.join("after"),
        probe.join("linked"),
    );
    let expected = random::<32>()?;
    let write = |e: io::Error| Failure::new(Step::Write, &e);
    let rename = |e: io::Error| Failure::new(Step::Rename, &e);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&before)
        .map_err(write)?;
    file.write_all(&expected)
        .and_then(|()| file.sync_all())
        .map_err(write)?;
    drop(file);
    fs::rename(&before, &after).map_err(rename)?;
    File::open(probe)
        .and_then(|dir| dir.sync_all())
        .map_err(rename)?;
    let mut data = Vec::new();
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&after)
        .and_then(|file| file.take(33).read_to_end(&mut data))
        .map_err(rename)?;
    if data != expected || before.exists() {
        return Err(Failure::said(
            Step::Rename,
            "primary target failed its rename/readback probe",
        ));
    }
    fs::hard_link(&after, &linked).map_err(|e| Failure {
        message: format!(
            "primary target cannot publish a verified file without replacing an existing one: {e}"
        ),
        ..Failure::new(Step::Link, &e)
    })?;
    match fs::hard_link(&after, &linked) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(()),
        _ => Err(Failure::said(
            Step::Link,
            "primary target did not reliably refuse an existing filename",
        )),
    }
}

/// Tests the filesystem at `mount` in a private folder of its own, which it removes again.
pub(crate) fn run(mount: &Path) -> Result<(), Failure> {
    let name: String = random::<16>()?.iter().map(|b| format!("{b:02x}")).collect();
    let probe = mount.join(format!(".airgap-probe-{name}"));
    DirBuilder::new()
        .mode(0o700)
        .create(&probe)
        .map_err(|e| Failure::new(Step::Create, &e))?;
    let result = exercise(&probe);
    let cleanup = (|| {
        for file in ["before", "after", "linked"] {
            match fs::remove_file(probe.join(file)) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
                _ => (),
            }
        }
        fs::remove_dir(&probe)
    })();
    cleanup.map_err(|e| Failure {
        message: format!("could not remove the primary target test probe: {e}"),
        ..Failure::new(Step::Clean, &e)
    })?;
    result
}
