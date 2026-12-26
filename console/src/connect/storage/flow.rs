//! What using a disk and using a share have in common: the name is checked before the storage
//! changes, the first destination gets the working store, and the registry learns of it last.

use super::{
    Res,
    host::{Host, Server},
    mount::{self, Kind, Lock, Mount},
    store,
};
use crate::{
    connect::{
        Context, Outcome, Remove,
        registry::{self, Entry, MountSource},
    },
    repository,
};
use serde_json::json;
use std::path::Path;

/// Restores and downloads are prepared beside the working store: `workspace`.
const OPEN_RESTORES: &str = "The backups on it are encrypted. Files that you restore or download are prepared there first, in its folders restore and airgap-downloads, and are not encrypted.";
/// The server behind a share decides who reaches those files, and nothing here can check it.
const OPEN_SMB: &str = "Whoever may write to this share can also change them there. Let only the account that Airgap uses write to it.";
const OPEN_NFS: &str = "Another server that may use this share as root can also change them there. Allow only this server to use it.";

/// What a person has to know before Airgap works from a share, at its setup or later.
pub(crate) fn disclosure(kind: Kind) -> Option<String> {
    let others = match kind {
        Kind::Ext4 | Kind::Xfs => return None,
        Kind::Smb => OPEN_SMB,
        Kind::Nfs => OPEN_NFS,
    };
    Some(format!("{OPEN_RESTORES} {others}"))
}

pub(crate) struct Setup {
    pub host: Server,
    pub lock: Lock,
    pub id: String,
    /// Destinations the registry already holds.
    pub registered: Vec<String>,
    revision: String,
}

impl Setup {
    /// Everything that could refuse the new entry at the end is checked here first.
    pub fn begin(revision: &str, name: &str) -> Res<Self> {
        let host = Server;
        let lock = mount::exclusive(&host)?;
        if let Some(earlier) = adopt(&host, &lock)? {
            return Err(format!(
                "{earlier} from an earlier try is ready and now in the list. Refresh the page and try again."
            ));
        }
        registry::check(
            revision,
            &Entry::Mount(registry::Mount {
                name: name.into(),
                path: repository::DESTINATIONS.into(),
                from: MountSource::Disk {
                    filesystem: String::new(),
                    uuid: String::new(),
                },
            }),
        )?;
        Ok(Self {
            host,
            lock,
            id: registry::new_destination_id(),
            registered: registered()?,
            revision: revision.into(),
        })
    }

    pub fn finish(self, ctx: &mut Context, mount: &Mount, warnings: &[String]) -> Res<Outcome> {
        let first = self.save(ctx, mount).map_err(|error| {
            match mount::recover(&self.host, &self.lock, &self.registered) {
                Ok(None) => error,
                Ok(Some(_)) => format!("{error} The storage itself is ready. Look at the disks of this server again to finish."),
                Err(undo) => format!("{error} {undo}"),
            }
        })?;
        // The registry has it now, so a record that stays only costs the next setup a look.
        if let Err(error) = mount::settle(&self.host, &self.id) {
            ctx.say(&error);
        }
        let mut warnings = warnings.to_vec();
        if first {
            warnings.extend(disclosure(mount.kind));
        }
        for warning in &warnings {
            ctx.say(warning);
        }
        let result = json!({"id": self.id, "name": mount.name, "path": mount.path,
            "kind": mount.kind, "working": first, "warnings": warnings});
        Ok(Outcome::new(
            format!("{} is ready for backups.", mount.name),
            result,
        ))
    }

    /// Returns whether this destination got the working store.
    fn save(&self, ctx: &mut Context, mount: &Mount) -> Res<bool> {
        let first = !store::exists()?;
        if first {
            ctx.say("Preparing it to hold backups.");
            store::create(&self.host, &mount.path, 0)?;
            ctx.say("A small test file was backed up there and restored again.");
        } else {
            store::check_new(&self.host, &mount.name, &mount.path)?;
        }
        registry::add(&self.revision, &self.id, Entry::Mount(entry(mount)?), &[])?;
        Ok(first)
    }
}

fn registered() -> Res<Vec<String>> {
    Ok(registry::read()?.mounts.into_keys().collect())
}

/// Undoes a setup that stopped halfway. One that already holds the working store is registered
/// instead, and its name returned.
pub(crate) fn adopt(host: &dyn Host, lock: &Lock) -> Res<Option<String>> {
    let Some(mount) = mount::recover(host, lock, &registered()?)? else {
        return Ok(None);
    };
    let revision = registry::read()?.revision;
    let mut entry = entry(&mount)?;
    if registry::check(&revision, &Entry::Mount(entry.clone())).is_err() {
        // Its name was given away meanwhile.
        entry.name = format!("Backups {}", mount.id.trim_start_matches("dst-"));
    }
    let name = entry.name.clone();
    registry::add(&revision, &mount.id, Entry::Mount(entry), &[])?;
    mount::settle(host, &mount.id)?;
    Ok(Some(name))
}

/// What the registry checks again at the end. By then the storage would already be unmounted.
fn removable(
    revision: &str,
    task: &Remove,
    name: &str,
    storage: Option<&str>,
    unused: impl Fn(&str) -> Res<()>,
) -> Res<()> {
    if revision != task.revision {
        return Err(
            "The systems or destinations changed meanwhile. Refresh the page and try again.".into(),
        );
    }
    if task.confirm != name {
        return Err(format!("Type {name} to confirm."));
    }
    std::iter::once(task.id.as_str())
        .chain(storage)
        .try_for_each(unused)
}

/// Unmounts a destination and forgets it. What is stored on it stays.
pub(crate) fn remove(ctx: &mut Context, task: &Remove, from: &registry::Mount) -> Res<Outcome> {
    let host = Server;
    let lock = mount::exclusive(&host)?;
    // Jobs name the working store by the storage it is on.
    let storage = repository::find_at(&from.path, repository::Purpose::ExistingPrimary)
        .ok()
        .map(|target| target.id);
    let unused = || {
        removable(
            &registry::read()?.revision,
            task,
            &from.name,
            storage.as_deref(),
            |id| crate::jobs::without_destination(id, || Ok(())),
        )
    };
    unused()?;
    mount::remove(&host, &lock, &known(&task.id, from)?, &unused)?;
    ctx.say("The storage is disconnected. Its files were not changed.");
    registry::remove(&task.revision, &task.id, &task.confirm)?;
    Ok(Outcome::new(
        format!("{} is removed. The backups on it stay there.", from.name),
        json!({"id": task.id}),
    ))
}

/// How the registry records a mount.
pub(super) fn entry(mount: &Mount) -> Res<registry::Mount> {
    let damaged = "The details of this destination are damaged.";
    let from = match mount.kind {
        Kind::Ext4 | Kind::Xfs => MountSource::Disk {
            filesystem: mount.kind.filesystem().into(),
            uuid: Path::new(&mount.source)
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or(damaged)?
                .into(),
        },
        Kind::Smb => {
            let (address, share) = mount
                .source
                .strip_prefix("//")
                .and_then(|rest| rest.split_once('/'))
                .ok_or(damaged)?;
            MountSource::Smb {
                address: address.into(),
                share: share.into(),
            }
        }
        Kind::Nfs => {
            let (address, export) = mount.source.split_once(':').ok_or(damaged)?;
            MountSource::Nfs {
                address: address.into(),
                export: export.into(),
            }
        }
    };
    Ok(registry::Mount {
        name: mount.name.clone(),
        path: (&mount.path).into(),
        from,
    })
}

/// A registered mount again, without the options that only its setup needs.
pub(crate) fn known(id: &str, saved: &registry::Mount) -> Res<Mount> {
    let kind = match &saved.from {
        MountSource::Disk { filesystem, .. } => match filesystem.as_str() {
            "ext4" => Kind::Ext4,
            "xfs" => Kind::Xfs,
            _ => return Err(format!("{} has an unknown filesystem.", saved.name)),
        },
        MountSource::Smb { .. } => Kind::Smb,
        MountSource::Nfs { .. } => Kind::Nfs,
    };
    Ok(Mount {
        id: id.into(),
        name: saved.name.clone(),
        kind,
        source: crate::reconnect::source(saved),
        path: saved.path.to_string_lossy().into_owned(),
        options: String::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_registry_keeps_what_removing_a_mount_takes() {
        for (kind, source) in [
            (Kind::Ext4, "/dev/disk/by-uuid/aaaa-bbbb"),
            (Kind::Xfs, "/dev/disk/by-uuid/cccc"),
            (Kind::Smb, "//nas.example/Back ups"),
            (Kind::Nfs, "nas.example:/export/a:b"),
        ] {
            let mount = Mount {
                id: "dst-0a1b2c3d".into(),
                name: "Office".into(),
                kind,
                source: source.into(),
                path: "/srv/airgap-destinations/dst-0a1b2c3d".into(),
                options: String::new(),
            };
            assert_eq!(known(&mount.id, &entry(&mount).unwrap()).unwrap(), mount);
        }
    }

    #[test]
    fn a_destination_goes_only_as_reviewed_confirmed_and_unused() {
        let task = Remove {
            revision: "1".repeat(32),
            id: "dst-0a1b2c3d".into(),
            confirm: "Office NAS".into(),
            job: None,
        };
        let check = |revision: &str, name: &str, used: &str| {
            removable(revision, &task, name, Some("storage-id"), |id| {
                if id == used {
                    Err("Nightly still sends copies there.".into())
                } else {
                    Ok(())
                }
            })
        };
        let now = task.revision.as_str();
        check(now, "Office NAS", "").unwrap();
        let changed = check(&"2".repeat(32), "Office NAS", "").unwrap_err();
        assert!(changed.contains("changed meanwhile"), "{changed}");
        let unconfirmed = check(now, "Office NAS 2", "").unwrap_err();
        assert_eq!(unconfirmed, "Type Office NAS 2 to confirm.");
        for used in ["dst-0a1b2c3d", "storage-id"] {
            let error = check(now, "Office NAS", used).unwrap_err();
            assert!(error.contains("Nightly"), "{error}");
        }
    }

    #[test]
    fn a_share_says_who_else_reaches_restored_files_and_a_disk_does_not() {
        for (kind, who) in [(Kind::Smb, OPEN_SMB), (Kind::Nfs, OPEN_NFS)] {
            let said = disclosure(kind).unwrap();
            assert!(said.starts_with(OPEN_RESTORES) && said.ends_with(who));
        }
        assert_eq!(disclosure(Kind::Ext4), None);
        assert_eq!(disclosure(Kind::Xfs), None);
    }
}
