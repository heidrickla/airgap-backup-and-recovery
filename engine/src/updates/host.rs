use super::Res;
use super::policy::{Artifact, Config, PACKAGE, Platform, Role};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const CONSOLE: &str = "airgap-console.service";
// Runtime control fragments take precedence over administrator units in /etc.
const RUNTIME_UNITS: &str = "/run/systemd/system.control";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Package {
    pub(super) name: String,
    pub(super) version: String,
    pub(super) arch: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(super) struct Window {
    pub(super) jobs: BTreeSet<String>,
    pub(super) timers: BTreeSet<String>,
    pub(super) console: bool,
}

pub(super) struct Host {
    pub(super) platform: Platform,
    pub(super) arch: String,
}

impl Host {
    pub(super) fn detect(role: Role) -> Res<Self> {
        let os = fs::read_to_string("/etc/os-release")
            .map_err(|e| format!("Cannot identify OS: {e}"))?;
        let id = os
            .lines()
            .find_map(|line| line.strip_prefix("ID="))
            .map(|s| s.trim_matches('"'));
        let (platform, arch) = match (role, id) {
            (Role::Worker, _) => (Platform::Linux, std::env::consts::ARCH.into()),
            (Role::Server, Some("debian" | "ubuntu")) => (
                Platform::Debian,
                query(
                    cmd("/usr/bin/dpkg").arg("--print-architecture"),
                    "Debian architecture",
                )?
                .trim()
                .into(),
            ),
            (Role::Server, Some("arch")) => (Platform::Arch, std::env::consts::ARCH.into()),
            _ => return Err("Unsupported operating system for an Airgap update server".into()),
        };
        Ok(Self { platform, arch })
    }

    pub(super) fn installed(&self) -> Res<Package> {
        let (version, arch) = match self.platform {
            Platform::Debian => {
                let fields = query(
                    cmd("/usr/bin/dpkg-query").args([
                        "--show",
                        "--showformat=${db:Status-Status}\t${Version}\t${Architecture}\n",
                        "--",
                        PACKAGE,
                    ]),
                    "installed Airgap package",
                )?;
                let mut parts = fields.trim_end().split('\t');
                match (parts.next(), parts.next(), parts.next(), parts.next()) {
                    (Some("installed"), Some(version), Some(arch), None) => {
                        (version.into(), arch.into())
                    }
                    _ => return Err("Airgap Debian package is not fully installed".into()),
                }
            }
            Platform::Arch => {
                let pkg = arch_fields(&query(
                    cmd("/usr/bin/pacman").args(["--query", "--info", "--", PACKAGE]),
                    "installed Airgap package",
                )?)?;
                return Ok(pkg);
            }
            Platform::Linux => {
                return Err("Workers can only update enrolled Airgap binaries".into());
            }
        };
        Ok(Package {
            name: PACKAGE.into(),
            version,
            arch,
        })
    }

    pub(super) fn inspect(&self, path: &Path) -> Res<Package> {
        match self.platform {
            Platform::Debian => {
                let fields = query(
                    cmd("/usr/bin/dpkg-deb")
                        .args([
                            "--show",
                            "--showformat=${Package}\t${Version}\t${Architecture}\n",
                        ])
                        .arg(path),
                    "reviewed Debian artifact metadata",
                )?;
                let fields: Vec<_> = fields.trim_end().split('\t').collect();
                if let [name, version, arch] = fields.as_slice() {
                    Ok(Package {
                        name: (*name).into(),
                        version: (*version).into(),
                        arch: (*arch).into(),
                    })
                } else {
                    Err("Invalid Debian package metadata".into())
                }
            }
            Platform::Arch => arch_fields(&query(
                cmd("/usr/bin/pacman")
                    .args(["--query", "--info", "--file", "--"])
                    .arg(path),
                "reviewed Arch artifact metadata",
            )?),
            Platform::Linux => Err("Workers can only update enrolled Airgap binaries".into()),
        }
    }

    pub(super) fn newer(&self, version: &str, installed: &str) -> Res<bool> {
        match self.platform {
            Platform::Debian => match status(
                cmd("/usr/bin/dpkg").args(["--compare-versions", version, "gt", installed]),
                "Debian version comparison",
            )? {
                0 => Ok(true),
                1 => Ok(false),
                _ => Err("Cannot compare Debian package versions".into()),
            },
            Platform::Arch => query(
                cmd("/usr/bin/vercmp").args([version, installed]),
                "Arch version comparison",
            )?
            .trim()
            .parse::<i8>()
            .map(|n| n > 0)
            .map_err(|_| "Cannot compare Arch package versions".into()),
            Platform::Linux => Err("Workers can only update enrolled Airgap binaries".into()),
        }
    }

    pub(super) fn install(&self, path: &Path) -> Res<()> {
        match self.platform {
            Platform::Debian => checked(
                cmd("/usr/bin/dpkg")
                    .args(["--force-confold", "--install", "--"])
                    .arg(path),
                "install Airgap Debian package",
            ),
            Platform::Arch => checked(
                cmd("/usr/bin/pacman")
                    .args(["--upgrade", "--noconfirm", "--"])
                    .arg(path),
                "install Airgap Arch package",
            ),
            Platform::Linux => Err("Workers can only update enrolled Airgap binaries".into()),
        }
    }

    pub(super) fn update_os(&self) -> Res<()> {
        let prior = self.installed()?;
        match self.platform {
            Platform::Debian => {
                let mut apt = cmd("/usr/bin/apt-get");
                apt.args([
                    "-o",
                    "Acquire::AllowInsecureRepositories=false",
                    "-o",
                    "Acquire::AllowDowngradeToInsecureRepositories=false",
                    "-o",
                    "APT::Get::AllowUnauthenticated=false",
                    "-o",
                    "DPkg::Lock::Timeout=30",
                    "--error-on=any",
                ]);
                checked(apt.arg("update"), "refresh signed APT indexes")?;
                checked(
                    cmd("/usr/bin/apt-get").args([
                        "-o",
                        "APT::Get::AllowUnauthenticated=false",
                        "-o",
                        "DPkg::Lock::Timeout=30",
                        "-o",
                        "Dpkg::Options::=--force-confold",
                        "--assume-yes",
                        "--no-remove",
                        "upgrade",
                        &format!("{PACKAGE}={}", prior.version),
                    ]),
                    "apply APT OS upgrades",
                )?;
            }
            Platform::Arch => {
                verify_arch_repositories()?;
                checked(
                    cmd("/usr/bin/pacman").args([
                        "--sync",
                        "--refresh",
                        "--sysupgrade",
                        "--noconfirm",
                        "--ignore",
                        PACKAGE,
                    ]),
                    "apply a full signed Arch OS upgrade",
                )?;
            }
            Platform::Linux => return Err("Worker OS upgrades are outside the updater role".into()),
        }
        if self.installed()? != prior {
            return Err("OS package transaction changed the enrolled Airgap package".into());
        }
        Ok(())
    }

    pub(super) fn reboot_required(&self) -> Option<bool> {
        match self.platform {
            Platform::Debian => Path::new("/run/reboot-required").try_exists().ok(),
            Platform::Arch => {
                let kernel = fs::read_to_string("/proc/sys/kernel/osrelease").ok()?;
                Path::new("/usr/lib/modules")
                    .join(kernel.trim())
                    .try_exists()
                    .ok()
                    .map(|present| !present)
            }
            Platform::Linux => None,
        }
    }
}

pub(super) fn check_package(pkg: &Package, artifact: &Artifact, arch: &str) -> Res<()> {
    if pkg.name != PACKAGE || pkg.version != artifact.version || pkg.arch != arch {
        return Err(
            "Package name, version or architecture differs from the enrolled Airgap release".into(),
        );
    }
    Ok(())
}

fn arch_fields(output: &str) -> Res<Package> {
    let field = |needle| {
        output
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                (key.trim_end() == needle).then(|| value.trim().to_owned())
            })
            .filter(|v| !v.is_empty())
            .ok_or_else(|| format!("Missing Arch package field {needle}"))
    };
    Ok(Package {
        name: field("Name")?,
        version: field("Version")?,
        arch: field("Architecture")?,
    })
}

pub(super) fn fetch(url: &str, path: &Path, limit: u64) -> Res<()> {
    checked(
        cmd("/usr/bin/curl")
            .args([
                "--disable",
                "--globoff",
                "--silent",
                "--fail",
                "--proto",
                "=https",
                "--connect-timeout",
                "20",
                "--max-time",
                "300",
                "--max-filesize",
                &limit.to_string(),
                "--output",
            ])
            .arg(path)
            .args(["--url", url]),
        "fetch enrolled HTTPS update artifact",
    )
}

fn verify_arch_repositories() -> Res<()> {
    let base = query(
        cmd("/usr/bin/pacman-conf").arg("SigLevel"),
        "read Arch signature policy",
    )?;
    let repos = query(
        cmd("/usr/bin/pacman-conf").arg("--repo-list"),
        "read Arch repository list",
    )?;
    if repos.trim().is_empty() {
        return Err("No Arch repositories are configured for a full OS upgrade".into());
    }
    for repo in repos.split_whitespace() {
        let policy = query(
            cmd("/usr/bin/pacman-conf").args(["--repo", repo, "SigLevel"]),
            "read Arch repository signature policy",
        )?;
        let effective = if policy.trim().is_empty() {
            &base
        } else {
            &policy
        };
        if !trusted_arch_policy(effective) {
            return Err(
                "An Arch repository does not require packages signed by its trusted keyring".into(),
            );
        }
    }
    Ok(())
}

pub(super) fn trusted_arch_policy(policy: &str) -> bool {
    let options: BTreeSet<_> = policy.split_whitespace().collect();
    options.contains("PackageRequired")
        && options.contains("PackageTrustedOnly")
        && options.is_disjoint(&BTreeSet::from([
            "PackageOptional",
            "PackageNever",
            "PackageTrustAll",
        ]))
}

pub(super) fn snapshot(config: &Config) -> Res<Option<Window>> {
    let mut window = Window::default();
    let known = query(
        systemctl().args([
            "list-unit-files",
            "--no-legend",
            "--no-pager",
            "--type=service,timer",
        ]),
        "list scheduled Airgap units",
    )?;
    let loaded = query(
        systemctl().args([
            "list-units",
            "--all",
            "--no-legend",
            "--no-pager",
            "--plain",
            "--type=service,timer",
        ]),
        "list loaded Airgap units",
    )?;
    let units = known
        .lines()
        .chain(loaded.lines())
        .filter_map(|line| line.split_whitespace().next())
        .collect::<BTreeSet<_>>();
    for unit in units {
        if !managed_unit(unit, &config.extra_jobs) {
            continue;
        }
        validate_unit(unit)?;
        if unit.ends_with(".service") {
            window.jobs.insert(unit.into());
        } else if unit.ends_with(".timer") && active(unit)? {
            window.timers.insert(unit.into());
        }
    }
    window.jobs.extend(config.extra_jobs.iter().cloned());
    if jobs_active(&window)? {
        return Ok(None);
    }
    window.console = config.role == Role::Server && active(CONSOLE)?;
    Ok(Some(window))
}

pub(super) fn quiesce(window: &Window, mask: &Path) -> Res<bool> {
    if jobs_active(window)? {
        return Ok(false);
    }
    unit_action("stop", &window.timers)?;
    super::ensure_dir(Path::new(RUNTIME_UNITS), 0o755)?;
    for job in &window.jobs {
        validate_unit(job)?;
        let path = Path::new(RUNTIME_UNITS).join(job);
        match fs::read_link(&path) {
            Ok(dest) if dest == mask || dest == Path::new("/dev/null") => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                symlink(mask, &path).map_err(|e| format!("Cannot pause job {job}: {e}"))?;
            }
            _ => {
                return Err(format!(
                    "Cannot pause {job} with an existing runtime definition"
                ));
            }
        }
    }
    checked(
        systemctl().arg("daemon-reload"),
        "load maintenance job masks",
    )?;
    for job in &window.jobs {
        let state = systemctl()
            .args(["is-enabled", "--", job])
            .output()
            .map_err(|e| format!("Cannot verify job mask for {job}: {e}"))?;
        if !matches!(
            String::from_utf8_lossy(&state.stdout).trim(),
            "masked" | "masked-runtime"
        ) {
            return Err(format!("Systemd did not mask {job}; update deferred"));
        }
    }
    Ok(!jobs_active(window)?)
}

pub(super) fn managed_unit(unit: &str, extra_jobs: &BTreeSet<String>) -> bool {
    let Some(name) = unit
        .strip_suffix(".service")
        .or_else(|| unit.strip_suffix(".timer"))
    else {
        return false;
    };
    let family = name.split_once('@').map_or(name, |(template, _)| template);
    matches!(
        family,
        "airgap-act"
            | "airgap-archive"
            | "airgap-b2-metrics"
            | "airgap-catchup"
            | "airgap-cleanup"
            | "airgap-console-guest"
            | "airgap-engine-backup"
            | "airgap-engine-bootcheck"
            | "airgap-engine-mount"
            | "airgap-engine-offsite"
            | "airgap-engine-tree-backup"
            | "airgap-engine-tree-scrub"
            | "airgap-engine-worker-test"
            | "airgap-inventory"
            | "airgap-job"
            | "airgap-job-copy"
            | "airgap-job-retry"
            | "airgap-workstation-full"
            | "airgap-workstation-request"
            | "vm-image-backup"
    ) || extra_jobs.contains(&format!("{name}.service"))
}

pub(super) fn set_console(running: bool) -> Res<()> {
    if running != active(CONSOLE)? {
        checked(
            systemctl().args([if running { "start" } else { "stop" }, "--", CONSOLE]),
            "restore Airgap console service",
        )?;
    }
    if running != active(CONSOLE)? {
        return Err("Airgap console service did not reach its requested state".into());
    }
    Ok(())
}

pub(super) fn reload_units() -> Res<()> {
    checked(
        systemctl().arg("daemon-reload"),
        "reload Airgap unit definitions",
    )
}

pub(super) fn restore(window: &Window, mask: &Path) -> Res<()> {
    for job in &window.jobs {
        validate_unit(job)?;
        let path = Path::new(RUNTIME_UNITS).join(job);
        match fs::read_link(&path) {
            Ok(dest) if dest == mask => fs::remove_file(&path)
                .map_err(|e| format!("Cannot remove maintenance mask for {job}: {e}"))?,
            Ok(_) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => (),
            Err(e) => return Err(format!("Cannot read maintenance mask for {job}: {e}")),
        }
    }
    checked(
        systemctl().arg("daemon-reload"),
        "reload restored Airgap units",
    )?;
    unit_action("start", &window.timers)?;
    for timer in &window.timers {
        if !active(timer)? {
            return Err(format!("Airgap timer {timer} did not restart"));
        }
    }
    Ok(())
}

fn jobs_active(window: &Window) -> Res<bool> {
    for unit in &window.jobs {
        // Template instances visible in list-units have their own names in the snapshot.
        if !unit.ends_with("@.service") && active(unit)? {
            return Ok(true);
        }
    }
    let running = query(
        systemctl().args([
            "list-units",
            "--all",
            "--state=active,activating,deactivating,reloading",
            "--no-legend",
            "--no-pager",
            "--plain",
            "--type=service",
        ]),
        "check active Airgap jobs",
    )?;
    Ok(running
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .any(|unit| {
            unit.split_once('@')
                .is_some_and(|(base, _)| window.jobs.contains(&format!("{base}@.service")))
        }))
}

fn active(unit: &str) -> Res<bool> {
    validate_unit(unit)?;
    let state = query(
        systemctl().args(["show", "--property=ActiveState", "--value", "--", unit]),
        "read systemd job state",
    )?;
    match state.trim() {
        "active" | "activating" | "reloading" | "deactivating" | "refreshing" => Ok(true),
        "failed" | "inactive" => Ok(false),
        _ => Err(format!("Unrecognized systemd state for {unit}")),
    }
}

fn unit_action(action: &str, units: &BTreeSet<String>) -> Res<()> {
    for unit in units {
        validate_unit(unit)?;
    }
    if !units.is_empty() {
        checked(
            systemctl().args([action, "--"]).args(units),
            "change scheduled Airgap timer state",
        )?;
    }
    Ok(())
}

fn validate_unit(unit: &str) -> Res<()> {
    if !unit.starts_with(|c: char| c.is_ascii_alphanumeric())
        || unit.len() > 255
        || !unit
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.@\\:".contains(&b))
    {
        return Err("Invalid systemd unit identifier in update state".into());
    }
    Ok(())
}

fn systemctl() -> Command {
    cmd("/usr/bin/systemctl")
}

fn cmd(exe: &str) -> Command {
    let mut c = Command::new(exe);
    c.env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LC_ALL", "C")
        .env("DEBIAN_FRONTEND", "noninteractive")
        .env("NEEDRESTART_MODE", "l")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    c
}

fn status(command: &mut Command, operation: &str) -> Res<i32> {
    command
        .stdout(Stdio::null())
        .status()
        .map(|s| s.code().unwrap_or(-1))
        .map_err(|e| format!("Cannot {operation}: {e}"))
}

fn checked(command: &mut Command, operation: &str) -> Res<()> {
    let code = status(command, operation)?;
    if code == 0 {
        Ok(())
    } else {
        Err(format!("Could not {operation} (exit {code})"))
    }
}

fn query(command: &mut Command, operation: &str) -> Res<String> {
    let o = command
        .output()
        .map_err(|e| format!("Cannot {operation}: {e}"))?;
    if o.status.success() {
        String::from_utf8(o.stdout)
            .map_err(|_| format!("Cannot decode response when trying to {operation}"))
    } else {
        Err(format!(
            "Could not {operation} (exit {})",
            o.status.code().unwrap_or(-1)
        ))
    }
}

pub(super) fn mask_path(id: &str) -> PathBuf {
    Path::new("/run/airgap-updates").join(id)
}
