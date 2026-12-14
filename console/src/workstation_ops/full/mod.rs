//! One-time independent workstation backup handoff from the forced SSH receiver to systemd.
use super::*;

pub(super) const PREFIX: &str = "airgap-workstation-full@";
const RESERVATIONS: &str = "/var/lib/airgap-engine/workstation-full-requests";

pub(super) fn installed() -> bool {
    crate::maintenance::unit_file_exists(PREFIX)
}

pub(super) fn unit(request: &str, after: &str) -> String {
    format!("{PREFIX}{request}.{after}.service")
}

pub(super) fn unit_binding(unit: &str) -> Option<(&str, &str)> {
    instance(unit.strip_prefix(PREFIX)?.strip_suffix(".service")?)
}

fn instance(suffix: &str) -> Option<(&str, &str)> {
    let (id, after) = suffix.split_once('.')?;
    (validate::id_ok(id) && valid_run(after)).then_some((id, after))
}

pub(super) fn reserve(id: &str, after: &str) -> Result<(), Refusal> {
    let root = Path::new(RESERVATIONS);
    private_dir(root)?;
    reserve_in(root, id, after)
}

fn reserve_in(root: &Path, id: &str, after: &str) -> Result<(), Refusal> {
    if !validate::id_ok(id) || !valid_run(after) {
        return Err(Refusal::Invalid);
    }
    create_once(root, &format!("{id}.request"), after.as_bytes())?;
    create_once(root, &format!("{after}.requested"), id.as_bytes()).map_err(|err| {
        if err == Refusal::Duplicate {
            Refusal::BaselineReserved
        } else {
            err
        }
    })
}

fn create_once(root: &Path, name: &str, value: &[u8]) -> Result<(), Refusal> {
    let mut file = exclusive_file(&root.join(name)).map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists {
            Refusal::Duplicate
        } else {
            Refusal::Unavailable
        }
    })?;
    // Reserve the baseline on persistent storage before handing off to systemd.
    file.write_all(value)
        .and_then(|()| file.sync_all())
        .and_then(|()| File::open(root)?.sync_all())
        .map_err(|_| Refusal::Unavailable)
}

fn check_binding(root: &Path, owner: u32, name: &str, value: &str) -> Result<(), Refusal> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join(name))
        .map_err(|_| Refusal::Unavailable)?;
    let md = file.metadata().map_err(|_| Refusal::Unavailable)?;
    if !md.is_file()
        || md.uid() != owner
        || md.mode() & 0o077 != 0
        || md.nlink() != 1
        || read_limit(file, 64).map_err(|_| Refusal::Unavailable)? != value.as_bytes()
    {
        return Err(Refusal::Invalid);
    }
    Ok(())
}

fn consume(root: &Path, owner: u32, id: &str, after: &str) -> Result<(), Refusal> {
    check_binding(root, owner, &format!("{after}.requested"), id)?;
    check_binding(root, owner, &format!("{id}.request"), after)?;
    create_once(root, &format!("{after}.started"), id.as_bytes())
}

fn writer(command: &[String], after: &str) -> Result<Command, Refusal> {
    let (program, configured) = command.split_first().ok_or(Refusal::Unavailable)?;
    if !Path::new(program).is_absolute() || !valid_run(after) {
        return Err(Refusal::Invalid);
    }
    let mut seen = BTreeSet::new();
    let (pairs, tail) = configured.as_chunks::<2>();
    if !tail.is_empty()
        || pairs.iter().any(|[flag, value]| {
            !seen.insert(flag)
                || !match flag.as_str() {
                    "--jobs" => value.parse::<u8>().is_ok_and(|n| (1..=12).contains(&n)),
                    "--upload-jobs" => {
                        value == "auto" || value.parse::<u8>().is_ok_and(|n| (1..=4).contains(&n))
                    }
                    "--backend" => matches!(value.as_str(), "cpu" | "gpu"),
                    "--adapter" => {
                        !value.is_empty()
                            && value.len() <= 200
                            && !value.starts_with('-')
                            && !value.chars().any(char::is_control)
                    }
                    _ => false,
                }
        })
    {
        return Err(Refusal::Invalid);
    }
    let mut cmd = sys::cmd(program).map_err(|_| Refusal::Unavailable)?;
    cmd.arg("tree-backup")
        .args(configured)
        .args(["--full-after", after])
        .env("AIRGAP_WORKSTATION_RECEIPTS", "1");
    Ok(cmd)
}

fn supports_full(path: &str) -> bool {
    system_command(path)
        .and_then(|mut cmd| system_output(cmd.arg("--help")))
        .is_ok_and(|help| {
            String::from_utf8_lossy(&help)
                .lines()
                .any(|line| line.starts_with("airgap-engine tree-backup [--full-after LAST_RUN]"))
        })
}

pub(crate) fn launch(args: &[String]) -> ExitCode {
    use std::os::unix::process::CommandExt;
    let prepare = || {
        let (instance_name, config) = args.split_first().ok_or(Refusal::Invalid)?;
        let (id, after) = instance(instance_name).ok_or(Refusal::Invalid)?;
        let root = Path::new(RESERVATIONS);
        private_dir(root)?;
        let command = writer(config, after)?;
        if !supports_full(&config[0]) {
            return Err(Refusal::UnsupportedFull);
        }
        consume(root, 0, id, after)?;
        Ok(command)
    };
    match prepare() {
        Ok(mut command) => {
            let _ = command.exec();
            eprintln!("Could not launch the configured independent workstation writer");
        }
        Err(reason) => eprintln!("{}", reason.message()),
    }
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests;
