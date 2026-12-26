//! The part of Airgap that runs on Proxmox itself. Proxmox hands out a backup only to a program
//! on the node, so Airgap puts its own there, once, over the login the person entered, and gives
//! it a key that can start this program and nothing else.
use super::{
    Ask, Context, Res,
    askpass::{self, Askpass},
    https,
    secret::Secret,
};
use crate::sys;
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    process::{Command, Stdio},
};

const SCRIPT: &str = include_str!("helper.sh");

/// The key an SSH server shows.
#[derive(Debug)]
pub(super) struct HostKey {
    /// `SHA256:` and 43 characters, as every SSH program shows it.
    pub fingerprint: String,
    kind: String,
    blob: String,
}

/// A key the person accepted in a question of its own. Nothing signs in over SSH without one.
#[derive(Debug)]
pub(super) struct Accepted(HostKey);

impl HostKey {
    /// Shows the key and waits for the person to say that it is the server's. The certificate
    /// they accepted before does not cover it: Proxmox has no way to give out its SSH key.
    pub fn accept(self, ctx: &mut Context, address: &str) -> Res<Accepted> {
        let ask = Ask::new(
            &format!(
                "Airgap puts its backup program on Proxmox over SSH, and signs in there with the same password. Check that this is the SSH key of {address}. The server shows its own with: ssh-keygen -lf /etc/ssh/ssh_host_{}_key.pub",
                if self.kind == "ssh-rsa" { "rsa" } else { "ed25519" }
            ),
            &[],
        )
        .accepting(&format!("SSH key of {address}"), &self.fingerprint);
        ctx.ask(ask)?;
        Ok(Accepted(self))
    }
}

/// A cluster member as its interface lists it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Node {
    pub name: String,
    pub address: String,
}

/// Which nodes have the program now.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Installed {
    /// Node name and its SSH alias.
    pub nodes: BTreeMap<String, String>,
    pub missed: Vec<String>,
    /// Nodes that do not work and still have a part of it.
    pub left: Vec<String>,
}

/// Why the program could not be put on the nodes.
#[derive(Debug, PartialEq)]
pub(super) struct Failed {
    pub why: String,
    /// Whether anything of it may be there now.
    pub left: bool,
}

impl From<String> for Failed {
    fn from(why: String) -> Self {
        Self { why, left: false }
    }
}

impl From<&str> for Failed {
    fn from(why: &str) -> Self {
        why.to_owned().into()
    }
}

fn new_file(path: &Path, body: &str) -> Res<()> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut f| f.write_all(body.as_bytes()))
        .map_err(|e| format!("Cannot write {}: {e}", path.display()))
}

fn blob_ok(kind: &str, blob: &str) -> bool {
    matches!(kind, "ssh-ed25519" | "ssh-rsa" | "ecdsa-sha2-nistp256")
        && (32..=2048).contains(&blob.len())
        && blob
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
}

/// Asks the node's SSH server for its key. Nothing is sent to it.
pub(super) fn host_key(address: &str) -> Res<HostKey> {
    let (host, _) = https::host_port(address, 0)?;
    let said = sys::cmd("ssh-keyscan")?
        .args(["-T", "8", "-t", "ed25519,rsa", &host])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|_| super::ssh::NO_CLIENT)?;
    let said = String::from_utf8_lossy(&said.stdout);
    let mut keys: Vec<_> = said
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace().skip(1);
            Some((parts.next()?, parts.next()?))
        })
        .filter(|(kind, blob)| blob_ok(kind, blob))
        .collect();
    keys.sort_by_key(|(kind, _)| *kind != "ssh-ed25519");
    let (kind, blob) = keys.first().ok_or("SSH does not answer there.")?;
    let shown = sys::output_with_stdin(
        sys::cmd("ssh-keygen")?.args(["-l", "-E", "sha256", "-f", "-"]),
        format!("{kind} {blob}\n").as_bytes(),
    )?;
    let fingerprint = shown
        .split_whitespace()
        .find(|w| w.starts_with("SHA256:"))
        .ok_or("SSH does not answer there.")?;
    Ok(HostKey {
        fingerprint: fingerprint.into(),
        kind: (*kind).into(),
        blob: (*blob).into(),
    })
}

const ENDED: &str = "The connection to the node ended early. Try again.";

fn sentence(code: &str) -> &'static str {
    match code {
        "not-root" => "This login is not the administrator root.",
        "not-proxmox" => "The Proxmox tools are missing on this node.",
        "other-cpu" => "This node has another kind of processor than this backup server.",
        "no-space" => "The node's disk is full or read-only.",
        "cannot-run" => "Airgap's program does not start on this node.",
        _ => "The node answered in a way Airgap does not understand.",
    }
}

/// Everything in it is checked by the caller to hold no quote and no line end.
fn script(id: &str, sha: &str, storage: Option<&str>, key: &str, nodes: &[Node]) -> String {
    let list: Vec<_> = nodes
        .iter()
        .map(|n| format!("{} {}", n.name, n.address))
        .collect();
    SCRIPT
        .replace("@ID@", id)
        .replace("@SHA@", sha)
        .replace("@ARCH@", std::env::consts::ARCH)
        .replace(
            "@STORAGE@",
            &storage.map_or(String::new(), |s| format!(" {s}")),
        )
        .replace("@KEY@", key)
        .replace("@NODES@", &list.join("\n"))
}

fn read_answer(id: &str, said: &str) -> Result<(Installed, Vec<(String, String)>), Failed> {
    let mut installed = Installed::default();
    let mut keys = Vec::new();
    for line in said.lines() {
        let mut parts = line.split('\t');
        match (parts.next(), parts.next(), parts.next()) {
            (Some("@error"), Some(code), _) => {
                return Err(Failed {
                    why: sentence(code).into(),
                    left: !installed.left.is_empty(),
                });
            }
            (Some("@left"), Some(node), _) => installed.left.push(node.into()),
            (Some("@missed"), Some(node), _) => installed.missed.push(node.into()),
            (Some("@node"), Some(node), Some(key)) => {
                let alias = format!("{id}.{}", installed.nodes.len());
                let mut words = key.split_whitespace();
                match (key, words.next(), words.next()) {
                    ("-", ..) => {}
                    (_, Some(kind), Some(blob)) if blob_ok(kind, blob) => {
                        keys.push((alias.clone(), format!("{kind} {blob}")));
                    }
                    _ => {
                        installed.left.push(node.into());
                        continue;
                    }
                }
                installed.nodes.insert(node.into(), alias);
            }
            _ => {}
        }
    }
    if said.lines().next_back() != Some("@ok") || installed.nodes.is_empty() {
        return Err(Failed {
            why: ENDED.into(),
            left: true,
        });
    }
    Ok((installed, keys))
}

fn settings(folder: &Path, alias: &str, address: &str) -> String {
    let folder = folder.display();
    format!(
        "Host {alias}\n  HostName {address}\n  User root\n  HostKeyAlias {alias}\n  IdentityFile {folder}/key\n  IdentitiesOnly yes\n  PreferredAuthentications publickey\n  UserKnownHostsFile {folder}/ssh_known_hosts\n  GlobalKnownHostsFile /dev/null\n\n"
    )
}

/// What `install` needs to know.
pub(super) struct Setup<'a> {
    pub id: &'a str,
    /// This connection's files on the backup server.
    pub folder: &'a Path,
    pub address: &'a str,
    pub accepted: &'a Accepted,
    pub password: &'a Secret,
    pub nodes: &'a [Node],
    /// Where restored machines may go.
    pub storage: Option<&'a str>,
}

/// Puts the program on the node at `address` and, through it, on the rest of its cluster.
pub(super) fn install(ctx: &mut Context, setup: &Setup) -> Result<Installed, Failed> {
    let Setup {
        id,
        folder,
        address,
        accepted: Accepted(accepted),
        password,
        nodes,
        storage,
    } = *setup;
    let (host, _) = https::host_port(address, 0)?;
    let plain = |s: &str| crate::sources::connected::ssh_name(s);
    if nodes
        .iter()
        .any(|n| !plain(&n.name) || n.address.parse::<std::net::IpAddr>().is_err())
        || storage.is_some_and(|s| !plain(s))
    {
        return Err("The Proxmox nodes have names Airgap cannot use.".into());
    }
    let key = folder.join("key");
    sys::output(
        sys::cmd("ssh-keygen")?
            .args(["-q", "-t", "ed25519", "-N", "", "-C", "airgap", "-f"])
            .arg(&key),
    )
    .map_err(|_| "Cannot make an SSH key on this backup server.")?;
    let public = fs::read_to_string(folder.join("key.pub")).map_err(|e| e.to_string())?;
    let public: Vec<_> = public.split_whitespace().take(2).collect();
    let known = folder.join("ssh_known_hosts");
    // Whatever number the entered node gets, it is known by the key the person accepted.
    let first = format!("{} {}", accepted.kind, accepted.blob);
    new_file(&known, &format!("{id}.setup {first}\n"))?;

    let program = std::env::current_exe().map_err(|e| e.to_string())?;
    let bytes = fs::read(&program).map_err(|e| format!("Cannot read Airgap's program: {e}"))?;
    let script = script(
        id,
        &https::fingerprint(&bytes),
        storage,
        &public.join(" "),
        nodes,
    );
    ctx.say("Put Airgap's backup program on Proxmox");
    let said = as_root(&host, id, &known, password, &script, &program)?;
    let (installed, keys) = read_answer(id, &said)?;
    let here = |e: String| Failed { why: e, left: true };

    let mut hosts = String::new();
    let mut config = String::new();
    for (node, alias) in &installed.nodes {
        let own = keys.iter().find(|(a, _)| a == alias);
        let (address, key) = match own {
            Some((_, key)) => {
                let node = nodes.iter().find(|n| n.name == *node);
                (
                    node.map_or(host.as_str(), |n| n.address.as_str()),
                    key.as_str(),
                )
            }
            None => (host.as_str(), first.as_str()),
        };
        hosts.push_str(&format!("{alias} {key}\n"));
        config.push_str(&settings(folder, alias, address));
    }
    fs::remove_file(&known).map_err(|e| here(e.to_string()))?;
    new_file(&known, &hosts).map_err(here)?;
    new_file(&folder.join("ssh_config"), &config).map_err(here)?;
    Ok(installed)
}

/// `ssh` that signs in only to a server with the key in `known`.
fn ssh(host: &str, id: &str, known: &Path, command: &str) -> Res<Command> {
    let mut ssh = sys::cmd("timeout")?;
    ssh.args(["--kill-after=5s", "10m", "ssh", "-F", "/dev/null", "-T"])
        .args(askpass::OPTIONS)
        .args([
            "-o",
            "ConnectTimeout=10",
            "-o",
            "GlobalKnownHostsFile=/dev/null",
        ])
        .arg("-o")
        .arg(format!("UserKnownHostsFile={}", known.display()))
        .arg("-o")
        .arg(format!("HostKeyAlias={id}.setup"))
        .args(["-l", "root", "--", host])
        .arg(command);
    Ok(ssh)
}

/// Runs `script` on the node with the typed password. `input` is its standard input.
fn as_root(
    host: &str,
    id: &str,
    known: &Path,
    password: &Secret,
    script: &str,
    input: &Path,
) -> Result<String, Failed> {
    let askpass = Askpass::start(password)?;
    let command = format!("sh -c '{}'", script.replace('\'', r"'\''"));
    let mut ssh = ssh(host, id, known, &command)?;
    askpass.apply(&mut ssh);
    let input = fs::File::open(input).map_err(|e| format!("Cannot read Airgap's program: {e}"))?;
    let mut child = ssh
        .stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| super::ssh::NO_CLIENT)?;
    let (mut said, mut errors) = (String::new(), String::new());
    let (out, err) = (child.stdout.take(), child.stderr.take());
    std::thread::scope(|s| {
        s.spawn(|| err.map(|e| e.take(64 << 10).read_to_string(&mut errors)));
        out.map(|o| o.take(64 << 10).read_to_string(&mut said))
    });
    let status = child.wait().map_err(|e| e.to_string())?;
    // The script names its own errors on standard output.
    if status.success() || said.contains("@error\t") {
        return Ok(said);
    }
    let has = |text: &str| errors.contains(text);
    let why = if has("Host key verification failed") || has("IDENTIFICATION HAS CHANGED") {
        "The node's SSH key is not the one you accepted. The password was not sent there."
    } else if has("Permission denied") {
        "The node's SSH does not let root sign in with this password. Set PermitRootLogin to yes in /etc/ssh/sshd_config on the node, reload its SSH service, then connect it again."
    } else if has("timed out") || has("refused") || has("No route") {
        "SSH on the node does not answer. Check that it runs and that this backup server can reach it."
    } else {
        ENDED
    };
    Err(Failed {
        why: why.into(),
        // These come before the script starts.
        left: ![
            "Host key verification failed",
            "Permission denied",
            "connect to host",
        ]
        .iter()
        .any(|before| has(before)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connect::{Outcome, tests::act_with};
    use serde_json::{Value, json};

    const ID: &str = "sys-1a2b3c4d";
    const BLOB: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIJ8k2mD0q1v9p1o2n3m4l5k6j7h8g9f0a1b2c3d4e5f6";

    #[test]
    fn the_answer_names_each_node_and_the_key_it_is_known_by() {
        let said = format!(
            "@node\tpve1\t-\n@missed\tpve2\n@node\tpve3\tssh-ed25519 {BLOB} root@pve3\n@ok\n"
        );
        let (installed, keys) = read_answer(ID, &said).unwrap();
        assert_eq!(
            installed.nodes,
            BTreeMap::from([
                ("pve1".into(), "sys-1a2b3c4d.0".into()),
                ("pve3".into(), "sys-1a2b3c4d.1".into())
            ])
        );
        assert_eq!(installed.missed, ["pve2"]);
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].0, "sys-1a2b3c4d.1");
        assert_eq!(keys[0].1, format!("ssh-ed25519 {BLOB}"));
    }

    #[test]
    fn an_answer_that_broke_off_or_makes_no_sense_installs_nothing() {
        assert!(read_answer(ID, "@node\tpve1\t-\n").unwrap_err().left);
        assert!(read_answer(ID, "@ok\n").unwrap_err().left);
        let e = read_answer(ID, "@error\tother-cpu\n").unwrap_err();
        assert!(e.why.contains("processor") && !e.left, "{e:?}");
        let e = read_answer(ID, "@left\tpve1\n@error\tcannot-run\n").unwrap_err();
        assert!(e.why.contains("does not start") && e.left, "{e:?}");
        // A node whose key is not a key is not trusted under any other.
        let said = "@node\tpve1\t-\n@node\tpve2\tssh-ed25519 x;reboot\n@ok\n";
        let (installed, keys) = read_answer(ID, said).unwrap();
        // The program is on it all the same.
        assert_eq!(
            (installed.missed.len(), installed.left),
            (0, vec!["pve2".into()])
        );
        assert!(keys.is_empty());
    }

    fn key() -> HostKey {
        HostKey {
            fingerprint: format!("SHA256:{}", "x".repeat(43)),
            kind: "ssh-ed25519".into(),
            blob: BLOB.into(),
        }
    }

    /// The password goes out only through `install`, which takes an `Accepted`, and only this
    /// makes one.
    #[test]
    fn an_ssh_key_is_accepted_in_a_question_of_its_own() {
        let ask = |answer: Value| {
            let mut accepted = None;
            let (outcome, _, saved, _) = act_with("nodes-accept", answer, |ctx| {
                accepted = Some(key().accept(ctx, "pve.example")?);
                Ok(Outcome::new("", Value::Null))
            });
            let asked = saved
                .iter()
                .find_map(|r| r.awaiting_secret.clone())
                .unwrap();
            assert!(asked.fields.is_empty());
            assert_eq!(asked.identity.unwrap().fingerprint, key().fingerprint);
            (outcome.is_ok(), accepted.is_some())
        };
        assert_eq!(ask(json!({"accept": key().fingerprint})), (true, true));
        assert_eq!(ask(json!({"cancel": true})), (false, false));
    }

    #[test]
    fn ssh_sends_a_password_only_to_the_accepted_key() {
        let ssh = ssh("pve.example", ID, Path::new("/x/known"), "true").unwrap();
        let all: Vec<_> = ssh
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        for option in [
            "StrictHostKeyChecking=yes",
            "UserKnownHostsFile=/x/known",
            "GlobalKnownHostsFile=/dev/null",
            "HostKeyAlias=sys-1a2b3c4d.setup",
        ] {
            let at = all.iter().position(|a| a == option);
            assert_eq!(at.map(|at| all[at - 1].as_str()), Some("-o"), "{option}");
        }
    }

    #[test]
    fn the_script_is_complete_and_passes_the_shell() {
        let nodes = [Node {
            name: "pve1".into(),
            address: "192.0.2.1".into(),
        }];
        let text = script(
            ID,
            &"0a".repeat(32),
            Some("local-lvm"),
            "ssh-ed25519 AAAA",
            &nodes,
        );
        for mark in ["@ID@", "@SHA@", "@ARCH@", "@STORAGE@", "@KEY@", "@NODES@"] {
            assert!(!text.contains(mark), "{mark}");
        }
        assert!(text.contains("spool local-lvm") || text.contains("' local-lvm'"));
        assert!(text.contains("pve1 192.0.2.1\nAIRGAP-NODES"));
        sys::output_with_stdin(sys::cmd("sh").unwrap().args(["-n", "-s"]), text.as_bytes())
            .unwrap();
    }
}
