//! System services are changed only after the administrator accepts the plan.
use super::Result;
use crate::{paths::*, sys};
use std::{fs, path::Path, process::Command};

const UNIT: &str = "airgap-console.service";
pub(super) const RULE: &str = "/etc/polkit-1/rules.d/50-airgap-console.rules";
pub(super) const TEMPLATE: &str = "/usr/share/airgap/50-airgap-console.rules";

pub(super) fn command(program: &str) -> Command {
    let mut cmd = sys::isolated_cmd(program);
    cmd.env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("HOME", "/root");
    cmd
}

fn run(prog: &str, args: &[&str]) -> Result<()> {
    let status = command(prog)
        .args(args)
        .status()
        .map_err(|e| format!("Cannot run {prog}: {e}"))?;
    if !status.success() {
        return Err(format!("{prog} {} failed ({status}).", args[0]));
    }
    Ok(())
}

fn property(name: &str) -> Result<String> {
    unit_property(UNIT, name)
}

fn unit_property(unit: &str, name: &str) -> Result<String> {
    let output = command("systemctl")
        .args(["show", "--value", "-p", name, unit])
        .output()
        .map_err(|e| format!("Cannot check {unit}: {e}"))?;
    if !output.status.success() {
        return Err("Run setup on the Linux server that runs systemd.".into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub(super) fn running() -> Result<bool> {
    match property("ActiveState")?.as_str() {
        "active" => Ok(true),
        "inactive" | "failed" => Ok(false),
        "activating" if property("SubState")? == "auto-restart" => Ok(false),
        _ => Err("The Console service is changing state. Retry when it settles.".into()),
    }
}

pub(super) fn check_unit() -> Result<()> {
    if std::env::var_os("AIRGAP_SITE").is_some() {
        return Err(
            "This server uses a custom AIRGAP_SITE. Setup manages the packaged paths only.".into(),
        );
    }
    if !Path::new(CONSOLE_BIN).is_file()
        || !Path::new("/usr/lib/systemd/system/airgap-console.service").is_file()
    {
        return Err("Install the Airgap package on the backup server first.".into());
    }
    if !matches!(
        property("FragmentPath")?.as_str(),
        "/usr/lib/systemd/system/airgap-console.service"
            | "/lib/systemd/system/airgap-console.service"
    ) || property("User")? != GROUP
        || property("Group")? != GROUP
        || !property("DropInPaths")?.is_empty()
    {
        return Err("This server overrides the packaged Console service. Review systemctl cat airgap-console before using setup.".into());
    }
    Ok(())
}

pub(super) fn enabled() -> Result<bool> {
    match property("UnitFileState")?.as_str() {
        "enabled" => Ok(true),
        "disabled" => Ok(false),
        _ => Err("The Console service has a custom startup policy. Review systemctl is-enabled airgap-console.".into()),
    }
}

pub(super) fn reload() -> Result<()> {
    run("systemctl", &["daemon-reload"])
}
/// The Console asks systemd over D-Bus to start its jobs. A minimal Debian gets D-Bus with the
/// packages this setup installs, and would start it only at the next boot.
pub(super) fn start_bus() -> Result<()> {
    run("systemctl", &["start", "dbus.socket"])
}
pub(super) fn enable() -> Result<()> {
    run("systemctl", &["enable", UNIT])
}
pub(super) fn disable() -> Result<()> {
    run("systemctl", &["disable", UNIT])
}

const TIMER: &str = "airgap-inventory.timer";
const SCAN: &str = "airgap-inventory.service";

pub(super) fn unused_inventory() -> Result<bool> {
    for unit in [TIMER, SCAN] {
        let path = unit_property(unit, "FragmentPath")?;
        if !unit_property(unit, "DropInPaths")?.is_empty()
            || !["/usr/lib", "/lib"]
                .iter()
                .any(|root| path == format!("{root}/systemd/system/{unit}"))
            || !matches!(
                unit_property(unit, "ActiveState")?.as_str(),
                "inactive" | "failed"
            )
        {
            return Ok(false);
        }
    }
    Ok(unit_property(TIMER, "UnitFileState")? == "disabled")
}

pub(super) fn start_inventory() -> Result<()> {
    if !unused_inventory()? {
        return Err(
            "Inventory scheduling changed during setup. Check the existing schedule.".into(),
        );
    }
    run("systemctl", &["start", SCAN])?;
    if !Path::new(INVENTORY).is_file() {
        return Err("Airgap could not read the first inventory.".into());
    }
    run("systemctl", &["enable", "--now", TIMER])
}

pub(super) fn undo_inventory() -> Result<()> {
    run("systemctl", &["disable", "--now", TIMER])
}
pub(super) fn start() -> Result<()> {
    run("systemctl", &["start", UNIT])
}
pub(super) fn stop() -> Result<()> {
    run("systemctl", &["stop", UNIT])
}

/// The web process must be a dedicated, local, non-login user. Its group can read
/// the TLS key and the sign-in configuration.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Account {
    pub uid: u32,
    pub gid: u32,
}

fn lookup(database: &str) -> Result<Option<String>> {
    let result = command("getent")
        .args([database, GROUP])
        .output()
        .map_err(|e| e.to_string())?;
    match result.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8_lossy(&result.stdout)
                .trim_end()
                .to_string(),
        )),
        Some(2) => Ok(None),
        _ => Err(format!("Could not check the airgap entry in {database}.")),
    }
}

pub(super) fn account() -> Result<Option<Account>> {
    let user = lookup("passwd")?;
    let group = lookup("group")?;
    if user.is_none() && group.is_none() {
        return Ok(None);
    }
    let local =
        |file, entry: &str| fs::read_to_string(file).is_ok_and(|s| s.lines().any(|l| l == entry));
    let invalid = "The existing airgap user or group is shared or can sign in. Keep it separate from the Console service account.";
    let (Some(user), Some(group)) = (user, group) else {
        return Err(invalid.into());
    };
    let fields: Vec<_> = user.split(':').collect();
    let groups: Vec<_> = group.split(':').collect();
    if fields.len() != 7
        || groups.len() != 4
        || !local("/etc/passwd", &user)
        || !local("/etc/group", &group)
        || !matches!(
            fields[6],
            "/usr/sbin/nologin"
                | "/sbin/nologin"
                | "/usr/bin/nologin"
                | "/bin/false"
                | "/usr/bin/false"
        )
        || fields[3] != groups[2]
        || !matches!(groups[3], "" | "airgap")
    {
        return Err(invalid.into());
    }
    let uid = fields[2].parse().map_err(|_| invalid)?;
    let gid = fields[3].parse().map_err(|_| invalid)?;
    let users = fs::read_to_string("/etc/passwd").map_err(|e| e.to_string())?;
    if uid == 0
        || gid == 0
        || users.lines().any(|s| {
            let f: Vec<_> = s.split(':').collect();
            f.len() == 7 && f[0] != GROUP && (f[2] == fields[2] || f[3] == fields[3])
        })
    {
        return Err(invalid.into());
    }
    Ok(Some(Account { uid, gid }))
}

pub(super) fn prepare_account() -> Result<Account> {
    if let Some(a) = account()? {
        return Ok(a);
    }
    run(
        "systemd-sysusers",
        &[
            "--inline",
            "u airgap - \"Airgap Console\" /var/lib/airgap-console",
        ],
    )?;
    account()?.ok_or("The airgap service account was not created.".into())
}

// The same package also runs on workers which have no web interface. Only a
// server running setup needs the tools for HTTPS checks and job authorization.
pub(super) fn required_packages() -> Vec<&'static str> {
    let mut missing = Vec::new();
    if !Path::new("/usr/lib/systemd/system/polkit.service").is_file() {
        missing.push(if Path::new("/usr/bin/pacman").is_file() {
            "polkit"
        } else {
            "polkitd"
        });
    }
    if !Path::new("/usr/bin/curl").is_file() {
        missing.push("curl");
    }
    // Adding a server by its address needs both.
    if !["ssh", "ssh-keyscan"]
        .iter()
        .all(|p| Path::new("/usr/bin").join(p).is_file())
    {
        missing.push(if Path::new("/usr/bin/pacman").is_file() {
            "openssh"
        } else {
            "openssh-client"
        });
    }
    if !Path::new("/etc/ssl/certs/ca-certificates.crt").is_file() {
        missing.push("ca-certificates");
    }
    if !["/usr/bin", "/usr/sbin"]
        .iter()
        .any(|p| Path::new(p).join("ip").is_file())
    {
        missing.push("iproute2");
    }
    if !Path::new("/usr/bin/findmnt").is_file()
        || !["/usr/bin", "/usr/sbin"]
            .iter()
            .any(|p| Path::new(p).join("runuser").is_file())
    {
        missing.push("util-linux");
    }
    missing
}

/// Whether a service finds this program, by the path systemd gives it.
pub(super) fn installed(program: &str) -> bool {
    ["/usr/local/sbin", "/usr/local/bin", "/usr/sbin", "/usr/bin"]
        .iter()
        .any(|dir| Path::new(dir).join(program).is_file())
}

pub(super) fn package_command() -> Result<Option<(&'static str, Vec<&'static str>)>> {
    let needed = required_packages();
    if needed.is_empty() {
        return Ok(None);
    }
    let Some((program, mut args)) = installer() else {
        return Err(format!(
            "Install these packages for the Console, then run setup again: {}",
            needed.join(", ")
        ));
    };
    args.extend(needed);
    Ok(Some((program, args)))
}

/// This distribution's package manager and the arguments that add packages without removing any.
pub(crate) fn installer() -> Option<(&'static str, Vec<&'static str>)> {
    if Path::new("/usr/bin/pacman").is_file() {
        Some(("pacman", vec!["-S", "--needed"]))
    } else if Path::new("/usr/bin/apt-get").is_file() {
        Some(("apt-get", vec!["install", "--no-remove"]))
    } else {
        None
    }
}

pub(super) fn install(program: &str, args: &[&str]) -> Result<()> {
    run(program, args)?;
    check_packages()
}

pub(super) fn check_packages() -> Result<()> {
    let missing = required_packages();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "Missing Console packages: {}. Run setup with access to your distribution's package repository or local package cache.",
            missing.join(", ")
        ))
    }
}
