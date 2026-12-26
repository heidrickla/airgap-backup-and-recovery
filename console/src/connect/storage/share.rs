//! Network shares as backup destinations. Every failure a person can fix becomes one sentence
//! that says how. A password reaches other programs on standard input or in a root-only file.

use super::{
    Res,
    host::{Host, Reach},
    mount::{self, CREDENTIALS, Kind, Lock, Mount, Problem},
};
pub(crate) use crate::connect::Protocol;
use crate::{probe::Step, reconnect, serve::setup::system};
use serde::Serialize;
use std::{fs::DirBuilder, net::Ipv4Addr, os::unix::fs::DirBuilderExt};
use zeroize::Zeroizing;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Share {
    pub name: String,
    pub comment: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Shares {
    pub shares: Vec<Share>,
    pub warnings: Vec<String>,
}

const OLD_SMB: &str = "This server does not offer SMB 3, so Airgap uses the older SMB 2.1. The connection is signed but cannot be encrypted. Turn on SMB 3 on that server if you can.";
const OLD_NFS: &str =
    "This server does not offer this folder over NFS 4, so Airgap uses the older NFS 3.";

/// The protocol steps Airgap accepts, newest first: smbclient's name, the mount option, and
/// what to tell the person. Both sign every message. SMB 1 is never used.
const SMB_VERSIONS: [(&str, &str, Option<&str>); 2] =
    [("SMB3", "3", None), ("SMB2_10", "2.1", Some(OLD_SMB))];
const NFS_VERSIONS: [(&str, Option<&str>); 2] = [("4", None), ("3", Some(OLD_NFS))];

/// Packages this server still needs for a protocol. The plan names them before they are added.
pub(crate) fn needed(host: &dyn Host, protocol: Protocol) -> Vec<&'static str> {
    let arch = host.installed("pacman");
    let tools: &[(&str, &str)] = match protocol {
        Protocol::Smb => &[("mount.cifs", "cifs-utils"), ("smbclient", "smbclient")],
        Protocol::Nfs if arch => &[("mount.nfs", "nfs-utils")],
        Protocol::Nfs => &[("mount.nfs", "nfs-common")],
    };
    tools
        .iter()
        .filter(|(tool, _)| !host.installed(tool))
        .map(|(_, package)| *package)
        .collect()
}

/// Adds what `needed` named, without questions and without removing anything.
pub(crate) fn install(host: &dyn Host, protocol: Protocol) -> Res<()> {
    let packages = needed(host, protocol);
    if packages.is_empty() {
        return Ok(());
    }
    let list = packages.join(" and ");
    let by_hand = format!("Install {list} on this server, then try again.");
    let (program, mut args) = system::installer().ok_or(&by_hand)?;
    if program == "apt-get" {
        args.extend([
            "-y",
            "-q",
            "--no-install-recommends",
            "-o",
            "DPkg::Lock::Timeout=300",
        ]);
    } else {
        args.push("--noconfirm");
    }
    args.extend(&packages);
    let mut output = host.run(program, &args, b"", 1800)?;
    if !output.ok() && program == "apt-get" {
        // A new server may never have read its package lists.
        host.run("apt-get", &["update", "-q"], b"", 900)?;
        output = host.run(program, &args, b"", 1800)?;
    }
    if !output.ok() || !needed(host, protocol).is_empty() {
        let reason = output
            .stderr
            .lines()
            .find_map(|line| line.trim().strip_prefix("E: "))
            .map_or_else(|| output.first_line(), str::to_string);
        return Err(format!(
            "This server could not install {list}: {reason}. {by_hand}"
        ));
    }
    Ok(())
}

pub(crate) fn check_address(address: &str) -> Res<()> {
    let name = !address.is_empty()
        && address.len() <= 253
        && address.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        });
    let numeric = address.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    if !name || (numeric && address.parse::<Ipv4Addr>().is_err()) {
        return Err(
            "Type the server's name or IPv4 address, for example nas.local or 192.168.1.20.".into(),
        );
    }
    Ok(())
}

/// Finds out whether the server answers before a slower tool has to.
fn reach(host: &dyn Host, address: &str, protocol: Protocol) -> Res<()> {
    let (port, service) = match protocol {
        Protocol::Smb => (reconnect::SMB_PORT, "Windows file sharing (SMB)"),
        Protocol::Nfs => (reconnect::NFS_PORT, "NFS"),
    };
    Err(match host.reach(address, port) {
        Reach::Answers => return Ok(()),
        Reach::Unknown => format!(
            "This server cannot find {address} on the network. Check the spelling, or type the IP address instead."
        ),
        Reach::Refused => format!(
            "{address} answers, but {service} is off or blocked there. Turn it on, and allow TCP port {port} in its firewall."
        ),
        Reach::Silent => format!(
            "{address} does not answer. Check that it is switched on and that its firewall allows TCP port {port} from this server."
        ),
    })
}

pub(crate) struct Login<'a> {
    pub username: &'a str,
    pub password: &'a str,
}

impl Login<'_> {
    fn check(&self) -> Res<()> {
        let plain = |text: &str, most: usize| {
            !text.is_empty() && text.len() <= most && !text.chars().any(char::is_control)
        };
        if !plain(self.username, 256) || self.username.trim() != self.username {
            return Err("Type the user name for this share.".into());
        }
        if !plain(self.password, 512) {
            return Err("Type the password for this share.".into());
        }
        if self.password.trim() != self.password {
            return Err("This password starts or ends with a space, which the sharing tools cannot pass on. Change it on the server, then try again.".into());
        }
        Ok(())
    }

    /// The form both smbclient and mount.cifs read.
    fn file(&self) -> Zeroizing<String> {
        let (domain, user) = self
            .username
            .split_once('\\')
            .map_or((None, self.username), |(domain, user)| (Some(domain), user));
        // Reserved whole, so growing it leaves no copy of the password behind.
        let mut text = Zeroizing::new(String::with_capacity(
            self.username.len() + self.password.len() + 32,
        ));
        for (name, value) in [
            ("username=", Some(user)),
            ("password=", Some(self.password)),
            ("domain=", domain),
        ] {
            if let Some(value) = value {
                text.push_str(name);
                text.push_str(value);
                text.push('\n');
            }
        }
        text
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    /// The two sides share no protocol version.
    Version,
    Said(String),
}

/// What smbclient's status codes mean for the person.
fn smb_refusal(text: &str, address: &str, share: Option<&str>) -> Refusal {
    let has = |codes: &[&str]| codes.iter().any(|code| text.contains(code));
    let share = share.unwrap_or("the list of shares");
    if has(&[
        "INVALID_NETWORK_RESPONSE",
        "CONNECTION_DISCONNECTED",
        "CONNECTION_RESET",
        "NOT_SUPPORTED",
        "PROTOCOL_UNREACHABLE",
        "REVISION_MISMATCH",
    ]) {
        return Refusal::Version;
    }
    Refusal::Said(
        if has(&["LOGON_FAILURE", "WRONG_PASSWORD", "NO_SUCH_USER"]) {
            format!(
                "{address} did not accept this user name and password. Check both, then try again."
            )
        } else if has(&["ACCOUNT_LOCKED_OUT"]) {
            format!(
                "{address} has locked this account after too many wrong passwords. Unlock it there, then try again."
            )
        } else if has(&["PASSWORD_EXPIRED", "PASSWORD_MUST_CHANGE"]) {
            format!(
                "The password of this account has expired. Set a new one on {address}, then try again."
            )
        } else if has(&[
            "ACCOUNT_DISABLED",
            "ACCOUNT_RESTRICTION",
            "LOGON_TYPE_NOT_GRANTED",
        ]) {
            format!(
                "{address} does not let this account sign in over the network. Allow it there, or use another account."
            )
        } else if has(&["BAD_NETWORK_NAME", "OBJECT_NAME_NOT_FOUND"]) {
            format!(
                "{address} has no share named {share}. Check the name, or choose one from the list."
            )
        } else if has(&["ACCESS_DENIED"]) {
            format!(
                "This account may not open {share} on {address}. Give it read and write access there, then try again."
            )
        } else if has(&[
            "IO_TIMEOUT",
            "HOST_UNREACHABLE",
            "CONNECTION_REFUSED",
            "timed out",
        ]) {
            format!("{address} stopped answering. Check that it is switched on, then try again.")
        } else {
            let code = text
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .find(|word| word.starts_with("NT_STATUS_"))
                .unwrap_or("no reason given");
            format!(
                "{address} refused the connection ({code}). Check its sharing settings, then try again."
            )
        },
    )
}

struct Answer {
    text: String,
    version: &'static str,
    warnings: Vec<String>,
}

/// Runs smbclient with the newest protocol both sides accept.
fn smbclient(
    host: &dyn Host,
    address: &str,
    share: Option<&str>,
    login: &Login,
    args: &[&str],
) -> Res<Answer> {
    let file = login.file();
    for (least, version, warning) in SMB_VERSIONS {
        let least = format!("--option=client min protocol={least}");
        let mut all = vec![
            "--configfile=/dev/null",
            "--authentication-file=/dev/stdin",
            "--client-protection=sign",
            "--timeout=20",
            &least,
        ];
        all.extend(args);
        let output = host.run("smbclient", &all, file.as_bytes(), 60)?;
        let text = output.text();
        // Listing can fail after a sign-in that worked, and still exit cleanly.
        if output.ok() && !text.contains("NT_STATUS_") {
            return Ok(Answer {
                text: output.stdout,
                version,
                warnings: warning.map(str::to_string).into_iter().collect(),
            });
        }
        match smb_refusal(&text, address, share) {
            Refusal::Version => (),
            Refusal::Said(message) => return Err(message),
        }
    }
    Err(format!(
        "{address} only offers SMB 1, which is not safe to use. Turn on SMB 3 there, then try again."
    ))
}

/// The folders a server shares. SMB needs the login, NFS has none.
pub(crate) fn list(
    host: &dyn Host,
    address: &str,
    protocol: Protocol,
    login: Option<&Login>,
) -> Res<Shares> {
    check_address(address)?;
    install(host, protocol)?;
    reach(host, address, protocol)?;
    match protocol {
        Protocol::Smb => {
            let login = login.ok_or("Type the user name and password for this server.")?;
            login.check()?;
            let target = format!("//{address}");
            let answer = smbclient(
                host,
                address,
                None,
                login,
                &["--grepable", "--list", &target],
            )?;
            Ok(Shares {
                shares: smb_shares(&answer.text),
                warnings: answer.warnings,
            })
        }
        Protocol::Nfs => {
            let output = host.run(
                "showmount",
                &["--exports", "--no-headers", address],
                b"",
                30,
            )?;
            if !output.ok() {
                return Err(format!(
                    "{address} does not list its NFS folders. Type the folder's path as that server shares it, for example /export/backups."
                ));
            }
            Ok(Shares {
                shares: nfs_exports(&output.stdout),
                warnings: Vec::new(),
            })
        }
    }
}

fn smb_shares(text: &str) -> Vec<Share> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, '|');
            (fields.next()? == "Disk").then_some(())?;
            let name = fields.next()?;
            // Hidden shares are the server's own, such as C$ and print$.
            (!name.ends_with('$') && check_share(name).is_ok()).then(|| Share {
                name: name.into(),
                comment: fields.next().unwrap_or_default().trim().into(),
            })
        })
        .collect()
}

fn nfs_exports(text: &str) -> Vec<Share> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim_end();
            // The clients follow the path. An export for everyone may name none.
            let (path, clients) = line
                .rsplit_once(char::is_whitespace)
                .map_or((line, ""), |(path, clients)| (path.trim_end(), clients));
            check_export(path).is_ok().then(|| Share {
                name: path.into(),
                comment: format!("for {clients}"),
            })
        })
        .collect()
}

fn check_share(share: &str) -> Res<()> {
    if share.trim() != share
        || share.is_empty()
        || share.chars().count() > 80
        || share
            .chars()
            .any(|c| c.is_control() || "\\/[]:|<>+=;,*?\"".contains(c))
        || matches!(share, "." | "..")
    {
        return Err("Type the share's name only, for example Backups, without slashes.".into());
    }
    Ok(())
}

fn check_export(path: &str) -> Res<()> {
    if !path.starts_with('/')
        || path.len() > 768
        || path.trim() != path
        || path
            .chars()
            .any(|c| c.is_control() || matches!(c, '\\' | '"'))
        || path.split('/').any(|part| part == "..")
    {
        return Err(
            "Type the folder's full path as the NFS server shares it, for example /export/backups."
                .into(),
        );
    }
    Ok(())
}

pub(crate) struct UseShare<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub address: &'a str,
    pub protocol: Protocol,
    pub share: &'a str,
    /// Needed for SMB.
    pub login: Option<Login<'a>>,
    /// Destinations the registry already holds.
    pub registered: &'a [String],
}

/// Tests a share and mounts it for good. The caller registers the result and then calls
/// `mount::settle`. The second value holds warnings for the person.
pub(crate) fn use_share(
    host: &dyn Host,
    lock: &Lock,
    request: &UseShare,
) -> Res<(Mount, Vec<String>)> {
    if !mount::valid_id(request.id) {
        return Err("The destination has no valid identity.".into());
    }
    mount::check_name(request.name)?;
    check_address(request.address)?;
    let login = match request.protocol {
        Protocol::Smb => {
            check_share(request.share)?;
            let login = request
                .login
                .as_ref()
                .ok_or("Type the user name and password for this server.")?;
            login.check()?;
            Some(login)
        }
        Protocol::Nfs => {
            check_export(request.share)?;
            None
        }
    };
    if mount::recover(host, lock, request.registered)?.is_some() {
        return Err("An earlier destination is ready but not listed yet. Look at the destinations again, then retry.".into());
    }
    install(host, request.protocol)?;
    reach(host, request.address, request.protocol)?;
    let kind = match request.protocol {
        Protocol::Smb => Kind::Smb,
        Protocol::Nfs => Kind::Nfs,
    };
    let mut mount = Mount {
        id: request.id.into(),
        name: request.name.trim().into(),
        kind,
        source: match kind {
            Kind::Smb => format!("//{}/{}", request.address, request.share),
            _ => format!("{}:{}", request.address, request.share),
        },
        path: Mount::place(host, request.id, kind)?,
        options: String::new(),
    };
    if mount::table(host)?.iter().any(|entry| {
        entry.target.starts_with(crate::repository::DESTINATIONS)
            && [&mount.source, &mount::inside(&mount.source)]
                .iter()
                .any(|source| entry.source.eq_ignore_ascii_case(source))
    }) {
        return Err("This share is already one of your destinations.".into());
    }
    let connected = match login {
        Some(login) => connect_smb(host, &mut mount, request, login),
        None => connect_nfs(host, lock, &mut mount, request),
    };
    connected
        .map(|warnings| (mount, warnings))
        .map_err(
            |error| match mount::recover(host, lock, request.registered) {
                Ok(_) => error,
                Err(undo) => format!("{error} {undo}"),
            },
        )
}

fn connect_smb(
    host: &dyn Host,
    mount: &mut Mount,
    request: &UseShare,
    login: &Login,
) -> Res<Vec<String>> {
    // smbclient tells a wrong password from a missing share. The kernel does not.
    let answer = smbclient(
        host,
        request.address,
        Some(request.share),
        login,
        &[&mount.source, "--command=quit"],
    )?;
    mount.options = format!(
        // A share shows one owner and mode for everything on it, restored files too. Nobody but
        // root and the Console's own account may look inside.
        "vers={},sec=ntlmsspi,uid=0,gid={},file_mode=0640,dir_mode=0750",
        answer.version,
        crate::sys::gid_of(crate::paths::GROUP).unwrap_or(0)
    );
    mount::begin(host, mount)?;
    let file = mount.credentials().ok_or("no login file for this share")?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(host.path(CREDENTIALS))
        .map_err(|e| format!("Cannot create {CREDENTIALS}: {e}"))?;
    host.write(&file, login.file().as_bytes(), 0o600)?;
    mount::trial(host, mount, None).map_err(|problem| match problem {
        Problem::Mount(text) => smb_mount_failure(&text, request),
        other => storage_failure(other, request),
    })?;
    mount::attach(host, mount, None)?;
    Ok(answer.warnings)
}

fn connect_nfs(
    host: &dyn Host,
    lock: &Lock,
    mount: &mut Mount,
    request: &UseShare,
) -> Res<Vec<String>> {
    let top = mount.source.clone();
    let mut first = None;
    let mut hidden = true;
    for (version, warning) in NFS_VERSIONS {
        mount.options = format!("vers={version}");
        mount::begin(host, mount)?;
        let mut tried = mount::trial(host, mount, None);
        if matches!(tried, Err(Problem::Open)) {
            tried = mount::own_folder(host, mount).and_then(|()| {
                // The record has to name what is mounted.
                mount::recover(host, lock, request.registered)?;
                mount.source = mount::inside(&top);
                mount::begin(host, mount)?;
                mount::trial(host, mount, None)
            });
        }
        match tried {
            Ok(()) => {
                mount::attach(host, mount, None)?;
                return Ok(warning.map(str::to_string).into_iter().collect());
            }
            Err(Problem::Mount(text)) => {
                // Some servers name their folders differently, or not at all, in NFS 4. It also
                // calls a folder missing that this server may not use, and NFS 3 says denied.
                if first.is_none() || (hidden && text.contains("access denied")) {
                    first = Some(if mount.source == top {
                        nfs_mount_failure(&text, request)
                    } else {
                        storage_failure(Problem::Open, request)
                    });
                }
                mount::recover(host, lock, request.registered)?;
            }
            // NFS 4 sends owners by name, and names that this server does not know look the same.
            Err(Problem::Squashed) => {
                first.get_or_insert_with(|| storage_failure(Problem::Squashed, request));
                hidden = false;
                mount::recover(host, lock, request.registered)?;
            }
            Err(other) => return Err(storage_failure(other, request)),
        }
    }
    Err(first.unwrap_or_else(|| "NFS is not available.".into()))
}

fn missing_module(text: &str) -> bool {
    text.contains("unknown filesystem type") || text.contains("No such device")
}

fn smb_mount_failure(text: &str, request: &UseShare) -> String {
    let (address, share) = (request.address, request.share);
    if missing_module(text) {
        "This server's Linux kernel lacks Windows file sharing. On Ubuntu, install the linux-modules-extra package for its kernel, then try again.".into()
    } else if text.contains("error(13)") {
        format!(
            "{address} did not let this account use {share}. Give it read and write access there, then try again."
        )
    } else if text.contains("error(2)") {
        format!(
            "{address} has no share named {share}. Check the name, or choose one from the list."
        )
    } else if text.contains("error(95)") || text.contains("error(22)") {
        format!(
            "{address} does not offer signed SMB connections. Turn on SMB 3 and signing there, then try again."
        )
    } else if text.contains("error(112)")
        || text.contains("error(110)")
        || text.contains("timed out")
    {
        format!("{address} stopped answering. Check that it is switched on, then try again.")
    } else {
        format!(
            "This server could not connect to {share} on {address}. {}",
            kernel_words(text)
        )
    }
}

fn nfs_mount_failure(text: &str, request: &UseShare) -> String {
    let (address, share) = (request.address, request.share);
    if missing_module(text) {
        "This server's Linux kernel lacks NFS. Install the kernel's full module package, then try again.".into()
    } else if text.contains("access denied") || text.contains("Permission denied") {
        format!(
            "{address} has no NFS folder {share} for this server. Check the path, and add this server's address to that folder's NFS permissions, then try again."
        )
    } else if text.contains("No such file") {
        format!("{address} has no NFS folder {share}. Check the path, or choose one from the list.")
    } else if text.contains("Connection refused") || text.contains("timed out") {
        format!(
            "NFS on {address} does not answer. Turn it on there, and allow TCP ports 111 and 2049 in its firewall."
        )
    } else if text.contains("not supported") {
        format!(
            "{address} offers neither NFS 4 nor NFS 3 for {share}. Turn one of them on there, then try again."
        )
    } else {
        format!(
            "This server could not connect to {share} on {address}. {}",
            kernel_words(text)
        )
    }
}

fn kernel_words(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("It gave no reason.")
        .chars()
        .take(200)
        .collect()
}

/// The share is connected, and one of the things Airgap does on it failed.
fn storage_failure(problem: Problem, request: &UseShare) -> String {
    let (address, share) = (request.address, request.share);
    let failure = match problem {
        Problem::Probe(failure) => failure,
        Problem::Mount(text) | Problem::Other(text) => return text,
        Problem::Open => {
            return format!(
                "Others may write to the top folder of {share} on {address}, and that server does not let Airgap use a folder of its own inside it. There, make root the owner of {share} (chown root) and let nobody else write to it (chmod 755), then try again."
            );
        }
        Problem::Squashed => {
            return format!(
                "{address} gives everything that this server's root account writes to {share} to another account, so others could change files while they are restored. Turn off root squash (no_root_squash) for this server there, then try again."
            );
        }
        Problem::Taken => {
            return format!(
                "{share} on {address} already has a folder named airgap that others can change. Give that folder another name there, then try again."
            );
        }
    };
    let denied = matches!(failure.code, Some(libc::EACCES | libc::EPERM));
    match (request.protocol, failure.step) {
        _ if failure.code == Some(libc::EROFS) => {
            format!("{share} on {address} is read-only. Allow writing there, then try again.")
        }
        _ if matches!(failure.code, Some(libc::ENOSPC | libc::EDQUOT)) => {
            format!("{share} on {address} is full. Free some space there, or choose another share.")
        }
        (_, Step::Link) => format!(
            "{share} on {address} cannot make hard links, which Airgap needs to store backups safely. Choose a share on another disk or another kind of server."
        ),
        (Protocol::Nfs, _) if denied => format!(
            "{address} does not let this server's root account write to {share}. Turn off root squash (no_root_squash) for this server there, then try again."
        ),
        (Protocol::Smb, _) if denied => format!(
            "This account may read {share} on {address} but not write to it. Give it write access there, then try again."
        ),
        _ => format!(
            "Writing to {share} on {address} failed: {}. Check that server, then try again.",
            failure.message
        ),
    }
}

#[cfg(test)]
#[path = "share_tests.rs"]
mod tests;
