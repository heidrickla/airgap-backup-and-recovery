//! SSH stdin carries a single bounded request followed by a restore bundle, if any.
use super::{Consistency, CoordinatedStorage, Res, Target, collect, docker, proxmox};
use crate::{sys, workspace::Workspace};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const SSH_COMMAND: &str = "airgap-native";
const LIMIT: u64 = 8192;
const RESERVE: u64 = 1 << 30;
const TRANSFER_TIMEOUT: &str = "4h";

pub(super) struct Stage(PathBuf);
impl Stage {
    pub(super) fn new(root: &Path) -> Res<Self> {
        crate::staging::check_root(root, Workspace::rules_at(root)?.0)?;
        let mut random = [0; 12];
        SystemRandom::new()
            .fill(&mut random)
            .map_err(|_| "Cannot allocate private staging")?;
        let folder = crate::repository::checksum(&random);
        let path = root.join(crate::staging::native_folder(&folder));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|_| "Cannot create private native staging")?;
        let stage = Self(path);
        stage.require(1)?;
        Ok(stage)
    }
    pub(super) fn path(&self) -> &Path {
        &self.0
    }
    pub(super) fn require(&self, bytes: u64) -> Res<()> {
        let free = self.capacity()?;
        if bytes > free {
            let gb = |bytes: u64| bytes.div_ceil(1_000_000_000);
            Err(format!(
                "There is too little free space on the backup disk to collect this system. For a while it needs {} GB, and Airgap can use {} GB there.",
                gb(bytes),
                free / 1_000_000_000
            ))
        } else {
            Ok(())
        }
    }
    pub(super) fn capacity(&self) -> Res<u64> {
        capacity(self.path())
    }
}
impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn capacity(path: &Path) -> Res<u64> {
    let reserve = Workspace::rules_at(path)?.1.max(RESERVE);
    sys::disk_space(path)
        .map(|(_, free)| free.saturating_sub(reserve))
        .map_err(|_| "Cannot read free space on the native staging disk".into())
}

pub(super) fn new_file(path: &Path) -> Res<File> {
    OpenOptions::new()
        .write(true)
        .mode(0o600)
        .create_new(true)
        .open(path)
        .map_err(|_| "Cannot open a private native staging file".into())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Subject {
    pub instance: Option<String>,
    pub object: String,
    pub identity: String,
    pub node: Option<String>,
}

impl Subject {
    pub fn new(target: &Target, node: Option<String>) -> Self {
        Self {
            instance: target.instance.clone(),
            object: target.object.clone(),
            identity: target.identity.clone(),
            node,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Operation {
    /// Which node and installation this is. Changes nothing.
    Identify {},
    /// Takes off what connecting this installation put there. `account` includes what the
    /// whole cluster shares: Airgap's user, its role and the line for its key.
    Retire {
        account: bool,
    },
    Check {
        subject: Subject,
    },
    Capture {
        subject: Subject,
    },
    CaptureStopped {
        subject: Subject,
        owner: String,
    },
    Replica {
        subject: Subject,
        bridge: String,
        storage: String,
        command: proxmox::replica::Command,
    },
    CheckStorage {
        subject: Subject,
    },
    CaptureStorage {
        subject: Subject,
    },
    Restore {
        subject: Subject,
        destination: String,
        storage: Option<String>,
        bytes: u64,
    },
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Reply {
    Ready,
    Identity {
        node: String,
        instance: String,
    },
    Retired {
        left: Vec<String>,
    },
    Replica {
        guest: Option<proxmox::replica::State>,
    },
    ReplicaImportChecked,
    ReplicaRejected {
        message: String,
    },
    StorageCaptured {
        consistency: Consistency,
        storage: CoordinatedStorage,
    },
    Restored {
        identity: String,
    },
    StorageRefused {
        message: String,
    },
}

fn copy_exact(input: &mut dyn Read, output: &mut dyn Write, bytes: u64) -> Res<()> {
    if bytes == 0 {
        return Err("Native workload bundle is empty".into());
    }
    let written = io::copy(&mut input.take(bytes), output)
        .map_err(|_| "Native workload transfer could not be written")?;
    if written != bytes {
        return Err("Native workload transfer ended early".into());
    }
    Ok(())
}

pub(super) fn no_extra(input: &mut dyn Read) -> Res<()> {
    let mut extra = [0; 1];
    if input
        .read(&mut extra)
        .map_err(|_| "Cannot read native request")?
        == 0
    {
        Ok(())
    } else {
        Err("Native request contained extraneous data".into())
    }
}

fn line<T: serde::de::DeserializeOwned>(reader: &mut dyn BufRead) -> Res<T> {
    let mut bytes = vec![];
    reader
        .take(LIMIT)
        .read_until(b'\n', &mut bytes)
        .map_err(|_| "Cannot read native message")?;
    if bytes.last() != Some(&b'\n') {
        return Err("Incomplete native request or reply".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| "Invalid native request or reply".into())
}

pub(super) fn check(alias: &str, subject: Subject) -> Res<()> {
    match call(alias, Operation::Check { subject }, None, None)? {
        Some(Reply::Ready) => Ok(()),
        _ => Err("Native access check did not confirm readiness".into()),
    }
}

pub(super) fn identify(alias: &str) -> Res<(String, String)> {
    match call(alias, Operation::Identify {}, None, None)? {
        Some(Reply::Identity { node, instance }) => Ok((node, instance)),
        _ => Err("The Proxmox node did not say which one it is.".into()),
    }
}

/// Returns what the node could not take off.
pub(super) fn retire(alias: &str, account: bool) -> Res<Vec<String>> {
    match call(alias, Operation::Retire { account }, None, None)? {
        Some(Reply::Retired { left })
            if left.len() <= 8
                && left
                    .iter()
                    .all(|l| l.len() <= 200 && !l.chars().any(char::is_control)) =>
        {
            Ok(left)
        }
        _ => Err("The Proxmox node did not confirm the removal.".into()),
    }
}

pub(super) fn capture(alias: &str, subject: Subject, bundle: &Path) -> Res<()> {
    call(alias, Operation::Capture { subject }, None, Some(bundle)).map(|_| ())
}

pub(super) fn capture_stopped(
    alias: &str,
    subject: Subject,
    owner: &str,
    bundle: &Path,
) -> Res<()> {
    call(
        alias,
        Operation::CaptureStopped {
            subject,
            owner: owner.into(),
        },
        None,
        Some(bundle),
    )
    .map(|_| ())
}

pub(super) fn check_storage(alias: &str, subject: Subject) -> Res<()> {
    match call(alias, Operation::CheckStorage { subject }, None, None)? {
        Some(Reply::Ready) => Ok(()),
        Some(Reply::StorageRefused { message }) => Err(storage_error(message)),
        _ => Err("Coordinated storage access did not confirm readiness".into()),
    }
}

pub(super) fn capture_storage(
    alias: &str,
    subject: Subject,
    bundle: &Path,
) -> Res<(Consistency, CoordinatedStorage)> {
    match call(
        alias,
        Operation::CaptureStorage { subject },
        None,
        Some(bundle),
    )? {
        Some(Reply::StorageCaptured {
            consistency,
            storage,
        }) if matches!(consistency, Consistency::PoweredOff | Consistency::Quiesced)
            && storage.valid() =>
        {
            Ok((consistency, storage))
        }
        Some(Reply::StorageRefused { message }) => Err(storage_error(message)),
        _ => Err("The receiver did not confirm all coordinated disks and guest consistency".into()),
    }
}

fn storage_error(message: String) -> String {
    if !message.is_empty() && message.len() <= 512 && !message.chars().any(char::is_control) {
        message
    } else {
        "The receiver refused the coordinated storage request".into()
    }
}

pub(super) fn write_reply(mut output: impl Write, reply: &Reply) -> Res<()> {
    serde_json::to_writer(&mut output, reply).map_err(|_| "Cannot write native reply")?;
    writeln!(output).map_err(|_| "Cannot finish native reply".into())
}

pub(super) fn restore(
    alias: &str,
    subject: Subject,
    bundle: &Path,
    destination: &str,
    storage: Option<String>,
) -> Res<String> {
    let file = File::open(bundle).map_err(|_| "Cannot open verified native bundle")?;
    let bytes = file
        .metadata()
        .map_err(|_| "Cannot measure verified native bundle")?
        .len();
    let op = Operation::Restore {
        subject,
        destination: destination.into(),
        storage,
        bytes,
    };
    match call(alias, op, Some(file), None)? {
        Some(Reply::Restored { identity }) => Ok(identity),
        _ => Err("Native restore did not confirm a stopped copy".into()),
    }
}

pub(super) fn replica(
    alias: &str,
    subject: Subject,
    settings: &super::Settings,
    command: proxmox::replica::Command,
    bundle: Option<&Path>,
) -> Res<Option<proxmox::replica::State>> {
    let check_import = matches!(command, proxmox::replica::Command::CheckImport { .. });
    let upload = bundle
        .map(File::open)
        .transpose()
        .map_err(|_| "Cannot open the verified replica bundle")?;
    let bridge = settings
        .replica_bridge
        .clone()
        .ok_or("Missing Proxmox replica bridge")?;
    let storage = settings
        .restore_storage
        .clone()
        .ok_or("Missing Proxmox replica storage")?;
    let reply = call(
        alias,
        Operation::Replica {
            subject,
            bridge,
            storage,
            command,
        },
        upload,
        None,
    )
    .map_err(|error| {
        if check_import {
            format!("{error} Confirm the recovery node runs the current Airgap Console helper.")
        } else {
            error
        }
    })?;
    replica_receipt(reply, check_import)
}

fn replica_receipt(
    reply: Option<Reply>,
    check_import: bool,
) -> Res<Option<proxmox::replica::State>> {
    match reply {
        Some(Reply::ReplicaImportChecked) if check_import => Ok(None),
        Some(Reply::Replica { guest }) if !check_import => Ok(guest),
        Some(Reply::ReplicaRejected { message }) => Err(message),
        _ if check_import => Err("The Proxmox node did not confirm the archive check. Install the current Airgap Console helper on the recovery node.".into()),
        _ => Err("The Proxmox site did not return a replica receipt".into()),
    }
}

fn call(
    alias: &str,
    op: Operation,
    upload: Option<File>,
    download: Option<&Path>,
) -> Res<Option<Reply>> {
    let timeout = if matches!(
        op,
        Operation::CheckStorage { .. } | Operation::Retire { .. }
    ) {
        "2m"
    } else if matches!(op, Operation::Check { .. } | Operation::Identify {}) {
        "30s"
    } else {
        TRANSFER_TIMEOUT
    };
    let command = collect::ssh_command(alias, timeout, SSH_COMMAND)?;
    exchange(command, op, upload, download)
}

fn exchange(
    mut command: Command,
    op: Operation,
    upload: Option<File>,
    download: Option<&Path>,
) -> Res<Option<Reply>> {
    let header = serde_json::to_vec(&op).map_err(|_| "Invalid native request")?;
    if header.len() as u64 + 1 > LIMIT {
        return Err("Native request is too large".into());
    }
    let file = download
        .map(|path| -> Res<_> {
            let limit = capacity(path.parent().ok_or("Missing native stage")?)?;
            if limit == 0 {
                return Err("The native staging disk has reached its reserve".into());
            }
            Ok((new_file(path)?, limit))
        })
        .transpose()?;
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "Cannot start the native provider connection")?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let has_prefix = matches!(op, Operation::CaptureStorage { .. });
    let result = std::thread::scope(|scope| {
        let writer = scope.spawn(move || -> io::Result<()> {
            stdin.write_all(&header)?;
            stdin.write_all(b"\n")?;
            if let Some(mut file) = upload {
                io::copy(&mut file, &mut stdin)?;
            }
            Ok(())
        });
        let result = if let Some((mut file, limit)) = file {
            let mut reader = BufReader::new(stdout);
            (|| {
                let reply = if has_prefix {
                    Some(line(&mut reader)?)
                } else {
                    None
                };
                if matches!(reply, Some(Reply::StorageRefused { .. })) {
                    return no_extra(&mut reader).map(|()| reply);
                }
                let bytes = io::copy(&mut reader.take(limit.saturating_add(1)), &mut file)
                    .map_err(|_| "Cannot write native provider bundle")?;
                if bytes == 0 || bytes > limit {
                    return Err("Native bundle is empty or exceeded available staging space".into());
                }
                file.sync_all().map_err(|_| "Cannot sync native bundle")?;
                Ok(reply)
            })()
        } else {
            let mut reader = BufReader::new(stdout);
            line(&mut reader).and_then(|reply| no_extra(&mut reader).map(|_| Some(reply)))
        };
        let written = writer.join().is_ok_and(|r| r.is_ok());
        (result, written)
    });
    let successful = child.wait().is_ok_and(|status| status.success());
    if !successful || !result.1 {
        return Err(if matches!(op, Operation::Restore { .. }) {
            "Native restore was not confirmed. Check the destination for a stopped partial copy before retrying.".into()
        } else {
            "The native provider refused or did not complete the request. Check the workload state, configured access and provider log.".into()
        });
    }
    result.0
}

pub(super) fn receive(provider: &str, spool: &Path, extra: &[String]) -> Res<()> {
    // SAFETY: geteuid reads the caller's effective uid.
    if unsafe { libc::geteuid() } != 0
        || std::env::var("SSH_ORIGINAL_COMMAND").as_deref() != Ok(SSH_COMMAND)
    {
        return Err("The request requires the restricted native SSH key".into());
    }
    crate::staging::check_root(spool, 0o077)?;
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let op = line(&mut input)?;
    // The first of these changes nothing here, and the second removes the spool.
    let _working = (!matches!(op, Operation::Identify {} | Operation::Retire { .. }))
        .then(|| crate::staging::enter_spool(spool))
        .transpose()?;
    let storage = matches!(
        op,
        Operation::CheckStorage { .. } | Operation::CaptureStorage { .. }
    );
    let response = match provider {
        "proxmox" => proxmox::receive(spool, extra, op, &mut input),
        "docker" if extra.len() == 1 => docker::receive(spool, &extra[0], op, &mut input),
        _ => Err("Invalid configured native provider".into()),
    };
    let reply = match response {
        Err(message) if storage => Some(Reply::StorageRefused {
            message: storage_error(message),
        }),
        other => other?,
    };
    if let Some(reply) = reply {
        write_reply(io::stdout().lock(), &reply)?;
    }
    Ok(())
}

pub(super) fn accept_bundle(
    stage: &Stage,
    path: &Path,
    bytes: u64,
    input: &mut dyn Read,
) -> Res<()> {
    stage.require(bytes)?;
    let mut bundle = new_file(path)?;
    copy_exact(input, &mut bundle, bytes)?;
    no_extra(input)?;
    bundle
        .sync_all()
        .map_err(|_| "Cannot sync native restore bundle".into())
}

pub(super) fn provider_command(program: &str, timeout: &str) -> Command {
    let mut command = crate::sys::isolated_cmd("/usr/bin/timeout");
    command
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("HOME", "/")
        .args(["--kill-after=10s", timeout, program])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

pub(super) fn text(command: &mut Command, limit: u64) -> Res<Vec<u8>> {
    let mut child = command
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| "Cannot start a native provider command")?;
    let mut bytes = vec![];
    let stdout = child.stdout.take().expect("piped stdout");
    let read = stdout.take(limit.saturating_add(1)).read_to_end(&mut bytes);
    if !child.wait().is_ok_and(|s| s.success()) || read.is_err() || bytes.len() as u64 > limit {
        return Err("Native provider command failed or returned an incomplete response".into());
    }
    Ok(bytes)
}

pub(super) fn run(command: &mut Command) -> Res<()> {
    if command.status().is_ok_and(|status| status.success()) {
        Ok(())
    } else {
        Err("Native provider command failed".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_boundaries_refuse_short_and_trailing_restore_payloads() {
        let mut short = io::Cursor::new(b"[partial".to_vec());
        assert!(line::<Operation>(&mut short).is_err());
        assert!(copy_exact(&mut &b"ab"[..], &mut Vec::new(), 3).is_err());
        let mut with_tail = &b"abcd"[..];
        let mut bytes = vec![];
        copy_exact(&mut with_tail, &mut bytes, 3).unwrap();
        assert_eq!(bytes, b"abc");
        assert!(no_extra(&mut with_tail).is_err());
    }

    fn subject() -> Subject {
        Subject {
            instance: Some("test-cluster".into()),
            object: "qemu:310".into(),
            identity: "w5qczgiem26qnwzwsoil".into(),
            node: Some("pve-1".into()),
        }
    }

    #[test]
    fn replica_transfer_pins_site_and_checks_binary_bundle_and_typed_receipt() -> Res<()> {
        let stage = crate::testdir::TempDir::new("replica-wire");
        let path = stage.join("vma.zst");
        let payload = b"\x28\xb5\x2f\xfd\0guest-config\xffdisk-data";
        fs::write(&path, payload).unwrap();
        let mut process = Command::new("/bin/sh");
        process.args([
            "-c",
            r#"read -r header && case "$header" in
              *'"bridge":"vmbr7","storage":"fast","command":{"action":"import","owner":"20261214T030000-aaaaaa","bytes":27}'*) ;;
              *) exit 42;;
            esac
            cmp - "$1" && printf '%s\n' '{"status":"replica","guest":{"identity":"bbbbbbbbbbbbbbbbbbbb","running":false,"fenced":false,"isolated":true}}'"#,
            "fixture",
        ]).arg(&path);
        let command = proxmox::replica::Command::Import {
            owner: "20261214T030000-aaaaaa".into(),
            bytes: payload.len() as u64,
        };
        assert_eq!(
            exchange(
                process,
                Operation::Replica {
                    subject: subject(),
                    bridge: "vmbr7".into(),
                    storage: "fast".into(),
                    command,
                },
                Some(File::open(path).unwrap()),
                None
            )?,
            Some(Reply::Replica {
                guest: Some(proxmox::replica::State {
                    identity: "bbbbbbbbbbbbbbbbbbbb".into(),
                    running: false,
                    fenced: false,
                    isolated: true,
                }),
            })
        );
        Ok(())
    }

    #[test]
    fn cleanroom_proxmox_dry_run_has_a_distinct_read_only_bundle_check() -> Res<()> {
        let stage = crate::testdir::TempDir::new("cleanroom-import-wire");
        let path = stage.join("historical.vma.zst");
        let payload = b"fixture VMA";
        fs::write(&path, payload).unwrap();
        let command = serde_json::from_value::<proxmox::replica::Command>(serde_json::json!({
            "action": "check_import",
            "owner": "20261214T030000-aaaaaa",
            "bytes": payload.len(),
        }))
        .map_err(|e| format!("Dry run cannot request the historical archive check: {e}"))?;
        let mut process = Command::new("/bin/sh");
        process.args([
            "-c",
            r#"read -r header && case "$header" in
               *'"bridge":"vmbr7","storage":"fast","command":{"action":"check_import","owner":"20261214T030000-aaaaaa","bytes":11}'*) ;;
               *) exit 42;;
             esac
             cmp - "$1" && printf '%s\n' '{"status":"replica_import_checked"}'"#,
            "fixture",
        ]).arg(&path);
        let receipt = exchange(
            process,
            Operation::Replica {
                subject: subject(),
                bridge: "vmbr7".into(),
                storage: "fast".into(),
                command,
            },
            Some(File::open(path).unwrap()),
            None,
        )?;
        assert_eq!(receipt, Some(Reply::ReplicaImportChecked));
        assert!(replica_receipt(receipt, true)?.is_none());
        assert!(replica_receipt(Some(Reply::Replica { guest: None }), true).is_err());
        assert!(replica_receipt(Some(Reply::ReplicaImportChecked), false).is_err());
        let rejected = "The recovery point contains autostart or external cloud-init configuration";
        assert_eq!(
            replica_receipt(
                Some(Reply::ReplicaRejected {
                    message: rejected.into()
                }),
                true
            ),
            Err(rejected.into())
        );
        Ok(())
    }

    #[test]
    fn coordinated_capture_requires_a_valid_receipt_and_binary_bundle() -> Res<()> {
        let stage = crate::testdir::TempDir::new("coordinated-ssh");
        let message = r#"{"status":"storage_captured","consistency":"quiesced","storage":{"disks":2,"drivers":["ceph-rbd","lvm-thin"]}}"#;
        let refusal = r#"{"status":"storage_refused","message":"Unsupported VM disk layout"}"#;
        let responses = [
            (message, r"cfg\000disk", "0", true),
            (message, "", "0", false),
            (message, "partial", "1", false),
            (refusal, "unexpected", "0", false),
            (refusal, "", "0", true),
        ];
        for (index, (reply, body, code, success)) in responses.into_iter().enumerate() {
            let path = stage.join(index.to_string());
            let mut command = Command::new("/bin/sh");
            command.args([
                "-c",
                r#"read -r header && printf "%s\n" "$1" && printf "%b" "$2"; exit "$3""#,
                "fixture",
                reply,
                body,
                code,
            ]);
            let response = exchange(
                command,
                Operation::CaptureStorage { subject: subject() },
                None,
                Some(&path),
            );
            assert_eq!(response.is_ok(), success, "{index}");
            if index == 0 {
                assert!(
                    matches!(response?, Some(Reply::StorageCaptured { consistency: Consistency::Quiesced, storage }) if storage.valid())
                );
                assert_eq!(fs::read(path).unwrap(), b"cfg\0disk");
            } else if index == 4 {
                assert!(
                    matches!(response?, Some(Reply::StorageRefused { message }) if message == "Unsupported VM disk layout")
                );
            }
        }
        Ok(())
    }

    #[test]
    fn ssh_transport_requires_provider_success_and_preserves_binary_payloads() -> Res<()> {
        let stage = crate::testdir::TempDir::new("native-ssh");
        let path = stage.join("bundle");
        let mut capture = Command::new("/bin/sh");
        capture.args([
            "-c",
            "read -r header && printf 'vma\\000guest-config\\377data'",
        ]);
        exchange(
            capture,
            Operation::Capture { subject: subject() },
            None,
            Some(&path),
        )?;
        let payload = b"vma\0guest-config\xffdata";
        assert_eq!(fs::read(&path).unwrap(), payload);

        let mut restore = Command::new("/bin/sh");
        restore.args(["-c", r#"read -r header && cmp - "$1" && printf '%s\n' '{"status":"restored","identity":"different-guest"}'"#, "fixture"]).arg(&path);
        let backup = File::open(&path).unwrap();
        let operation = Operation::Restore {
            subject: subject(),
            destination: "311".into(),
            storage: Some("local".into()),
            bytes: payload.len() as u64,
        };
        assert_eq!(
            exchange(restore, operation, Some(backup), None)?,
            Some(Reply::Restored {
                identity: "different-guest".into()
            })
        );

        let mut truncated = Command::new("/bin/sh");
        truncated.args(["-c", "read -r header && printf 'partial' && exit 1"]);
        assert!(
            exchange(
                truncated,
                Operation::Capture { subject: subject() },
                None,
                Some(&stage.join("truncated"))
            )
            .is_err()
        );
        Ok(())
    }
}
