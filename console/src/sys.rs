//! Running tools as root for `inventory` and `act`. Credentials arrive in the environment from
//! `/etc/backups/creds.env`, which the root units source (`set -a; . creds.env`), and reach only
//! the tools that need them: rclone (B2) and govc (vCenter). Every other child gets none.
//!
//! A credential is any name `creds.env` sets, or a name of the families in `CRED_PREFIXES`. The
//! names are read from the file itself (never a value), so no list here has to follow the file.
//! When this process cannot know the names while it could have sourced the file, it spawns
//! nothing and redacts nothing: `cmd`, `tokio_cmd` and `cred_values` refuse with the reason.
//!
//! A login kept for a system or destination connected in the Console is looked up after the
//! environment (`credential`), and its name and value are stripped and redacted alike.

use crate::credentials::Store;
use std::collections::BTreeSet;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use std::sync::Mutex;

/// Families of credential names, credentials whether or not `creds.env` sets them: the guest
/// logins of a live fix, the GitHub App, every forge token.
const CRED_PREFIXES: &[&str] = &["GUEST_", "GITHUB_APP_", "FORGE_TOKEN_"];

/// The names a `creds.env` text sets. The file is shell, sourced with `set -a`; each line is
/// blank, a `#` comment, or `NAME=value` with an optional `export ` before it (the vault
/// delivery writes `NAME=<shell-quoted value>`, one line each). Any other line is an error,
/// since it could set a name this parser does not see; the error names the line, not its text.
pub fn creds_file_names(text: &str) -> Result<BTreeSet<String>, String> {
    let mut names = BTreeSet::new();
    for (i, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line
            .strip_prefix("export")
            .filter(|r| r.starts_with([' ', '\t']))
            .map_or(line, str::trim_start);
        let name = line.split_once('=').map_or(line, |(n, _)| n);
        let valid = name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !valid {
            return Err(format!(
                "{}: line {} is not NAME=value",
                crate::paths::CREDS_ENV,
                i + 1
            ));
        }
        names.insert(name.to_string());
    }
    Ok(names)
}

/// The names from reading `creds.env`. Absent, nothing was sourced from it. Not readable by a
/// process that is not root, it cannot have been sourced by this process either: the file is
/// root's (600), and the web process, which runs as its own user, never sources it. Any other
/// failure, or root failing to read it, leaves the names unknown: an error.
fn names_from(read: std::io::Result<String>, root: bool) -> Result<BTreeSet<String>, String> {
    use std::io::ErrorKind;
    let file = crate::paths::CREDS_ENV;
    match read {
        Ok(text) => creds_file_names(&text),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(e) if e.kind() == ErrorKind::PermissionDenied && !root => Ok(BTreeSet::new()),
        Err(e) => Err(format!("{file}: {e}")),
    }
}

/// Whether this process runs as root (effective uid 0), from `/proc/self/status`; when that
/// cannot be read, as root, the stricter answer.
fn is_root() -> bool {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return true;
    };
    status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|l| l.split_whitespace().nth(1))
        .is_none_or(|euid| euid == "0")
}

/// The file the names are read from: `creds.env`, or in a test the file `AIRGAP_CREDS_ENV`
/// names (the guard tests run this binary as a child with a stand-in file).
fn creds_path() -> String {
    #[cfg(test)]
    if let Ok(p) = std::env::var("AIRGAP_CREDS_ENV") {
        return p;
    }
    crate::paths::CREDS_ENV.into()
}

/// The names `creds.env` and the stored logins set, read once per process: the environment was
/// set when the process started, so a later change of the files does not change what it holds.
fn delivered() -> Result<&'static BTreeSet<String>, String> {
    static NAMES: std::sync::OnceLock<Result<BTreeSet<String>, String>> =
        std::sync::OnceLock::new();
    NAMES
        .get_or_init(|| {
            let mut names = names_from(std::fs::read_to_string(creds_path()), is_root())?;
            names.extend(Store::system().load().names().into_iter().map(String::from));
            Ok(names)
        })
        .as_ref()
        .map_err(|e| {
            format!("refused: the credential names are unknown ({e}), so no child may start")
        })
}

/// Whether an environment name carries a credential, given the names `creds.env` sets: the one
/// test the child strip and the redaction both use.
fn is_cred(delivered: &BTreeSet<String>, name: &str) -> bool {
    delivered.contains(name)
        || CRED_PREFIXES.iter().any(|p| name.starts_with(p))
        || (name.starts_with("OS_")
            && [
                "_APPLICATION_CREDENTIAL_ID",
                "_APPLICATION_CREDENTIAL_SECRET",
            ]
            .iter()
            .any(|suffix| name.ends_with(suffix)))
}

/// The credential names in this process's environment, read at each spawn.
fn cred_names() -> Result<Vec<std::ffi::OsString>, String> {
    let d = delivered()?;
    Ok(std::env::vars_os()
        .map(|(k, _)| k)
        .filter(|k| k.to_str().is_none_or(|k| is_cred(d, k)))
        .collect())
}

/// The credential values in this process's environment, for redaction; with a Gmail app
/// password also as send_mail.py packs it (the spaces Gmail shows taken out). The stored logins
/// are read again at each call, since an action may have saved one, and one this process used
/// stays redacted after it is removed.
pub fn cred_values() -> Result<Vec<String>, String> {
    let d = delivered()?;
    let mut out = Vec::new();
    for (k, v) in std::env::vars_os() {
        let (Some(k), Some(v)) = (k.to_str(), v.to_str()) else {
            continue;
        };
        if !is_cred(d, k) {
            continue;
        }
        let v = v.trim().to_string();
        let packed: String = v.chars().filter(|c| !c.is_whitespace()).collect();
        if packed != v {
            out.push(packed);
        }
        out.push(v);
    }
    out.extend(Store::system().load().secrets().map(String::from));
    if let Ok(used) = USED.lock() {
        out.extend(used.iter().cloned());
    }
    Ok(out)
}

/// Stored values this process has handed out.
static USED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// A provider credential by name: this process's environment, then the stored logins. None when
/// neither sets it; an error when a damaged stored login might have.
pub fn credential(name: &str) -> Result<Option<String>, String> {
    if let Some(value) = std::env::var(name).ok().filter(|v| !v.is_empty()) {
        return Ok(Some(value));
    }
    let stored = Store::system().load();
    let value = stored.get(name)?.map(String::from);
    if let (Some(value), Ok(mut used)) = (&value, USED.lock())
        && stored.secrets().any(|secret| secret == value)
    {
        used.insert(value.clone());
    }
    Ok(value)
}

/// A child process with no credential in its environment; the tools that need one get it
/// explicitly (`rclone_env`, `govc_env`). Refused while the credential names are unknown.
pub fn cmd(prog: &str) -> Result<Command, String> {
    let mut c = Command::new(prog);
    for n in cred_names()? {
        c.env_remove(n);
    }
    c.env("LC_ALL", "C");
    Ok(c)
}

/// Provider hosts have their own tools and no backup-server credential file.
/// A child in this path inherits no environment variables.
pub(crate) fn isolated_cmd(prog: &str) -> Command {
    let mut command = Command::new(prog);
    command.env_clear().env("LC_ALL", "C");
    command
}

/// `cmd` for the async server code.
pub fn tokio_cmd(prog: &str) -> Result<tokio::process::Command, String> {
    let mut c = tokio::process::Command::new(prog);
    for n in cred_names()? {
        c.env_remove(n);
    }
    Ok(c)
}

fn need(name: &str) -> Result<String, String> {
    credential(name)?
        .ok_or_else(|| format!("{name} is not set (the unit sources /etc/backups/creds.env)"))
}

/// The b2raw and vmcrypt remotes, built from the environment exactly as
/// vm_image_backup.setup_rclone_env builds them; the passphrase reaches `rclone obscure` on stdin.
pub fn rclone_env() -> Result<Vec<(String, String)>, String> {
    let key_id = need("B2_VMIMAGES_KEY_ID")?;
    let key = need("B2_VMIMAGES_APP_KEY")?;
    let bucket = need("B2_VMIMAGES_BUCKET")?;
    let pass = need("B2_VMIMAGES_CRYPT_PASS")?;
    let mut child = cmd("rclone")?
        .args(["obscure", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("rclone: {e}"))?;
    child
        .stdin
        .take()
        .ok_or("rclone stdin")?
        .write_all(pass.as_bytes())
        .map_err(|e| format!("rclone obscure: {e}"))?;
    let out = child
        .wait_with_output()
        .map_err(|e| format!("rclone obscure: {e}"))?;
    let obscured = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || obscured.is_empty() {
        return Err("rclone obscure failed".into());
    }
    Ok(vec![
        ("RCLONE_CONFIG_B2RAW_TYPE".into(), "b2".into()),
        ("RCLONE_CONFIG_B2RAW_ACCOUNT".into(), key_id),
        ("RCLONE_CONFIG_B2RAW_KEY".into(), key),
        ("RCLONE_CONFIG_VMCRYPT_TYPE".into(), "crypt".into()),
        (
            "RCLONE_CONFIG_VMCRYPT_REMOTE".into(),
            format!("b2raw:{bucket}"),
        ),
        ("RCLONE_CONFIG_VMCRYPT_PASSWORD".into(), obscured),
    ])
}

/// vm_image_backup.govc_env: vCenter by name, certificate not verified, as the backup does. The
/// name is `VCENTER_FQDN` from the environment, else the site file's `vcenter_fqdn`.
pub fn govc_env() -> Result<Vec<(String, String)>, String> {
    // A damaged stored login must not decide this: without the name, the site file does.
    let url = match credential("VCENTER_FQDN").unwrap_or_default() {
        Some(u) => u,
        None => crate::site::string("vcenter_fqdn")?,
    };
    Ok(vec![
        ("GOVC_URL".into(), url),
        ("GOVC_USERNAME".into(), need("VCENTER_USERNAME")?),
        ("GOVC_PASSWORD".into(), need("VCENTER_PASSWORD")?),
        ("GOVC_INSECURE".into(), "1".into()),
        ("GOVC_PERSIST_SESSION".into(), "false".into()),
    ])
}

pub(crate) fn not_started(prog: &str, e: &std::io::Error) -> String {
    crate::tools::missing(prog, e).unwrap_or_else(|| format!("{prog}: {e}"))
}

/// `output` with `input` on stdin.
pub fn output_with_stdin(c: &mut Command, input: &[u8]) -> Result<String, String> {
    let prog = c.get_program().to_string_lossy().to_string();
    let mut child = c
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| not_started(&prog, &e))?;
    if let Some(mut i) = child.stdin.take() {
        i.write_all(input).map_err(|e| format!("{prog}: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("{prog}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let first: String = text
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .chars()
            .take(300)
            .collect();
        Err(format!(
            "{prog} exited {}: {first}",
            out.status.code().unwrap_or(-1)
        ))
    }
}

/// Runs a command; stdout on success, otherwise an error naming the exit and stderr's first line.
pub fn output(c: &mut Command) -> Result<String, String> {
    let prog = c.get_program().to_string_lossy().to_string();
    let out = c
        .stdin(Stdio::null())
        .output()
        .map_err(|e| not_started(&prog, &e))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        let first = err
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .chars()
            .take(300)
            .collect::<String>();
        Err(format!(
            "{prog} exited {}: {first}",
            out.status.code().unwrap_or(-1)
        ))
    }
}

pub fn gid_of(group: &str) -> Option<u32> {
    let text = std::fs::read_to_string("/etc/group").ok()?;
    text.lines().find_map(|l| {
        let mut f = l.split(':');
        if f.next()? == group {
            f.nth(1)?.parse().ok()
        } else {
            None
        }
    })
}

/// Total and free bytes of the file system that holds `path`, as a normal user sees them.
pub fn disk_space(path: &std::path::Path) -> std::io::Result<(u64, u64)> {
    let path = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()))?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: path is a C string and stat points to writable memory.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: statvfs initialized the structure on success.
    let stat = unsafe { stat.assume_init() };
    Ok((
        stat.f_blocks.saturating_mul(stat.f_frsize),
        stat.f_bavail.saturating_mul(stat.f_frsize),
    ))
}

/// Writes through a temporary file and a rename, then sets mode and group.
pub fn write_atomic(path: &str, data: &[u8], mode: u32, gid: Option<u32>) -> Result<(), String> {
    let tmp = format!("{path}.tmp.{}", std::process::id());
    std::fs::write(&tmp, data).map_err(|e| format!("write {tmp}: {e}"))?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))
        .map_err(|e| format!("chmod {tmp}: {e}"))?;
    if let Some(g) = gid {
        std::os::unix::fs::chown(&tmp, Some(0), Some(g))
            .map_err(|e| format!("chown {tmp}: {e}"))?;
    }
    std::fs::rename(&tmp, path).map_err(|e| format!("rename {tmp}: {e}"))
}

pub fn ensure_dir(path: &str, mode: u32, uid: u32, gid: Option<u32>) -> Result<(), String> {
    std::fs::create_dir_all(path).map_err(|e| format!("mkdir {path}: {e}"))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|e| format!("chmod {path}: {e}"))?;
    std::os::unix::fs::chown(path, Some(uid), gid).map_err(|e| format!("chown {path}: {e}"))
}

/// Bytes free for an unprivileged writer on the filesystem holding `path`, from `df`.
pub fn df(path: &str) -> Option<(u64, u64)> {
    let out = output(cmd("df").ok()?.args(["-B1", "--output=size,avail", path])).ok()?;
    let line = out.lines().nth(1)?;
    let mut f = line.split_whitespace().map(|x| x.parse::<u64>().ok());
    Some((f.next()??, f.next()??))
}

pub fn du(path: &str, exclude_git: bool) -> Option<u64> {
    let mut c = cmd("du").ok()?;
    c.args(["-sb"]);
    if exclude_git {
        c.arg("--exclude=.git");
    }
    let out = output(c.arg(path)).ok()?;
    out.split_whitespace().next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Credentials planted in a child's environment: names the stand-in creds.env sets, in each
    /// line form, and names of the prefix families it does not set.
    const PLANTED: [(&str, &str); 8] = [
        ("VCENTER_PASSWORD", "plant-01"),
        ("GITHUB_TOKEN", "plant-02"),
        ("GH_PAT", "plant-03"),
        ("SOME_NEW_NAME", "plant 04"),
        ("GUEST_SOMETHING_NEW", "plant-05"),
        ("GITHUB_APP_PRIVATE_KEY", "plant-06"),
        ("FORGE_TOKEN_RW", "plant-07"),
        ("LAST_LINE_NAME", "plant-08"),
    ];

    /// A creds.env as the vault delivery writes it, with the forms a hand edit may add.
    const STAND_IN: &str = "# delivered\n\nVCENTER_PASSWORD=plant-01\n  export GITHUB_TOKEN='plant-02'\nexport\tGH_PAT=\"plant-03\"\nSOME_NEW_NAME='plant 04'\nLAST_LINE_NAME=plant-08";

    #[test]
    fn names_come_from_every_line_form_of_the_file() {
        let names = creds_file_names(STAND_IN).unwrap();
        assert_eq!(
            names.iter().map(String::as_str).collect::<Vec<_>>(),
            [
                "GH_PAT",
                "GITHUB_TOKEN",
                "LAST_LINE_NAME",
                "SOME_NEW_NAME",
                "VCENTER_PASSWORD"
            ]
        );
        // A value with an equals sign, a quote or a hash sign is not a name.
        let names = creds_file_names("A_B='x=y # z'\nexport C=\"#\"\nexportD=1\n").unwrap();
        assert_eq!(
            names.iter().map(String::as_str).collect::<Vec<_>>(),
            ["A_B", "C", "exportD"]
        );
        assert!(names.iter().all(|n| is_cred(&names, n)));
        assert!(!is_cred(&names, "PATH") && !is_cred(&names, "HOME"));
        assert!(is_cred(&names, "GUEST_X") && is_cred(&names, "FORGE_TOKEN_RO"));
    }

    /// A line the parser cannot read could set a name it does not see, so it is an error, and
    /// the error does not carry the line's text (it may be a value).
    #[test]
    fn a_line_that_is_not_name_value_is_an_error() {
        for bad in [
            "plant-09",
            "1ABC=x",
            "A B=x",
            "set -a",
            "declare -x X=1",
            "X='a\nb'",
        ] {
            let e = creds_file_names(bad).unwrap_err();
            assert!(e.contains("is not NAME=value"), "{bad}: {e}");
            assert!(!e.contains("plant"), "{e}");
        }
    }

    /// Absent, the file was not sourced; unreadable by a user other than root, it cannot have
    /// been; any other failure is unknown, and so an error.
    #[test]
    fn the_names_are_unknown_only_when_the_file_could_have_been_sourced() {
        use std::io::{Error, ErrorKind};
        let err = |k| Err(Error::from(k));
        assert_eq!(
            names_from(err(ErrorKind::NotFound), true),
            Ok(BTreeSet::new())
        );
        assert_eq!(
            names_from(err(ErrorKind::NotFound), false),
            Ok(BTreeSet::new())
        );
        assert_eq!(
            names_from(err(ErrorKind::PermissionDenied), false),
            Ok(BTreeSet::new())
        );
        assert!(names_from(err(ErrorKind::PermissionDenied), true).is_err());
        assert!(names_from(err(ErrorKind::InvalidData), false).is_err());
        assert!(names_from(Ok("set -a".into()), false).is_err());
    }

    /// Runs this test binary as a child running only `test`, with the planted credentials and a
    /// stand-in creds.env holding `file`; its stdout.
    fn run_child(test: &str, file: &str) -> String {
        let d = crate::testdir::TempDir::new("creds");
        let f = d.join("creds.env");
        std::fs::write(&f, file).unwrap();
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture", "--test-threads=1"])
            .envs(PLANTED)
            .env("AIRGAP_CREDS_ENV", &f)
            .env("AIRGAP_TEST_KEEP", "keep-me")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(
            out.status.success(),
            "{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        text
    }

    /// A stored login is found after the environment, and is stripped and redacted like it.
    #[test]
    fn a_stored_login_is_looked_up_last_and_never_shown() {
        let d = crate::testdir::TempDir::new("stored");
        let store = Store::at(d.join("credentials.d"));
        store
            .write(
                "sys-00000001",
                &[
                    ("SYS_00000001_PASSWORD", "plant-10"),
                    ("SYS_00000001_USERNAME", "operator"),
                    ("VCENTER_PASSWORD", "plant-11"),
                ],
            )
            .unwrap();
        let creds = d.join("creds.env");
        std::fs::write(&creds, STAND_IN).unwrap();
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "sys::tests::child_stored", "--nocapture"])
            .env("VCENTER_PASSWORD", "plant-01")
            // Set by the unit as well: only the store's name says that it is a login.
            .env("SYS_00000001_PASSWORD", "")
            .env("SYS_00000001_USERNAME", "plant-12")
            .env("AIRGAP_CREDS_ENV", &creds)
            .env("AIRGAP_CREDENTIALS_DIR", d.join("credentials.d"))
            .env("AIRGAP_TEST_KEEP", "keep-me")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(text.contains("AIRGAP_TEST_KEEP=keep-me"), "{text}");
        assert!(text.contains("stored: [redacted] operator"), "{text}");
        assert!(!text.contains("plant-"), "{text}");
    }

    /// The child half of `a_stored_login_is_looked_up_last_and_never_shown`.
    #[test]
    fn child_stored() {
        let Some(directory) = std::env::var_os("AIRGAP_CREDENTIALS_DIR") else {
            return;
        };
        println!("{}", output(&mut cmd("env").unwrap()).unwrap());
        assert_eq!(need("VCENTER_PASSWORD").unwrap(), "plant-01");
        let used = need("SYS_00000001_PASSWORD").unwrap();
        assert_eq!(used, "plant-10");
        assert!(credential("SYS_00000001_NONE").unwrap().is_none());
        // Removing the login does not make what was already used safe to print.
        Store::at(directory.into()).remove("sys-00000001").unwrap();
        let text = crate::alertmail::redact(&format!("{used} operator"), &cred_values().unwrap());
        println!("stored: {text}");
        assert!(need("SYS_00000001_PASSWORD").is_err());
    }

    /// The child spawns `env` through both builders and redacts a text holding every planted
    /// value; no value of a name the file sets, or of a prefix family, reaches either.
    #[test]
    fn no_delivered_credential_reaches_a_child_or_the_redacted_output() {
        let text = run_child("sys::tests::child_env", STAND_IN);
        // Both children really ran env, the redaction ran, and a plain variable still passes.
        assert_eq!(
            text.matches("AIRGAP_TEST_KEEP=keep-me").count(),
            2,
            "{text}"
        );
        assert!(text.contains("redacted: [redacted]"), "{text}");
        for (k, v) in PLANTED {
            assert!(
                !text.contains(v),
                "{k} reached a child or the output: {text}"
            );
        }
    }

    /// The child half of the guard tests; does nothing in a plain run.
    #[test]
    fn child_env() {
        if std::env::var("AIRGAP_TEST_KEEP").is_err() {
            return;
        }
        println!("{}", output(&mut cmd("env").unwrap()).unwrap());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let o = rt
            .block_on(async { tokio_cmd("env").unwrap().output().await })
            .unwrap();
        println!("{}", String::from_utf8_lossy(&o.stdout));
        let all = PLANTED.map(|(_, v)| v).join(" | ");
        let redacted = crate::alertmail::redact(&all, &cred_values().unwrap());
        println!("redacted: {redacted}");
    }

    /// A creds.env whose names cannot all be read: the child spawns nothing and redacts
    /// nothing, and says why.
    #[test]
    fn unknown_names_refuse_every_spawn_and_the_redaction() {
        let file = format!("{STAND_IN}\nset -a\n");
        let text = run_child("sys::tests::child_refused", &file);
        assert!(text.contains("refused all three"), "{text}");
        for (k, v) in PLANTED {
            assert!(!text.contains(v), "{k} reached the output: {text}");
        }
    }

    /// The child half of `unknown_names_refuse_every_spawn_and_the_redaction`.
    #[test]
    fn child_refused() {
        if std::env::var("AIRGAP_TEST_KEEP").is_err() {
            return;
        }
        let errors = [
            cmd("env").err(),
            tokio_cmd("env").err(),
            cred_values().err(),
        ];
        for e in &errors {
            let e = e
                .as_deref()
                .expect("a credential builder ran with unknown names");
            assert!(e.starts_with("refused:") && e.contains("line 8"), "{e}");
        }
        println!("refused all three");
    }

    /// Only the builders here spawn a process, apart from the mail, which clears its environment.
    #[test]
    fn every_spawn_goes_through_the_strip() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut bad = Vec::new();
        let mut stack = vec![dir];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                let all = std::fs::read_to_string(&p).unwrap();
                // Tests spawn their own stand-ins; the shipped code is what runs with credentials.
                let text = all.split("#[cfg(test)]").next().unwrap_or_default();
                let name = p.file_name().unwrap().to_string_lossy().to_string();
                for (i, l) in text.lines().enumerate() {
                    if !l.contains("Command::new(") || l.trim_start().starts_with("//") {
                        continue;
                    }
                    let ok = match name.as_str() {
                        "sys.rs" => true,
                        "alertmail.rs" => text
                            .lines()
                            .skip(i)
                            .take(3)
                            .any(|l| l.contains("env_clear()")),
                        _ => false,
                    };
                    if !ok {
                        bad.push(format!("{}:{}", p.display(), i + 1));
                    }
                }
            }
        }
        assert!(bad.is_empty(), "spawns outside the strip: {bad:?}");
    }
}
