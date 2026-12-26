//! Making a VM ready for a Proxmox move, by either of two routes.
//!
//! Live fix (`ready-fix`): each missing item readiness found is fixed in the running guest through
//! vCenter guest operations, under a vCenter snapshot with memory taken first. A step that fails
//! reverts the VM to that snapshot; once every step passed and the guest still answers, the
//! snapshot is removed. Every step is journaled, so reconcile undoes a fix that was killed.
//!
//! Convert at restore (`ready-mark`): the VM is only marked; `restore-kvm` (kvm.rs) reads the mark
//! and runs `virt-v2v-in-place` on the restored images before anything boots them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::exec;
use crate::govc::{Govc, spec_for};
use crate::journal::{Journal, Removal, Resource, Row};
use crate::paths::{CREDS_ENV, STATE_DIR, valid_vm_name};
use crate::util::{
    Res, log, read_credentials, read_json_shaped, rfc3339, stamp, unix_now, update_json,
};

/// Fix snapshots are named outside `airgap-engine-*`, which a backup and `--sweep` remove on sight.
pub const FIX_PREFIX: &str = "airgap-readyfix-";
#[cfg(test)]
thread_local! {
    static JOURNAL_FAULT: std::cell::Cell<(u32, Option<u32>)> = const { std::cell::Cell::new((0, None)) };
}

#[cfg(test)]
pub(crate) fn fault_tick() {
    JOURNAL_FAULT.with(|cell| {
        let (n, at) = cell.get();
        cell.set((n + 1, at));
        if at == Some(n + 1) {
            panic!("journal write killed at tick");
        }
    });
}

#[cfg(test)]
fn fault_at(at: Option<u32>) -> u32 {
    JOURNAL_FAULT.with(|cell| {
        let (n, _) = cell.replace((0, at));
        n
    })
}
pub fn valid_fix_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(FIX_PREFIX) else {
        return false;
    };
    if crate::util::valid_stamp(rest) {
        return true;
    }
    let Some((stamp, tail)) = rest.split_at_checked(15) else {
        return false;
    };
    let Some(tail) = tail.strip_prefix('-') else {
        return false;
    };
    let Some((id, random)) = tail.rsplit_once('-') else {
        return false;
    };
    crate::util::valid_stamp(stamp)
        && !id.is_empty()
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && random.len() == 16
        && random.bytes().all(|b| b.is_ascii_hexdigit())
}
/// How long after a fix snapshot was made a revert may still be automatic. Past it the guest may
/// have done real work since, so a person decides.
pub const REVERT_BOUND: u64 = 3600;
/// Where the Windows installers are placed on the backups VM; nothing downloads them.
pub const MSI_DIR: &str = "/var/lib/airgap-engine/virtio-win";
pub const VIRTIO_MSI: &str = "virtio-win-gt-x64.msi";
pub const AGENT_MSI: &str = "qemu-ga-x86_64.msi";
const WIN_TEMP: &str = "C:\\Windows\\Temp";
const POWERSHELL: &str = "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe";

pub fn state_path() -> PathBuf {
    Path::new(STATE_DIR).join("readyfix.json")
}

// ---------------------------------------------------------------- guest logins

/// Where a guest login's user name comes from: usernames are configuration, so most are named
/// in the site file; one that is a secret of its own comes from creds.env.
#[derive(Clone, Debug, PartialEq)]
pub enum User {
    Named(String),
    Env(String),
}

/// One guest login a live fix uses: the VM, its user, and the creds.env name of the password.
#[derive(Clone, Debug, PartialEq)]
pub struct GuestLogin {
    pub vm: String,
    pub user: User,
    pub password_env: String,
}

/// A creds.env name: upper-case letters, digits and `_`.
fn env_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// The guest logins from the site file's `engine.guest_logins`:
/// `{"<vm>": {"user": "<name>" or "user_env": "<creds.env name>", "password_env": "<creds.env name>"}}`.
/// They are logins already in use on those guests; the passwords stay in creds.env. A VM not
/// listed has no live fix.
pub fn parse_logins(v: &Value) -> Res<Vec<GuestLogin>> {
    let bad = |vm: &str, why: &str| format!("engine.guest_logins.{vm}: {why}");
    let m = v
        .as_object()
        .ok_or("engine.guest_logins must be an object keyed by VM")?;
    m.iter()
        .map(|(vm, l)| {
            if !valid_vm_name(vm) {
                return Err(bad(vm, "not a VM name"));
            }
            let user = match (l["user"].as_str(), l["user_env"].as_str()) {
                (Some(u), None) if !u.is_empty() => User::Named(u.to_string()),
                (None, Some(k)) if env_name(k) => User::Env(k.to_string()),
                _ => return Err(bad(vm, "needs one of user or user_env (a creds.env name)")),
            };
            let password_env = l["password_env"]
                .as_str()
                .filter(|k| env_name(k))
                .ok_or_else(|| bad(vm, "needs password_env (a creds.env name)"))?
                .to_string();
            Ok(GuestLogin {
                vm: vm.clone(),
                user,
                password_env,
            })
        })
        .collect()
}

/// The site file's guest logins.
pub fn guest_logins() -> Res<Vec<GuestLogin>> {
    parse_logins(&crate::site::get("engine.guest_logins")?)
}

/// The creds.env names a VM's guest login needs; empty when it has no configured login.
pub fn login_keys(logins: &[GuestLogin], vm: &str) -> Vec<String> {
    logins
        .iter()
        .filter(|l| l.vm == vm)
        .flat_map(|l| match &l.user {
            User::Env(k) => vec![k.clone(), l.password_env.clone()],
            User::Named(_) => vec![l.password_env.clone()],
        })
        .collect()
}

/// A guest login. No Debug or Display, so it cannot be formatted into a message by mistake.
pub struct Login {
    user: String,
    password: String,
}

/// How a Linux login becomes root for the steps, decided once by `Vc::precheck` with the same
/// invocation the steps use.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sudo {
    /// The login is root.
    Root,
    /// Passwordless sudo: `sudo -n`, the script on stdin; the password never reaches the guest
    /// beyond the login itself.
    NoPassword,
    /// sudo asks: the script goes in as a file and stdin carries only the password, read by
    /// `sudo -S -k` (which always asks, cached or not), so the password is never read as a
    /// command and the script is never read as a password.
    Password,
}

impl Login {
    pub fn new(user: &str, password: &str) -> Login {
        Login {
            user: user.into(),
            password: password.into(),
        }
    }

    /// govc reads it from `GOVC_GUEST_LOGIN`, so it is never an argument.
    fn env(&self) -> String {
        format!("{}:{}", self.user, self.password)
    }

    fn is_root(&self) -> bool {
        self.user == "root"
    }

    /// `text` with the login taken out, for anything a guest command printed or failed with.
    fn scrub(&self, text: &str) -> String {
        let mut t = text.replace(&self.env(), "<guest login>");
        if !self.password.is_empty() {
            t = t.replace(&self.password, "<password>");
        }
        t
    }
}

pub fn login_in(logins: &[GuestLogin], env: &BTreeMap<String, String>, vm: &str) -> Option<Login> {
    let l = logins.iter().find(|l| l.vm == vm)?;
    let get = |k: &str| env.get(k).filter(|v| !v.is_empty()).cloned();
    let user = match &l.user {
        User::Named(u) => u.clone(),
        User::Env(k) => get(k)?,
    };
    Some(Login::new(&user, &get(&l.password_env)?))
}

/// Whether creds.env holds a guest login for `vm`. Only presence leaves this function.
pub fn login_present(logins: &[GuestLogin], vm: &str) -> bool {
    read_credentials(CREDS_ENV).is_ok_and(|e| login_in(logins, &e, vm).is_some())
}

/// VMs whose live fix needs the VM's name typed in the console, passed on as `--confirm <vm>`:
/// the site file's `confirm_fix_vms`, a list that may be empty but must be there, so a
/// missing site file refuses every live fix rather than skipping a confirmation.
pub fn confirm_vms() -> Res<Vec<String>> {
    let bad = || "site file: confirm_fix_vms must be a list of VM names".to_string();
    crate::site::get("confirm_fix_vms")?
        .as_array()
        .ok_or_else(bad)?
        .iter()
        .map(|v| v.as_str().map(str::to_string).ok_or_else(bad))
        .collect()
}

/// A VM in `confirm_vms` is fixed live only with its name typed as confirmation.
pub fn confirmed(vm: &str, confirm: Option<&str>) -> Res<()> {
    let list = confirm_vms().map_err(|e| format!("refused: {e}"))?;
    if list.iter().any(|v| v == vm) && confirm != Some(vm) {
        return Err(format!(
            "refused: a live fix of {vm} needs its own confirmation: type {vm} in the console (the engine's --confirm {vm})"
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------- vCenter and the guest

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Os {
    Linux,
    Windows,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskState {
    Unknown,
    Running,
    Succeeded,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotTask {
    Create,
    Revert,
}

/// What a fix needs of vCenter: the VM's snapshots, and commands in its guest.
pub trait Vc {
    /// (name, moref) of every snapshot on `vm`; None when vCenter has no such VM.
    fn snapshots(&self, vm: &str) -> Res<Option<Vec<(String, String)>>>;
    fn current_snapshot(&self, vm: &str) -> Res<Option<String>> {
        let _ = vm;
        Ok(None)
    }
    fn task_state(&self, vm: &str, name: &str, task: SnapshotTask, since: u64) -> Res<TaskState> {
        let _ = (vm, name, task, since);
        Ok(TaskState::Unknown)
    }
    /// A snapshot with the VM's memory, so a revert returns it running.
    fn snapshot_create(&self, vm: &str, name: &str) -> Res<()>;
    fn snapshot_revert(&self, vm: &str, moref: &str) -> Res<()>;
    fn snapshot_remove(&self, vm: &str, moref: &str) -> Res<()>;
    fn tools_running(&self, vm: &str) -> Res<bool>;
    /// Copies a local file into the guest at `guest_path`.
    fn upload(&self, vm: &str, local: &Path, guest_path: &str) -> Res<()>;
    /// Logs in and checks the login can act as root, the way the steps will, before anything is
    /// made; says how.
    fn precheck(&self, vm: &str, os: Os) -> Res<String>;
    /// Runs `script` in the guest as the VM's login (sh as root on Linux, PowerShell on Windows);
    /// its output on success, an error carrying its error output otherwise.
    fn run(&self, vm: &str, os: Os, id: &str, script: &str) -> Res<String>;
}

/// What a snapshot task came to, from what vCenter shows: the morefs of the snapshots named for
/// it, the VM's current snapshot, and the clock. One rule for the live `Vc` and the test fake.
/// A create is proven by exactly one snapshot of the name, and failed once the client's create
/// window has passed with none; a revert only by the current snapshot being the one target.
pub(crate) fn task_verdict(
    task: SnapshotTask,
    morefs: &[&str],
    current: Option<&str>,
    now: u64,
    since: u64,
) -> TaskState {
    match task {
        SnapshotTask::Create if morefs.len() == 1 => TaskState::Succeeded,
        SnapshotTask::Create if morefs.len() > 1 => TaskState::Unknown,
        SnapshotTask::Create if now >= since.saturating_add(create_wait()) => TaskState::Failed,
        SnapshotTask::Create => TaskState::Running,
        SnapshotTask::Revert if morefs.len() == 1 && current == Some(morefs[0]) => {
            TaskState::Succeeded
        }
        SnapshotTask::Revert => TaskState::Unknown,
    }
}

/// The live `Vc`: govc with vCenter's login for snapshots and, for guest commands only, the
/// VM's guest login in `GOVC_GUEST_LOGIN`.
pub struct GovcVc<'a> {
    g: &'a Govc,
    login: Option<Login>,
    /// Set by `precheck`; until then a non-root login is taken as passwordless.
    sudo: std::cell::Cell<Option<Sudo>>,
    /// Where a script is written before it is copied into the guest.
    script_dir: PathBuf,
}

impl<'a> GovcVc<'a> {
    /// Snapshots only: what reconcile needs.
    pub fn vcenter(g: &'a Govc) -> Self {
        GovcVc {
            g,
            login: None,
            sudo: Default::default(),
            script_dir: PathBuf::from("/run/airgap-engine/readyfix"),
        }
    }

    pub fn with_login(g: &'a Govc, login: Login) -> Self {
        GovcVc {
            login: Some(login),
            ..GovcVc::vcenter(g)
        }
    }

    /// Scripts are written under `dir` before they are copied in.
    #[cfg(test)]
    pub fn scripts_in(mut self, dir: &Path) -> Self {
        self.script_dir = dir.into();
        self
    }

    /// Writes `text` where a guest command can copy it from, for `vm`'s step `id`.
    fn local_file(&self, vm: &str, id: &str, ext: &str, text: &str) -> Res<PathBuf> {
        std::fs::create_dir_all(&self.script_dir)
            .map_err(|e| format!("{}: {e}", self.script_dir.display()))?;
        let f = self.script_dir.join(format!("{vm}-{id}.{ext}"));
        std::fs::write(&f, text).map_err(|e| format!("{}: {e}", f.display()))?;
        Ok(f)
    }

    fn run_linux(&self, vm: &str, sudo: Sudo, id: &str, script: &str) -> Res<String> {
        let what = format!("{id} in {vm}");
        let mut args = vec!["guest.run", "-vm", vm, "-d", "-"];
        match sudo {
            Sudo::Root | Sudo::NoPassword => {
                if sudo == Sudo::NoPassword {
                    // -n fails rather than asks.
                    args.extend(["/usr/bin/sudo", "-n"]);
                }
                args.extend(["/bin/sh", "-s"]);
                self.guest(&args, Some(script.as_bytes()), &what)
            }
            Sudo::Password => {
                let login = self.login.as_ref().ok_or("no guest login")?;
                let body = format!("exec </dev/null\n{script}");
                let local = self.local_file(vm, id, "sh", &body)?;
                let remote = format!("/tmp/{FIX_PREFIX}{id}.sh");
                let r = self.upload(vm, &local, &remote).and_then(|_| {
                    args.extend(["/usr/bin/sudo", "-S", "-k", "/bin/sh", &remote]);
                    let pw = format!("{}\n", login.password);
                    self.guest(&args, Some(pw.as_bytes()), &what)
                });
                let cleanup = self.guest(
                    &["guest.run", "-vm", vm, "/bin/rm", "-f", "--", &remote],
                    None,
                    "remove uploaded script",
                );
                let _ = std::fs::remove_file(&local);
                finish_uploaded(r, cleanup)
            }
        }
    }

    fn guest(&self, args: &[&str], stdin: Option<&[u8]>, what: &str) -> Res<String> {
        let login = self
            .login
            .as_ref()
            .ok_or("no guest login for this VM in creds.env")?;
        let mut c = self.g.cmd();
        c.env("GOVC_GUEST_LOGIN", login.env());
        c.args(args);
        exec::run(&mut c, stdin, &spec_for(args, what))
            .into_res()
            .map(|r| login.scrub(&String::from_utf8_lossy(&r.stdout)))
            .map_err(|e| login.scrub(&e))
    }
}

impl Vc for GovcVc<'_> {
    fn snapshots(&self, vm: &str) -> Res<Option<Vec<(String, String)>>> {
        Ok(self.g.vm_info(vm)?.map(|i| {
            crate::vadp::snapshots(&i)
                .into_iter()
                .map(|s| (s.name, s.moref))
                .collect()
        }))
    }

    fn current_snapshot(&self, vm: &str) -> Res<Option<String>> {
        Ok(self.g.vm_info(vm)?.and_then(|i| {
            i["snapshot"]["currentSnapshot"]["value"]
                .as_str()
                .map(str::to_string)
        }))
    }

    fn task_state(&self, vm: &str, name: &str, task: SnapshotTask, since: u64) -> Res<TaskState> {
        let snaps = self.snapshots(vm)?.unwrap_or_default();
        let morefs: Vec<&str> = snaps
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, m)| m.as_str())
            .collect();
        let current = match task {
            SnapshotTask::Revert => self.current_snapshot(vm)?,
            SnapshotTask::Create => None,
        };
        Ok(task_verdict(
            task,
            &morefs,
            current.as_deref(),
            unix_now(),
            since,
        ))
    }

    fn snapshot_create(&self, vm: &str, name: &str) -> Res<()> {
        self.g
            .run(
                &["snapshot.create", "-vm", vm, "-m=true", "-q=false", name],
                &format!("snapshot.create {name} on {vm}"),
            )
            .map(|_| ())
    }

    fn snapshot_revert(&self, vm: &str, moref: &str) -> Res<()> {
        self.g
            .run(
                &["snapshot.revert", "-vm", vm, moref],
                &format!("snapshot.revert {vm}"),
            )
            .map(|_| ())
    }

    fn snapshot_remove(&self, vm: &str, moref: &str) -> Res<()> {
        self.g
            .run(
                &["snapshot.remove", "-vm", vm, moref],
                &format!("snapshot.remove {vm}"),
            )
            .map(|_| ())
    }

    fn tools_running(&self, vm: &str) -> Res<bool> {
        Ok(self.g.vm_info(vm)?.is_some_and(|i| {
            i["guest"]["toolsRunningStatus"].as_str() == Some("guestToolsRunning")
        }))
    }

    fn upload(&self, vm: &str, local: &Path, guest_path: &str) -> Res<()> {
        let l = local.to_string_lossy();
        self.guest(
            &["guest.upload", "-vm", vm, "-f", &l, guest_path],
            None,
            &format!("copy {} into {vm}", local.display()),
        )
        .map(|_| ())
    }

    fn precheck(&self, vm: &str, os: Os) -> Res<String> {
        let login = self
            .login
            .as_ref()
            .ok_or("no guest login for this VM in creds.env")?;
        if os == Os::Windows {
            return self
                .run(vm, os, "login", noop(os))
                .map(|_| "logged in".into());
        }
        if login.is_root() {
            self.run_linux(vm, Sudo::Root, "login", "true\n")?;
            self.sudo.set(Some(Sudo::Root));
            return Ok("logged in as root".into());
        }
        let quiet = self.run_linux(vm, Sudo::NoPassword, "login", "true\n");
        let (mode, how) = match quiet {
            Ok(_) => (Sudo::NoPassword, "passwordless sudo"),
            Err(e1) => match self.run_linux(vm, Sudo::Password, "login", "true\n") {
                Ok(_) => (Sudo::Password, "sudo with its password"),
                Err(e2) => {
                    return Err(format!(
                        "the guest login cannot run commands as root (sudo -n: {e1}; sudo -S: {e2})"
                    ));
                }
            },
        };
        self.sudo.set(Some(mode));
        Ok(format!("logged in; root through {how}"))
    }

    fn run(&self, vm: &str, os: Os, id: &str, script: &str) -> Res<String> {
        let what = format!("{id} in {vm}");
        match os {
            Os::Linux => {
                let root = self.login.as_ref().is_some_and(Login::is_root);
                let sudo =
                    self.sudo
                        .get()
                        .unwrap_or(if root { Sudo::Root } else { Sudo::NoPassword });
                self.run_linux(vm, sudo, id, script)
            }
            Os::Windows => {
                // PowerShell reads a script from a file reliably, not from stdin.
                let local = self.local_file(vm, id, "ps1", script)?;
                let remote = format!("{WIN_TEMP}\\{FIX_PREFIX}{id}.ps1");
                let r = self.upload(vm, &local, &remote).and_then(|_| {
                    self.guest(
                        &[
                            "guest.run",
                            "-vm",
                            vm,
                            POWERSHELL,
                            "-NoProfile",
                            "-NonInteractive",
                            "-ExecutionPolicy",
                            "Bypass",
                            "-File",
                            &remote,
                        ],
                        None,
                        &what,
                    )
                });
                let cleanup = self.guest(
                    &[
                        "guest.run",
                        "-vm",
                        vm,
                        POWERSHELL,
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        &format!("Remove-Item -LiteralPath '{remote}' -Force -ErrorAction Stop"),
                    ],
                    None,
                    "remove uploaded script",
                );
                let _ = std::fs::remove_file(&local);
                finish_uploaded(r, cleanup)
            }
        }
    }
}

fn finish_uploaded(run: Res<String>, cleanup: Res<String>) -> Res<String> {
    match (run, cleanup) {
        (Ok(out), Ok(_)) => Ok(out),
        (Err(e), Ok(_)) => Err(e),
        (Ok(out), Err(e)) => {
            log(&format!("uploaded script cleanup failed: {e}"));
            Ok(out)
        }
        (Err(e), Err(c)) => Err(format!("{e}; uploaded script cleanup failed: {c}")),
    }
}

// ---------------------------------------------------------------- the plan

pub struct Step {
    pub id: &'static str,
    pub what: String,
    pub script: String,
    /// (local file, guest path) copied in before the script runs.
    pub uploads: Vec<(PathBuf, String)>,
}

pub struct FixPlan {
    pub os: Os,
    pub steps: Vec<Step>,
    /// Missing items no live step fixes, for a person or the conversion.
    pub left: Vec<String>,
}

fn safe(s: &str, extra: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
}

fn items(row: &Value) -> Vec<&Value> {
    row["missing"].as_array().into_iter().flatten().collect()
}

/// The steps that fix `row`'s missing items (a readiness report). Every value placed into a
/// script is checked to a closed shape first; a report from an older engine, whose items carry
/// no kind, is refused rather than guessed at.
pub fn plan_for(vm: &str, row: &Value, run_stamp: &str) -> Res<FixPlan> {
    let missing = items(row);
    if let Some(m) = missing.iter().find(|m| m["kind"].as_str().is_none()) {
        return Err(format!(
            "{vm}'s readiness report has an item without a kind ({}): written by an older engine; inspect it again first",
            m["item"].as_str().unwrap_or("?")
        ));
    }
    let kinds =
        |k: &str| -> Vec<&Value> { missing.iter().copied().filter(|m| m["kind"] == k).collect() };
    let mut left = Vec::new();
    let mut steps = Vec::new();
    let os = match row["os"].as_str() {
        Some("linux") => Os::Linux,
        Some("windows") => Os::Windows,
        o => {
            return Err(format!(
                "{vm}: unknown guest OS {o:?}; inspect it again first"
            ));
        }
    };
    match os {
        Os::Linux => {
            let mut dev = Vec::new();
            for m in kinds("fstab") {
                let d = m["device"].as_str().unwrap_or("");
                if !d.starts_with("/dev/") || !safe(d, "/_.-") {
                    return Err(format!("{vm}: refusing fstab device {d:?}"));
                }
                dev.push(d.to_string());
            }
            if !dev.is_empty() {
                steps.push(linux_fstab(&dev, run_stamp));
            }
            if !kinds("grub-root").is_empty() {
                steps.push(linux_grub(run_stamp));
            }
            let mut names = Vec::new();
            for m in kinds("net-name") {
                for n in m["names"].as_array().into_iter().flatten() {
                    let n = n.as_str().unwrap_or("");
                    if n.len() > 15 || !safe(n, "_.-") {
                        return Err(format!("{vm}: refusing interface name {n:?}"));
                    }
                    if !names.iter().any(|x| x == n) {
                        names.push(n.to_string());
                    }
                }
            }
            let mut modules = Vec::new();
            for m in kinds("initramfs-module") {
                let name = m["module"].as_str().unwrap_or("");
                if !crate::readiness::MODULES.contains(&name) {
                    return Err(format!("{vm}: refusing module {name:?}"));
                }
                modules.push(name.to_string());
            }
            let kernel = row["kernel"]["kernel"].as_str().unwrap_or("");
            if !modules.is_empty() && !safe(kernel, "._+-") {
                return Err(format!("{vm}: refusing kernel version {kernel:?}"));
            }
            if !names.is_empty() {
                steps.push(linux_net(&names, modules.is_empty()));
            }
            if !modules.is_empty() {
                steps.push(linux_modules(&modules, kernel));
            }
            for m in kinds("vmware-tools") {
                left.push(m["item"].as_str().unwrap_or("").to_string());
            }
        }
        Os::Windows => {
            let storage = !kinds("win-storage").is_empty() || !kinds("win-hive").is_empty();
            if storage || !kinds("win-drivers").is_empty() {
                steps.push(win_drivers());
            }
            if !kinds("win-agent").is_empty() {
                steps.push(win_agent());
            }
            if storage {
                steps.push(win_storage_start());
                steps.push(win_critical_devices());
            }
            if !kinds("win-netkvm-start").is_empty() {
                steps.push(win_netkvm_start());
            }
        }
    }
    let known = [
        "fstab",
        "grub-root",
        "net-name",
        "initramfs-module",
        "vmware-tools",
        "win-storage",
        "win-hive",
        "win-drivers",
        "win-agent",
        "win-netkvm-start",
    ];
    for m in &missing {
        if !known.contains(&m["kind"].as_str().unwrap_or("")) {
            left.push(m["item"].as_str().unwrap_or("").to_string());
        }
    }
    Ok(FixPlan { os, steps, left })
}

fn sh_list(xs: &[String]) -> String {
    xs.iter()
        .map(|x| format!("'{x}'"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn linux_fstab(devices: &[String], run_stamp: &str) -> Step {
    Step {
        id: "fstab",
        what: format!("/etc/fstab mounts {} by UUID", devices.join(", ")),
        script: format!(
            r#"set -eu
f=/etc/fstab
new=/etc/fstab.airgap-new
verify=false
if findmnt --help 2>/dev/null | grep -q -- --verify; then verify=true; fi
# The original first: a rejection of the rewritten file only means something if this one passes.
if $verify && ! findmnt --verify --tab-file "$f" >&2; then
  echo "findmnt --verify already rejects $f as it is; fix it by hand first" >&2; exit 1
fi
cp -p "$f" "$new"
for d in {devs}; do
  u=$(blkid -s UUID -o value "$d" || true)
  [ -n "$u" ] || {{ echo "blkid gives no UUID for $d" >&2; rm -f "$new"; exit 1; }}
  # A UUID two devices carry (a cloned disk) would mount either one.
  c=$(blkid -c /dev/null -t "UUID=$u" -o device 2>/dev/null | wc -l)
  [ "$c" -eq 1 ] || {{ echo "UUID=$u of $d is on $c devices, not one; $d stays as it is" >&2; rm -f "$new"; exit 1; }}
  awk -v d="$d" -v u="UUID=$u" '$1 == d {{ p = index($0, d); $0 = substr($0, 1, p - 1) u substr($0, p + length(d)) }} {{ print }}' "$new" > "$new.t"
  mv "$new.t" "$new"
done
[ "$(wc -l < "$f")" = "$(wc -l < "$new")" ] || {{ echo "the rewritten fstab has a different line count" >&2; rm -f "$new"; exit 1; }}
if $verify; then
  findmnt --verify --tab-file "$new" >&2 || {{ echo "findmnt --verify rejects the rewritten fstab" >&2; rm -f "$new"; exit 1; }}
fi
for d in {devs}; do
  if awk -v d="$d" '$1 == d {{ found = 1 }} END {{ exit !found }}' "$new"; then echo "$d is still in the rewritten fstab" >&2; rm -f "$new"; exit 1; fi
done
cp -p "$f" "/etc/fstab.airgap-{run_stamp}"
mv "$new" "$f"
echo "fstab: {n} entr(ies) now by UUID; the old file is /etc/fstab.airgap-{run_stamp}"
"#,
            devs = sh_list(devices),
            n = devices.len()
        ),
        uploads: vec![],
    }
}

fn linux_grub(run_stamp: &str) -> Step {
    Step {
        id: "grub",
        what: "the boot entry's root= by UUID".into(),
        script: format!(
            r#"set -eu
# Layouts update-grub and grub2-mkconfig do not rewrite in place are declined before any change,
# as readiness reads them: a full grub.cfg on the ESP of a UEFI guest (RHEL 7 and 8), and BLS
# entries (blscfg, or loader entries and no linux line).
if [ -d /sys/firmware/efi ]; then
  for c in /boot/efi/EFI/*/grub.cfg; do
    [ -f "$c" ] || continue
    if grep -Eq '^[[:space:]]*linux(efi|16)?[[:space:]]' "$c" || ! grep -Eq '^[[:space:]]*configfile[[:space:]]+.*grub\.cfg' "$c"; then
      echo "$c is the guest's real grub.cfg (UEFI); this step does not rewrite it" >&2; exit 1
    fi
  done
fi
for c in /boot/grub/grub.cfg /boot/grub2/grub.cfg; do
  [ -f "$c" ] || continue
  if grep -q blscfg "$c"; then echo "$c loads BLS entries; this step does not rewrite them" >&2; exit 1; fi
  if [ -n "$(ls /boot/loader/entries 2>/dev/null)" ] && ! grep -qE '^[[:space:]]*linux(efi|16)?[[:space:]]' "$c"; then
    echo "/boot/loader/entries holds the boot entries; this step does not rewrite them" >&2; exit 1
  fi
done
f=/etc/default/grub
cp -p "$f" "$f.airgap-{run_stamp}"
if grep -q '^GRUB_DISABLE_LINUX_UUID=' "$f"; then
  sed -i 's/^GRUB_DISABLE_LINUX_UUID=.*/GRUB_DISABLE_LINUX_UUID=false/' "$f"
fi
if command -v update-grub >/dev/null 2>&1; then
  update-grub >&2
  cfg=/boot/grub/grub.cfg
elif command -v grub2-mkconfig >/dev/null 2>&1; then
  cfg=/boot/grub2/grub.cfg
  grub2-mkconfig -o "$cfg" >&2
else
  echo "neither update-grub nor grub2-mkconfig is installed" >&2; exit 1
fi
line=$(grep -E '^[[:space:]]*linux(efi|16)?[[:space:]]' "$cfg" | head -n 1)
case "$line" in
  *root=UUID=*|*root=PARTUUID=*|*root=LABEL=*|*root=/dev/mapper/*|*root=ZFS=*) echo "grub: root= is stable" ;;
  *) echo "grub: the default entry's root= is still not stable: $line" >&2; exit 1 ;;
esac
"#
        ),
        uploads: vec![],
    }
}

/// A systemd `.link` per physical interface keeps its name tied to its MAC, so netplan,
/// NetworkManager and ifupdown configs that name it keep matching on the new bus. The restore
/// must keep the MAC. A virtual interface (no device under /sys/class/net) has no hardware to pin
/// and is passed over, as readiness passes it over. Two physical interfaces with one MAC are
/// refused before anything is written: a `.link` per MAC would match both. A bond member's MAC is
/// its permanent one, which udev matches when the device appears. The match also names the
/// kernel's own names (`OriginalName=`, systemd 218 and later: the name before any rename, `ethN`
/// on VMware and KVM alike),
/// so a VLAN or bridge that carries the NIC's MAC under a name given in user space is never
/// matched and renamed.
fn linux_net(names: &[String], rebuild: bool) -> Step {
    let rebuild = if rebuild {
        r#"if command -v update-initramfs >/dev/null 2>&1; then update-initramfs -u -k all >&2
elif command -v dracut >/dev/null 2>&1; then dracut -f --regenerate-all >&2
fi
"#
    } else {
        ""
    };
    Step {
        id: "net",
        what: format!("{} named by MAC in a systemd .link file", names.join(", ")),
        script: format!(
            r#"set -eu
s=/sys/class/net
mac() {{ cat "$s/$1/bonding_slave/perm_hwaddr" 2>/dev/null || cat "$s/$1/address" 2>/dev/null || true; }}
# Every physical interface's MAC, to find two on one MAC.
all=""
for i in "$s"/*; do
  [ -e "$i/device" ] || continue
  all="$all $(basename "$i")=$(mac "$(basename "$i")")"
done
pin=""
for n in {names}; do
  [ -e "$s/$n" ] || {{ echo "$n is not an interface on this guest now (is it named differently?)" >&2; exit 1; }}
  if [ ! -e "$s/$n/device" ]; then echo "$n: virtual (no device), nothing to pin"; continue; fi
  a=$(mac "$n")
  case "$a" in
    [0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]) ;;
    *) echo "$n has no MAC in $s" >&2; exit 1 ;;
  esac
  for x in $all; do
    if [ "${{x#*=}}" = "$a" ] && [ "${{x%%=*}}" != "$n" ]; then
      echo "$n and ${{x%%=*}} share MAC $a; a .link by MAC would name both" >&2; exit 1
    fi
  done
  pin="$pin $n=$a"
done
mkdir -p /etc/systemd/network
for x in $pin; do
  n=${{x%%=*}}; a=${{x#*=}}
  f="/etc/systemd/network/10-airgap-$n.link"
  printf '[Match]\nMACAddress=%s\nOriginalName=eth[0-9] eth[0-9][0-9]\n\n[Link]\nName=%s\n' "$a" "$n" > "$f.new"
  mv "$f.new" "$f"
  echo "$n: $f matches $a"
done
{rebuild}"#,
            names = sh_list(names),
        ),
        uploads: vec![],
    }
}

fn linux_modules(modules: &[String], kernel: &str) -> Step {
    Step {
        id: "initramfs",
        what: format!("{} in the initramfs of {kernel}", modules.join(", ")),
        script: format!(
            r#"set -eu
ver='{kernel}'
# A module compiled into the kernel has no .ko to add: it is present already.
builtin="/lib/modules/$ver/modules.builtin"
mods=""
for m in {mods}; do
  if grep -qs "/$m\.ko$" "$builtin"; then echo "$m is built into $ver"; else mods="$mods $m"; fi
done
[ -n "$mods" ] || {{ echo "initramfs: nothing to add"; exit 0; }}
if command -v update-initramfs >/dev/null 2>&1; then
  f=/etc/initramfs-tools/modules
  for m in $mods; do grep -qx "$m" "$f" 2>/dev/null || echo "$m" >> "$f"; done
  update-initramfs -u -k all >&2
  img="/boot/initrd.img-$ver"
  list() {{ lsinitramfs "$img"; }}
elif command -v dracut >/dev/null 2>&1; then
  printf 'add_drivers+=" %s "\n' "$mods" > /etc/dracut.conf.d/airgap-virtio.conf
  dracut -f --regenerate-all >&2
  img="/boot/initramfs-$ver.img"
  list() {{ lsinitrd "$img"; }}
else
  echo "neither update-initramfs nor dracut is installed" >&2; exit 1
fi
[ -f "$img" ] || {{ echo "$img is not there after the rebuild" >&2; exit 1; }}
l=$(list)
for m in $mods; do
  printf '%s\n' "$l" | grep -q "/$m\.ko" || {{ echo "$m is not in $img after the rebuild" >&2; exit 1; }}
done
echo "initramfs: $mods in $img"
"#,
            mods = modules.join(" "),
        ),
        uploads: vec![],
    }
}

const PS_HEAD: &str = "$ErrorActionPreference = 'Stop'\n$svc = 'HKLM:\\SYSTEM\\CurrentControlSet\\Services'\nfunction Fail($m) { [Console]::Error.WriteLine($m); exit 1 }\n";

fn msi_step(id: &'static str, what: &str, msi: &str, done_test: &str, check: &str) -> Step {
    let remote = format!("{WIN_TEMP}\\airgap-{msi}");
    let register = if msi == VIRTIO_MSI {
        include_str!("win_driver_services.ps1")
    } else {
        ""
    };
    Step {
        id,
        what: what.into(),
        script: format!(
            r#"{PS_HEAD}if ([IntPtr]::Size -ne 8) {{ Fail 'not a 64-bit Windows: only the x64 installer is staged' }}
function Done {{ {done_test} }}
if (Done) {{ '{what}: already installed'; exit 0 }}
$p = Start-Process msiexec.exe -ArgumentList '/i','"{remote}"','/qn','/norestart','/l*v','"{WIN_TEMP}\airgap-{id}.log"' -Wait -PassThru
if ($p.ExitCode -ne 0 -and $p.ExitCode -ne 3010) {{ Fail "msiexec exit $($p.ExitCode); its log is {WIN_TEMP}\airgap-{id}.log" }}
{register}
if (-not (Done)) {{ Fail "{check}" }}
'{what}: installed'
"#
        ),
        uploads: vec![(Path::new(MSI_DIR).join(msi), remote)],
    }
}

fn win_drivers() -> Step {
    msi_step(
        "virtio-drivers",
        "virtio-win drivers",
        VIRTIO_MSI,
        // Windows 11 drivers can run directly from DriverStore (INF DIRID 13).
        // Check the registered image, just as the offline SYSTEM hive reader does.
        r#"
$missing = foreach ($d in 'vioscsi','viostor','netkvm') {
    if (-not (Test-Path -LiteralPath "$svc\$d")) { "$d service"; continue }
    $path = [string](Get-ItemProperty -LiteralPath "$svc\$d").ImagePath
    if (-not $path) { $path = "System32\drivers\$d.sys" }
    $path = [Environment]::ExpandEnvironmentVariables($path.Trim('"'))
    $path = $path -replace '^\\SystemRoot\\', "$env:SystemRoot\" -replace '^\\\?\?\\', ''
    if ($path -match '^System32\\') { $path = "$env:SystemRoot\$path" }
    if (-not $path.StartsWith("$env:SystemRoot\System32\", [StringComparison]::OrdinalIgnoreCase) -or
        -not (Test-Path -LiteralPath $path -PathType Leaf)) { "$d image" }
}
$script:missingDrivers = $missing -join ', '
return -not $missing
"#,
        "missing after the VirtIO MSI: $script:missingDrivers",
    )
}

fn win_agent() -> Step {
    msi_step(
        "qemu-ga",
        "QEMU guest agent",
        AGENT_MSI,
        "Test-Path \"$env:ProgramFiles\\qemu-ga\"",
        "Program Files\\qemu-ga is not there after the MSI",
    )
}

fn win_storage_start() -> Step {
    Step {
        id: "storage-start",
        what: "vioscsi and viostor start at boot (Start=0)".into(),
        script: format!(
            r#"{PS_HEAD}$n = 0
foreach ($d in 'vioscsi','viostor') {{
  if (Test-Path "$svc\$d") {{
    & reg.exe add "HKLM\SYSTEM\CurrentControlSet\Services\$d" /v Start /t REG_DWORD /d 0 /f | Out-Null
    if ($LASTEXITCODE -ne 0) {{ Fail "reg add $d Start failed" }}
    if ((Get-ItemProperty "$svc\$d").Start -ne 0) {{ Fail "$d Start is not 0 after the change" }}
    # Booting without a VirtIO controller can demote an otherwise boot-start driver.
    $over = "$svc\$d\StartOverride"
    if (Test-Path -LiteralPath $over) {{
      $key = Get-Item -LiteralPath $over
      if ($key.GetValueNames() -contains '0') {{
        if ($key.GetValueKind('0') -ne 'DWord') {{ Fail "$d StartOverride 0 is not a DWORD" }}
        if ($key.GetValue('0') -ne 0) {{
          Set-ItemProperty -LiteralPath $over -Name '0' -Value 0
          if ((Get-Item -LiteralPath $over).GetValue('0') -ne 0) {{ Fail "$d boot override verification failed" }}
        }}
      }}
    }}
    "$d Start=0"
    $n++
  }}
}}
if ($n -eq 0) {{ Fail 'neither vioscsi nor viostor is installed' }}
"#
        ),
        uploads: vec![],
    }
}

/// Windows 7, Server 2008 R2 and earlier bind a boot disk's driver through the
/// CriticalDeviceDatabase; later versions need no entry, so the step changes nothing there.
fn win_critical_devices() -> Step {
    Step {
        id: "critical-devices",
        what: "CriticalDeviceDatabase entries for vioscsi and viostor (Windows 7 and earlier)"
            .into(),
        script: format!(
            r#"{PS_HEAD}$v = [Environment]::OSVersion.Version
if ($v.Major -gt 6 -or ($v.Major -eq 6 -and $v.Minor -gt 1)) {{ "Windows $v binds boot drivers without CriticalDeviceDatabase entries"; exit 0 }}
$ids = @{{ 'vioscsi' = 'pci#ven_1af4&dev_1004&subsys_00081af4&rev_00'; 'viostor' = 'pci#ven_1af4&dev_1001&subsys_00021af4&rev_00' }}
$n = 0
foreach ($d in $ids.Keys) {{
  if (Test-Path "$svc\$d") {{
    $k = "HKLM\SYSTEM\CurrentControlSet\Control\CriticalDeviceDatabase\" + $ids[$d]
    & reg.exe add $k /v Service /t REG_SZ /d $d /f | Out-Null
    if ($LASTEXITCODE -ne 0) {{ Fail "reg add $k Service failed" }}
    & reg.exe add $k /v ClassGUID /t REG_SZ /d '{{4D36E97B-E325-11CE-BFC1-08002BE10318}}' /f | Out-Null
    if ($LASTEXITCODE -ne 0) {{ Fail "reg add $k ClassGUID failed" }}
    "$d bound in the CriticalDeviceDatabase"
    $n++
  }}
}}
if ($n -eq 0) {{ Fail 'neither vioscsi nor viostor is installed' }}
"#
        ),
        uploads: vec![],
    }
}

fn win_netkvm_start() -> Step {
    Step {
        id: "netkvm-start",
        what: "netkvm enabled (Start=3)".into(),
        script: format!(
            r#"{PS_HEAD}if (-not (Test-Path "$svc\netkvm")) {{ Fail 'netkvm is not installed' }}
& reg.exe add "HKLM\SYSTEM\CurrentControlSet\Services\netkvm" /v Start /t REG_DWORD /d 3 /f | Out-Null
if ((Get-ItemProperty "$svc\netkvm").Start -ne 3) {{ Fail 'netkvm Start is not 3 after the change' }}
'netkvm Start=3'
"#
        ),
        uploads: vec![],
    }
}

/// A command that proves the guest still takes commands.
fn noop(os: Os) -> &'static str {
    match os {
        Os::Linux => "true\n",
        Os::Windows => "exit 0\n",
    }
}

// ---------------------------------------------------------------- readyfix.json

/// `readyfix.json`, read only in its exact shape: an object with a `vms` object.
pub fn read_state(path: &Path) -> Res<Option<Value>> {
    read_json_shaped(path, "an object with a vms object", |v| {
        v["vms"].is_object()
    })
}

/// Changes one VM's entry under the file's lock; an unreadable file is an error, never replaced.
pub fn record(
    path: &Path,
    vm: &str,
    f: impl FnOnce(&mut serde_json::Map<String, Value>),
) -> Res<()> {
    #[cfg(test)]
    fault_tick();
    let out = update_json(path, |old| {
        let mut v = match old {
            None => json!({"schema": 1, "vms": {}}),
            Some(v) if v["vms"].is_object() => v,
            Some(_) => {
                return Err(format!(
                    "state file {} is unreadable (not an object with a vms object)",
                    path.display()
                ));
            }
        };
        let vms = v["vms"].as_object_mut().ok_or("vms")?;
        let e = vms.entry(vm.to_string()).or_insert_with(|| json!({}));
        if !e.is_object() {
            *e = json!({});
        }
        f(e.as_object_mut().ok_or("entry")?);
        v["updated"] = json!(rfc3339(unix_now()));
        Ok(v)
    })
    .map(|_| ());
    #[cfg(test)]
    fault_tick();
    out
}

fn set_live(path: &Path, vm: &str, live: Value) {
    if let Err(e) = record(path, vm, |e| {
        e.insert("live".into(), live);
    }) {
        log(&format!("{vm}: readyfix.json: {e}"));
    }
}

/// What `readyfix.json` records of a revert to `name`: `Some(true)` done, `Some(false)` started
/// and never recorded as done (the VM may or may not be back at the snapshot), `None` none.
fn revert_record(path: &Path, vm: &str, name: &str) -> Res<Option<bool>> {
    Ok(read_state(path)?.and_then(|v| {
        let r = &v["vms"][vm]["reverted"];
        // A record from before the intent was written first has no `done`: it was done.
        (r["snapshot"] == name).then(|| r["done"] != false)
    }))
}

/// The revert's record, written before the revert (`done` false) and after it (`done` true), so
/// a revert whose outcome was never recorded goes to a person and is never repeated. The CBT floor
/// counts from the first write.
fn record_revert(
    path: &Path,
    vm: &str,
    name: &str,
    now: u64,
    done: bool,
    by: &str,
    before: Option<&str>,
) -> Res<()> {
    record(path, vm, |e| {
        let old = e.get("reverted").cloned().unwrap_or(Value::Null);
        let same = old["snapshot"] == name;
        let at = old.get("at_stamp").filter(|_| same).cloned();
        let prior = if same {
            old["prior"].clone()
        } else {
            old.clone()
        };
        let mut r = json!({"snapshot": name, "at": rfc3339(now), "done": done, "by": by,
            "at_stamp": at.unwrap_or_else(|| json!(stamp(now)))});
        if let Some(before) = before {
            r["before"] = json!(before);
        } else if same && old.get("before").is_some() {
            r["before"] = old["before"].clone();
        }
        if !prior.is_null() {
            r["prior"] = prior;
        }
        e.insert("reverted".into(), r);
    })
}

/// The oldest run a CBT base of `vm` may come from: a revert discards changes CBT may have
/// counted, so the next image after one is read whole. An unreadable file refuses every base.
pub fn cbt_floor(vm: &str) -> Option<String> {
    match read_state(&state_path()) {
        Ok(v) => v.and_then(|v| {
            v["vms"][vm]["reverted"]["at_stamp"]
                .as_str()
                .map(str::to_string)
        }),
        Err(e) => {
            log(&format!("{vm}: {e}; reading the whole disk"));
            Some("99999999-999999".into())
        }
    }
}

/// A fix snapshot among a VM's snapshots: while one is there, a person may revert to it by hand,
/// so no CBT base is trusted (any path that keeps one for a person ends here).
pub fn fix_snapshot_among<'a>(names: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    names.into_iter().find(|n| n.starts_with(FIX_PREFIX))
}

// ---------------------------------------------------------------- undo, for the fix and reconcile

/// How a fix snapshot is undone.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Undo {
    /// Removed only: no step was in flight.
    Remove,
    /// Reverted to first: the fix's own failure path.
    Revert,
    /// Reverted to first only within `REVERT_BOUND` of when it was made: reconcile.
    RevertWithinBound,
}

/// Undoes a fix snapshot: unless `how` is `Remove`, reverts the VM to it first (once), then
/// removes it. The fix's own failure path is not bounded: its steps are what the revert undoes,
/// however long they or the lock wait took. A revert that fails, is not allowed, or whose outcome
/// was never recorded keeps the snapshot: it is never removed while the VM may still need it.
pub fn undo(
    vc: &dyn Vc,
    vm: &str,
    name: &str,
    since: u64,
    how: Undo,
    now: u64,
    state: &Path,
) -> Removal {
    let snaps = match vc.snapshots(vm) {
        Err(e) => return Removal::Failed(e),
        Ok(None) => Vec::new(),
        Ok(Some(s)) => s,
    };
    let mine: Vec<&(String, String)> = snaps.iter().filter(|(n, _)| n == name).collect();
    let mut said = String::new();
    // A revert started and never recorded as done: the VM may be anywhere between, so the
    // snapshot is neither reverted to again nor removed, whatever this undo was asked to do.
    let record = match revert_record(state, vm, name) {
        Err(e) => return Removal::Failed(format!("{e}; the snapshot is kept")),
        Ok(Some(false)) => {
            if mine.is_empty() {
                return Removal::Gone;
            }
            let before = read_state(state).ok().flatten().and_then(|v| {
                v["vms"][vm]["reverted"]["before"]
                    .as_str()
                    .map(str::to_string)
            });
            if mine.len() == 1
                && reference_changed(before.as_deref(), &mine[0].1)
                && matches!(
                    vc.task_state(vm, name, SnapshotTask::Revert, since),
                    Ok(TaskState::Succeeded)
                )
            {
                if let Err(e) =
                    record_revert(state, vm, name, now, true, "vCenter current snapshot", None)
                {
                    return Removal::Failed(format!("revert proven but recording failed: {e}"));
                }
                Some(true)
            } else {
                return Removal::Failed(format!(
                    "a revert of {vm} to {name} has an unknown outcome; inspect the VM in vCenter, revert to {name} by hand if needed, remove the snapshot, then run reconcile; the snapshot is kept"
                ));
            }
        }
        Ok(r) => r,
    };
    if mine.is_empty() {
        return Removal::Gone;
    }
    if how != Undo::Remove {
        match record {
            Some(_) => {}
            None => {
                if how == Undo::RevertWithinBound && now > since + REVERT_BOUND {
                    return Removal::Failed(format!(
                        "made {} minutes ago, past the {}-minute bound for an automatic revert, so the guest may have done real work since: revert to it or remove it in vCenter, and reconcile releases this once it is gone",
                        now.saturating_sub(since) / 60,
                        REVERT_BOUND / 60
                    ));
                }
                if mine.len() != 1 {
                    return Removal::Failed(format!(
                        "{} snapshots are named {name}; revert by hand",
                        mine.len()
                    ));
                }
                let before = match vc.current_snapshot(vm) {
                    Ok(v) => v,
                    Err(e) => {
                        return Removal::Failed(format!(
                            "cannot observe the VM before revert: {e}"
                        ));
                    }
                };
                if let Err(e) = record_revert(
                    state,
                    vm,
                    name,
                    now,
                    false,
                    "the engine",
                    Some(before.as_deref().unwrap_or("")),
                ) {
                    return Removal::Failed(format!(
                        "{e}; nothing was reverted and the snapshot is kept"
                    ));
                }
                let call = vc.snapshot_revert(vm, &mine[0].1);
                let proven = matches!(
                    vc.task_state(vm, name, SnapshotTask::Revert, since),
                    Ok(TaskState::Succeeded)
                );
                if !proven || call.is_err() && !reference_changed(before.as_deref(), &mine[0].1) {
                    return Removal::Failed(format!(
                        "revert outcome unknown, so the snapshot is kept; inspect the VM in vCenter, revert to {name} by hand if needed, remove the snapshot, then run reconcile: {}",
                        call.err()
                            .unwrap_or_else(|| "current snapshot was not proven".into())
                    ));
                }
                if let Err(e) = record_revert(state, vm, name, now, true, "the engine", None) {
                    return Removal::Failed(format!(
                        "reverted, but recording it failed ({e}); the snapshot is kept: remove it in vCenter"
                    ));
                }
                said = "reverted to it, then removed".into();
            }
        }
    }
    for (_, m) in &mine {
        if let Err(e) = vc.snapshot_remove(vm, m) {
            return Removal::Failed(e);
        }
    }
    Removal::Removed(said)
}

/// Whether the recorded current snapshot from before a revert shows the revert took effect: only
/// a reference that was read, and differs from the target. A revert whose `before` was not read
/// (stored empty) is never proven by the reference, so it stays unknown for a person.
fn reference_changed(before: Option<&str>, target: &str) -> bool {
    before.is_some_and(|b| !b.is_empty() && b != target)
}

/// The client wait bound for snapshot.create. An absent snapshot after this bound closes an
/// unsent or refused create intent.
pub fn create_wait() -> u64 {
    let s = spec_for(&["snapshot.create"], "");
    s.overall.unwrap_or_default().as_secs() * u64::from(s.attempts.max(1))
}

/// Reconcile's undo of a dead fix's snapshot, by the row the fix left open (see
/// `Resource::FixSnapshot`), which also ends the fix's `running` status.
///
/// | where the fix stopped      | open row                    | reconcile                                   |
/// |----------------------------|-----------------------------|---------------------------------------------|
/// | before or in the create    | remove, 0 steps done        | remove; if absent, prove task ended         |
/// | in a step                  | revert                      | revert (within the bound), then remove      |
/// | between steps, or after    | remove, n steps done        | remove; guest not answering: keep it        |
pub fn reconcile_undo(vc: &dyn Vc, r: &Resource, now: u64, state: &Path) -> Removal {
    let Resource::FixSnapshot {
        vm,
        name,
        since,
        revert,
        steps_done,
        steps,
    } = r
    else {
        return Removal::Failed("not a fix snapshot".into());
    };
    let (vm, ran) = (vm.as_str(), *revert || *steps_done > 0);
    let observed = match vc.snapshots(vm) {
        Ok(s) => s,
        Err(e) => return Removal::Failed(e),
    };
    let create_pending = *steps_done == 0
        && !*revert
        && !observed
            .as_ref()
            .is_some_and(|s| s.iter().any(|(n, _)| n == name))
        && !matches!(
            vc.task_state(vm, name, SnapshotTask::Create, *since),
            Ok(TaskState::Succeeded | TaskState::Failed)
        );
    let live = read_state(state).ok().flatten();
    let os = if live
        .as_ref()
        .is_some_and(|v| v["vms"][vm]["live"]["os"] == "windows")
    {
        Os::Windows
    } else {
        Os::Linux
    };
    let guest_failure = if *steps_done > 0
        && !*revert
        && observed
            .as_ref()
            .is_some_and(|s| s.iter().any(|(n, _)| n == name))
    {
        // The order the fix takes: Tools first, so a guest that takes no commands gets no call.
        tools_up(vc, vm)
            .and_then(|_| vc.precheck(vm, os))
            .and_then(|_| vc.run(vm, os, "answer", noop(os)))
            .err()
    } else {
        None
    };
    let out = if create_pending {
        Removal::Failed(format!(
            "{name} is not listed on {vm}; wait for snapshot.create's client timeout, then run reconcile; if it remains listed later, remove it in vCenter"
        ))
    } else if *revert {
        undo(vc, vm, name, *since, Undo::RevertWithinBound, now, state)
    } else if let Some(reason) = guest_failure {
        // The steps that passed may be why the guest stopped: the snapshot is the way back.
        match vc.snapshots(vm) {
            Ok(Some(s)) if s.iter().any(|(n, _)| n == name) => Removal::Failed(format!(
                "{vm}'s guest check failed after {steps_done} step(s) of the fix ({reason}): {name} is kept for a person to revert to or remove"
            )),
            Ok(_) => Removal::Gone,
            Err(e) => Removal::Failed(e),
        }
    } else {
        undo(vc, vm, name, *since, Undo::Remove, now, state)
    };
    // Removed or gone after a step ran: while the snapshot was there a person may have reverted to
    // it by hand (and kept it, or removed it), so the next image is read whole. A revert this undo
    // made is already recorded.
    let reverted_here = matches!(&out, Removal::Removed(h) if !h.is_empty());
    if ran && !reverted_here && matches!(out, Removal::Gone | Removal::Removed(_)) {
        let _ = record_revert(state, vm, name, now, true, "unknown (a step ran)", None);
    }
    let live = read_state(state)
        .ok()
        .flatten()
        .map(|v| v["vms"][vm]["live"].clone());
    let open = live.as_ref().is_some_and(|l| {
        l["status"] == "running" || (l["status"] == "failed" && l["pending"] == true)
    });
    if open {
        let at = rfc3339(now);
        let mut live = match &out {
            // A revert recorded and never proven stays as it is however often reconcile runs, so
            // the row is not pending: it names what a person does.
            Removal::Failed(_)
                if *revert && revert_record(state, vm, name).ok().flatten() == Some(false) =>
            {
                json!({"status": "failed", "at": at, "snapshot_kept": true, "snapshot": name,
                "error": format!("the fix stopped during a step and whether the revert of {vm} to {name} happened is unknown, so the snapshot is kept: inspect {vm} in vCenter, revert to {name} by hand if needed, remove the snapshot, then run reconcile")})
            }
            Removal::Failed(e) => json!({"status": "failed", "at": at, "pending": true,
                "snapshot_kept": true, "snapshot": name,
                "error": format!("the fix stopped and reconcile could not finish undoing it: {e}; reconcile tries again")}),
            o if *revert => json!({"status": "failed", "at": at, "snapshot": name,
                "reverted": matches!(o, Removal::Removed(h) if !h.is_empty()),
                "error": format!("the fix stopped during a step; reconcile: {}", o.how())}),
            _ if *steps_done == 0 && *steps > 0 => {
                json!({"status": "failed", "at": at, "snapshot": name,
                "error": "the fix stopped before any step ran; nothing in the guest changed"})
            }
            _ if *steps_done < *steps => json!({"status": "failed", "at": at, "snapshot": name,
                "error": format!("the fix stopped after {steps_done} of {steps} steps; those are kept: inspect again")}),
            _ => json!({"status": "fixed", "at": at, "at_stamp": stamp(now), "snapshot": name,
                "note": "the fix stopped after its steps passed; reconcile removed the snapshot"}),
        };
        live["os"] = json!(if os == Os::Windows {
            "windows"
        } else {
            "linux"
        });
        set_live(state, vm, live);
    }
    out
}

/// Reconcile's undo over one pass: rows run newest first, and an older row of a snapshot a newer
/// row kept (a revert refused or past its bound) keeps it too, so a remove-only row never deletes
/// the way back a revert row held for a person.
#[derive(Default)]
pub struct FixUndo {
    kept: std::cell::RefCell<std::collections::BTreeSet<(String, String)>>,
}

impl FixUndo {
    pub fn remove(&self, vc: &dyn Vc, r: &Resource, now: u64, state: &Path) -> Removal {
        let Resource::FixSnapshot { vm, name, .. } = r else {
            return Removal::Failed("not a fix snapshot".into());
        };
        let key = (vm.clone(), name.clone());
        if self.kept.borrow().contains(&key) {
            return Removal::Failed(format!(
                "a newer row of this fix keeps {name}; this row is undone with it"
            ));
        }
        let out = reconcile_undo(vc, r, now, state);
        if matches!(out, Removal::Failed(_)) {
            self.kept.borrow_mut().insert(key);
        }
        out
    }
}

// ---------------------------------------------------------------- the journal of one fix

/// Journal rows of one fix job, with its own ids: acquire before making, release after removing.
pub struct Track {
    j: Journal,
    job: String,
    next: u64,
}

impl Track {
    pub fn new(j: Journal, job: &str) -> Track {
        Track {
            j,
            job: job.into(),
            next: 0,
        }
    }

    pub(crate) fn acquire(&mut self, r: Resource) -> Res<u64> {
        crate::journal::allowed(&r)?;
        self.next += 1;
        let mut row = Row::new("acquired", &self.job);
        row.id = Some(self.next);
        row.undo = Some(r.undo().into());
        row.res = Some(r);
        self.j.append(&row)?;
        Ok(self.next)
    }

    pub(crate) fn close(&self, id: u64, out: &Removal) {
        let mut row;
        match out {
            Removal::Failed(e) => {
                row = Row::new("cleanup-failed", &self.job);
                row.error = Some(e.clone());
            }
            ok => {
                row = Row::new("released", &self.job);
                row.how = Some(ok.how());
            }
        }
        row.id = Some(id);
        row.by = Some("self".into());
        if let Err(e) = self.j.append(&row) {
            log(&format!("journal: {e}"));
        }
    }

    /// The snapshot of a fix row of `vm` still open in the journal, from any job.
    pub(crate) fn open_fix(&self, vm: &str) -> Res<Option<String>> {
        Ok(self.j.state()?.values().find_map(|st| {
            st.unreleased().find_map(|(_, h)| match &h.res {
                Resource::FixSnapshot { vm: v, name, .. } if v == vm => Some(name.clone()),
                _ => None,
            })
        }))
    }

    pub(crate) fn note(&self, v: Value) {
        let mut row = Row::new("note", &self.job);
        row.note = Some(v);
        if let Err(e) = self.j.append(&row) {
            log(&format!("journal: {e}"));
        }
    }
}

// ---------------------------------------------------------------- the fix

/// How often, and how far apart, the guest is asked to answer after the steps.
const ANSWER_TRIES: u32 = 30;
#[cfg(not(test))]
const ANSWER_GAP: Duration = Duration::from_secs(10);
#[cfg(test)]
const ANSWER_GAP: Duration = Duration::ZERO;

fn answers(vc: &dyn Vc, vm: &str, os: Os) -> bool {
    guest_check(vc, vm, os).is_ok()
}

fn tools_up(vc: &dyn Vc, vm: &str) -> Res<()> {
    if !vc.tools_running(vm)? {
        return Err("VMware Tools are not running".into());
    }
    Ok(())
}

fn guest_check(vc: &dyn Vc, vm: &str, os: Os) -> Res<()> {
    tools_up(vc, vm)?;
    vc.run(vm, os, "answer", noop(os)).map(|_| ())
}

/// Applies `plan` to the running `vm` under a fix snapshot. Every step's outcome is a journal
/// note; a failed step, or a guest that stops answering, reverts the VM to the snapshot.
pub fn fix(
    vc: &dyn Vc,
    t: &mut Track,
    vm: &str,
    plan: &FixPlan,
    now: u64,
    state: &Path,
) -> Res<String> {
    let os = plan.os;
    // The file that records a revert must be readable before anything could need reverting.
    read_state(state)?;
    if !vc.tools_running(vm)? {
        return Err(format!(
            "{vm}: VMware Tools are not running, so its guest takes no commands"
        ));
    }
    // The login is checked before the snapshot: a memory snapshot of a VM the fix cannot act in
    // is all cost.
    let how = vc
        .precheck(vm, os)
        .map_err(|e| format!("{vm}: {e}; nothing was changed"))?;
    log(&format!("{vm}: {how}"));
    // A fix snapshot already there (one kept for a person, or an orphan) is decided first: a
    // second fix would stack on it and a revert could land on the wrong one.
    if let Some((old, _)) = vc
        .snapshots(vm)?
        .unwrap_or_default()
        .into_iter()
        .find(|(n, _)| n.starts_with(FIX_PREFIX))
    {
        return Err(format!(
            "{vm} already has the fix snapshot {old}: revert to it or remove it in vCenter first"
        ));
    }
    // A fix row still open (a create whose outcome is unknown, a snapshot kept for a person) is
    // decided first too: its snapshot may yet appear, and two would stack.
    if let Some(old) = t.open_fix(vm)? {
        return Err(format!(
            "{vm} has an open fix row for {old}: run reconcile, or settle it in vCenter, first"
        ));
    }
    let mut random = [0u8; 8];
    getrandom::fill(&mut random).map_err(|e| format!("snapshot name randomness: {e}"))?;
    let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
    let job_hash = blake3::hash(t.job.as_bytes()).to_hex();
    let name = format!("{FIX_PREFIX}{}-{}-{suffix}", stamp(now), &job_hash[..8]);
    let ids: Vec<&str> = plan.steps.iter().map(|s| s.id).collect();
    let steps = u32::try_from(plan.steps.len()).unwrap_or(u32::MAX);
    let snap = |revert, steps_done| Resource::FixSnapshot {
        vm: vm.into(),
        name: name.clone(),
        since: now,
        revert,
        steps_done,
        steps,
    };
    // One row is open at a time and says where the fix stands: the next is written before the
    // last is closed, so a kill between leaves both and reconcile reads the newer first.
    let mut held = t.acquire(snap(false, 0))?;
    let advance = |t: &mut Track, held: &mut u64, revert: bool, done: u32| -> Res<()> {
        let id = t.acquire(snap(revert, done))?;
        t.close(
            *held,
            &Removal::Kept("superseded by the fix's next row".into()),
        );
        *held = id;
        Ok(())
    };
    // Written once the row is: a status of running always has a row reconcile can close.
    set_live(
        state,
        vm,
        json!({"status": "running", "at": rfc3339(now), "snapshot": name, "os": if os == Os::Windows {"windows"} else {"linux"}, "steps": ids, "left": plan.left}),
    );
    t.note(json!({"vm": vm, "step": "snapshot", "snapshot": name}));
    // Undoes the fix (`how` matches the open row), ends its status, and gives the job's error.
    let fail = |t: &Track, held: u64, how: Undo, at: &str, e: String| -> Res<String> {
        let out = undo(vc, vm, &name, now, how, unix_now().max(now), state);
        t.close(held, &out);
        let reverted = matches!(&out, Removal::Removed(h) if !h.is_empty());
        let kept = matches!(out, Removal::Failed(_));
        let what = match &out {
            Removal::Failed(x) => format!("the snapshot is kept for a person: {x}"),
            Removal::Gone => "no snapshot was made, so nothing changed".into(),
            o => format!("the VM is back as it was ({})", o.how()),
        };
        set_live(
            state,
            vm,
            json!({"status": "failed", "at": rfc3339(unix_now().max(now)), "step": at,
                "os": if os == Os::Windows {"windows"} else {"linux"},
                "error": e, "reverted": reverted, "snapshot_kept": kept, "snapshot": name}),
        );
        Err(format!("{vm}: {at} failed: {e}; {what}"))
    };
    if let Err(e) = vc.snapshot_create(vm, &name) {
        // Any response error can follow a task vCenter accepted. Reconcile observes the task.
        t.close(
            held,
            &Removal::Failed(format!("snapshot.create's outcome is unknown: {e}")),
        );
        set_live(
            state,
            vm,
            json!({"status": "failed", "at": rfc3339(unix_now().max(now)), "step": "snapshot",
                "os": if os == Os::Windows {"windows"} else {"linux"},
                "error": e, "reverted": false, "snapshot_kept": true, "pending": true, "snapshot": name}),
        );
        return Err(format!(
            "{vm}: snapshot.create's outcome is unknown ({e}); no step ran, and reconcile removes the snapshot if it appears"
        ));
    }
    let mut done = Vec::new();
    for (i, s) in (0u32..).zip(&plan.steps) {
        if let Err(e) = advance(t, &mut held, true, i) {
            return fail(t, held, Undo::Revert, "journal", e);
        }
        t.note(json!({"vm": vm, "step": s.id, "status": "start"}));
        let r = s
            .uploads
            .iter()
            .try_for_each(|(l, g)| vc.upload(vm, l, g))
            .and_then(|_| vc.run(vm, os, s.id, &s.script));
        match r {
            Ok(out) => {
                log(&format!("{vm}: {}: {}", s.id, out.trim()));
                t.note(json!({"vm": vm, "step": s.id, "status": "done"}));
                done.push(s.what.clone());
            }
            Err(e) => {
                t.note(json!({"vm": vm, "step": s.id, "status": "failed"}));
                return fail(t, held, Undo::Revert, s.id, e);
            }
        }
        if let Err(e) = advance(t, &mut held, false, i + 1) {
            return fail(t, held, Undo::Revert, "journal", e);
        }
    }
    // The snapshot goes only once the guest answers after the steps.
    let mut ok = answers(vc, vm, os);
    for _ in 1..ANSWER_TRIES {
        if ok {
            break;
        }
        std::thread::sleep(ANSWER_GAP);
        ok = answers(vc, vm, os);
    }
    if !ok {
        // The fix itself saw the guest stop: the snapshot is the way back, so it reverts, under a
        // revert row so that a kill now is read as one in a step.
        let _ = advance(t, &mut held, true, steps);
        return fail(
            t,
            held,
            Undo::Revert,
            "answer",
            "the guest stopped answering after the steps".into(),
        );
    }
    let out = undo(vc, vm, &name, now, Undo::Remove, unix_now().max(now), state);
    t.close(held, &out);
    let end = unix_now().max(now);
    let mut live = json!({"status": "fixed", "at": rfc3339(end), "at_stamp": stamp(end),
        "os": if os == Os::Windows {"windows"} else {"linux"},
        "steps": done, "left": plan.left, "snapshot": name});
    if let Removal::Failed(e) = &out {
        live["note"] = json!(format!(
            "the snapshot was not removed ({e}); reconcile removes it"
        ));
    }
    set_live(state, vm, live);
    Ok(format!(
        "{vm}: fixed live ({}); it reads ready after its next backup is inspected",
        done.join("; ")
    ))
}

fn require_latest(vm: &str, row: &Value, latest: &str) -> Res<()> {
    if row["snapshot"].as_str() != Some(latest) {
        return Err(format!(
            "{vm}: inspect the latest backup {latest} before a live fix"
        ));
    }
    Ok(())
}

fn readiness_row(vm: &str) -> Res<Value> {
    let path = Path::new(STATE_DIR).join("readiness.json");
    let v = read_json_shaped(&path, "an object with a vms object", |v| {
        v["vms"].is_object()
    })?
    .ok_or("no readiness report yet: inspect the VM first")?;
    let row = v["vms"][vm].clone();
    if row.is_null() {
        return Err(format!("{vm} has no readiness report: inspect it first"));
    }
    Ok(row)
}

/// `airgap-engine ready-fix <vm> [--confirm <vm>]`: the live fix of route a.
pub fn live(vm: &str, confirm: Option<&str>) -> Res<bool> {
    if !valid_vm_name(vm) {
        return Err(format!("{vm:?} is not a VM name"));
    }
    confirmed(vm, confirm)?;
    let guard = crate::journal::job("ready-fix", None)?;
    let result = live_locked(vm, &guard.id);
    guard.end(result.is_ok(), result.as_ref().err().map(String::as_str));
    result
}

// Keep the snapshot check and the guest change under the same engine lock.
fn live_locked(vm: &str, job: &str) -> Res<bool> {
    let row = readiness_row(vm)?;
    let latest = crate::bootcheck::latest(&crate::store::open_default()?, vm)?;
    require_latest(vm, &row, &latest)?;
    match row["verdict"].as_str() {
        Some("ready") => {
            println!("{vm}: already ready; nothing to fix");
            return Ok(true);
        }
        Some("not ready") => {}
        v => return Err(format!("{vm}: readiness is {v:?}; inspect it first")),
    }
    let plan = plan_for(vm, &row, &stamp(unix_now()))?;
    if plan.steps.is_empty() {
        return Err(format!(
            "{vm}: nothing here a live fix applies ({}); convert at restore instead",
            plan.left.join("; ")
        ));
    }
    for s in &plan.steps {
        for (l, _) in &s.uploads {
            if !l.is_file() {
                return Err(format!(
                    "{} is not on the backups VM; place it there (from the virtio-win ISO) first",
                    l.display()
                ));
            }
        }
    }
    let logins = guest_logins()?;
    let env = read_credentials(CREDS_ENV)?;
    let login = login_in(&logins, &env, vm).ok_or_else(|| match login_keys(&logins, vm) {
        k if k.is_empty() => {
            format!("{vm} has no guest login configured; convert at restore instead")
        }
        k => format!(
            "{vm}'s guest login needs {} in {CREDS_ENV}; convert at restore instead",
            k.join(" and ")
        ),
    })?;
    let g = Govc::from_creds()?;
    let vc = GovcVc::with_login(&g, login);
    let now = unix_now();
    let mut t = Track::new(Journal::default_path(), job);
    let r = fix(&vc, &mut t, vm, &plan, now, &state_path());
    match &r {
        Ok(s) => println!("{s}"),
        Err(e) => log(e),
    }
    r.map(|_| true)
}

/// `airgap-engine ready-mark <vm> convert|none`: route b, the mark a Proxmox restore reads.
pub fn mark(vm: &str, what: &str) -> Res<bool> {
    mark_at(&state_path(), vm, what)
}

pub fn mark_at(path: &Path, vm: &str, what: &str) -> Res<bool> {
    if !valid_vm_name(vm) {
        return Err(format!("{vm:?} is not a VM name"));
    }
    let now = rfc3339(unix_now());
    match what {
        "convert" => record(path, vm, |e| {
            e.insert("mark".into(), json!("convert"));
            e.insert("marked".into(), json!(now));
        })?,
        "none" => record(path, vm, |e| {
            e.remove("mark");
            e.insert("marked".into(), json!(now));
        })?,
        m => return Err(format!("unknown mark {m:?}: convert or none")),
    }
    println!(
        "{vm}: {}",
        if what == "convert" {
            "marked for virt-v2v-in-place at restore"
        } else {
            "conversion mark cleared"
        }
    );
    Ok(true)
}

#[cfg(test)]
mod tests;
