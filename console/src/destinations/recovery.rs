//! Read only a completed cloud stage. The browser never supplies a repository or output path.
use super::{ENGINE_BIN, GROUP, Res, invoke, profile_id, sys, validate};
use crate::operation_lock::OperationLock;
use crate::{
    act::{self, ActResult},
    paths::{BACKUP_DISK, RESULTS},
    workspace::Workspace,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::Path,
};

const PAGE: u64 = 50;
const STORE_RESERVE: u64 = 15_000_000_000;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Archive {
    pub profile: String,
    pub name: String,
    pub provider: String,
    pub set: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Task {
    List {
        offset: u64,
    },
    Files {
        snapshot: String,
        offset: u64,
    },
    Verify {
        snapshot: String,
    },
    Restore {
        snapshot: String,
        index: u64,
        name: String,
        bytes: u64,
    },
}

fn confirmed(id: &str, result: ActResult) -> Res<Archive> {
    let invalid = "Only a verified cloud stage can be opened.";
    if !validate::id_ok(id)
        || result.id != id
        || result.stage.as_deref() != Some(id)
        || result.kind != "destination"
        || result.state != "ok"
        || result.refused
        || result.finished.is_none()
    {
        return Err(invalid.into());
    }
    if let Some(a) = result.archive {
        return (profile_id(&a.profile)
            && matches!(a.provider.as_str(), "b2" | "azure")
            && validate::name_ok(&a.set, 96))
        .then_some(a)
        .ok_or_else(|| invalid.into());
    }
    // Pre-descriptor releases wrote the complete verified set and path into the root receipt.
    let profile = result
        .summary
        .strip_prefix("stage archive set ")
        .filter(|p| profile_id(p))
        .ok_or(invalid)?;
    let set = result
        .message
        .strip_prefix("Verified archive set ")
        .and_then(|s| s.strip_suffix(&format!(" staged under {BACKUP_DISK}/restore/{id}.")))
        .filter(|s| validate::name_ok(s, 80))
        .ok_or(invalid)?;
    Ok(Archive {
        profile: profile.into(),
        name: format!("Archive {profile}"),
        provider: "legacy".into(),
        set: set.into(),
    })
}

pub fn receipt(id: &str) -> Res<Archive> {
    if !validate::id_ok(id) {
        return Err("Invalid stage ID.".into());
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(act::result_path(id))
        .map_err(|_| "The staging receipt is missing.")?;
    if !file
        .metadata()
        .is_ok_and(|m| m.is_file() && m.uid() == 0 && m.mode() & 0o022 == 0 && m.len() < 65536)
    {
        return Err("The staging receipt is not a private server result.".into());
    }
    confirmed(
        id,
        serde_json::from_reader(file).map_err(|_| "Invalid staging receipt.")?,
    )
}

fn directory(path: &Path) -> Res<File> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|_| "The recovery directory is missing or unavailable.")?;
    if !dir
        .metadata()
        .is_ok_and(|m| m.uid() == 0 && m.mode() & 0o022 == 0)
    {
        return Err("The recovery directory must be owned and controlled by root.".into());
    }
    Ok(dir)
}

pub fn stage_lock(id: &str, discard: bool) -> Res<OperationLock> {
    if !validate::id_ok(id) {
        return Err("Select an existing stage on the mounted backup disk.".into());
    }
    let restore = Workspace::ready()?.restore();
    let root = directory(&restore)?;
    let dir = OperationLock::of(directory(&restore.join(id))?);
    let lock = if discard {
        dir.try_lock()
    } else {
        dir.try_lock_shared()
    };
    lock.map_err(|_| "The staged copy is busy. Wait for the current operation to finish.")?;
    if !dir
        .metadata()
        .is_ok_and(|m| m.nlink() > 0 && root.metadata().is_ok_and(|r| r.dev() == m.dev()))
    {
        return Err("The selected copy is no longer on the backup disk.".into());
    }
    Ok(dir)
}

/// Downloads on the backup volume must never compete for free space on the OS disk.
fn download_dir(place: &Workspace) -> Res<OperationLock> {
    let path = &place.downloads();
    let gid = sys::gid_of(GROUP).ok_or("Missing console group.")?;
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => sys::ensure_dir(
            path.to_str().ok_or("Cannot prepare download directory.")?,
            0o750,
            0,
            Some(gid),
        )?,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err("Cannot prepare download directory.".into()),
    }
    let dir = OperationLock::of(directory(path)?);
    if !dir.metadata().is_ok_and(|m| {
        m.gid() == gid
            && m.mode() & 0o777 == 0o750
            && fs::metadata(&place.base).is_ok_and(|d| m.dev() == d.dev())
    }) {
        return Err(
            "The download directory must be private to the console on the backup volume.".into(),
        );
    }
    dir.try_lock()
        .map_err(|_| "A download is already being prepared on the backup disk.")?;
    Ok(dir)
}

fn valid_member(name: &str) -> bool {
    !name.is_empty() && name.len() <= 4096 && !name.contains('\0')
}

fn valid_point(name: &str) -> bool {
    crate::engine::split_snapshot(name).is_some_and(|(_, vm)| {
        vm.len() <= 64
            && !vm.starts_with(['.', '-'])
            && vm
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    })
}

fn validate_page(data: &Value, offset: u64, points: bool) -> Res<()> {
    let total = data["total"].as_u64().ok_or("Missing entry count.")?;
    let items = data[if points { "points" } else { "files" }]
        .as_array()
        .ok_or("Missing archive page.")?;
    if offset > total || items.len() as u64 != (total - offset).min(PAGE) {
        return Err("The archive listing changed. Reopen the point.".into());
    }
    for (i, row) in items.iter().enumerate() {
        let ok = if points {
            row["snapshot"].as_str().is_some_and(valid_point) && row["files"].is_u64()
        } else {
            row["index"].as_u64() == Some(offset + i as u64)
                && row["name"].as_str().is_some_and(valid_member)
        };
        if !ok || !row["bytes"].is_u64() {
            return Err("Invalid archive page entry.".into());
        }
    }
    Ok(())
}

fn page(stage: &str, snapshot: Option<&str>, offset: u64) -> Res<Value> {
    let offset_text = offset.to_string();
    let v = match snapshot {
        Some(s) => invoke(
            ENGINE_BIN,
            &["recovery", "files", stage, s, &offset_text],
            "archived member listing",
        )?,
        None => invoke(
            ENGINE_BIN,
            &["recovery", "list", stage, &offset_text],
            "archived point listing",
        )?,
    };
    validate_page(&v, offset, snapshot.is_none())?;
    Ok(v)
}

pub fn page_path(id: &str) -> String {
    format!("{RESULTS}/{id}.page")
}

fn save_page(id: &str, v: Value) -> Res<String> {
    let bytes = serde_json::to_vec(&v).map_err(|_| "Cannot encode this page.")?;
    sys::write_atomic(&page_path(id), &bytes, 0o640, sys::gid_of(GROUP))?;
    Ok(format!(
        "Read the staged archive listing ({} entries in total).",
        v["total"]
    ))
}

/// Only long-running actions appear in Storage activity. The browser can reopen
/// the receipt without retaining a member path or the potentially large listing.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Operation {
    pub stage: String,
    pub snapshot: String,
    pub member: Option<u64>,
}

impl Task {
    pub fn operation(&self, stage: &str) -> Option<Operation> {
        let (snapshot, member) = match self {
            Self::Verify { snapshot } => (snapshot, None),
            Self::Restore {
                snapshot, index, ..
            } => (snapshot, Some(*index)),
            _ => return None,
        };
        (validate::id_ok(stage) && valid_point(snapshot)).then(|| Operation {
            stage: stage.to_owned(),
            snapshot: snapshot.clone(),
            member,
        })
    }

    pub fn summary(&self, stage: &str) -> String {
        if let Some(op) = self.operation(stage) {
            let what = op
                .member
                .map_or_else(|| "verify".into(), |i| format!("restore member {i} from"));
            return format!("{what} {} in stage {stage}", op.snapshot);
        }
        let what = match self {
            Self::List { .. } => "list points",
            Self::Files { .. } => "browse files",
            Self::Verify { .. } => "verify point",
            Self::Restore { .. } => "restore file",
        };
        format!("{what} in stage {stage}")
    }
    fn shape(&self) -> bool {
        match self {
            Self::List { offset } => offset.is_multiple_of(PAGE),
            Self::Files { snapshot, offset } => {
                valid_point(snapshot) && offset.is_multiple_of(PAGE)
            }
            Self::Verify { snapshot } => valid_point(snapshot),
            Self::Restore { snapshot, name, .. } => valid_point(snapshot) && valid_member(name),
        }
    }
    pub fn validate(&self, stage: &str) -> Res<()> {
        if !self.shape() {
            return Err("Choose a valid staged point, page or member.".into());
        }
        receipt(stage).map(|_| ())
    }
    pub fn execute(&self, id: &str, stage: &str, result: &mut ActResult) -> Res<String> {
        let _held = stage_lock(stage, false)?;
        self.validate(stage)?;
        match self {
            Self::List { offset } => save_page(id, page(stage, None, *offset)?),
            Self::Files { snapshot, offset } => {
                save_page(id, page(stage, Some(snapshot), *offset)?)
            }
            Self::Verify { snapshot } => {
                let v = invoke(
                    ENGINE_BIN,
                    &["recovery", "verify", stage, snapshot],
                    "archive verification",
                )?;
                if v["verified"] != true
                    || v["snapshot"] != *snapshot
                    || !v["files"].is_u64()
                    || !v["bytes"].is_u64()
                {
                    return Err("The engine did not confirm this recovery point.".into());
                }
                Ok(format!(
                    "Verified {snapshot} in stage {stage} ({} files, {} bytes).",
                    v["files"], v["bytes"]
                ))
            }
            Self::Restore {
                snapshot,
                index,
                name,
                bytes,
            } => {
                let offset = index - index % PAGE;
                let files = page(stage, Some(snapshot), offset)?;
                let f = &files["files"][(index - offset) as usize];
                if f["index"] != *index || f["name"] != *name || f["bytes"] != *bytes {
                    return Err(
                        "This file does not match the selected member. Refresh the archive.".into(),
                    );
                }
                let place = Workspace::ready()?;
                let _writing = download_dir(&place)?;
                let folder = place.downloads().to_string_lossy().into_owned();
                let reserve = place.reserve()?.max(STORE_RESERVE);
                if !sys::df(&folder)
                    .is_some_and(|(_, free)| free.checked_sub(*bytes).is_some_and(|n| n >= reserve))
                {
                    return Err(format!(
                        "The backup disk needs space for the complete file with {} GB left free.",
                        reserve / 1_000_000_000
                    ));
                }
                let leaf = format!("{id}.archive");
                let dest = format!("{folder}/{leaf}");
                let v = invoke(
                    ENGINE_BIN,
                    &[
                        "recovery",
                        "restore",
                        stage,
                        snapshot,
                        &index.to_string(),
                        &dest,
                    ],
                    "archive restore",
                )?;
                if v["name"] != *name
                    || v["bytes"] != *bytes
                    || !fs::symlink_metadata(&dest).is_ok_and(|m| {
                        m.uid() == 0 && m.is_file() && m.len() == *bytes && m.nlink() == 1
                    })
                {
                    return Err("The restored file did not match the verified member.".into());
                }
                act::finish_download(&dest)?;
                result.download = Some(leaf);
                result.download_name = Some(
                    name.rsplit(['/', '\\'])
                        .next()
                        .unwrap_or("download")
                        .to_string(),
                );
                Ok(format!(
                    "Restored {bytes} bytes from {snapshot} in stage {stage}. Download within two hours."
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    const ID: &str = "20261117T030405-a1b2c3";
    const SNAP: &str = "20261117-010101_database";
    const PROFILE: &str = "0123456789abcdef";
    fn result() -> ActResult {
        ActResult {
            id: ID.into(),
            stage: Some(ID.into()),
            kind: "destination".into(),
            state: "ok".into(),
            summary: format!("stage archive set {PROFILE}"),
            message: format!(
                "Verified archive set ae-123 staged under {BACKUP_DISK}/restore/{ID}."
            ),
            finished: Some(12),
            ..Default::default()
        }
    }
    #[test]
    fn legacy_receipt_requires_an_exact_successful_stage() {
        let desc = confirmed(ID, result()).unwrap();
        assert_eq!(desc.set, "ae-123");
        assert_eq!(desc.profile, PROFILE);
        let mut typed = result();
        typed.archive = Some(Archive {
            provider: "b2".into(),
            ..desc
        });
        typed.message.clear();
        assert!(confirmed(ID, typed.clone()).is_ok());
        typed.refused = true;
        assert!(confirmed(ID, typed).is_err());
        for bad in [
            ActResult {
                message: format!(
                    "Verified archive set ae-123 staged under {BACKUP_DISK}/restore/other."
                ),
                ..result()
            },
            ActResult {
                summary: "stage archive set /tmp/foo".into(),
                ..result()
            },
            ActResult {
                state: "failed".into(),
                ..result()
            },
            ActResult {
                stage: None,
                ..result()
            },
            ActResult {
                finished: None,
                ..result()
            },
            ActResult {
                kind: "stage-vm".into(),
                ..result()
            },
        ] {
            assert!(confirmed(ID, bad).is_err());
        }
    }
    #[test]
    fn recovery_accepts_only_selections_and_pages() {
        for (name, ok) in [
            (SNAP, true),
            ("20261213-090000__data", true),
            ("20261213-090000_..", false),
            ("20261213-090000_a/b", false),
            ("x", false),
        ] {
            assert_eq!(
                Task::Verify {
                    snapshot: name.into()
                }
                .shape(),
                ok
            );
        }
        assert!(!Task::List { offset: 1 }.shape());
        assert!(Task::List { offset: 50 }.shape());
        assert!(serde_json::from_value::<Task>(json!({"op":"restore","snapshot":SNAP,"index":0,"name":"disk","bytes":1,"destination":"/tmp/z"})).is_err());
        assert!(
            serde_json::from_value::<Task>(json!({"op":"list","offset":0,"root":"/tmp/dir"}))
                .is_err()
        );
        assert!(Task::List { offset: 0 }.validate("../stage").is_err());
    }
    #[test]
    fn require_complete_pages_with_correct_member_indices() {
        for total in [0, 1, 49, 50, 51, 99, 100, 101, 130] {
            for offset in (0..=total).step_by(50) {
                let files: Vec<_> = (offset..(offset + 50).min(total))
                    .map(|i| json!({"name":format!("item-{i}"),"bytes":i+2,"index":i}))
                    .collect();
                let mut page = json!({"total":total,"files":files});
                assert!(validate_page(&page, offset, false).is_ok());
                if offset < total {
                    page["files"][0]["index"] = json!(offset + 1);
                    assert!(validate_page(&page, offset, false).is_err());
                }
            }
        }
        let mut page = json!({"total":1,"points":[{"snapshot":SNAP,"files":3,"bytes":4}]});
        assert!(validate_page(&page, 0, true).is_ok());
        page["total"] = json!(2);
        assert!(validate_page(&page, 0, true).is_err());
        assert!(validate_page(&page, u64::MAX, true).is_err());
    }
}
