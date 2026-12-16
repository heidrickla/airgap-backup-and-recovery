//! Resolve help before looking up a repository, opening a device or running a job.
use std::ffi::OsStr;
use std::io::{self, Write};
use std::process::ExitCode;

const NAME: &str = env!("CARGO_PKG_NAME");

fn print(text: &str) -> ExitCode {
    let mut out = io::stdout().lock();
    match writeln!(out, "{text}").and_then(|()| out.flush()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            let _ = writeln!(io::stderr().lock(), "{NAME}: {e}");
            ExitCode::FAILURE
        }
    }
}

pub fn information(args: &[impl AsRef<OsStr>], usage: &str) -> Option<ExitCode> {
    let help = |arg: &OsStr| arg == "--help" || arg == "-h";
    let version = |arg: &OsStr| arg == "--version" || arg == "-V";
    match args {
        [flag] if version(flag.as_ref()) => {
            return Some(print(concat!(
                env!("CARGO_PKG_NAME"),
                " ",
                env!("CARGO_PKG_VERSION")
            )));
        }
        [flag] if help(flag.as_ref()) => {
            return Some(print(&format!(
                "{NAME} --help | COMMAND --help | --version\n{usage}"
            )));
        }
        [command, flag] if help(flag.as_ref()) => {
            let mut lines = Vec::new();
            let mut selected = false;
            for line in usage.lines() {
                if !line.starts_with(' ') {
                    selected = line
                        .strip_prefix(NAME)
                        .and_then(|s| s.strip_prefix(' '))
                        .and_then(|s| s.split_whitespace().next())
                        .is_some_and(|word| command.as_ref() == word);
                }
                if selected {
                    lines.push(line);
                }
            }
            if !lines.is_empty() {
                return Some(print(&lines.join("\n")));
            }
        }
        _ => {}
    }
    if args
        .iter()
        .any(|arg| help(arg.as_ref()) || version(arg.as_ref()))
    {
        let _ = writeln!(io::stderr().lock(), "Run {NAME} --help for command syntax");
        return Some(ExitCode::from(2));
    }
    None
}
