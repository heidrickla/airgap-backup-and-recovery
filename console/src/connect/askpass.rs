//! Lets ssh take a typed password without it being an argument, a variable or a file.
//!
//! ssh starts the program `SSH_ASKPASS` names with its prompt as the only argument and reads the
//! password from its output. That program is this binary: it finds the socket in
//! `AIRGAP_ASKPASS_SOCKET`, passes the prompt on, and prints what the action answers. The action
//! answers one password prompt and closes, so a wrong password is tried once.
use super::secret::{Secret, peer_uid, wait_readable};
use crate::{
    paths::{ASKPASS, CONSOLE_BIN},
    serve::random_hex,
    sys,
};
use std::{
    fs,
    io::{IsTerminal, Read, Write},
    net::Shutdown,
    os::{
        fd::AsRawFd,
        unix::net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Command, ExitCode},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};
use zeroize::Zeroizing;

type Res<T> = Result<T, String>;

const SOCKET: &str = "AIRGAP_ASKPASS_SOCKET";
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX: u64 = 16 * 1024;

/// Options that go with `Askpass::apply`: password sign-in only, asked for once. A host key must
/// already be pinned, since a question about one is never answered here.
pub const OPTIONS: [&str; 10] = [
    "-o",
    "BatchMode=no",
    "-o",
    "StrictHostKeyChecking=yes",
    "-o",
    "PubkeyAuthentication=no",
    "-o",
    "PreferredAuthentications=password,keyboard-interactive",
    "-o",
    "NumberOfPasswordPrompts=1",
];

/// The folder for what ssh takes a login from: in memory, and only root can open it.
pub(super) fn private_folder() -> Res<&'static Path> {
    let folder = Path::new(ASKPASS);
    let parent = folder.parent().ok_or("Invalid password folder.")?;
    sys::ensure_dir(&parent.to_string_lossy(), 0o755, 0, None)?;
    sys::ensure_dir(ASKPASS, 0o700, 0, Some(0))?;
    Ok(folder)
}

/// Holds a password ready for one ssh. Dropping it removes the socket and wipes the password.
pub struct Askpass {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Askpass {
    pub fn start(password: &Secret) -> Res<Self> {
        Self::start_in(private_folder()?, password)
    }

    /// `folder` is private to this process's user.
    fn start_in(folder: &Path, password: &Secret) -> Res<Self> {
        let failed = |e: std::io::Error| format!("Cannot hand the password to ssh: {e}");
        let path = folder.join(format!("{}.sock", random_hex(8)));
        let listener = UnixListener::bind(&path).map_err(failed)?;
        let mut askpass = Self {
            path,
            stop: Arc::default(),
            thread: None,
        };
        listener.set_nonblocking(true).map_err(failed)?;
        let password = Zeroizing::new(password.expose().to_string());
        let stop = askpass.stop.clone();
        askpass.thread = Some(std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                wait_readable(listener.as_raw_fd(), Duration::from_millis(100));
                if let Ok((stream, _)) = listener.accept()
                    && answer(stream, &password).unwrap_or(false)
                {
                    return;
                }
            }
        }));
        Ok(askpass)
    }

    /// Points `ssh` at this socket. Add `OPTIONS` to its arguments as well, before the host.
    pub fn apply(&self, ssh: &mut Command) {
        // A package upgrade during the run replaces the file this process was started from.
        let program = std::env::current_exe()
            .ok()
            .filter(|p| p.is_file())
            .unwrap_or_else(|| CONSOLE_BIN.into());
        ssh.env("SSH_ASKPASS", program)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env(SOCKET, &self.path);
    }
}

impl Drop for Askpass {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = fs::remove_file(&self.path);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Whether ssh is asking for the account's password, and not to accept a host key or to choose a
/// new password.
fn asks_password(prompt: &str) -> bool {
    let prompt = prompt.to_lowercase();
    prompt.contains("password")
        && prompt.trim_end().ends_with(':')
        && !["yes/no", "new password", "old password", "retype"]
            .iter()
            .any(|other| prompt.contains(other))
}

/// Answers one connection; true once the password was given.
fn answer(mut stream: UnixStream, password: &str) -> std::io::Result<bool> {
    // SAFETY: geteuid takes no arguments and cannot fail.
    if peer_uid(&stream)? != unsafe { libc::geteuid() } {
        return Ok(false);
    }
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let mut prompt = String::new();
    Read::by_ref(&mut stream)
        .take(4096)
        .read_to_string(&mut prompt)?;
    if !asks_password(&prompt) {
        return Ok(false);
    }
    stream.write_all(password.as_bytes())?;
    Ok(true)
}

/// What `main` runs before it looks at a subcommand: Some when ssh started this process for a
/// password. `airgap-console askpass` does the same and explains itself to a person.
pub fn requested(args: &[String]) -> Option<ExitCode> {
    let named = args.first().is_some_and(|a| a == "askpass");
    let Some(socket) = std::env::var_os(SOCKET) else {
        if named && !args.iter().any(|a| a == "--help" || a == "-h") {
            eprintln!("ssh starts airgap-console askpass while a system is being connected.");
            return Some(ExitCode::from(2));
        }
        return None;
    };
    let prompt = args.get(usize::from(named)).map_or("", String::as_str);
    let mut out = std::io::stdout();
    // Set by ssh for a question that takes no password.
    let question = std::env::var_os("SSH_ASKPASS_PROMPT").is_some();
    if question || out.is_terminal() {
        return Some(ExitCode::FAILURE);
    }
    let printed = fetch(Path::new(&socket), prompt).and_then(|password| {
        out.write_all(password.as_bytes())?;
        out.write_all(b"\n")?;
        out.flush()
    });
    Some(match printed {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    })
}

fn fetch(socket: &Path, prompt: &str) -> std::io::Result<Zeroizing<String>> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    stream.write_all(prompt.as_bytes())?;
    stream.shutdown(Shutdown::Write)?;
    let mut password = Zeroizing::new(String::with_capacity(MAX as usize));
    stream.take(MAX).read_to_string(&mut password)?;
    if password.is_empty() {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    Ok(password)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;

    const PROMPT: &str = "backup@lab.example's password: ";
    const MARKER: &str = "MARKER-91ce";

    fn secret() -> Secret {
        serde_json::from_str(&format!("{MARKER:?}")).unwrap()
    }

    #[test]
    fn a_password_is_given_once() {
        let d = TempDir::short("askpass-once");
        let askpass = Askpass::start_in(&d, &secret()).unwrap();
        assert_eq!(*fetch(&askpass.path, PROMPT).unwrap(), MARKER);
        assert!(fetch(&askpass.path, PROMPT).is_err());
        drop(askpass);
        assert_eq!(fs::read_dir(&*d).unwrap().count(), 0);
    }

    #[test]
    fn only_a_password_prompt_is_answered() {
        let d = TempDir::short("askpass-prompt");
        let askpass = Askpass::start_in(&d, &secret()).unwrap();
        for prompt in [
            "",
            "The authenticity of host 'password:' can't be established. Continue (yes/no/[fingerprint])? password:",
            "Are you sure you want to continue connecting (yes/no)? ",
            "Verification code: ",
            "backup@lab.example's new password: ",
            "Retype password: ",
        ] {
            assert!(fetch(&askpass.path, prompt).is_err(), "{prompt}");
        }
        // The refusals did not use up the answer.
        assert_eq!(
            *fetch(&askpass.path, "(backup@lab.example) Password: ").unwrap(),
            MARKER
        );
    }

    #[test]
    fn ssh_is_told_where_to_ask_and_never_the_password() {
        let d = TempDir::short("askpass-apply");
        let askpass = Askpass::start_in(&d, &secret()).unwrap();
        let mut ssh = sys::cmd("ssh").unwrap();
        ssh.args(OPTIONS);
        askpass.apply(&mut ssh);
        let shown = format!(
            "{:?} {:?}",
            ssh.get_args().collect::<Vec<_>>(),
            ssh.get_envs().collect::<Vec<_>>()
        );
        assert!(!shown.contains("MARKER"), "{shown}");
        assert!(shown.contains("SSH_ASKPASS_REQUIRE"), "{shown}");
        assert!(shown.contains("StrictHostKeyChecking=yes"), "{shown}");
    }
}
