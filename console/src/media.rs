//! Registered image and file sources and private recovery staging for the Console.

use crate::{
    act::{ActResult, Log, stream_redacted},
    browse::guest_path_ok,
    engine::split_snapshot,
    model::Inventory,
    openstack_volume::{self, Driver},
    paths::{BACKUP_DISK, DOWNLOADS, GROUP, RESTORE, adapter_engine},
    site, sys, validate,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{
    DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, chown, symlink,
};
use std::path::{Path, PathBuf};
use std::process::Command;

const SITE_KEY: &str = "console.media_sources";
const GIB: u64 = 1 << 30;
const BACKUP_RESERVE: u64 = GIB;
const DOWNLOAD_MAX: u64 = 256 << 20;
const DOWNLOAD_RESERVE: u64 = 4 * GIB;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Task {
    ImageBackup {
        source: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous: Option<String>,
    },
    ImageOnline {
        source: String,
    },
    CephfsBackup {
        source: String,
    },
    OpenstackBackup {
        source: String,
    },
    OpenstackStatus {
        source: String,
        point: String,
    },
    OpenstackRestore {
        source: String,
        point: String,
    },
    Restore {
        snapshot: String,
        file: String,
    },
    RestoreKvm {
        snapshot: String,
    },
    LsImage {
        source: String,
        path: String,
    },
    CpImage {
        source: String,
        path: String,
    },
}

#[derive(Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Kind {
    Qemu,
    Lvm,
    Rbd,
    LvmOnline,
    Cephfs,
    OfflineImage,
}

impl Kind {
    fn snapshot_prefix(self) -> Option<&'static str> {
        match self {
            Self::Qemu => Some("qemu"),
            Self::Lvm | Self::LvmOnline => Some("lvm"),
            Self::Rbd => Some("rbd"),
            Self::Cephfs => Some("cephfs"),
            Self::OfflineImage => None,
        }
    }

    fn operations(self) -> &'static [&'static str] {
        match self {
            Self::Qemu | Self::Lvm | Self::Rbd => &["image-backup"],
            Self::LvmOnline => &["image-online"],
            Self::Cephfs => &["cephfs-backup"],
            Self::OfflineImage => &["ls-image", "cp-image"],
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    kind: Kind,
    label: Option<String>,
    name: Option<String>,
    path: Option<String>,
    volume: Option<String>,
}

impl Source {
    fn name<'a>(&'a self, key: &'a str) -> &'a str {
        self.name.as_deref().unwrap_or(key)
    }

    fn slot(&self, key: &str) -> Option<String> {
        Some(format!(
            "{}-{}",
            self.kind.snapshot_prefix()?,
            self.name(key)
        ))
    }

    fn path(&self) -> Result<&str, String> {
        self.path
            .as_deref()
            .ok_or_else(|| "media source has no path".into())
    }

    fn validate(&self, key: &str) -> Result<(), String> {
        if !validate::name_ok(key, 64)
            || self.label.as_deref().is_some_and(|label| {
                label.trim().is_empty() || label.len() > 160 || label.chars().any(char::is_control)
            })
        {
            return Err("invalid media source key or label".into());
        }
        if let Some(slot) = self.slot(key)
            && (!validate::name_ok(&slot, 64) || !engine_name_ok(self.name(key)))
        {
            return Err(format!("invalid backup name for media source {key}"));
        }
        let valid = match self.kind {
            Kind::LvmOnline => {
                self.path.is_none()
                    && self.volume.as_deref().is_some_and(|value| {
                        value
                            .split_once('/')
                            .is_some_and(|(vg, lv)| engine_name_ok(vg) && engine_name_ok(lv))
                    })
            }
            _ => {
                self.volume.is_none()
                    && self.path.as_deref().is_some_and(|path| {
                        path != "/" && guest_path_ok(path) && Path::new(path).file_name().is_some()
                    })
            }
        };
        if valid {
            Ok(())
        } else {
            Err(format!("invalid path or volume for media source {key}"))
        }
    }
}

fn engine_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with(['.', '-'])
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

fn sources() -> Result<BTreeMap<String, Source>, String> {
    let value = match site::value(SITE_KEY) {
        Ok(value) => value,
        Err(error) if error.ends_with(&format!(" has no {SITE_KEY}")) => return Ok(BTreeMap::new()),
        Err(error) => return Err(error),
    };
    let sources: BTreeMap<String, Source> =
        serde_json::from_value(value).map_err(|_| format!("invalid {SITE_KEY} configuration"))?;
    for (key, value) in &sources {
        value.validate(key)?;
    }
    Ok(sources)
}

fn openstack_sources() -> Result<BTreeMap<String, openstack_volume::Source>, String> {
    let key = openstack_volume::SITE_KEY;
    match site::value(key) {
        Ok(value) => openstack_volume::registrations(value),
        Err(error) if error.ends_with(&format!(" has no {key}")) => Ok(BTreeMap::new()),
        Err(error) => Err(error),
    }
}

pub(crate) fn slot_reserved(slot: &str) -> Result<bool, String> {
    if slot.starts_with("openstack-") {
        return Ok(true);
    }
    if sources()?
        .iter()
        .any(|(k, v)| v.slot(k).as_deref() == Some(slot))
    {
        return Ok(true);
    }
    let entries = crate::paths::snapshot_dir()
        .map_err(|_| "Cannot verify the recovery point index. Mount the repository and retry.")?;
    for item in entries {
        let name = item.map_err(|e| e.to_string())?.file_name();
        if name.to_str().is_some_and(|s| {
            s.strip_suffix(".snap")
                .and_then(split_snapshot)
                .is_some_and(|(_, n)| n == slot)
        }) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn source(key: &str, operation: &str) -> Result<Source, String> {
    if !validate::name_ok(key, 64) {
        return Err("media source key is malformed".into());
    }
    sources()?
        .remove(key)
        .filter(|source| source.kind.operations().contains(&operation))
        .ok_or_else(|| format!("no registered media source {key} for {operation}"))
}

/// These name prefixes are assigned by the native media snapshot writers.
pub fn non_vm_snapshot(snapshot: &str) -> bool {
    split_snapshot(snapshot).is_some_and(|(_, slot)| {
        ["qemu-", "lvm-", "rbd-", "cephfs-", "zfs-", "openstack-"]
            .iter()
            .any(|prefix| slot.starts_with(prefix))
    })
}

fn snapshot_ok(snapshot: &str, inv: Option<&Inventory>) -> Result<(), String> {
    if !validate::snapshot_ok(snapshot) {
        return Err("snapshot name is malformed".into());
    }
    if inv.is_some_and(|inv| !inv.engine.snapshots.iter().any(|name| name == snapshot)) {
        return Err(format!("no engine snapshot {snapshot} in the store"));
    }
    Ok(())
}

pub fn menu(inv: &Inventory) -> Value {
    let (registered, error) = match sources() {
        Ok(registered) => (registered, None),
        Err(error) => (BTreeMap::new(), Some(error)),
    };
    let sources: Vec<_> = registered
        .iter()
        .map(|(id, source)| {
            let slot = source.slot(id);
            let previous: Vec<_> = if source.kind.operations().contains(&"image-backup") {
                inv.engine
                    .snapshots
                    .iter()
                    .rev()
                    .filter(|name| {
                        validate::snapshot_ok(name)
                            && split_snapshot(name).map(|(_, name)| name) == slot.as_deref()
                    })
                    .collect()
            } else {
                Vec::new()
            };
            json!({
                "id": id,
                "label": source.label.as_ref().unwrap_or(id),
                "kind": source.kind,
                "ops": source.kind.operations(),
                "previous": previous,
            })
        })
        .collect();
    let restore: Vec<_> = inv
        .engine
        .snapshots
        .iter()
        .rev()
        .filter(|name| validate::snapshot_ok(name))
        .collect();
    let restore_kvm: Vec<_> = restore
        .iter()
        .filter(|name| !non_vm_snapshot(name))
        .collect();
    let (openstack, openstack_error) = match openstack_sources() {
        Ok(sources) => {
            let rows: Vec<_> = sources.iter().map(|(id, source)| {
                let slot = source.slot(id);
                let points: Vec<_> = restore.iter().filter(|point| {
                    split_snapshot(point).is_some_and(|(_, name)| name == slot)
                }).collect();
                let provider = match source.driver {
                    Driver::RhosoRbd => "Red Hat OpenStack",
                    Driver::Virtuozzo => "Virtuozzo Infrastructure",
                    Driver::VirtuozzoNative => "Virtuozzo Infrastructure CBT",
                };
                json!({"id":id,"label":source.label.as_ref().unwrap_or(id),
                    "provider":provider,"managed":source.driver == Driver::Virtuozzo,"points":points})
            }).collect();
            (rows, None)
        }
        Err(error) => (Vec::new(), Some(error)),
    };
    json!({"sources": sources, "restore": restore, "restore_kvm": restore_kvm, "error": error,
        "openstack":openstack,"openstack_error":openstack_error})
}

enum Plan<'a> {
    Backup(Vec<String>),
    Openstack {
        registration: Box<openstack_volume::Source>,
        args: Vec<String>,
    },
    RestoreFile {
        snapshot: &'a str,
        file: &'a str,
    },
    RestoreKvm {
        snapshot: &'a str,
    },
    ReadImage {
        image: String,
        guest: &'a str,
        copy: bool,
    },
}

impl Task {
    pub fn summary(&self) -> String {
        match self {
            Self::ImageBackup { source, .. } => format!("back up image {source:?}"),
            Self::ImageOnline { source } => format!("back up live LVM volume {source:?}"),
            Self::CephfsBackup { source } => format!("back up CephFS source {source:?}"),
            Self::OpenstackBackup { source } => format!("back up OpenStack source {source:?}"),
            Self::OpenstackStatus { source, point } => {
                format!("check OpenStack point {point:?} for {source:?}")
            }
            Self::OpenstackRestore { source, point } => {
                format!("restore OpenStack point {point:?} for {source:?}")
            }
            Self::Restore { snapshot, file } => format!("stage {file:?} from {snapshot:?}"),
            Self::RestoreKvm { snapshot } => format!("stage {snapshot:?} for KVM"),
            Self::LsImage { source, path } => format!("list {path:?} in image {source:?}"),
            Self::CpImage { source, path } => format!("stage {path:?} from image {source:?}"),
        }
    }

    pub fn confirmation(&self) -> Option<String> {
        match self {
            Self::ImageOnline { source } => Some(source.clone()),
            Self::OpenstackRestore { source, .. } => Some(source.clone()),
            _ => None,
        }
    }

    pub fn validate(&self, inv: &Inventory) -> Result<(), String> {
        self.plan(Some(inv)).map(|_| ())
    }

    fn plan(&self, inv: Option<&Inventory>) -> Result<Plan<'_>, String> {
        match self {
            Self::ImageBackup {
                source: key,
                previous,
            } => {
                let registered = source(key, "image-backup")?;
                let kind = registered
                    .kind
                    .snapshot_prefix()
                    .ok_or("invalid image source")?;
                let mut args = vec![
                    "image-backup".into(),
                    kind.into(),
                    registered.name(key).into(),
                    registered.path()?.into(),
                ];
                if let Some(previous) = previous {
                    snapshot_ok(previous, inv)?;
                    if split_snapshot(previous).map(|(_, slot)| slot)
                        != registered.slot(key).as_deref()
                    {
                        return Err("previous snapshot belongs to another media source".into());
                    }
                    args.push(previous.clone());
                }
                Ok(Plan::Backup(args))
            }
            Self::ImageOnline { source: key } => {
                let registered = source(key, "image-online")?;
                let volume = registered
                    .volume
                    .as_deref()
                    .ok_or("media source has no volume")?;
                Ok(Plan::Backup(vec![
                    "image-online".into(),
                    registered.name(key).into(),
                    volume.into(),
                ]))
            }
            Self::CephfsBackup { source: key } => {
                let registered = source(key, "cephfs-backup")?;
                Ok(Plan::Backup(vec![
                    "cephfs-backup".into(),
                    registered.name(key).into(),
                    registered.path()?.into(),
                ]))
            }
            Self::OpenstackBackup { source } => Self::openstack_plan(source, "backup", None, inv),
            Self::OpenstackStatus { source, point } => {
                Self::openstack_plan(source, "status", Some(point), inv)
            }
            Self::OpenstackRestore { source, point } => {
                Self::openstack_plan(source, "restore", Some(point), inv)
            }
            Self::Restore { snapshot, file } => {
                snapshot_ok(snapshot, inv)?;
                if file.is_empty() || file.starts_with("--") || !guest_path_ok(&format!("/{file}"))
                {
                    return Err("snapshot file must be a plain relative path".into());
                }
                Ok(Plan::RestoreFile { snapshot, file })
            }
            Self::RestoreKvm { snapshot } => {
                snapshot_ok(snapshot, inv)?;
                if non_vm_snapshot(snapshot) {
                    return Err("KVM recovery requires a VM snapshot".into());
                }
                Ok(Plan::RestoreKvm { snapshot })
            }
            Self::LsImage { source: key, path } | Self::CpImage { source: key, path } => {
                let copy = matches!(self, Self::CpImage { .. });
                if !guest_path_ok(path) || (copy && path == "/") {
                    return Err(
                        "guest path must be a plain absolute path to the requested entry".into(),
                    );
                }
                let operation = if copy { "cp-image" } else { "ls-image" };
                let registered = source(key, operation)?;
                Ok(Plan::ReadImage {
                    image: registered.path()?.into(),
                    guest: path,
                    copy,
                })
            }
        }
    }

    fn openstack_plan<'a>(
        source: &str,
        operation: &str,
        point: Option<&str>,
        inv: Option<&Inventory>,
    ) -> Result<Plan<'a>, String> {
        let registered = openstack_sources()?
            .remove(source)
            .ok_or("No matching OpenStack registration.")?;
        let mut args = vec!["openstack-volume".into(), operation.into(), source.into()];
        if let Some(point) = point {
            match registered.driver {
                Driver::RhosoRbd | Driver::VirtuozzoNative => {
                    snapshot_ok(point, inv)?;
                    if !split_snapshot(point)
                        .is_some_and(|(_, slot)| slot == registered.slot(source))
                    {
                        return Err("Recovery point belongs to a different registration.".into());
                    }
                }
                Driver::Virtuozzo if !openstack_volume::uuid(point) => {
                    return Err("Enter the exact provider backup UUID.".into());
                }
                Driver::Virtuozzo => {}
            }
            args.push(point.into());
        }
        Ok(Plan::Openstack {
            registration: Box::new(registered),
            args,
        })
    }

    pub fn execute(&self, id: &str, log: &mut Log, res: &mut ActResult) -> Result<String, String> {
        let plan = self.plan(None)?;
        let secrets = sys::cred_values()?;
        let mut run = |command: &mut Command| stream_redacted(command, log, &secrets);
        match plan {
            Plan::Backup(args) => {
                run(sys::cmd(adapter_engine())?.args(args))?;
                Ok(format!("{} finished", self.summary()))
            }
            Plan::Openstack { registration, args } => {
                let mut command = sys::cmd(adapter_engine())?;
                for key in registration.credential_keys() {
                    let value = std::env::var_os(&key)
                        .filter(|v| !v.is_empty())
                        .ok_or("OpenStack application credentials are unavailable.")?;
                    command.env(key, value);
                }
                run(command.args(args))?;
                Ok(
                    "OpenStack operation finished. See the action log for the provider receipt."
                        .into(),
                )
            }
            Plan::RestoreFile { snapshot, file } => {
                let name = basename(file)?;
                let stage = Stage::create(id, false)?;
                let mut command = limited_file_command(stage.limit)?;
                let pending = stage.work.join(".working-file");
                let result = run(command.args(["restore", snapshot, file]).arg(&pending));
                let result = result.and_then(|()| stage.publish_file(&pending, &name));
                let _ = fs::remove_file(&pending);
                if result.is_err() {
                    stage.remove_if_empty();
                }
                let dest = result?;
                Ok(report_file(id, &dest, res))
            }
            Plan::RestoreKvm { snapshot } => {
                let mut command = sys::cmd(adapter_engine())?;
                let stage = Stage::create(id, true)?;
                let result = run(command.args(["restore-kvm", snapshot]).arg(&stage.work));
                report_kvm(id, &stage.work, result, res)
            }
            Plan::ReadImage { image, guest, copy } => {
                let image = Path::new(&image);
                if !fs::metadata(image).is_ok_and(|meta| meta.is_file()) {
                    return Err(
                        "registered offline image is unavailable or not a regular file".into(),
                    );
                }
                let stage = Stage::create(id, false)?;
                let link = stage.work.join("image");
                let pending = stage.work.join(".working-files");
                let copied = (|| {
                    // The action-specific guestmount key preserves relative VMDK extents.
                    symlink(
                        image.parent().ok_or("image must have a parent folder")?,
                        &link,
                    )
                    .map_err(|error| format!("cannot isolate offline image mount: {error}"))?;
                    let image = link.join(basename(image)?);
                    if copy {
                        run(limited_file_command(stage.limit)?
                            .arg("cp-image")
                            .arg(image)
                            .arg(guest)
                            .arg(&pending))?;
                        Ok(Some(basename(guest)?))
                    } else {
                        run(sys::cmd(adapter_engine())?
                            .arg("ls-image")
                            .arg(image)
                            .arg(guest))?;
                        Ok(None)
                    }
                })();
                let removed = fs::remove_file(&link);
                let result = copied.and_then(|name| {
                    removed.map_err(|error| format!("remove offline image alias: {error}"))?;
                    if let Some(name) = name {
                        let dest = stage.publish_file(&pending.join(&name), &name)?;
                        Ok(report_file(id, &dest, res))
                    } else {
                        Ok("image directory listed in the action log".into())
                    }
                });
                if !copy || result.is_err() {
                    if let Ok(file) = basename(guest) {
                        let _ = fs::remove_file(pending.join(file));
                    }
                    stage.remove_if_empty();
                }
                result
            }
        }
    }
}

fn basename(path: impl AsRef<Path>) -> Result<PathBuf, String> {
    path.as_ref()
        .file_name()
        .map(PathBuf::from)
        .ok_or_else(|| "expected a file name".into())
}

fn finish_file(stage: &Path, pending: &Path, name: &Path) -> Result<(), String> {
    if !fs::symlink_metadata(pending).is_ok_and(|metadata| metadata.is_file()) {
        return Err("engine did not stage a regular file".into());
    }
    fs::File::open(pending)
        .and_then(|file| {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            file.sync_all()
        })
        .map_err(|error| format!("sync recovered file: {error}"))?;
    let directory = stage.join("files");
    fs::create_dir(&directory)
        .map_err(|error| format!("create recovery output folder: {error}"))?;
    rename_new(pending, &directory.join(name))
        .map_err(|error| format!("prepare recovered file for publication: {error}"))
}

struct Stage {
    _lock: File,
    work: PathBuf,
    final_path: PathBuf,
    limit: u64,
}

impl Stage {
    fn create(id: &str, direct: bool) -> Result<Self, String> {
        if !validate::id_ok(id) {
            return Err("recovery action ID is malformed".into());
        }
        let root = Path::new(RESTORE);
        check_stage_root(root)?;
        let mountinfo = fs::read_to_string("/proc/self/mountinfo")
            .map_err(|error| format!("cannot verify the backup disk mount: {error}"))?;
        let dev = |path| {
            fs::metadata(path)
                .map(|meta| meta.dev())
                .map_err(|error| error.to_string())
        };
        let backup_device = dev(BACKUP_DISK)?;
        if !backup_disk_mounted(&mountinfo, backup_device, dev("/")?, dev(RESTORE)?) {
            return Err("backup disk must be mounted before staging recovery".into());
        }
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(root.join(".media.lock"))
            .map_err(|error| format!("open media recovery lock: {error}"))?;
        if !lock
            .metadata()
            .is_ok_and(|metadata| metadata.dev() == backup_device)
        {
            return Err("backup disk changed while preparing recovery staging".into());
        }
        lock.try_lock()
            .map_err(|error| format!("acquire media recovery lock: {error}"))?;
        let (_, free) = sys::df(RESTORE).ok_or("cannot read free space on the backup disk")?;
        let limit = staging_limit(free)?;
        let final_path = root.join(id);
        let work = if direct {
            final_path.clone()
        } else {
            root.join(format!("engine-{id}"))
        };
        DirBuilder::new()
            .mode(0o700)
            .create(&work)
            .map_err(|error| format!("create recovery staging folder: {error}"))?;
        Ok(Self {
            _lock: lock,
            work,
            final_path,
            limit,
        })
    }

    fn publish_file(&self, pending: &Path, name: &Path) -> Result<PathBuf, String> {
        finish_file(&self.work, pending, name)?;
        if let Some(parent) = pending.parent().filter(|path| *path != self.work.as_path()) {
            fs::remove_dir(parent)
                .map_err(|error| format!("remove recovery work folder: {error}"))?;
        }
        publish_stage(&self.work, &self.final_path, name)
    }

    fn remove_if_empty(&self) {
        let _ = fs::remove_dir(self.work.join(".working-files"));
        let _ = fs::remove_dir(self.work.join("files"));
        let _ = fs::remove_dir(&self.work);
    }
}

fn backup_disk_mounted(mountinfo: &str, backup: u64, root: u64, staging: u64) -> bool {
    backup == staging && backup != root && crate::engine::is_mount_point(mountinfo, BACKUP_DISK)
}

fn staging_limit(free: u64) -> Result<u64, String> {
    let limit = free.saturating_sub(BACKUP_RESERVE);
    if limit == 0 {
        Err(format!(
            "backup disk has {free} bytes free; staging needs a 1 GiB reserve"
        ))
    } else {
        Ok(limit)
    }
}

fn limited_file_command(limit: u64) -> Result<Command, String> {
    // Let the engine handle EFBIG and release its mounts when the file reaches the limit.
    let mut command = sys::cmd("/usr/bin/prlimit")?;
    command.arg(format!("--fsize={limit}")).args([
        "--",
        "/bin/sh",
        "-c",
        r#"trap '' XFSZ; exec "$@""#,
        "airgap-media",
        adapter_engine(),
    ]);
    Ok(command)
}

pub(crate) fn check_stage_root(root: &Path) -> Result<(), String> {
    let metadata =
        fs::symlink_metadata(root).map_err(|error| format!("recovery staging: {error}"))?;
    if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o077 != 0 {
        return Err("recovery staging root must be a private root-owned directory".into());
    }
    for parent in root.ancestors().skip(1) {
        let metadata = fs::symlink_metadata(parent)
            .map_err(|error| format!("recovery staging parent: {error}"))?;
        if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            return Err("recovery staging parents must be root-owned directories".into());
        }
    }
    Ok(())
}

fn publish_stage(work: &Path, final_path: &Path, name: &Path) -> Result<PathBuf, String> {
    rename_new(work, final_path).map_err(|error| {
        format!(
            "publish recovery stage: {error}; completed file kept in {}",
            work.display()
        )
    })?;
    Ok(final_path.join("files").join(name))
}

fn report_kvm(
    id: &str,
    stage: &Path,
    result: Result<(), String>,
    res: &mut ActResult,
) -> Result<String, String> {
    if let Err(error) = result {
        if fs::remove_dir(stage).is_err() {
            res.stage = Some(id.to_string());
            return Err(format!(
                "{error}; recovery work kept in {}",
                stage.display()
            ));
        }
        return Err(error);
    }
    res.stage = Some(id.to_string());
    Ok(format!("KVM recovery staged under {}", stage.display()))
}

fn report_file(id: &str, path: &Path, res: &mut ActResult) -> String {
    res.stage = Some(id.to_string());
    let message = format!("restored to {}", path.display());
    match offer_download(id, path) {
        Ok((file, name)) => {
            res.download = Some(file);
            res.download_name = Some(name);
            message
        }
        Err(reason) => format!("{message}; download skipped: {reason}"),
    }
}

fn download_limit(size: u64, total: u64, free: u64) -> Result<u64, String> {
    if size > DOWNLOAD_MAX {
        return Err(format!(
            "file exceeds the {} MiB download limit",
            DOWNLOAD_MAX >> 20
        ));
    }
    let reserve = DOWNLOAD_RESERVE.max(total / 10);
    if free < size || free - size < reserve {
        return Err("download storage free-space reserve would be crossed".into());
    }
    Ok(size)
}

fn offer_download(id: &str, path: &Path) -> Result<(String, String), String> {
    let input = File::open(path).map_err(|error| error.to_string())?;
    let size = input.metadata().map_err(|error| error.to_string())?.len();
    let (total, free) = sys::df(DOWNLOADS).ok_or("cannot read free space on download storage")?;
    let limit = download_limit(size, total, free)?;
    let group = sys::gid_of(GROUP).ok_or("download group is unavailable")?;
    let filename = format!("{id}.file");
    let dir = Path::new(DOWNLOADS);
    write_download(
        input,
        limit,
        &dir.join(format!(".{id}.pending")),
        &dir.join(&filename),
        group,
    )
    .map_err(|error| format!("could not prepare the file for download: {error}"))?;
    Ok((filename, basename(path)?.to_string_lossy().into_owned()))
}

fn write_download(
    input: impl Read,
    size: u64,
    pending: &Path,
    output: &Path,
    group: u32,
) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(pending)?;
    let written = (|| {
        let mut limited = input.take(size);
        let copied = io::copy(&mut limited, &mut file)?;
        if copied != size || limited.into_inner().read(&mut [0])? != 0 {
            return Err(io::Error::other(
                "staged file size changed during download preparation",
            ));
        }
        chown(pending, None, Some(group))?;
        file.set_permissions(fs::Permissions::from_mode(0o640))?;
        file.sync_all()?;
        rename_new(pending, output)
    })();
    if written.is_err() {
        let _ = fs::remove_file(pending);
    }
    written
}

pub(crate) fn rename_new(source: &Path, target: &Path) -> io::Result<()> {
    let source = CString::new(source.as_os_str().as_bytes())?;
    let target = CString::new(target.as_os_str().as_bytes())?;
    // Both paths are valid for the call. musl has no renameat2 wrapper.
    let status = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            target.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SITE: &str = r#"{"console":{"media_sources":{
        "img":{"kind":"qemu","name":"store","path":"/srv/private/store.qcow2","label":"Store disk"},
        "rbd":{"kind":"rbd","path":"/dev/rbd9"},
        "thin":{"kind":"lvm","path":"/dev/main/archive"},
        "live":{"kind":"lvm-online","volume":"main/live"},
        "ceph":{"kind":"cephfs","path":"/srv/ceph/.snap/backup/archive"},
        "import":{"kind":"offline-image","path":"/srv/private/import.vmdk"}
    }}}"#;
    const VM: &str = "20261212-010100_ExampleVM";
    const QEMU: &str = "20261212-010100_qemu-store";
    const CEPH: &str = "20261212-010100_cephfs-ceph";

    fn inventory() -> Inventory {
        let mut inv = Inventory::default();
        inv.engine.listed = true;
        inv.engine.snapshots = [VM, CEPH, QEMU].map(str::to_string).to_vec();
        inv
    }

    fn request(value: Value) -> Task {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn openstack_operations_rebuild_fixed_dispatch_and_bind_existing_points() {
        let site = json!({"openstack_volumes":{
            "rhoso":{"label":"RHOSO demo","driver":"rhoso-rbd","project":"0123456789abcdef0123456789abcdef",
                "volume":"aaaaaaaa-1111-2222-3333-aaaaaaaaaaaa","keystone":"https://identity.example.test",
                "cinder":"https://volume.example.test","glance":"https://image.example.test","credential":"OS_RHOSO",
                "restore_type":"default","rbd":{"pool":"volumes","cluster":"cccccccc-1111-2222-3333-cccccccccccc",
                    "pool_id":4,"image_id":"a0b1c2"}},
            "vhi":{"label":"Virtuozzo demo","driver":"virtuozzo","project":"0123456789abcdef0123456789abcdef",
                "volume":"bbbbbbbb-1111-2222-3333-bbbbbbbbbbbb","keystone":"https://identity.example.test",
                "cinder":"https://volume.example.test","credential":"OS_VHI","restore_type":"default"}
        }});
        let _site = site::TestSite::new(Some(&site.to_string()));
        let mut inv = inventory();
        let slot = openstack_sources().unwrap()["rhoso"].slot("rhoso");
        let point = format!("20261212-010100_{slot}");
        inv.engine.snapshots.push(point.clone());
        let menu = menu(&inv);
        assert_eq!(menu["openstack"][0]["points"], json!([point]));
        assert_eq!(menu["openstack"][1]["managed"], true);
        assert!(!menu.to_string().contains("OS_VHI"));
        assert!(!menu.to_string().contains("example.test"));
        assert!(non_vm_snapshot(&point));
        assert!(
            !menu["restore_kvm"]
                .as_array()
                .unwrap()
                .contains(&json!(point))
        );
        for (task, expected) in [
            (
                request(json!({"op":"openstack-backup","source":"rhoso"})),
                vec!["openstack-volume", "backup", "rhoso"],
            ),
            (
                request(json!({"op":"openstack-restore","source":"rhoso","point":point})),
                vec!["openstack-volume", "restore", "rhoso", point.as_str()],
            ),
            (
                request(
                    json!({"op":"openstack-status","source":"vhi","point":"cccccccc-1111-2222-3333-cccccccccccc"}),
                ),
                vec![
                    "openstack-volume",
                    "status",
                    "vhi",
                    "cccccccc-1111-2222-3333-cccccccccccc",
                ],
            ),
        ] {
            let Plan::Openstack { args, .. } = task.plan(Some(&inv)).unwrap() else {
                panic!("Unexpected dispatcher");
            };
            assert_eq!(args, expected);
        }
        for bad in [
            json!({"op":"openstack-backup","source":"https://attacker.example.test"}),
            json!({"op":"openstack-restore","source":"rhoso","point":VM}),
            json!({"op":"openstack-restore","source":"rhoso","point":format!("20261213-010100_{slot}")}),
            json!({"op":"openstack-restore","source":"vhi","point":point}),
        ] {
            assert!(request(bad).validate(&inv).is_err());
        }
        assert!(
            serde_json::from_value::<Task>(json!({"op":"openstack-restore","source":"vhi",
            "point":"cccccccc-1111-2222-3333-cccccccccccc","target_volume":"overwrite"}))
            .is_err()
        );
    }

    #[test]
    fn registered_sources_dispatch_to_fixed_native_arguments() {
        let _site = site::TestSite::new(Some(SITE));
        let inv = inventory();
        for (task, expected) in [
            (
                json!({"op":"image-backup","source":"img","previous":QEMU}),
                vec![
                    "image-backup",
                    "qemu",
                    "store",
                    "/srv/private/store.qcow2",
                    QEMU,
                ],
            ),
            (
                json!({"op":"image-backup","source":"thin"}),
                vec!["image-backup", "lvm", "thin", "/dev/main/archive"],
            ),
            (
                json!({"op":"image-backup","source":"rbd"}),
                vec!["image-backup", "rbd", "rbd", "/dev/rbd9"],
            ),
            (
                json!({"op":"image-online","source":"live"}),
                vec!["image-online", "live", "main/live"],
            ),
            (
                json!({"op":"cephfs-backup","source":"ceph"}),
                vec!["cephfs-backup", "ceph", "/srv/ceph/.snap/backup/archive"],
            ),
        ] {
            let task = request(task);
            let Plan::Backup(args) = task.plan(Some(&inv)).unwrap() else {
                panic!("expected native backup");
            };
            assert_eq!(args, expected);
        }
        let live = request(json!({"op":"image-online","source":"live"}));
        assert_eq!(live.confirmation().as_deref(), Some("live"));
        for invalid in [
            json!({"op":"image-backup","source":"img","previous":VM}),
            json!({"op":"image-backup","source":"img","previous":"20261211-010100_qemu-store"}),
            json!({"op":"cephfs-backup","source":"img"}),
            json!({"op":"image-online","source":"other"}),
            json!({"op":"image-online","source":"/dev/main/live"}),
        ] {
            assert!(request(invalid).validate(&inv).is_err());
        }
        for invalid in [
            json!({"op":"image-backup","source":"img","path":"/dev/other"}),
            json!({"op":"restore","snapshot":VM,"file":"disk0.raw","dest":"/etc/other"}),
            json!({"op":"ls-image","source":"import","path":"/","keep":true}),
        ] {
            assert!(serde_json::from_value::<Task>(invalid).is_err());
        }
    }

    #[test]
    fn menu_and_restore_requests_use_current_exact_snapshot_names() {
        let _site = site::TestSite::new(Some(SITE));
        let inv = inventory();
        let options = menu(&inv);
        assert!(!options.to_string().contains("/srv/"));
        assert!(!options.to_string().contains("main/live"));
        assert_eq!(options["restore"], json!([QEMU, CEPH, VM]));
        assert_eq!(options["restore_kvm"], json!([VM]));
        let img = options["sources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "img")
            .unwrap();
        assert_eq!(img["label"], "Store disk");
        assert_eq!(img["previous"], json!([QEMU]));

        assert!(
            request(json!({"op":"restore","snapshot":CEPH,"file":"tree/report café.txt"}))
                .validate(&inv)
                .is_ok()
        );
        assert!(
            request(json!({"op":"restore-kvm","snapshot":VM}))
                .validate(&inv)
                .is_ok()
        );
        for snapshot in ["latest", "20261211-010100_ExampleVM", CEPH, QEMU] {
            assert!(
                request(json!({"op":"restore-kvm","snapshot":snapshot}))
                    .validate(&inv)
                    .is_err()
            );
        }
        for file in [
            "",
            "/",
            "/etc/hosts",
            "../hosts",
            "etc/../hosts",
            "etc//hosts",
            "--disk",
            "a\nb",
        ] {
            let task = request(json!({"op":"restore","snapshot":CEPH,"file":file}));
            assert!(task.validate(&inv).is_err(), "{file:?}");
            assert!(!task.summary().contains('\n'));
        }
    }

    #[test]
    fn offline_sources_accept_plain_guest_paths() {
        let _site = site::TestSite::new(Some(SITE));
        let inv = inventory();
        assert!(
            request(json!({"op":"ls-image","source":"import","path":"/"}))
                .validate(&inv)
                .is_ok()
        );
        assert!(
            request(json!({"op":"cp-image","source":"import","path":"/etc/hostname"}))
                .validate(&inv)
                .is_ok()
        );
        for (source, path) in [
            ("import", "/"),
            ("import", "/a/../b"),
            ("import", "etc/hosts"),
            ("img", "/etc/hosts"),
        ] {
            assert!(
                request(json!({"op":"cp-image","source":source,"path":path}))
                    .validate(&inv)
                    .is_err()
            );
        }
    }

    #[test]
    fn optional_source_configuration_does_not_block_restore_menu() {
        let _site = site::TestSite::new(Some("{}"));
        let options = menu(&inventory());
        assert_eq!(options["sources"], json!([]));
        assert_eq!(options["error"], Value::Null);
        assert_eq!(options["restore_kvm"], json!([VM]));
    }

    #[test]
    fn completed_recovery_is_published_once_and_symbolic_links_are_refused() {
        let tmp = crate::testdir::TempDir::new("media-stage");
        let stage = tmp.join("stage");
        fs::create_dir(&stage).unwrap();
        let first = tmp.join("first");
        let second = tmp.join("second");
        let link = tmp.join("link");
        fs::write(&first, b"first").unwrap();
        fs::write(&second, b"second").unwrap();
        symlink(&first, &link).unwrap();
        let name = Path::new("disk.raw");
        assert!(finish_file(&stage, &link, name).is_err());
        assert!(!stage.join("files").exists());
        finish_file(&stage, &first, name).unwrap();
        assert!(finish_file(&stage, &second, name).is_err());
        let published = tmp.join("20261212T010100-aaaaaa");
        fs::create_dir(&published).unwrap();
        assert!(publish_stage(&stage, &published, name).is_err());
        assert!(stage.join("files").join(name).is_file());
        assert!(!published.join("files").exists());
        fs::remove_dir(&published).unwrap();
        let output = publish_stage(&stage, &published, name).unwrap();
        assert_eq!(fs::metadata(&output).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::read(output).unwrap(), b"first");
        assert!(!stage.exists());
        assert!(check_stage_root(&link).is_err());
    }

    #[test]
    fn stage_admission_requires_the_backup_mount_and_keeps_a_space_reserve() {
        let mounted = "42 17 8:32 / /var/backups/vmimages rw - ext4 /dev/vdc rw\n";
        assert!(backup_disk_mounted(mounted, 32, 1, 32));
        assert!(!backup_disk_mounted("", 32, 1, 32));
        assert!(!backup_disk_mounted(mounted, 1, 1, 1));
        assert!(!backup_disk_mounted(mounted, 32, 1, 1));
        assert!(staging_limit(GIB).is_err());
        assert_eq!(staging_limit(3 * GIB).unwrap(), 2 * GIB);
    }

    #[test]
    fn kvm_conversion_failure_keeps_the_actual_stage() {
        let tmp = crate::testdir::TempDir::new("media-kvm");
        let id = "20261212T010100-aaaaaa";
        let stage = tmp.join(id);
        fs::create_dir(&stage).unwrap();
        let mut res = ActResult::default();
        assert!(report_kvm(id, &stage, Err("restore failed".into()), &mut res).is_err());
        assert!(!stage.exists());
        assert_eq!(res.stage, None);

        let failed = stage.join("example-kvm.failed");
        fs::create_dir(&stage).unwrap();
        fs::create_dir(&failed).unwrap();
        let error = report_kvm(id, &stage, Err("conversion failed".into()), &mut res).unwrap_err();
        assert!(error.contains(&stage.display().to_string()));
        assert!(failed.exists());
        assert_eq!(res.stage.as_deref(), Some(id));
        assert_eq!(res.download, None);
    }

    #[test]
    fn downloads_are_bounded_and_published_without_overwriting() {
        assert!(download_limit(DOWNLOAD_MAX + 1, 100 * GIB, 80 * GIB).is_err());
        assert!(download_limit(1024, 20 * GIB, DOWNLOAD_RESERVE).is_err());
        assert!(download_limit(1024, 100 * GIB, 8 * GIB).is_err());
        assert_eq!(download_limit(1024, 20 * GIB, 8 * GIB).unwrap(), 1024);

        let tmp = crate::testdir::TempDir::new("media-download");
        let pending = tmp.join(".pending");
        let final_path = tmp.join("example.file");
        let group = fs::metadata(pending.parent().unwrap()).unwrap().gid();
        assert!(write_download(&b"extra"[..], 1, &pending, &final_path, group).is_err());
        assert!(!pending.exists());
        assert!(!final_path.exists());
        write_download(&b"first"[..], 5, &pending, &final_path, group).unwrap();
        assert!(write_download(&b"other"[..], 5, &pending, &final_path, group).is_err());
        assert!(!pending.exists());
        assert_eq!(fs::read(&final_path).unwrap(), b"first");
        assert_eq!(fs::metadata(&final_path).unwrap().mode() & 0o777, 0o640);
    }
}
