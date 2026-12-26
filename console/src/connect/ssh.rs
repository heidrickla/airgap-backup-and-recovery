//! One SSH connection to a system that a person is connecting, signed in with the login they
//! typed, to run scripts as root there. The host key is checked before anything signs in.
use super::{
    askpass::{self, Askpass},
    secret::Secret,
    source,
};
use crate::{sources::collect, sys};
use std::{
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
    process::{ExitStatus, Stdio},
};
use zeroize::Zeroizing;

type Res<T> = Result<T, String>;

/// The account Airgap makes on a server.
pub(super) const ACCOUNT: &str = "airgap-backup";

pub(super) const NO_CLIENT: &str = "This backup server lacks the program it signs in to other servers with. Run `sudo airgap-console setup` on it once more, which adds it, then try again.";

/// The login a person typed. It lives as long as the operation that uses it.
pub(super) struct Login<'a> {
    /// A name or address, with `:port` if it is not 22.
    pub address: &'a str,
    pub user: &'a str,
    pub auth: Auth<'a>,
}

pub(super) enum Auth<'a> {
    Password(&'a Secret),
    Key {
        file: &'a Path,
        /// What sudo asks for, unless the server lets this user run it without a password.
        sudo: Option<&'a Secret>,
    },
}

impl Login<'_> {
    fn sudo(&self) -> Option<&Secret> {
        match &self.auth {
            Auth::Password(secret) => Some(secret),
            Auth::Key { sudo, .. } => *sudo,
        }
    }
}

fn host_port(address: &str) -> Res<(String, u16)> {
    if !crate::sources::address_ok(address) {
        return Err("Enter a name or IP address, without https:// or a folder.".into());
    }
    let (host, port) = match address.strip_prefix('[').and_then(|a| a.split_once(']')) {
        Some((ip, rest)) => (ip, rest.strip_prefix(':')),
        None => match address.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (address, None),
        },
    };
    let port = port
        .map_or(Ok(22), str::parse)
        .map_err(|_| "Check the port")?;
    Ok((host.into(), port))
}

/// How a server proves which machine it is.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct HostKey {
    /// `SHA256:` and 43 characters, as every SSH program shows it.
    pub fingerprint: String,
    /// What the server's SSH calls itself.
    pub banner: String,
    kind: String,
    blob: String,
}

/// Asks a server for its best key. This needs no login. It connects as few times as it can:
/// current SSH servers shut out an address that keeps connecting without signing in.
pub(super) fn host_key(address: &str) -> Res<HostKey> {
    let (host, port) = host_port(address)?;
    for (wanted, kinds) in [
        ("ed25519", &["ssh-ed25519"][..]),
        (
            "ecdsa",
            &[
                "ecdsa-sha2-nistp256",
                "ecdsa-sha2-nistp384",
                "ecdsa-sha2-nistp521",
            ],
        ),
        ("rsa", &["ssh-rsa"]),
    ] {
        let output = collect::tool("ssh-keyscan", "25s")?
            .args([
                "-T",
                "8",
                "-t",
                wanted,
                "-p",
                &port.to_string(),
                "--",
                &host,
            ])
            .stdin(Stdio::null())
            .output()
            .map_err(|_| "Cannot start ssh-keyscan on this backup server")?;
        // What `timeout` answers for a program that is not there.
        if output.status.code() == Some(127) {
            return Err(NO_CLIENT.into());
        }
        let answer = String::from_utf8_lossy(&output.stdout);
        let banner = answer
            .lines()
            .chain(std::str::from_utf8(&output.stderr).unwrap_or("").lines())
            .find_map(|l| Some(l.strip_prefix('#')?.split_once(" SSH-")?.1))
            .unwrap_or("");
        for line in answer.lines() {
            let fields: Vec<_> = line.split(' ').collect();
            if let [_, kind, blob] = fields[..]
                && kinds.contains(&kind)
                && blob
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
            {
                return Ok(HostKey {
                    fingerprint: fingerprint(kind, blob)?,
                    banner: banner.into(),
                    kind: kind.into(),
                    blob: blob.into(),
                });
            }
        }
        // Only a server that answered and lacks this kind of key is worth another question.
        if let Some(why) = source::ssh_sentence(&String::from_utf8_lossy(&output.stderr)) {
            return Err(why);
        }
    }
    Err("Nothing answers SSH at that address. Check the address, that the server is on, and that its SSH service runs.".into())
}

fn fingerprint(kind: &str, blob: &str) -> Res<String> {
    let line = format!("{kind} {blob}\n");
    let answer = sys::output_with_stdin(
        sys::cmd("ssh-keygen")?.args(["-l", "-E", "sha256", "-f", "-"]),
        line.as_bytes(),
    )?;
    answer
        .split_whitespace()
        .find(|word| word.starts_with("SHA256:"))
        .map(str::to_owned)
        .ok_or_else(|| "The server sent a key that cannot be read".into())
}

/// The key of a server that answered with the fingerprint a person accepted. Nothing signs in
/// without one.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Accepted(HostKey);

/// Asks the server for its key again and refuses any other than the accepted one.
pub(super) fn accepted(address: &str, fingerprint: &str) -> Res<Accepted> {
    host_key(address)?.accept(fingerprint)
}

impl HostKey {
    fn accept(self, fingerprint: &str) -> Res<Accepted> {
        if self.fingerprint == fingerprint {
            Ok(Accepted(self))
        } else {
            Err("The server that answers now is not the one you accepted. Look for it again and compare its fingerprint before you go on.".into())
        }
    }
}

pub(super) fn private_dir(path: &Path) -> Res<()> {
    fs::DirBuilder::new()
        .mode(0o700)
        .create(path)
        .map_err(|e| format!("Cannot make {}: {e}", path.display()))
}

pub(super) fn private_file(path: &Path, body: &str) -> Res<()> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut f| f.write_all(body.as_bytes()).and_then(|()| f.sync_all()))
        .map_err(|e| format!("Cannot write {}: {e}", path.display()))
}

/// ssh's settings for one server: this key, this host key and no others.
pub(super) fn config(
    folder: &Path,
    alias: &str,
    address: &str,
    user: &str,
    Accepted(key): &Accepted,
    extra: &str,
) -> Res<String> {
    let (host, port) = host_port(address)?;
    let user = format!("\"{user}\"");
    let kinds = if key.kind == "ssh-rsa" {
        "rsa-sha2-512,rsa-sha2-256"
    } else {
        &key.kind
    };
    let folder = folder.display();
    Ok(format!(
        "Host {alias}\n  HostName {host}\n  Port {port}\n  User {user}\n  HostKeyAlias {alias}\n  \
         HostKeyAlgorithms {kinds}\n  UserKnownHostsFile {folder}/known_hosts\n  GlobalKnownHostsFile /dev/null\n  \
         StrictHostKeyChecking yes\n  UpdateHostKeys no\n  IdentityAgent none\n  AddKeysToAgent no\n  \
         ForwardAgent no\n  ClearAllForwardings yes\n  LogLevel ERROR\n{extra}"
    ))
}

pub(super) fn known_host(alias: &str, Accepted(key): &Accepted) -> String {
    format!("{alias} {} {}\n", key.kind, key.blob)
}

fn working_folder() -> Res<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix("airgap-ssh-")
        .tempdir()
        .map_err(|_| "Cannot make a working folder on this backup server".into())
}

struct Said {
    status: ExitStatus,
    out: String,
    errors: String,
}

/// One signed-in SSH connection that every step shares, so the server sees one sign-in.
pub(super) struct Session {
    folder: tempfile::TempDir,
    root: Root,
}

/// How commands become root on the server.
enum Root {
    Already,
    Sudo,
    SudoPassword(Zeroizing<String>),
}

const ALIAS: &str = "server";

impl Session {
    pub(super) fn open(login: &Login, key: &Accepted) -> Res<Self> {
        if login.user.is_empty()
            || login.user.len() > 128
            || login.user.starts_with('-')
            || login
                .user
                .chars()
                .any(|c| c.is_control() || c == '"' || c == '\\')
        {
            return Err("Enter the user name.".into());
        }
        let folder = working_folder()?;
        let path = folder.path();
        let mut extra = format!("  ControlPath {}/s\n", path.display());
        if let Auth::Key { file, .. } = &login.auth {
            extra += &format!(
                "  IdentityFile \"{}\"\n  IdentitiesOnly yes\n  PreferredAuthentications publickey\n  BatchMode yes\n",
                file.display()
            );
        }
        private_file(&path.join("known_hosts"), &known_host(ALIAS, key))?;
        private_file(
            &path.join("config"),
            &config(path, ALIAS, login.address, login.user, key, &extra)?,
        )?;
        // The connection stays open in the background and keeps whatever it was started with,
        // so its messages go to a file: a pipe would never end.
        let messages = path.join("messages");
        private_file(&messages, "")?;
        let errors = fs::OpenOptions::new()
            .append(true)
            .open(&messages)
            .map_err(|e| e.to_string())?;
        let mut ssh = collect::tool("ssh", "60s")?;
        // Lives until ssh has signed in, and answers one time.
        let askpass = match &login.auth {
            Auth::Password(secret) => Some(Askpass::start(secret)?),
            Auth::Key { .. } => None,
        };
        if let Some(askpass) = &askpass {
            askpass.apply(&mut ssh);
        }
        ssh.arg("-F")
            .arg(path.join("config"))
            .args(askpass.iter().flat_map(|_| askpass::OPTIONS))
            .args([
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ControlMaster=yes",
                "-o",
                "ControlPersist=300",
                "-f",
                "-N",
                ALIAS,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(errors);
        let status = ssh
            .status()
            .map_err(|_| "Cannot start ssh on this backup server")?;
        if !status.success() {
            let errors = fs::read_to_string(&messages).unwrap_or_default();
            return Err(refused(login, &errors, status));
        }
        let mut session = Self {
            folder,
            root: Root::Already,
        };
        session.root = session.become_root(login)?;
        Ok(session)
    }

    fn run(&self, command: &str, input: &[u8], timeout: &str) -> Res<Said> {
        let mut child = collect::tool("ssh", timeout)?
            .arg("-F")
            .arg(self.folder.path().join("config"))
            .args(["-o", "ControlMaster=no", "-T", ALIAS, command])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| "Cannot start ssh on this backup server")?;
        let mut stdin = child.stdin.take().expect("piped");
        let stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");
        let (out, errors) = std::thread::scope(|scope| {
            scope.spawn(move || {
                let _ = stdin.write_all(input);
            });
            let errors = scope.spawn(move || source::limited(stderr));
            (source::limited(stdout), errors.join().unwrap_or_default())
        });
        let status = child.wait().map_err(|_| "Cannot wait for ssh")?;
        Ok(Said {
            status,
            out,
            errors,
        })
    }

    fn become_root(&self, login: &Login) -> Res<Root> {
        let said = self.run(
            "sh -c 'id -u; command -v sudo >/dev/null 2>&1 && echo sudo; sudo -k -n true >/dev/null 2>&1 && echo free'",
            b"",
            "60s",
        )?;
        let has = |word: &str| said.out.lines().any(|l| l == word);
        if has("0") {
            return Ok(Root::Already);
        }
        if !said
            .out
            .lines()
            .any(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit()))
        {
            return Err(format!(
                "{} can sign in but cannot run commands on this server. Use another user, or root.",
                login.user
            ));
        }
        if !has("sudo") {
            return Err(format!(
                "{} is not an administrator of this server, and sudo is not installed on it. Use the root login instead.",
                login.user
            ));
        }
        if has("free") {
            return Ok(Root::Sudo);
        }
        let Some(password) = login.sudo() else {
            return Err(format!(
                "{} needs a password to become administrator with sudo. Enter that password as well.",
                login.user
            ));
        };
        // Tried alone first: after a wrong password sudo would take the next lines for more
        // guesses, and the server might lock the account.
        let said = self.run(SUDO_TRY, line(password.expose()).as_bytes(), "60s")?;
        if said.status.success() {
            return Ok(Root::SudoPassword(Zeroizing::new(password.expose().into())));
        }
        let e = said.errors.to_lowercase();
        Err(
            if [
                "not in the sudoers",
                "may not run sudo",
                "is not allowed to",
                "i can't do that",
                "i'm afraid",
            ]
            .iter()
            .any(|t| e.contains(t))
            {
                format!(
                    "{} may not use sudo on this server, so Airgap cannot read all of its files. Use an administrator's login, or root.",
                    login.user
                )
            } else if e.contains("tty") {
                "This server lets sudo run only from a terminal. Use the root login instead.".into()
            } else {
                format!(
                    "sudo on this server did not accept that password for {}. If it asks for a different one, use the root login instead.",
                    login.user
                )
            },
        )
    }

    /// Runs a script as root and returns what it reported, or why it could not finish.
    pub(super) fn as_root(&self, script: &str, timeout: &str) -> Res<Vec<String>> {
        let (command, input) = match &self.root {
            Root::Already => ("sh -s".to_owned(), Zeroizing::new(script.to_owned())),
            Root::Sudo => (
                "sudo -n sh -s".to_owned(),
                Zeroizing::new(script.to_owned()),
            ),
            Root::SudoPassword(password) => {
                let mut input = line(password);
                input.push_str(script);
                (SUDO_RUN.to_owned(), input)
            }
        };
        let said = self.run(&command, input.as_bytes(), timeout)?;
        let lines: Vec<String> = said.out.lines().map(str::to_owned).collect();
        // The last one: a script that could not take its changes back says so after the reason.
        let mut latest = lines.iter().rev();
        if let Some(code) = latest.find_map(|l| l.strip_prefix("@error\t")) {
            let why = lines.iter().find_map(|l| l.strip_prefix("@why\t"));
            let why = why.map_or(String::new(), |w| {
                let w: String = w.chars().filter(|c| !c.is_control()).take(300).collect();
                format!(" It said: {w}")
            });
            return Err(step_failed(code) + &why);
        }
        if !said.status.success() || lines.last().map(String::as_str) != Some("@ok") {
            return Err(source::failure(said.status, &said.errors));
        }
        Ok(lines)
    }

    /// Sends a file to a new private folder of the signed-in user and returns its path there.
    pub(super) fn upload(&self, file: &Path) -> Res<String> {
        let bytes = fs::read(file).map_err(|e| format!("Cannot read {}: {e}", file.display()))?;
        let said = self.run(
            "sh -c 'umask 077; d=$(mktemp -d /tmp/airgap-push.XXXXXX) && cat >\"$d/file\" && echo \"$d/file\"'",
            &bytes,
            "30m",
        )?;
        let path = said.out.trim();
        let plain = path.starts_with("/tmp/airgap-push.")
            && path
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/.-".contains(&b));
        if said.status.success() && plain {
            Ok(path.to_owned())
        } else if said.errors.contains("No space left") {
            Err(step_failed("no-work-space"))
        } else {
            Err(source::failure(said.status, &said.errors))
        }
    }
}

impl Session {
    /// Removes an upload that no script took.
    pub(super) fn discard(&self, path: &str) {
        if let Some((folder, "file")) = path.rsplit_once('/') {
            let _ = self.run(&format!("rm -rf {folder}"), b"", "60s");
        }
    }
}

const SUDO_TRY: &str = "env LC_ALL=C sudo -k -S -p '' true";
const SUDO_RUN: &str = "env LC_ALL=C sudo -k -S -p '' sh -s";

fn line(password: &str) -> Zeroizing<String> {
    // Sized once, so that growing leaves no copy of the password behind.
    let mut line = Zeroizing::new(String::with_capacity(password.len() + 64 * 1024));
    line.push_str(password);
    line.push('\n');
    line
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Ok(mut ssh) = collect::tool("ssh", "10s") {
            let _ = ssh
                .arg("-F")
                .arg(self.folder.path().join("config"))
                .args(["-O", "exit", ALIAS])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

fn refused(login: &Login, errors: &str, status: ExitStatus) -> String {
    match (&login.auth, methods(errors)) {
        (Auth::Password(_), Some(_)) if offered(errors) == Takes::Key => {
            format!("This server accepts no password from {}, only a key. Use another user, or allow passwords in the server's SSH settings while you add it.", login.user)
        }
        (Auth::Password(_), _) if errors.contains("Permission denied") || errors.contains("Too many authentication failures") => {
            "The server did not accept that user name and password. Check both and try again. Many servers do not let root sign in with a password; then use your own user.".into()
        }
        (Auth::Key { .. }, Some(_)) => {
            format!("The server did not accept that key for {}. Check that the key's public half is in that user's authorized_keys.", login.user)
        }
        (Auth::Key { .. }, None) if errors.contains("invalid format") || errors.contains("error in libcrypto") => {
            "That key cannot be read. Choose an SSH private key without a passphrase.".into()
        }
        _ => source::failure(status, errors),
    }
}

/// What the install and remove scripts report when they stop.
pub(super) fn step_failed(code: &str) -> String {
    match code {
        "no-work-space" => "The server's disk is full or read-only, so nothing was set up. Free some space on it, then try again.".into(),
        "user-taken" => format!("The server already has a user called {ACCOUNT} that Airgap did not make. Rename or remove it, then try again."),
        "no-user" => format!("The server did not let Airgap make its user {ACCOUNT}. Check that users can be added on it, then try again."),
        "no-rule" => "The server's sudo did not accept Airgap's rule. Check the server's sudo settings with visudo -c, then try again.".into(),
        "user-busy" => "Airgap's user on this server is still in use, most likely by a backup that is running. Wait for it to finish, then try again.".into(),
        "user-left" => format!("Nothing uses Airgap's user {ACCOUNT} on this server any more, but the server did not remove it. Try again. If that fails too, remove the user there with: userdel {ACCOUNT}"),
        "not-approved" => "The program changed on the way to the server, so it was not installed. Try again.".into(),
        "not-root" => "That login could not become administrator on the server. Use an administrator's login, or root.".into(),
        "no-zfs" => "This computer has no ZFS file system in use, and the backup program for computers that are often off reads only ZFS. Airgap can still back it up over its login whenever it is on.".into(),
        "no-tar" => "The server's package manager could not install the full version of tar, so the server was left as it was. Airgap needs it there to save owners, access lists and links. Check that the server can reach its package source, then try again.".into(),
        "no-manager" => "This server's tar cannot save owners, access lists and links, and Airgap found no package manager (apk or opkg) on it to install the full version with. Airgap cannot back up this server over its login.".into(),
        "tar-left" => "Airgap's access is off the server, but the server's package manager did not remove the tar that Airgap had installed. Try again.".into(),
        "no-systemd" => "This server does not use systemd, which this program needs. Back it up over SSH instead.".into(),
        "wrong-machine" => "The program does not run on this server's processor or system. Back it up over SSH instead.".into(),
        "packaged" => "This server already has the Airgap package installed. Update it with that server's package manager.".into(),
        "not-ours" => "This server already has this program, and Airgap's push did not put it there. Remove it first.".into(),
        "no-start" => "The program was installed but its first run failed, so the computer was put back as it was.".into(),
        "no-systemd-creds" => "This computer's systemd cannot keep the program's keys safe (systemd-creds is missing). Update the computer, then try again.".into(),
        "worker-busy" => "The program is making a backup right now. Wait for it to finish, then try again.".into(),
        "still-running" => "Airgap's backup program on this computer did not stop, so it was not removed. Restart the computer, then try again.".into(),
        "program-left" => "Airgap's backup program is stopped, but some of its files could not be removed from this computer. Check that its disk is not read-only, then try again.".into(),
        "not-back" => "The program could not be set up, and some of it could not be taken off this computer again. Check that its disk is not full or read-only, then try again: Airgap first takes off what is left.".into(),
        "push-busy" => "Another change to this program is still running. Wait for it to finish, then try again.".into(),
        other => match other.strip_prefix("no-") {
            Some(tool) => format!("The server lacks the program {tool}, which every ordinary Linux system has, so Airgap cannot use it this way."),
            None => "The server answered in a way Airgap does not understand. Try again.".into(),
        },
    }
}

/// What a server lets one user sign in with.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Takes {
    Password,
    /// A key and never a password.
    Key,
    /// It did not say.
    Unknown,
}

/// What this user can sign in with. It asks without offering a login.
pub(super) fn takes(address: &str, user: &str, key: &Accepted) -> Res<Takes> {
    let folder = working_folder()?;
    let path = folder.path();
    private_file(&path.join("known_hosts"), &known_host(ALIAS, key))?;
    private_file(
        &path.join("config"),
        &config(path, ALIAS, address, user, key, "")?,
    )?;
    let answer = collect::tool("ssh", "30s")?
        .arg("-F")
        .arg(path.join("config"))
        .args(["-o", "PreferredAuthentications=none", "-o", "BatchMode=yes"])
        .args(["-o", "ConnectTimeout=10", "-T", ALIAS, "true"])
        .stdin(Stdio::null())
        .output()
        .map_err(|_| "Cannot start ssh on this backup server")?;
    Ok(offered(&String::from_utf8_lossy(&answer.stderr)))
}

/// Reads the methods a server names when it turns a sign-in down.
fn offered(errors: &str) -> Takes {
    match methods(errors) {
        Some(m) if m.contains("password") || m.contains("keyboard-interactive") => Takes::Password,
        Some(_) => Takes::Key,
        None => Takes::Unknown,
    }
}

fn methods(errors: &str) -> Option<&str> {
    let (_, rest) = errors.rsplit_once("Permission denied (")?;
    rest.split_once(')').map(|(methods, _)| methods)
}

#[cfg(test)]
#[path = "ssh_tests.rs"]
mod tests;
