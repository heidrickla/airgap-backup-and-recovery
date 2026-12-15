//! Direct recovery of one authenticated BIOS Linux boot disk into an isolated OCI VM.
mod provider;
mod source;
#[cfg(test)]
mod tests;

use std::fs::{self, DirBuilder};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::to_value;

use crate::exec::{Spec, run_once};
use crate::oci_restore::{KEY, Site, Target, digest};
use crate::store::Repo;
use crate::store::snapshot::split_name;
use crate::util::{Res, gc_lock, read_json, rfc3339, state_lock, unix_now, write_json_locked};
use provider::{Cli, Provider};
use source::{Source, Staged};

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Progress {
    version: u32,
    id: String,
    snapshot: String,
    manifest: String,
    target: String,
    revision: String,
    name: String,
    object: String,
    image_name: String,
    phase: String,
    updated: String,
    error: Option<String>,
    bytes: Option<u64>,
    sha256: Option<String>,
    etag: Option<String>,
    verified_object: bool,
    removed_object: bool,
    import_submitted: bool,
    image_id: Option<String>,
    launch_submitted: bool,
    instance_id: Option<String>,
}

impl Progress {
    fn new(target_id: &str, target: &Target, snapshot: &str, manifest: &str, name: &str) -> Self {
        let id = key(target, name);
        Self {
            version: 1,
            snapshot: snapshot.into(),
            manifest: manifest.into(),
            target: target_id.into(),
            revision: target.revision(),
            name: name.into(),
            object: format!("airgap-oci/{id}.qcow2"),
            image_name: format!("airgap-oci-{id}"),
            id,
            phase: "verified-manifest".into(),
            updated: rfc3339(unix_now()),
            error: None,
            bytes: None,
            sha256: None,
            etag: None,
            verified_object: false,
            removed_object: false,
            import_submitted: false,
            image_id: None,
            launch_submitted: false,
            instance_id: None,
        }
    }

    fn read(path: &Path) -> Res<Option<Self>> {
        read_json(path)?
            .map(|value| {
                serde_json::from_value(value)
                    .map_err(|_| "The OCI restore receipt is invalid".into())
            })
            .transpose()
    }

    fn matches(&self, expected: &Self) -> bool {
        self.version == expected.version
            && self.id == expected.id
            && self.snapshot == expected.snapshot
            && self.manifest == expected.manifest
            && self.target == expected.target
            && self.revision == expected.revision
            && self.name == expected.name
            && self.object == expected.object
            && self.image_name == expected.image_name
            && (self.bytes.is_some() == self.sha256.is_some())
            && (!self.verified_object || (self.etag.is_some() && self.bytes.is_some()))
            && (!self.removed_object || self.verified_object)
            && (!self.import_submitted || self.verified_object)
            && (!self.launch_submitted || self.image_id.is_some())
            && (self.instance_id.is_none() || self.launch_submitted)
            && (self.image_id.is_none() || self.import_submitted)
    }

    fn save(&mut self, path: &Path, phase: &str) -> Res<()> {
        self.phase = phase.into();
        self.error = None;
        self.write(path)
    }

    fn write(&mut self, path: &Path) -> Res<()> {
        self.updated = rfc3339(unix_now());
        let state = to_value(self).map_err(|_| "Cannot encode OCI restore progress")?;
        write_json_locked(path, &state)
    }
}

fn key(target: &Target, name: &str) -> String {
    digest(
        format!(
            "oci-restore-v1:{}:{}:{}:{name}",
            target.tenancy, target.region, target.compartment
        )
        .as_bytes(),
    )[..32]
        .into()
}

fn state_dir() -> PathBuf {
    Path::new(crate::paths::STATE_DIR).join("oci-restores")
}

fn private_dir(dir: &Path) -> Res<()> {
    let created = DirBuilder::new().mode(0o700).create(dir);
    if let Err(error) = created
        && error.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err("Cannot create the private OCI workspace directory".into());
    }
    let meta = fs::symlink_metadata(dir).map_err(|_| "OCI workspace directory is unavailable")?;
    // SAFETY: geteuid has no preconditions and does not mutate process state.
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
        return Err("OCI workspace must be a private directory owned by the engine user".into());
    }
    Ok(())
}

struct Workspace(PathBuf);

impl Workspace {
    fn clear(root: &Path, id: &str) -> Res<PathBuf> {
        let path = root.join(format!("{id}.work"));
        // The restore holds the only writer lock for this private path. Leftovers
        // from a stopped process carry no proof and are removed before restaging.
        if fs::symlink_metadata(&path).is_ok() {
            private_dir(&path)?;
            fs::remove_dir_all(&path).map_err(|_| "Cannot clear the interrupted OCI workspace")?;
        }
        Ok(path)
    }

    fn new(root: &Path, id: &str) -> Res<Self> {
        let path = Self::clear(root, id)?;
        private_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        if fs::remove_dir_all(&self.0).is_err() {
            crate::util::log(
                "OCI workspace cleanup failed. Retry the same restore to reconcile it.",
            );
        }
    }
}

pub(super) fn run_tool(name: &str, args: &[&str], limit: Duration, home: &Path) -> Res<Vec<u8>> {
    let mut cmd = Command::new(name);
    cmd.env_clear()
        .env(
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        )
        .env("HOME", home)
        .env("TMPDIR", home)
        .env("LC_ALL", "C")
        .env("LIBGUESTFS_BACKEND", "direct")
        .env("LIBGUESTFS_CACHEDIR", home)
        .args(args);
    let raw = run_once(&mut cmd, None, &Spec::change(name, limit))
        .map_err(|_| format!("Cannot start or run {name} for OCI restore"))?;
    if raw.code != Some(0) || raw.killed.is_some() {
        return Err(format!(
            "{name} failed or timed out during OCI restore. Check tool availability and provider operation status."
        ));
    }
    if raw.stdout.len() > 4 * 1024 * 1024 {
        return Err(format!("{name} returned excessive OCI restore output"));
    }
    Ok(raw.stdout)
}

pub(super) fn command(args: &[String]) -> Res<bool> {
    match args {
        [op] if op == "targets" => {
            let site = Site::from_value(crate::site::get(KEY)?)?;
            println!("{}", serde_json::to_string(&site.choices()).map_err(|_| "Cannot encode OCI targets")?);
            Ok(true)
        }
        [op, target, name] if op == "status" => {
            let site = Site::from_value(crate::site::get(KEY)?)?;
            let target = site.targets.get(target).ok_or("OCI restore target is not enabled")?;
            let path = state_dir().join(format!("{}.json", key(target, name)));
            let progress = Progress::read(&path)?.ok_or("No OCI restore receipt for that destination")?;
            println!("{}", serde_json::to_string_pretty(&progress).map_err(|_| "Cannot encode OCI restore status")?);
            Ok(true)
        }
        [op, snapshot, target, name, revision, flag, confirmation] if op == "restore" && flag == "--confirm" => {
            restore(snapshot, target, name, revision, confirmation)?;
            Ok(true)
        }
        _ => Err("Usage: airgap-engine oci targets | oci status TARGET NAME | oci restore SNAPSHOT TARGET NAME REVISION --confirm 'RESTORE NAME TO TARGET'".into()),
    }
}

fn restore(
    snapshot: &str,
    target_id: &str,
    name: &str,
    revision: &str,
    confirmation: &str,
) -> Res<()> {
    let (run, vm) = split_name(snapshot).ok_or("Invalid OCI recovery-point name")?;
    let site = Site::from_value(crate::site::get(KEY)?)?;
    let target = site.select(target_id, vm, name, revision, confirmation)?;
    let root = state_dir();
    private_dir(&root)?;
    let path = root.join(format!("{}.json", key(target, name)));
    let _lock = state_lock(&path)?;
    let _workspace_budget = state_lock(&root.join("staging"))?;
    let guard = crate::journal::job("oci-restore", Some(run))?;
    let result = (|| {
        let manifest = {
            let _gc = gc_lock(true)?;
            let repo = crate::store::open_default()?;
            let snap = repo
                .load_snapshot(snapshot)
                .map_err(|_| "The selected archived recovery point is unavailable")?;
            Source::check(&snap, snapshot, target.max_image_bytes)?.manifest
        };
        let expected = Progress::new(target_id, target, snapshot, &manifest, name);
        let mut progress = Progress::read(&path)?
            .unwrap_or_else(|| Progress::new(target_id, target, snapshot, &manifest, name));
        if !progress.matches(&expected) {
            return Err(
                "This OCI destination is bound to a different point or site configuration".into(),
            );
        }
        progress.write(&path)?;
        let result = restore_provider(
            &Provider { target, cli: &Cli },
            &mut progress,
            &path,
            &root,
            |dir| {
                let _gc = gc_lock(true)?;
                let repo: Repo = crate::store::open_default()?;
                let snap = repo
                    .load_snapshot(snapshot)
                    .map_err(|_| "The selected archived recovery point is unavailable")?;
                let source = Source::check(&snap, snapshot, target.max_image_bytes)?;
                if source.manifest != manifest {
                    return Err("The recovery point changed before local staging".into());
                }
                source.stage(&repo, &snap, dir, target.max_image_bytes)
            },
        );
        if let Err(error) = &result {
            progress.error = Some(error.clone());
            progress.write(&path)?;
        }
        result
    })();
    guard.end(result.is_ok(), result.as_ref().err().map(String::as_str));
    result
}

fn restore_provider(
    provider: &Provider<'_>,
    progress: &mut Progress,
    path: &Path,
    root: &Path,
    stage: impl FnOnce(&Path) -> Res<Staged>,
) -> Res<()> {
    if progress.verified_object {
        Workspace::clear(root, &progress.id)?;
    }
    provider.preflight()?;
    let mut image = provider.image(progress)?;
    let mut instance = provider.instance(progress)?;
    if (progress.image_id.is_some() && progress.image_id != image)
        || (progress.instance_id.is_some() && progress.instance_id != instance)
    {
        return Err("A recorded OCI resource is missing or has changed identity".into());
    }

    if !progress.verified_object {
        let work = Workspace::new(root, &progress.id)?;
        let existing = match progress.sha256 {
            Some(_) => provider.object(progress)?,
            None => None,
        };
        if existing.is_none() {
            let artifact = stage(&work.0)?;
            if progress
                .sha256
                .as_ref()
                .is_some_and(|previous| previous != &artifact.proof.sha256)
                || progress
                    .bytes
                    .is_some_and(|previous| previous != artifact.proof.size)
            {
                return Err("Restaged OCI artifact differs from the saved upload proof".into());
            }
            progress.sha256 = Some(artifact.proof.sha256);
            progress.bytes = Some(artifact.proof.size);
            progress.save(path, "upload-submitted")?;
            if let Err(error) = provider.upload(progress, &artifact.image)
                && provider.object(progress)?.is_none()
            {
                return Err(error);
            }
        }
        let etag = provider
            .object(progress)?
            .ok_or("OCI staging upload is absent")?;
        if crate::space::free_bytes(&work.0)? < progress.bytes.unwrap_or_default() {
            return Err("Not enough space for OCI staging readback".into());
        }
        provider.readback(progress, &etag, &work.0.join("readback.qcow2"))?;
        let current = provider
            .object(progress)?
            .ok_or("OCI object is missing after readback")?;
        if current != etag {
            return Err("OCI staging object changed during readback".into());
        }
        progress.etag = Some(etag);
        progress.verified_object = true;
        progress.save(path, "verified-object")?;
    }

    if image.is_none() {
        if progress.import_submitted {
            return Err("OCI image import was submitted but is not visible. Reconcile its provider outcome before creating a new restore.".into());
        }
        if provider.object(progress)?.as_deref() != progress.etag.as_deref() {
            return Err("OCI staging object no longer matches the verified upload".into());
        }
        progress.import_submitted = true;
        progress.save(path, "import-submitted")?;
        image = Some(provider.import(progress)?);
    }
    let image = image.as_deref().ok_or("OCI custom image is unavailable")?;
    progress.image_id = Some(image.into());
    progress.import_submitted = true;
    progress.save(path, "waiting-for-image")?;
    provider.image_ready(progress, image)?;
    progress.save(path, "verified-image")?;
    if instance.is_none() {
        if progress.launch_submitted {
            return Err("OCI instance launch was submitted but is not visible. Reconcile its provider outcome before creating a new restore.".into());
        }
        // Check that the approved private network has not changed while the image imported.
        provider.preflight()?;
        provider.check_shape(image)?;
        progress.launch_submitted = true;
        progress.save(path, "launch-submitted")?;
        instance = Some(provider.launch(progress, image)?);
    }
    let instance = instance
        .as_deref()
        .ok_or("OCI recovery instance is unavailable")?;
    progress.instance_id = Some(instance.into());
    progress.launch_submitted = true;
    progress.save(path, "waiting-for-instance")?;
    provider.instance_ready(progress, instance, image)?;
    progress.save(path, "verified-private-instance")?;
    if provider.target.remove_staging_object && !progress.removed_object {
        provider.remove_object(progress)?;
        progress.removed_object = true;
    }
    progress.save(path, "complete")?;
    println!(
        "OCI instance {instance} is running on the private recovery subnet. Guest and application checks are pending."
    );
    Ok(())
}
