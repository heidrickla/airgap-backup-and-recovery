//! Puts Airgap's backup program on a computer that needs one of its own, over the same login
//! that connected it, and updates or removes it the same way.
//!
//! An ordinary server never needs this: `source.rs` reads it over SSH. The program is for a
//! computer that is often off or away, which has to start its backups itself. It backs up ZFS
//! folders straight to Backblaze B2.
use super::ssh::Session;
use std::{fmt::Write as _, fs, path::Path};
use zeroize::Zeroizing;

type Res<T> = Result<T, String>;

const SCRIPT: &str = include_str!("worker.sh");
/// Where the package keeps what is sent.
pub(crate) const PROGRAMS: &str = "/usr/bin";
pub(crate) const UNITS: &str = "/usr/share/airgap/workstation";
const NAMES: [&str; 2] = ["airgap-engine", "airgap-console"];
const SERVICE: &str = "airgap-engine-tree-backup.service";
const TIMER: &str = "airgap-engine-tree-backup.timer";
const SHIPPED: [&str; 5] = [
    SERVICE,
    "airgap-engine-tree-scrub.service",
    "airgap-engine-tree-scrub.timer",
    "airgap-workstation-request@.service",
    "airgap-workstation-full@.service",
];
/// The package leaves a workstation's schedule to its administrator. A pushed one has none.
const TIMER_TEXT: &str = "[Unit]\nDescription=Daily Airgap backup of this computer\n\n[Timer]\n\
    OnCalendar=daily\nRandomizedDelaySec=1h\nPersistent=true\n\n[Install]\nWantedBy=timers.target\n";
const HOME: &str = "/usr/local/libexec/airgap";

/// What the program needs to know before its first run.
pub(crate) struct Setup<'a> {
    /// `/etc/airgap-engine/workstation.json`.
    pub config: &'a [u8],
    /// The Backblaze account and the key of the encrypted store. The computer keeps both only
    /// in a form that it alone can read.
    pub b2: &'a Zeroizing<Vec<u8>>,
    pub store_key: &'a Zeroizing<Vec<u8>>,
}

fn sha256(file: &Path) -> Res<String> {
    let name = file.display();
    let bytes = fs::read(file).map_err(|e| format!("Cannot read {name}: {e}"))?;
    Ok(ring::digest::digest(&ring::digest::SHA256, &bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Base64 in lines, so no content can end the here-document that carries it.
fn wrapped(bytes: &[u8]) -> Zeroizing<String> {
    let whole = Zeroizing::new(crate::b2meta::base64(bytes));
    let mut text = Zeroizing::new(String::with_capacity(whole.len() + whole.len() / 76 + 2));
    for line in whole.as_bytes().chunks(76) {
        text.push_str(std::str::from_utf8(line).expect("base64 is ASCII"));
        text.push('\n');
    }
    text
}

fn unit_files(folder: &Path) -> Res<Vec<(&'static str, String)>> {
    let mut units = vec![(TIMER, TIMER_TEXT.to_owned())];
    for name in SHIPPED {
        let text = fs::read_to_string(folder.join(name)).map_err(|e| {
            format!("This backup server's own copy of {name} cannot be read ({e}). Reinstall the Airgap package on it, then try again.")
        })?;
        units.push((
            name,
            text.replace("/usr/bin/airgap-", &format!("{HOME}/airgap-")),
        ));
    }
    Ok(units)
}

/// Fills in the script. `sent` holds a path on the computer and the SHA-256 for each program.
fn script(
    verb: &str,
    units: &[(&str, String)],
    sent: &[(String, String)],
    setup: Option<&Setup>,
) -> Zeroizing<String> {
    let mut take = String::new();
    for ((path, digest), name) in sent.iter().zip(NAMES) {
        let _ = writeln!(take, "    take '{path}' {digest} {name}");
    }
    let secrets = setup.map_or(0, |s| s.b2.len() + s.store_key.len() + s.config.len());
    let mut files = Zeroizing::new(String::with_capacity(64 * 1024 + 2 * secrets));
    let mut add = |command: &str, body: &[u8]| {
        files.push_str("    ");
        files.push_str(command);
        files.push_str(" <<'AIRGAP-FILE' || fail no-work-space\n");
        files.push_str(&wrapped(body));
        files.push_str("AIRGAP-FILE\n");
    };
    for (name, text) in units {
        add(&format!("base64 -d >\"$UNITS/{name}\""), text.as_bytes());
    }
    if let Some(setup) = setup {
        add(
            "mkdir -p \"$SETTINGS\" && base64 -d >\"$SETTINGS/workstation.json\"",
            setup.config,
        );
        add("secret airgap-workstation-b2.json", setup.b2);
        add("secret airgap-workstation-store-key", setup.store_key);
    }
    let names: Vec<_> = [TIMER].iter().chain(&SHIPPED).copied().collect();
    let sent: Vec<_> = sent.iter().map(|(path, _)| format!("'{path}'")).collect();
    let text = SCRIPT
        .replace("@VERB@", verb)
        .replace("@SERVICE@", SERVICE)
        .replace(
            "@TIMERS@",
            &format!("{TIMER} airgap-engine-tree-scrub.timer"),
        )
        .replace("@UNITS@", &names.join(" "))
        .replace("@SENT@", &sent.join(" "))
        .replace("@TAKE@\n", &take);
    let (before, after) = text
        .split_once("@FILES@\n")
        .expect("the script has the mark");
    let mut whole = Zeroizing::new(String::with_capacity(text.len() + files.len()));
    whole.push_str(before);
    whole.push_str(&files);
    whole.push_str(after);
    whole
}

/// Installs the program, starts it, and returns its first report. A push that fails at any
/// step leaves the computer as it was.
pub(crate) fn push(session: &Session, setup: &Setup, say: &mut dyn FnMut(&str)) -> Res<String> {
    let from = (Path::new(PROGRAMS), Path::new(UNITS));
    send(from, session, Some(setup), say)
}

/// Replaces the program with this backup server's version. Its settings and keys stay.
pub(crate) fn update(session: &Session, say: &mut dyn FnMut(&str)) -> Res<String> {
    let from = (Path::new(PROGRAMS), Path::new(UNITS));
    send(from, session, None, say)
}

fn send(
    (programs, units): (&Path, &Path),
    session: &Session,
    setup: Option<&Setup>,
    say: &mut dyn FnMut(&str),
) -> Res<String> {
    let units = unit_files(units)?;
    let digests = NAMES
        .iter()
        .map(|name| sha256(&programs.join(name)))
        .collect::<Res<Vec<_>>>()?;
    say("Copy the backup program to it");
    let mut sent = Vec::new();
    let result = (|| {
        for (name, digest) in NAMES.iter().zip(digests) {
            sent.push((session.upload(&programs.join(name))?, digest));
        }
        say("Check it, install it and wait for its first report");
        let verb = if setup.is_some() { "install" } else { "update" };
        let lines = session.as_root(&script(verb, &units, &sent, setup), "15m")?;
        lines
            .iter()
            .find_map(|l| l.strip_prefix("@report\t"))
            .map(str::to_owned)
            .ok_or_else(|| "The program is installed but sent no report. Try again.".to_owned())
    })();
    // The script removes these too. This is for a script that never started.
    for (path, _) in &sent {
        session.discard(path);
    }
    result
}

/// Takes the program, its settings and its keys off the computer. Backups are elsewhere and
/// stay. Returns how many of its snapshots are still on the computer's disks.
pub(crate) fn remove(session: &Session, say: &mut dyn FnMut(&str)) -> Res<u64> {
    say("Stop the backup program and remove it");
    let lines = session.as_root(&script("remove", &[], &[], None), "5m")?;
    Ok(lines
        .iter()
        .find_map(|l| l.strip_prefix("@snapshots\t")?.parse().ok())
        .unwrap_or(0))
}

#[cfg(test)]
#[path = "worker_tests.rs"]
mod tests;
