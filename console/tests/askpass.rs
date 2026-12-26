//! The password reaches ssh's askpass program over its socket, and only its standard output.
use std::{
    io::{Read, Write},
    os::unix::net::UnixListener,
    path::PathBuf,
    process::{Command, Output},
};

const PROMPT: &str = "backup@lab.example's password: ";

struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn askpass(folder: &Folder, args: &[&str], environment: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_airgap-console"))
        .env_clear()
        .env("AIRGAP_ASKPASS_SOCKET", folder.0.join("socket"))
        .envs(environment.iter().copied())
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn the_program_ssh_starts_prints_what_the_socket_answers() {
    // A socket path may have 107 bytes, and a build's temp dir can be longer by itself.
    let folder = Folder(format!("/tmp/airgap-askpass-{}", std::process::id()).into());
    std::fs::create_dir_all(&folder.0).unwrap();
    // Nothing listens yet: no output, and a failure that makes ssh give up.
    let none = askpass(&folder, &[PROMPT], &[]);
    assert!(!none.status.success() && none.stdout.is_empty() && none.stderr.is_empty());

    let listener = UnixListener::bind(folder.0.join("socket")).unwrap();
    let server = std::thread::spawn(move || {
        for reply in ["given one", "given two", ""] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut prompt = String::new();
            stream.read_to_string(&mut prompt).unwrap();
            assert_eq!(prompt, PROMPT);
            stream.write_all(reply.as_bytes()).unwrap();
        }
    });
    // ssh passes only the prompt; the subcommand form does the same.
    assert_eq!(askpass(&folder, &[PROMPT], &[]).stdout, b"given one\n");
    // A question ssh marks as taking no password never reaches the socket, which
    // still has an answer to give.
    let question = askpass(&folder, &[PROMPT], &[("SSH_ASKPASS_PROMPT", "confirm")]);
    assert!(!question.status.success() && question.stdout.is_empty());
    assert_eq!(
        askpass(&folder, &["askpass", PROMPT], &[]).stdout,
        b"given two\n"
    );
    let refused = askpass(&folder, &[PROMPT], &[]);
    assert!(!refused.status.success() && refused.stdout.is_empty());
    server.join().unwrap();
}

#[test]
fn a_person_who_runs_it_is_told_what_it_is() {
    let out = Command::new(env!("CARGO_BIN_EXE_airgap-console"))
        .env_clear()
        .arg("askpass")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("ssh starts"));
}
