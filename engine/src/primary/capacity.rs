//! Stage and validate capacity before changing the active topology.
use super::{
    active_id, checked_file, commit, confirm_selection, io_error, migrate, open_new, probe,
    quiescent, random_name, same_roots, source_roots, sync_dir, topology_locks,
};
use crate::{
    repository::{self, DEFAULT_ROOT, LOCAL_ID, Pinned, Purpose, Selection, capacity::Extent},
    store::{Repo, crypto},
    util::Res,
};
use serde_json::{Value, json};
use std::{
    fs::{self, DirBuilder},
    io::{ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

const DIRECTORY: &str = ".airgap-capacity";
pub(super) const MARKER: &str = ".airgap-volume";
const MAX_EXTENTS: usize = 16;
const GIB: u64 = 1 << 30;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Add,
    Pause,
    Resume,
    Consolidate,
}

impl Operation {
    fn parse(operation: &str, reserve: &str) -> Res<(Self, u32)> {
        let operation = match operation {
            "add" => Self::Add,
            "pause" => Self::Pause,
            "resume" => Self::Resume,
            "consolidate" => Self::Consolidate,
            _ => return Err("unknown repository capacity operation".into()),
        };
        if reserve.is_empty() || reserve.len() > 5 || !reserve.bytes().all(|b| b.is_ascii_digit()) {
            return Err("reserve must be a whole number of GiB".into());
        }
        let reserve = reserve.parse().map_err(|_| "invalid capacity reserve")?;
        if (operation == Self::Add && !(15..=65_536).contains(&reserve))
            || (operation != Self::Add && reserve != 0)
        {
            return Err(
                "add requires a 15 to 65536 GiB reserve; other capacity operations use 0".into(),
            );
        }
        Ok((operation, reserve))
    }

    fn set_enabled(self, selection: &mut Selection, id: &str) -> Res<()> {
        let extent = selection
            .extents
            .iter_mut()
            .find(|extent| extent.id == id)
            .ok_or("the selected capacity volume is not enrolled")?;
        let enabled = match self {
            Self::Pause => false,
            Self::Resume => true,
            _ => return Err("expected a change to a volume's write state".into()),
        };
        if extent.enabled == enabled {
            return Err("the selected capacity volume already has that write state".into());
        }
        extent.enabled = enabled;
        Ok(())
    }
}

pub(super) fn run(operation: &str, id: &str, expected: &str, reserve: &str) -> Res<Value> {
    let (operation, reserve_gib) = Operation::parse(operation, reserve)?;
    if id != LOCAL_ID && !super::is_hex(id, 64) {
        return Err("invalid capacity target identity".into());
    }
    if !super::is_hex(expected, 64) {
        return Err("invalid repository capacity revision".into());
    }
    let _locks = topology_locks()?;
    let previous = repository::selection()?;
    let roots = source_roots(previous.as_ref())?;
    let primary = roots.first().ok_or("the working primary is unavailable")?;
    let digest = repository::config_digest(&primary.io_path())?;
    check_revision(previous.as_ref(), &digest, expected)?;
    quiescent()?;
    if operation == Operation::Consolidate {
        if id != active_id(previous.as_ref()) || roots.len() < 2 {
            return Err("consolidate requires a pool and its current working primary".into());
        }
        let mut receipt = migrate(previous.as_ref(), id, true)?;
        receipt
            .as_object_mut()
            .expect("migration receipt is an object")
            .remove("path");
        return Ok(receipt);
    }

    super::source_files(&roots)?;
    let key = crypto::load_key(Path::new(crate::paths::STORE_KEY))?;
    let live = source_roots(previous.as_ref())?;
    same_roots(&roots, &live)?;
    let config = Repo::open_pinned(live, &key)?.cfg;
    let mut selection = previous.clone().unwrap_or_else(|| implicit(&digest));
    let prepared = if operation == Operation::Add {
        if id == selection.id || selection.extents.iter().any(|extent| extent.id == id) {
            return Err(
                "the selected capacity volume is already part of the working repository".into(),
            );
        }
        if selection.extents.len() >= MAX_EXTENTS {
            return Err("the working repository already has 16 additional volumes".into());
        }
        let mount = repository::find_for(id, Purpose::Setup)?.pin_mount()?;
        distinct_device(&roots, &mount)?;
        let free = probe(&mount)?;
        require_pack(free, reserve_gib, config.pack_target)?;
        let extent = Extent {
            id: id.into(),
            generation: random_name(),
            enabled: true,
            reserve_gib,
        };
        let prepared = prepare_extent(&mount, &extent, &digest)?;
        selection.extents.push(extent);
        Some(prepared)
    } else {
        operation.set_enabled(&mut selection, id)?;
        None
    };
    selection.version = 2;
    selection.config_digest = digest.clone();

    confirm_selection(previous.as_ref())?;
    let checked = repository::capacity::pins(Some(&selection))?;
    let (existing, additional) = checked
        .split_at_checked(roots.len())
        .ok_or("the confirmed repository lost a working volume")?;
    same_roots(&roots, existing)?;
    if let Some(prepared) = &prepared {
        same_roots(std::slice::from_ref(prepared), additional)?;
        require_pack(
            crate::space::free_bytes(&prepared.io_path())?,
            reserve_gib,
            config.pack_target,
        )?;
    } else if !additional.is_empty() {
        return Err("the confirmed repository volume list changed unexpectedly".into());
    }
    commit(&selection)?;
    Ok(json!({"ok":true,"verified":true,"current":selection.id,
        "revision":repository::capacity::revision(Some(&selection), &digest)}))
}

fn check_revision(selection: Option<&Selection>, digest: &str, expected: &str) -> Res<()> {
    if repository::capacity::revision(selection, digest) != expected {
        return Err("the working repository capacity changed since this request was made".into());
    }
    Ok(())
}

fn implicit(digest: &str) -> Selection {
    Selection {
        version: 2,
        id: LOCAL_ID.into(),
        generation: String::new(),
        config_digest: digest.into(),
        location: PathBuf::from(DEFAULT_ROOT),
        extents: vec![],
    }
}

fn distinct_device(roots: &[Pinned], mount: &Pinned) -> Res<()> {
    let candidate = fs::metadata(mount.io_path()).map_err(io_error)?;
    for root in roots {
        if fs::metadata(root.io_path()).map_err(io_error)?.dev() == candidate.dev() {
            return Err("capacity requires a filesystem distinct from each working volume".into());
        }
    }
    Ok(())
}

fn require_pack(free: u64, reserve_gib: u32, pack: u64) -> Res<()> {
    let reserve = u64::from(reserve_gib) * GIB;
    if pack == 0 || pack.checked_add(reserve).is_none() {
        return Err("the working repository pack size is invalid".into());
    }
    crate::space::require("capacity volume", free, pack, reserve)
}

fn public_directory(parent: &Pinned, name: &str) -> Res<Pinned> {
    DirBuilder::new()
        .mode(0o755)
        .create(parent.io_path().join(name))
        .map_err(io_error)?;
    let directory = parent.directory(name)?;
    // Override the umask on the pinned directory so the Console can read its public marker.
    fs::File::open(directory.io_path())
        .and_then(|file| file.set_permissions(fs::Permissions::from_mode(0o755)))
        .map_err(io_error)?;
    Ok(directory)
}

fn prepare_extent(mount: &Pinned, extent: &Extent, digest: &str) -> Res<Pinned> {
    let base_path = mount.io_path().join(DIRECTORY);
    let base = match fs::symlink_metadata(&base_path) {
        Ok(metadata) if metadata.is_dir() => mount.directory(DIRECTORY)?,
        Ok(_) => return Err("the dedicated capacity directory is unsafe".into()),
        Err(e) if e.kind() == ErrorKind::NotFound => public_directory(mount, DIRECTORY)?,
        Err(e) => return Err(e.to_string()),
    };
    let metadata = fs::metadata(base.io_path()).map_err(io_error)?;
    let mode = metadata.mode();
    let console_can_read =
        mode & 0o005 == 0o005 || (mode & 0o050 == 0o050 && super::airgap_gid()? == metadata.gid());
    if mode & 0o022 != 0 || !console_can_read {
        return Err("the dedicated capacity directory must allow Console read access without group or public writes".into());
    }
    let generation = public_directory(&base, &extent.generation)?;
    let path = generation.io_path();
    for child in ["tmp", "packs"] {
        let pinned = public_directory(&generation, child)?;
        sync_dir(&pinned.io_path())?;
    }
    let expected = extent.marker(digest);
    let marker_path = path.join(MARKER);
    let mut marker = open_new(&marker_path)?;
    marker
        .set_permissions(fs::Permissions::from_mode(0o644))
        .map_err(io_error)?;
    marker
        .write_all(expected.as_bytes())
        .and_then(|()| marker.sync_all())
        .map_err(io_error)?;
    let mut readback = Vec::new();
    checked_file(&marker_path)?
        .take(expected.len() as u64 + 1)
        .read_to_end(&mut readback)
        .map_err(io_error)?;
    if readback != expected.as_bytes() {
        return Err("the capacity volume marker did not match its written identity".into());
    }
    sync_dir(&path)?;
    sync_dir(&base.io_path())?;
    sync_dir(&mount.io_path())?;
    Ok(generation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;

    fn extent() -> Extent {
        Extent {
            id: "a".repeat(64),
            generation: "b".repeat(32),
            enabled: true,
            reserve_gib: 15,
        }
    }

    #[test]
    fn topology_review_expires_after_pause_and_resume_keeps_the_extent() {
        let digest = "c".repeat(64);
        let extent = extent();
        let mut selection = implicit(&digest);
        selection.extents.push(extent.clone());
        let reviewed = repository::capacity::revision(Some(&selection), &digest);
        check_revision(Some(&selection), &digest, &reviewed).unwrap();
        Operation::Pause
            .set_enabled(&mut selection, &extent.id)
            .unwrap();
        assert!(check_revision(Some(&selection), &digest, &reviewed).is_err());
        assert!(
            Operation::Pause
                .set_enabled(&mut selection, &extent.id)
                .is_err()
        );
        assert!(!selection.extents[0].enabled);
        assert_eq!(selection.extents[0].generation, extent.generation);
        assert_eq!(selection.extents[0].reserve_gib, extent.reserve_gib);
        Operation::Resume
            .set_enabled(&mut selection, &extent.id)
            .unwrap();
        assert!(selection.extents[0].enabled);
        assert!(
            Operation::Resume
                .set_enabled(&mut selection, "unrecognized")
                .is_err()
        );
    }

    #[test]
    fn capacity_command_round_trips_all_supported_operations() {
        for (name, action, arg, expected) in [
            ("add", Operation::Add, "15", 15),
            ("add", Operation::Add, "65536", 65_536),
            ("pause", Operation::Pause, "0", 0),
            ("resume", Operation::Resume, "0", 0),
            ("consolidate", Operation::Consolidate, "0", 0),
        ] {
            let (parsed, reserve) = Operation::parse(name, arg).unwrap();
            assert!(parsed == action);
            assert_eq!(reserve, expected);
        }
        for arg in ["", "000015", "+15", "15.0", "-1", " 15"] {
            assert!(matches!(Operation::parse("add", arg), Err(e) if e.contains("whole number")));
        }
        assert!(Operation::parse("replace", "0").is_err());
        assert!(require_pack(u64::MAX, 15, u64::MAX).is_err());
    }

    #[test]
    fn reserve_must_leave_one_complete_pack() {
        let pack = 256 * 1024 * 1024;
        assert!(require_pack(15 * GIB + pack, 15, pack).is_ok());
        assert!(require_pack(15 * GIB + pack - 1, 15, pack).is_err());
        assert!(require_pack(u64::MAX, 15, 0).is_err());
        assert!(require_pack(u64::MAX, 65_536, pack).is_ok());
        for (op, bytes) in [
            ("add", "14"),
            ("add", "65537"),
            ("resume", "15"),
            ("consolidate", "1"),
            ("pause", "+0"),
        ] {
            assert!(Operation::parse(op, bytes).is_err());
        }
    }

    #[test]
    fn enrollment_stages_a_public_marker_and_never_reuses_a_generation() {
        let mount = TempDir::new("capacity-enrollment");
        let pin = repository::pin_test(&mount).unwrap();
        let extent = extent();
        let digest = "c".repeat(64);
        assert!(distinct_device(std::slice::from_ref(&pin), &pin).is_err());
        let staged = prepare_extent(&pin, &extent, &digest).unwrap();
        let generation = staged.io_path();
        assert!(generation.join("packs").is_dir());
        assert!(generation.join("tmp").is_dir());
        let marker = fs::read(generation.join(MARKER)).unwrap();
        assert_eq!(marker, extent.marker(&digest).as_bytes());
        assert_eq!(
            fs::metadata(generation.join(MARKER)).unwrap().mode() & 0o777,
            0o644
        );
        assert_eq!(fs::metadata(&generation).unwrap().mode() & 0o777, 0o755);
        assert!(prepare_extent(&pin, &extent, &digest).is_err());
        assert_eq!(fs::read(generation.join(MARKER)).unwrap(), marker);
    }

    #[test]
    fn enrollment_refuses_a_redirected_capacity_directory() {
        let scratch = TempDir::new("capacity-alias");
        let mount = scratch.join("mount");
        let other = scratch.join("other");
        fs::create_dir(&mount).unwrap();
        fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(&other, mount.join(DIRECTORY)).unwrap();
        let pin = repository::pin_test(&mount).unwrap();
        assert!(prepare_extent(&pin, &extent(), &"c".repeat(64)).is_err());
        assert_eq!(fs::read_dir(other).unwrap().count(), 0);
    }
}
