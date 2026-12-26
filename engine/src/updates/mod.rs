//! Local, signed and role-scoped Airgap maintenance.
mod executable;
mod host;
mod policy;

#[cfg(test)]
mod tests;

use crate::operation_lock::OperationLock;
use crate::util::{Res, unix_now, write_file_atomic};
use host::{Host, Package, Window};
use policy::{Artifact, Attempt, Config, MAX_POLICY, Release, Role, Slot};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

const ROOT: &str = "/var/lib/airgap-updates";
const CONFIG: &str = "/etc/airgap-updates/config.json";
const BINARIES: &str = "/usr/local/libexec/airgap";
const PENDING_NAME: &str = "pending.json";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Phase {
    Quiescing,
    Installing,
    Restoring,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Pending {
    phase: Phase,
    started_at: u64,
    mask: String,
    window: Window,
    role: Role,
    app: Option<App>,
    console_paused: bool,
    os_applied: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct App {
    release: Release,
    attempt: Attempt,
    previous: Option<Package>,
    worker_files: Vec<WorkerFile>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct WorkerFile {
    slot: Slot,
    original: Artifact,
    mode: u32,
    gid: u32,
}

#[derive(Serialize)]
struct Status<'a> {
    schema: u32,
    role: Option<Role>,
    state: &'a str,
    message: &'a str,
    started_at: u64,
    updated_at: u64,
    release_sequence: Option<u64>,
    os_applied: bool,
    reboot_required: Option<bool>,
}

impl<'a> Status<'a> {
    fn new(role: Option<Role>, state: &'a str, message: &'a str) -> Self {
        let now = unix_now();
        Self {
            schema: 1,
            role,
            state,
            message,
            started_at: now,
            updated_at: now,
            release_sequence: None,
            os_applied: false,
            reboot_required: None,
        }
    }
}

struct State {
    root: PathBuf,
    transaction: PathBuf,
}

impl State {
    fn new(root: &Path) -> Self {
        Self {
            root: root.into(),
            transaction: root.join("transaction"),
        }
    }

    fn pending(&self) -> PathBuf {
        self.transaction.join(PENDING_NAME)
    }

    fn last(&self) -> PathBuf {
        self.root.join("attempt.json")
    }

    fn status(&self) -> PathBuf {
        self.root.join("status.json")
    }

    fn lock(&self) -> Res<OperationLock> {
        ensure_dir(&self.root, 0o755)?;
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.root.join("updater.lock"))
            .map_err(|e| format!("Cannot open updater lock: {e}"))?;
        validate_file(&f)?;
        let f = OperationLock::of(f);
        f.try_lock()
            .map_err(|_| "Another updater process holds the maintenance lock")?;
        Ok(f)
    }

    fn record(
        &self,
        pending: &Pending,
        host: Option<&Host>,
        state: &str,
        message: &str,
    ) -> Res<()> {
        write_json(
            &self.status(),
            &Status {
                started_at: pending.started_at,
                release_sequence: pending.app.as_ref().map(|app| app.attempt.sequence),
                os_applied: pending.os_applied,
                reboot_required: host.and_then(Host::reboot_required),
                ..Status::new(Some(pending.role), state, message)
            },
        )
    }

    fn remove_transaction(&self) -> Res<()> {
        match fs::symlink_metadata(&self.transaction) {
            Ok(_) => {
                secure_dir(&self.transaction)?;
                fs::remove_dir_all(&self.transaction)
                    .map_err(|e| format!("Cannot clean update staging directory: {e}"))?;
                sync_dir(&self.root)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("Cannot inspect update staging directory: {e}")),
        }
    }
}

pub(crate) fn command(args: &[String]) -> Res<bool> {
    let state = State::new(Path::new(ROOT));
    if matches!(args, [cmd] if cmd == "status") {
        if let Some(status) = read_optional::<serde_json::Value>(&state.status())? {
            println!("{status}");
        } else {
            println!("{{\"schema\":1,\"state\":\"no-result\"}}");
        }
        return Ok(true);
    }
    let recover = match args {
        [cmd] if cmd == "run" => false,
        [cmd] if cmd == "recover" => true,
        _ => return Err("usage: airgap-engine updates <run|status|recover>".into()),
    };
    if euid() != 0 {
        return Err("Airgap maintenance requires root".into());
    }
    let _lock = state.lock()?;
    if let Some(pending) = read_optional::<Pending>(&state.pending())? {
        let host = Host::detect(pending.role)?;
        recover_transaction(&state, &host, pending)?;
        return Ok(true);
    }
    if recover {
        return Ok(true);
    }

    run_attempt(&state, Path::new(CONFIG), run)
}

fn run_attempt(
    state: &State,
    path: &Path,
    operation: impl FnOnce(&State, &Config) -> Res<bool>,
) -> Res<bool> {
    let config = read_optional::<Config>(path).and_then(|config| {
        let config = config.ok_or("Airgap maintenance is not enrolled")?;
        config.validate()?;
        Ok(config)
    });
    let role = config.as_ref().ok().map(|config| config.role);
    let result = config.and_then(|config| operation(state, &config));
    if let Err(error) = &result {
        if let Ok(Some(pending)) = read_optional::<Pending>(&state.pending()) {
            let host = Host::detect(pending.role).ok();
            state.record(&pending, host.as_ref(), "recovery-required", error)?;
        } else {
            write_json(&state.status(), &Status::new(role, "failed", error))?;
        }
    }
    result
}

fn run(state: &State, config: &Config) -> Res<bool> {
    let host = Host::detect(config.role)?;
    let mut pending = Pending {
        phase: Phase::Quiescing,
        started_at: unix_now(),
        mask: format!(
            "mask-{}",
            policy::sha256(&crate::store::crypto::random::<16>())
        ),
        window: Window::default(),
        role: config.role,
        app: None,
        console_paused: false,
        os_applied: false,
    };
    state.remove_transaction()?;
    ensure_dir(&state.transaction, 0o700)?;
    pending.app = stage(state, config, &host)?;
    if pending.app.is_none() && !config.os_updates {
        state.remove_transaction()?;
        state.record(
            &pending,
            Some(&host),
            "no-update",
            "No new signed Airgap release",
        )?;
        return Ok(true);
    }
    let Some(_work_lock) = crate::journal::try_engine_lock()? else {
        state.remove_transaction()?;
        state.record(&pending, Some(&host), "deferred", "The engine is working")?;
        return Ok(true);
    };
    let Some(window) = host::snapshot(config)? else {
        state.remove_transaction()?;
        state.record(
            &pending,
            Some(&host),
            "deferred",
            "A scheduled Airgap job is working",
        )?;
        return Ok(true);
    };
    pending.window = window;
    if let Some(app) = pending.app.as_mut()
        && config.role == Role::Worker
    {
        if worker_active(&app.release)? {
            state.remove_transaction()?;
            state.record(
                &pending,
                Some(&host),
                "deferred",
                "An enrolled worker binary is running",
            )?;
            return Ok(true);
        }
        app.worker_files = snapshot_workers(&state.transaction, &app.release)?;
    }

    save_recovery_binary(&state.transaction)?;
    write_json(&state.pending(), &pending)?;
    let mask = prepare_mask(&pending)?;
    if !host::quiesce(&pending.window, &mask)? {
        finish(
            state,
            &host,
            &pending,
            &mask,
            "deferred",
            "An Airgap job entered before the window closed",
        )?;
        return Ok(true);
    }
    if let Some(app) = pending.app.as_ref() {
        if config.role == Role::Worker && worker_active(&app.release)? {
            finish(
                state,
                &host,
                &pending,
                &mask,
                "deferred",
                "An enrolled worker process started before the window closed",
            )?;
            return Ok(true);
        }
        if let Some(previous) = app.previous.as_ref()
            && &host.installed()? != previous
        {
            return Err(
                "The installed Airgap package changed during maintenance preparation".into(),
            );
        }
    }
    state.record(
        &pending,
        Some(&host),
        "updating",
        "Airgap maintenance window is active",
    )?;

    let outcome = apply(state, &host, config.os_updates, &mut pending);
    match outcome {
        Ok(()) => {
            finish(
                state,
                &host,
                &pending,
                &mask,
                "updated",
                "Maintenance completed",
            )?;
            Ok(true)
        }
        Err(error) => {
            let rolled_back = pending.phase == Phase::Installing;
            if rolled_back {
                rollback(state, &host, &pending)?;
            } else if pending.console_paused {
                host::set_console(pending.window.console)?;
            }
            pending.phase = Phase::Restoring;
            write_json(&state.pending(), &pending)?;
            finish(
                state,
                &host,
                &pending,
                &mask,
                if rolled_back { "rolled-back" } else { "failed" },
                &error,
            )?;
            eprintln!("Airgap maintenance: {error}");
            Ok(false)
        }
    }
}

fn apply(state: &State, host: &Host, update_os: bool, pending: &mut Pending) -> Res<()> {
    if pending.role == Role::Server {
        pending.console_paused = true;
        write_json(&state.pending(), pending)?;
        host::set_console(false)?;
    }
    if update_os {
        host.update_os()?;
        pending.os_applied = true;
        write_json(&state.pending(), pending)?;
    }
    if let Some(app) = &pending.app {
        if let Some(previous) = &app.previous
            && &host.installed()? != previous
        {
            return Err("The installed Airgap package changed before applying the release".into());
        }
        pending.phase = Phase::Installing;
        write_json(&state.pending(), pending)?;
        write_json(&state.last(), &app.attempt)?;
        if let Some(artifact) = artifact(app, Slot::Package) {
            host::set_console(false)?;
            install_package(&state.transaction, host, artifact)?;
            host::reload_units()?;
        } else {
            for file in &app.worker_files {
                let candidate =
                    artifact(app, file.slot).ok_or("Missing enrolled worker artifact")?;
                replace_worker(&state.transaction, Path::new(BINARIES), file, candidate)?;
            }
        }
    }
    if pending.console_paused {
        host::set_console(pending.window.console)?;
    }
    pending.phase = Phase::Restoring;
    write_json(&state.pending(), pending)
}

fn recover_transaction(state: &State, host: &Host, mut pending: Pending) -> Res<()> {
    let Some(_lock) = crate::journal::try_engine_lock()? else {
        return state.record(
            &pending,
            Some(host),
            "recovery-required",
            "Recovery is waiting for the engine lock",
        );
    };
    let mask = prepare_mask(&pending)?;
    if pending.phase == Phase::Installing {
        if !host::quiesce(&pending.window, &mask)? {
            return state.record(
                &pending,
                Some(host),
                "recovery-required",
                "Recovery is waiting for an active job",
            );
        }
        if pending.role == Role::Worker
            && pending
                .app
                .as_ref()
                .is_some_and(|a| worker_active(&a.release).unwrap_or(true))
        {
            return state.record(
                &pending,
                Some(host),
                "recovery-required",
                "Recovery is waiting for an enrolled worker binary to exit",
            );
        }
        rollback(state, host, &pending)?;
    } else if pending.console_paused {
        host::set_console(pending.window.console)?;
    }
    pending.phase = Phase::Restoring;
    write_json(&state.pending(), &pending)?;
    finish(
        state,
        host,
        &pending,
        &mask,
        "interrupted",
        "Recovered the surviving maintenance transaction",
    )
}

fn rollback(state: &State, host: &Host, pending: &Pending) -> Res<()> {
    let app = pending
        .app
        .as_ref()
        .ok_or("Interrupted release is missing rollback metadata")?;
    if let Some(previous) = &app.previous {
        host::set_console(false)?;
        let old = artifact(app, Slot::RollbackPackage).ok_or("Missing signed rollback package")?;
        install_package(&state.transaction, host, old)?;
        if &host.installed()? != previous {
            return Err("Airgap rollback package did not restore the previous version".into());
        }
        host::reload_units()?;
        host::set_console(pending.window.console)?;
    } else {
        for file in &app.worker_files {
            replace_worker(
                &state.transaction,
                Path::new(BINARIES),
                file,
                &file.original,
            )?;
        }
    }
    Ok(())
}

fn finish(
    state: &State,
    host: &Host,
    pending: &Pending,
    mask: &Path,
    result: &str,
    message: &str,
) -> Res<()> {
    host::restore(&pending.window, mask)?;
    state.record(pending, Some(host), result, message)?;
    fs::remove_file(mask).map_err(|e| format!("Cannot remove maintenance mask marker: {e}"))?;
    state.remove_transaction()
}

fn save_recovery_binary(dir: &Path) -> Res<()> {
    let mut running = File::open("/proc/self/exe")
        .map_err(|e| format!("Cannot open the running recovery executable: {e}"))?;
    let mut saved = create(&dir.join(".recover-engine"))?;
    io::copy(&mut running, &mut saved)
        .map_err(|e| format!("Cannot stage the running recovery executable: {e}"))?;
    saved
        .set_permissions(fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("Cannot make staged recovery executable: {e}"))?;
    saved
        .sync_all()
        .map_err(|e| format!("Cannot sync the staged recovery executable: {e}"))?;
    sync_dir(dir)
}

fn prepare_mask(pending: &Pending) -> Res<PathBuf> {
    if !pending.mask.starts_with("mask-")
        || pending.mask.len() != 69
        || !pending.mask[5..].bytes().all(|v| v.is_ascii_hexdigit())
    {
        return Err("Invalid maintenance mask identifier".into());
    }
    let path = host::mask_path(&pending.mask);
    ensure_dir(
        path.parent()
            .ok_or("Missing runtime maintenance directory")?,
        0o755,
    )?;
    match fs::read_link(&path) {
        Ok(dest) if dest == Path::new("/dev/null") => (),
        Err(e) if e.kind() == io::ErrorKind::NotFound => symlink("/dev/null", &path)
            .map_err(|e| format!("Cannot create maintenance mask: {e}"))?,
        _ => return Err("Unexpected maintenance mask marker".into()),
    }
    Ok(path)
}

fn artifact(app: &App, slot: Slot) -> Option<&Artifact> {
    app.release.artifacts.iter().find(|a| a.slot == slot)
}

fn install_package(dir: &Path, host: &Host, artifact: &Artifact) -> Res<()> {
    let path = dir.join(&artifact.name);
    policy::copy_verified(open(&path)?, io::sink(), artifact)?;
    host::check_package(&host.inspect(&path)?, artifact, &host.arch)?;
    host.install(&path)?;
    host::check_package(&host.installed()?, artifact, &host.arch)
}

fn stage(state: &State, config: &Config, host: &Host) -> Res<Option<App>> {
    let source = state.root.join("incoming");
    let transfer = state.transaction.join("transfer");
    if config.worker_url.is_some() {
        ensure_dir(&transfer, 0o700)?;
    }
    let source = if config.worker_url.is_some() {
        &transfer
    } else {
        &source
    };
    if let Some(url) = &config.worker_url {
        for (name, limit) in [("manifest.json", MAX_POLICY), ("manifest.sig", 256)] {
            host::fetch(
                &format!("{}/{name}", url.trim_end_matches('/')),
                &source.join(name),
                limit,
            )?;
        }
    } else if !source
        .try_exists()
        .map_err(|e| format!("Cannot read local update staging: {e}"))?
    {
        return Ok(None);
    }
    secure_dir(source)?;
    let Some(manifest) = bytes_optional(&source.join("manifest.json"), MAX_POLICY)? else {
        return Ok(None);
    };
    let prior: Option<Attempt> = read_optional(&state.last())?;
    if prior
        .as_ref()
        .is_some_and(|p| p.sha256 == policy::sha256(&manifest))
    {
        return Ok(None);
    }
    let sig = bytes_optional(&source.join("manifest.sig"), 256)?
        .ok_or("Detached release signature is missing")?;
    let sig = std::str::from_utf8(&sig).map_err(|_| "Invalid detached release signature")?;
    let (release, attempt) = policy::authenticate(
        config,
        host.platform,
        &host.arch,
        unix_now(),
        &manifest,
        sig,
    )?;
    if !policy::fresh(&attempt, prior.as_ref())? {
        return Ok(None);
    }
    let worker_arch = (config.role == Role::Worker)
        .then(executable::running_architecture)
        .transpose()?;
    for a in &release.artifacts {
        if let Some(url) = &config.worker_url {
            host::fetch(
                &format!("{}/{}", url.trim_end_matches('/'), a.name),
                &source.join(&a.name),
                a.bytes,
            )?;
        }
        let target = state.transaction.join(&a.name);
        let mut writer = create(&target)?;
        policy::copy_verified(open(&source.join(&a.name))?, &mut writer, a)?;
        writer
            .sync_all()
            .map_err(|e| format!("Cannot sync staged artifact: {e}"))?;
        if let Some(arch) = worker_arch {
            executable::check(&open(&target)?, arch)
                .map_err(|e| format!("Worker artifact {}: {e}", a.name))?;
        }
    }
    sync_dir(&state.transaction)?;
    let mut app = App {
        release,
        attempt,
        previous: None,
        worker_files: Vec::new(),
    };
    if let Some(candidate) = artifact(&app, Slot::Package) {
        let prior = host.installed()?;
        let old = artifact(&app, Slot::RollbackPackage).ok_or("Rollback package is missing")?;
        host::check_package(
            &host.inspect(&state.transaction.join(&old.name))?,
            old,
            &host.arch,
        )?;
        host::check_package(
            &host.inspect(&state.transaction.join(&candidate.name))?,
            candidate,
            &host.arch,
        )?;
        if prior.name != policy::PACKAGE
            || prior.arch != host.arch
            || old.version != prior.version
            || !host.newer(&candidate.version, &prior.version)?
        {
            return Err(
                "The release must upgrade installed Airgap and include its exact rollback version"
                    .into(),
            );
        }
        app.previous = Some(prior);
    }
    Ok(Some(app))
}

fn worker_active(release: &Release) -> Res<bool> {
    let targets: Vec<_> = release
        .artifacts
        .iter()
        .filter_map(|a| a.slot.binary())
        .map(|name| Path::new(BINARIES).join(name))
        .collect();
    processes_using(Path::new("/proc"), &targets)
}

fn processes_using(procfs: &Path, targets: &[PathBuf]) -> Res<bool> {
    for process in
        fs::read_dir(procfs).map_err(|e| format!("Cannot check worker processes: {e}"))?
    {
        let process = process.map_err(|e| format!("Cannot inspect worker process: {e}"))?;
        if !process
            .file_name()
            .as_encoded_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            continue;
        }
        match fs::read_link(process.path().join("exe")) {
            Ok(exe)
                if targets.iter().any(|target| {
                    let bytes = exe.as_os_str().as_encoded_bytes();
                    let executable = bytes.strip_suffix(b" (deleted)").unwrap_or(bytes);
                    executable == target.as_os_str().as_encoded_bytes()
                }) =>
            {
                return Ok(true);
            }
            Ok(_) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e)
                if e.kind() == io::ErrorKind::PermissionDenied
                    && process.metadata().is_ok_and(|m| m.uid() != euid()) => {}
            Err(e) => return Err(format!("Cannot check worker binary use: {e}")),
        }
    }
    Ok(false)
}

fn snapshot_workers(dir: &Path, release: &Release) -> Res<Vec<WorkerFile>> {
    secure_dir(Path::new(BINARIES))?;
    release
        .artifacts
        .iter()
        .map(|a| {
            let name = a
                .slot
                .binary()
                .ok_or("Unexpected package in worker release")?;
            let filename = format!(".previous-{name}");
            let mut current = open(&Path::new(BINARIES).join(name))?;
            let meta = current
                .metadata()
                .map_err(|e| format!("Cannot inspect worker binary: {e}"))?;
            if meta.mode() & 0o111 == 0
                || meta.mode() & 0o7000 != 0
                || meta.len() > 256 * 1024 * 1024
            {
                return Err("Installed worker binary has unsupported permissions or size".into());
            }
            let mut bytes = Vec::new();
            current
                .read_to_end(&mut bytes)
                .map_err(|e| format!("Cannot read original worker binary: {e}"))?;
            write_file_atomic(&dir.join(&filename), &bytes)?;
            Ok(WorkerFile {
                slot: a.slot,
                mode: meta.mode() & 0o777,
                gid: meta.gid(),
                original: Artifact {
                    slot: a.slot,
                    name: filename,
                    bytes: bytes.len() as u64,
                    sha256: policy::sha256(&bytes),
                    version: "installed".into(),
                },
            })
        })
        .collect()
}

fn replace_worker(dir: &Path, bin: &Path, file: &WorkerFile, artifact: &Artifact) -> Res<()> {
    let name = file
        .slot
        .binary()
        .ok_or("Unexpected package during worker replacement")?;
    secure_dir(bin)?;
    let staged = bin.join(format!(
        ".airgap-updates-{name}-{}",
        policy::sha256(&crate::store::crypto::random::<16>())
    ));
    let result = (|| {
        let mut output = create(&staged)?;
        policy::copy_verified(open(&dir.join(&artifact.name))?, &mut output, artifact)?;
        std::os::unix::fs::chown(&staged, Some(euid()), Some(file.gid))
            .map_err(|e| format!("Cannot set ownership for worker binary: {e}"))?;
        output
            .set_permissions(fs::Permissions::from_mode(file.mode & 0o777))
            .map_err(|e| format!("Cannot set worker binary mode: {e}"))?;
        output
            .sync_all()
            .map_err(|e| format!("Cannot sync new worker binary: {e}"))?;
        fs::rename(&staged, bin.join(name))
            .map_err(|e| format!("Cannot replace worker binary: {e}"))?;
        sync_dir(bin)?;
        policy::copy_verified(open(&bin.join(name))?, io::sink(), artifact)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    result
}

fn ensure_dir(path: &Path, mode: u32) -> Res<()> {
    match fs::DirBuilder::new().mode(mode).create(path) {
        Ok(()) => sync_dir(path.parent().ok_or("Missing update directory parent")?)?,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => {
            return Err(format!(
                "Cannot create update directory {}: {e}",
                path.display()
            ));
        }
    }
    secure_dir(path)
}

fn secure_dir(path: &Path) -> Res<()> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("Cannot inspect update directory {}: {e}", path.display()))?;
    if !meta.is_dir() || meta.uid() != euid() || meta.mode() & 0o022 != 0 {
        return Err(format!(
            "Update directory is not owned and controlled by its updater: {}",
            path.display()
        ));
    }
    Ok(())
}

fn sync_dir(path: &Path) -> Res<()> {
    File::open(path)
        .and_then(|f| f.sync_all())
        .map_err(|e| format!("Cannot sync update directory {}: {e}", path.display()))
}

fn validate_file(file: &File) -> Res<()> {
    let meta = file
        .metadata()
        .map_err(|e| format!("Cannot inspect update file: {e}"))?;
    if !meta.is_file() || meta.uid() != 0 && meta.uid() != euid() || meta.mode() & 0o022 != 0 {
        return Err("Invalid update file type, owner or permissions".into());
    }
    Ok(())
}

fn open(path: &Path) -> Res<File> {
    let file = options()
        .open(path)
        .map_err(|e| format!("Cannot open update file {}: {e}", path.display()))?;
    validate_file(&file)?;
    Ok(file)
}

fn options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    options
}

fn create(path: &Path) -> Res<File> {
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("Cannot create update file {}: {e}", path.display()))
}

fn bytes_optional(path: &Path, limit: u64) -> Res<Option<Vec<u8>>> {
    let file = match options().open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(format!(
                "Cannot open update metadata {}: {e}",
                path.display()
            ));
        }
    };
    validate_file(&file)?;
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Cannot read update metadata: {e}"))?;
    if bytes.len() as u64 > limit {
        return Err("Update metadata exceeds its size limit".into());
    }
    Ok(Some(bytes))
}

fn read_optional<T: DeserializeOwned>(path: &Path) -> Res<Option<T>> {
    bytes_optional(path, 64 * 1024)?
        .map(|bytes| {
            serde_json::from_slice(&bytes)
                .map_err(|_| format!("Invalid update metadata {}", path.display()))
        })
        .transpose()
}

fn write_json(path: &Path, value: &impl Serialize) -> Res<()> {
    let bytes =
        serde_json::to_vec_pretty(value).map_err(|e| format!("Cannot encode update state: {e}"))?;
    write_file_atomic(path, &bytes)
}

fn euid() -> u32 {
    unsafe { libc::geteuid() }
}
