//! What Airgap asks a connected Linux server, and how it reads the answer.
//!
//! `source.sh` does the reading there, with GNU tar or, where there is none, `source_tar.py`.
//! It travels with every request, `gate.sh` starts it only
//! if an administrator's login approved exactly these bytes, and it is gone when it ends.
use crate::native_point::{Filesystem, LeftOut, ReadFrom, ServerCapture, mount_ok};
use std::{
    collections::BTreeSet,
    io::{BufRead, BufReader, Read, Write},
    process::{Command, ExitStatus, Stdio},
};

type Res<T> = Result<T, String>;

pub(crate) const PROGRAM: &str = concat!(include_str!("source.sh"), include_str!("source_tar.py"));
pub(crate) const GATE: &str = include_str!("gate.sh");
/// The program each server approved, so that an update of Airgap needs no new login there.
/// Ignored by the server, which runs its one program whatever is asked for.
pub(crate) const COMMAND: &str = "airgap-source";
const ANSWER: u64 = 1 << 20;

pub(crate) use crate::sources::connected::folder;

pub(crate) fn digest(program: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, program.as_bytes())
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The program this server approved.
pub(crate) fn program(alias: &str) -> Res<String> {
    match std::fs::read_to_string(folder(alias).join("source.sh")) {
        Ok(program) => Ok(program),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(PROGRAM.into()),
        Err(_) => {
            Err("Airgap cannot read its own settings for this server. Connect it again.".into())
        }
    }
}

pub(crate) fn request(word: &str, program: &str) -> Vec<u8> {
    format!("{word}\n{}\n{program}", digest(program)).into_bytes()
}

/// What the source's error codes mean to a person, and what to do next.
fn sentence(code: &str) -> String {
    match code {
        "not-approved" => "This server has not approved the program Airgap reads it with. Connect it again with its login.",
        "unknown-request" => "The program on this server does not know this request. Connect it again with its login.",
        "not-root" => "Airgap's access on this server lost its administrator rights. Connect it again with its login.",
        "busy" => "Another backup of this server is still running. Wait for it to finish, then try again.",
        "no-work-space" => "This server has no room left, or its disk is read-only. Free some space on it, then try again.",
        "tar-none" => "This server has neither tar nor Python, so nothing on it can read its files for a backup. Connect it again with its login, and Airgap installs tar.",
        "tar-other" => "This server's tar is a short version (BusyBox) that cannot save owners, access lists and links. Connect it again with its login, and Airgap installs the full one.",
        "tar-limited" => "This server's tar is too old to save access lists and extended attributes. Update the server, then try again.",
        "tar-stopped" => "Reading this server was stopped before it was done. Try again.",
        "no-flock" => "This server lacks the program flock, which every ordinary Linux system has, so Airgap cannot read it over its login.",
        "no-awk" => "This server lacks the program awk, which every ordinary Linux system has, so Airgap cannot read it over its login.",
        "no-machine-id" => "This server has neither a machine id nor an SSH host key, so Airgap cannot tell it from another and cannot back it up.",
        "no-mounts" | "no-filesystem" => "Airgap could not find this server's disks. Check that /proc is mounted on it.",
        "root-not-local" => "This server's main filesystem is on the network, so its files belong to another machine. Back up that machine instead.",
        "snapshot-full" => "So much changed on this server during the backup that its LVM snapshot ran full. Try again at a quieter time, or give its volume group more free space.",
        "snapshot-left" => "A snapshot from an earlier backup is still on this server and could not be removed. Restart the server, then try again.",
        _ => "This server answered in a way Airgap does not understand. Connect it again with its login.",
    }
    .into()
}

/// ssh's own complaints, in words that say what to do.
pub(crate) fn ssh_sentence(errors: &str) -> Option<String> {
    let has = |text: &str| errors.contains(text);
    let sentence = if has("REMOTE HOST IDENTIFICATION HAS CHANGED")
        || has("Host key verification failed")
    {
        "This server's identity has changed since you accepted it. If it was reinstalled, remove it here and add it again. If not, something else is answering at its address."
    } else if has("Could not resolve hostname") {
        "That name is not known on the network. Check the spelling, or use the IP address."
    } else if has("Connection refused") {
        "The server is there but does not accept SSH. Check that its SSH service runs and that the port is right."
    } else if has("timed out") || has("No route to host") || has("Network is unreachable") {
        "The server does not answer. Check that it is on and that this backup server can reach it."
    } else if has("Permission denied") || has("Too many authentication failures") {
        "The server did not accept Airgap's key. Connect it again with its login."
    } else if has("no matching host key type")
        || has("no matching key exchange")
        || has("no matching cipher")
    {
        "This server's SSH is too old to connect to safely. Update its SSH server."
    } else if has("Connection closed")
        || has("Connection reset")
        || has("kex_exchange_identification")
    {
        "The server closed the connection. It may be busy, or it may block this backup server. Try again in a few minutes."
    } else {
        return None;
    };
    Some(sentence.into())
}

/// The plainest reason a request failed: the server's own code, then ssh's.
pub(crate) fn failure(status: ExitStatus, errors: &str) -> String {
    if let Some(code) = errors
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("@error\t"))
    {
        return sentence(code);
    }
    if status.code() == Some(124) || status.code() == Some(137) {
        return "The server took too long to answer. Try again.".into();
    }
    ssh_sentence(errors).unwrap_or_else(|| {
        if errors.contains("sudo") {
            "The server no longer lets Airgap's account read it. Connect it again with its login."
        } else {
            "The connection to the server ended early. Try again."
        }
        .into()
    })
}

/// Sends one small request over `ssh` and returns the whole answer.
pub(crate) fn ask(mut ssh: Command, word: &str, program: &str) -> Res<String> {
    let mut child = ssh
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| "Cannot start ssh on this backup server")?;
    let mut stdin = child.stdin.take().expect("piped");
    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    let body = request(word, program);
    let (answer, errors) = std::thread::scope(|scope| {
        // A server that refuses the request closes its end; its answer says why.
        scope.spawn(move || {
            let _ = stdin.write_all(&body);
        });
        let errors = scope.spawn(move || limited(stderr));
        (limited(stdout), errors.join().unwrap_or_default())
    });
    let status = child.wait().map_err(|_| "Cannot wait for ssh")?;
    if status.success() {
        Ok(answer)
    } else {
        Err(failure(status, &errors))
    }
}

pub(crate) fn limited(mut input: impl Read) -> String {
    let mut bytes = Vec::new();
    let _ = input.by_ref().take(ANSWER).read_to_end(&mut bytes);
    let _ = std::io::copy(&mut input, &mut std::io::sink());
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Undoes the octal escapes of mountinfo and of tar's messages.
fn unescape(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let octal = bytes
            .get(i + 1..i + 4)
            .filter(|d| bytes[i] == b'\\' && d.iter().all(|c| (b'0'..=b'7').contains(c)))
            .map(|d| d.iter().fold(0u32, |n, c| n * 8 + u32::from(c - b'0')))
            .filter(|n| *n < 256);
        match octal {
            Some(n) => {
                out.push(n as u8);
                i += 4;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    out
}

/// The path as text, to show. `mount_path` is for one that a restore uses.
fn shown_path(text: &str) -> Res<String> {
    String::from_utf8(unescape(text))
        .ok()
        .filter(|p| p.starts_with('/') && p.len() <= 4096 && !p.chars().any(char::is_control))
        .ok_or_else(|| {
            "This server has a disk mounted at a path with characters Airgap cannot store. Rename that folder, then try again.".into()
        })
}

fn mount_path(text: &str) -> Res<String> {
    shown_path(text).and_then(|path| mount_ok(&path).then_some(path).ok_or_else(|| sentence("")))
}

fn read_from(method: &str) -> Res<ReadFrom> {
    serde_json::from_value(method.into()).map_err(|_| sentence(""))
}

/// Text from the server that is shown to people.
fn clean(text: &str, max: usize) -> String {
    let text: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].trim().to_owned()
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Space {
    pub mount: String,
    pub kind: String,
    pub read: ReadFrom,
    pub why: Option<String>,
    pub bytes: u64,
}

/// What a server says about itself.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Facts {
    pub identity: String,
    /// The id of the machine it runs on, unless it is a container or that machine has none.
    pub hardware: Option<String>,
    pub name: String,
    pub os: String,
    pub family: String,
    /// gnu, python (its stand-in), limited, other or none.
    pub tar: String,
    pub filesystems: Vec<Space>,
    pub left_out: Vec<LeftOut>,
    pub databases: Vec<String>,
    pub containers: u64,
    /// What Airgap's own backup program there reports, on a computer that has it.
    pub program: Option<String>,
}

fn left_out(mount: &str, why: &str) -> Res<LeftOut> {
    Ok(LeftOut {
        mount: shown_path(mount)?,
        why: clean(why, 64),
    })
}

fn reason(why: &str) -> Option<String> {
    Some(clean(why, 64)).filter(|w| !w.is_empty() && w != "-")
}

pub(crate) fn digest_ok(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Reads the answer to `facts` or `estimate`. Only a complete answer counts.
pub(crate) fn facts(answer: &str) -> Res<Facts> {
    let mut facts = Facts::default();
    let mut ended = false;
    for line in answer.lines() {
        let fields: Vec<_> = line.split('\t').collect();
        match fields[..] {
            ["id", id] if digest_ok(id) => facts.identity = id.into(),
            ["hardware", id] => facts.hardware = crate::sources::hardware_id(id),
            ["name", v] => facts.name = clean(v, 253),
            ["os", v] => facts.os = clean(v, 128),
            ["family", v] => facts.family = clean(v, 128),
            ["tar", v] => facts.tar = clean(v, 16),
            ["fs", mount, kind, method, why, bytes] => facts.filesystems.push(Space {
                mount: mount_path(mount)?,
                kind: clean(kind, 64),
                read: read_from(method)?,
                why: reason(why),
                bytes: bytes.parse().map_err(|_| sentence(""))?,
            }),
            ["skip", mount, _, why] => facts.left_out.push(left_out(mount, why)?),
            ["database", v] => facts.databases.push(clean(v, 64)),
            ["containers", _, n] => facts.containers += n.parse::<u64>().unwrap_or(0),
            ["program", report] => facts.program = Some(report.into()),
            ["end"] => ended = true,
            _ => {}
        }
    }
    if !ended || facts.filesystems.first().is_none_or(|f| f.mount != "/") {
        return Err(sentence(""));
    }
    Ok(facts)
}

impl Facts {
    /// Refuses what would only fail later, in the middle of a backup.
    pub(crate) fn ready(&self) -> Res<()> {
        match self.tar.as_str() {
            "gnu" | "python" => Ok(()),
            other => Err(sentence(&format!("tar-{other}"))),
        }
    }

    /// Whether GNU tar would help. A tar that is only too old belongs to the server's own system.
    pub(crate) fn lacks_tar(&self) -> bool {
        matches!(self.tar.as_str(), "none" | "other")
    }
}

enum Said {
    Changed(String),
    Vanished(String),
    Nothing,
    Failed(String),
}

/// One line from GNU tar. Files of a running server come and go, and that is only counted.
/// Anything this does not recognise may mean a file is missing from the backup.
fn tar_said(line: &str) -> Said {
    let name = |text: &str| {
        let text = text.strip_prefix("tar: ").unwrap_or(text);
        String::from_utf8_lossy(&unescape(text)).into_owned()
    };
    if let Some(file) = line.strip_suffix(": file changed as we read it") {
        return Said::Changed(name(file));
    }
    if line.ends_with("; padding with zeros")
        && let Some(at) = line.rfind(": File shrank by ")
    {
        return Said::Changed(name(&line[..at]));
    }
    if let Some(file) = line.strip_suffix(": File removed before we read it") {
        return Said::Vanished(name(file));
    }
    if let Some(rest) = line.strip_suffix(": No such file or directory")
        && let Some(at) = rest
            .find(": Warning: Cannot ")
            .or_else(|| rest.rfind(": Cannot "))
    {
        return Said::Vanished(name(&rest[..at]));
    }
    if [
        ": socket ignored",
        ": door ignored",
        ": file is on a different filesystem; not dumped",
        "tar: Exiting with failure status due to previous errors",
    ]
    .iter()
    .any(|end| line.ends_with(end))
    {
        return Said::Nothing;
    }
    Said::Failed(name(line))
}

/// Follows a capture as the source reports it, line by line.
#[derive(Default)]
pub(crate) struct Reading {
    pub identity: Option<String>,
    capture: ServerCapture,
    layout: Vec<String>,
    current: Option<usize>,
    ended: usize,
    done: Option<usize>,
    pub leftover: bool,
    failed: Option<String>,
    failures: u64,
    /// The last lines that belong to neither the source nor tar: ssh and sudo.
    other: String,
}

impl Reading {
    const LINE: u64 = 16 << 10;

    /// Reads to the end, however much it is, and keeps only what matters. `say` gets a sentence
    /// for each filesystem as its turn comes.
    pub(crate) fn follow(&mut self, input: impl Read, say: &mut dyn FnMut(&str)) {
        let mut input = BufReader::new(input);
        loop {
            let mut line = Vec::new();
            match input.by_ref().take(Self::LINE).read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let line = String::from_utf8_lossy(&line);
            if let Err(e) = self.line(line.trim_end_matches('\n'), say) {
                self.fail(e);
            }
        }
    }

    fn fail(&mut self, why: String) {
        self.failures += 1;
        self.failed.get_or_insert(why);
    }

    fn line(&mut self, line: &str, say: &mut dyn FnMut(&str)) -> Res<()> {
        if let Some(rest) = line.strip_prefix('@') {
            let fields: Vec<_> = rest.split('\t').collect();
            return self.report(&fields, say);
        }
        if !line.starts_with("tar: ") {
            if self.other.len() < 4096 {
                self.other += line;
                self.other.push('\n');
            }
            return Ok(());
        }
        let Some(fs) = self
            .current
            .and_then(|i| self.capture.filesystems.get_mut(i))
        else {
            return Err(sentence(""));
        };
        let file = match tar_said(line) {
            Said::Nothing => return Ok(()),
            Said::Failed(what) => {
                return Err(format!("{}: {}", fs.mount, clean(&what, 300)));
            }
            // Times on these folders move all the while. What they hold is not in the backup.
            Said::Changed(file)
                if fs.mount == "/"
                    && ["./dev", "./proc", "./run", "./sys"].contains(&file.as_str()) =>
            {
                return Ok(());
            }
            Said::Changed(file) => {
                fs.changed += 1;
                self.capture.changed += 1;
                file
            }
            Said::Vanished(file) => {
                fs.vanished += 1;
                self.capture.vanished += 1;
                file
            }
        };
        if self.capture.named.len() < ServerCapture::NAMES {
            let inside = file
                .strip_prefix('.')
                .unwrap_or(&file)
                .trim_start_matches('/');
            let path = format!("{}/{inside}", fs.mount.trim_end_matches('/'));
            self.capture.named.push(clean(&path, 1024));
        }
        Ok(())
    }

    fn report(&mut self, fields: &[&str], say: &mut dyn FnMut(&str)) -> Res<()> {
        let number = |text: &str| text.parse::<usize>().map_err(|_| sentence(""));
        match fields {
            ["error", code] => return Err(sentence(code)),
            ["identity", id] if digest_ok(id) => self.identity = Some((*id).into()),
            ["fs", i, mount, kind, method, why]
                if number(i)? == self.capture.filesystems.len()
                    && self.capture.filesystems.len() < ServerCapture::FILESYSTEMS =>
            {
                self.capture.filesystems.push(Filesystem {
                    mount: mount_path(mount)?,
                    kind: clean(kind, 64),
                    read: read_from(method)?,
                    why: reason(why),
                    changed: 0,
                    vanished: 0,
                });
            }
            ["skip", mount, _, why] => {
                if self.capture.left_out.len() < ServerCapture::FILESYSTEMS {
                    self.capture.left_out.push(left_out(mount, why)?);
                }
            }
            ["database", name] => {
                if self.capture.databases.len() < 32 {
                    self.capture.databases.push(clean(name, 64));
                }
            }
            ["disk", line] | ["boot", line] => {
                if self.layout.len() < 256 {
                    let line = if fields[0] == "boot" {
                        format!("starts with {line}")
                    } else {
                        (*line).to_owned()
                    };
                    self.layout.push(clean(&line, 512));
                }
            }
            ["begin", i] if self.current.is_none() && number(i)? == self.ended => {
                let fs = self
                    .capture
                    .filesystems
                    .get(self.ended)
                    .ok_or_else(|| sentence(""))?;
                self.current = Some(self.ended);
                say(&format!("Read {} {}", fs.mount, how(fs.read)));
            }
            ["end", i, code] if self.current == Some(number(i)?) => {
                let fs = &self.capture.filesystems[self.ended];
                // tar says 2 for a file that vanished at the wrong moment, and for real trouble.
                if *code == "2" && fs.vanished == 0 && self.failures == 0 {
                    return Err(format!(
                        "{}: tar reported an error it did not name",
                        fs.mount
                    ));
                }
                self.current = None;
                self.ended += 1;
            }
            ["leftover"] => self.leftover = true,
            ["done", n] => self.done = Some(number(n)?),
            _ => return Err(sentence("")),
        }
        Ok(())
    }

    /// The receipt, if every filesystem was read to its end.
    pub(crate) fn finish(mut self, status: ExitStatus) -> Res<(ServerCapture, Vec<String>)> {
        if let Some(why) = self.failed {
            let more = self.failures - 1;
            return Err(if more == 0 {
                why
            } else {
                format!("{why} (and {more} more)")
            });
        }
        if !status.success() {
            return Err(failure(status, &self.other));
        }
        let all = self.capture.filesystems.len();
        if all == 0 || self.done != Some(all) || self.ended != all {
            return Err("The server's data stopped before the end. Try again.".into());
        }
        let mut seen = BTreeSet::new();
        self.capture.databases.retain(|d| seen.insert(d.clone()));
        Ok((self.capture, self.layout))
    }
}

pub(crate) fn how(read: ReadFrom) -> &'static str {
    match read {
        ReadFrom::Btrfs => "from a Btrfs snapshot",
        ReadFrom::Zfs => "from a ZFS snapshot",
        ReadFrom::Lvm | ReadFrom::LvmThin => "from an LVM snapshot",
        ReadFrom::Live => "while the server runs",
    }
}

#[cfg(test)]
#[path = "source_tests.rs"]
mod tests;
