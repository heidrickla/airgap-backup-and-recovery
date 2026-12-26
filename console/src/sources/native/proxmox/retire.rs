//! Taking Airgap off a Proxmox node again, from the node itself: the saved key can start this
//! and needs no administrator's login.
use super::{Res, get, wire};
use crate::connect::pve;
use serde_json::Value;
use std::{fs, path::Path};

const PVEUM: &str = "/usr/sbin/pveum";
const BASE: &str = "/var/lib/airgap";

/// The connection this program belongs to. Its key fixes the folder it is started with, so one
/// connection can never take off what another made.
fn owner<'a>(base: &Path, spool: &'a Path) -> Res<&'a str> {
    let folder = spool
        .parent()
        .filter(|f| f.parent() == Some(base) && spool.file_name().is_some_and(|n| n == "spool"));
    folder
        .and_then(|f| f.file_name()?.to_str())
        .filter(|id| id.starts_with("sys-") && crate::credentials::id_ok(id))
        .ok_or_else(|| "This receiver was not set up by connecting from the Console.".into())
}

/// `text` without the line of `id`, or None if it has none.
fn without_key(text: &str, id: &str) -> Option<String> {
    let mark = format!("airgap:{id}");
    let ours = |line: &&str| line.split_whitespace().next_back() == Some(mark.as_str());
    text.lines().any(|l| ours(&l)).then(|| {
        text.lines()
            .filter(|l| !ours(l))
            .flat_map(|l| [l, "\n"])
            .collect()
    })
}

fn remove_key(id: &str) -> Res<()> {
    let failed = |e: std::io::Error| e.to_string();
    // In a cluster this is a link to the file that all nodes share.
    let keys = fs::canonicalize("/root/.ssh/authorized_keys").map_err(failed)?;
    let text = fs::read_to_string(&keys).map_err(failed)?;
    if let Some(rest) = without_key(&text, id) {
        let new = keys.with_extension("airgap-new");
        let _ = fs::remove_file(&new);
        let mut file = wire::new_file(&new)?;
        std::io::Write::write_all(&mut file, rest.as_bytes()).map_err(failed)?;
        drop(file);
        fs::rename(&new, &keys).map_err(failed)?;
    }
    Ok(())
}

/// Whether the list at `path` still has `name`. A list that cannot be read counts as yes.
fn listed(path: &str, field: &str, name: &str) -> bool {
    get(path, &[])
        .ok()
        .as_ref()
        .and_then(Value::as_array)
        .is_none_or(|rows| rows.iter().any(|r| r[field] == name))
}

pub(super) fn retire(spool: &Path, account: bool) -> Res<Vec<String>> {
    let id = owner(Path::new(BASE), spool)?;
    let mut left = Vec::new();
    if account {
        let tag = id.trim_start_matches("sys-");
        for (path, field, what, name) in [
            ("/access/users", "userid", "user", pve::user_name(tag)),
            ("/access/roles", "roleid", "role", pve::role_name(tag)),
        ] {
            if listed(path, field, &name) {
                let mut command = wire::provider_command(PVEUM, "30s");
                let _ = wire::run(command.args([what, "delete", &name]));
                if listed(path, field, &name) {
                    left.push(format!("the {what} {name}"));
                }
            }
        }
        if remove_key(id).is_err() {
            left.push(format!(
                "the line that ends in airgap:{id} in /root/.ssh/authorized_keys"
            ));
        }
    }
    let folder = Path::new(BASE).join(id);
    if fs::remove_dir_all(&folder).is_err() && folder.exists() {
        left.push(format!("the folder {}", folder.display()));
    }
    Ok(left)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_folder_made_by_connecting_can_be_taken_off() {
        let base = Path::new(BASE);
        let of = |spool: &str| owner(base, Path::new(spool)).map(str::to_owned);
        assert_eq!(
            of("/var/lib/airgap/sys-1a2b3c4d/spool").unwrap(),
            "sys-1a2b3c4d"
        );
        for other in [
            "/var/lib/airgap-native",
            "/var/lib/airgap/spool",
            "/var/lib/airgap/dst-1a2b3c4d/spool",
            "/var/lib/airgap/sys-1a2b3c4d/other",
            "/var/lib/airgap/sys-1a2b3c4d/x/spool",
            "/srv/sys-1a2b3c4d/spool",
            "/var/lib/airgap/../spool",
        ] {
            assert!(of(other).is_err(), "{other}");
        }
    }

    #[test]
    fn only_this_connection_s_key_goes() {
        let text = "ssh-ed25519 AAAA root@pve1\nrestrict ssh-ed25519 BBBB airgap:sys-1a2b3c4d\nrestrict ssh-ed25519 CCCC airgap:sys-1a2b3c4e\n";
        assert_eq!(
            without_key(text, "sys-1a2b3c4d").unwrap(),
            "ssh-ed25519 AAAA root@pve1\nrestrict ssh-ed25519 CCCC airgap:sys-1a2b3c4e\n"
        );
        assert_eq!(without_key(text, "sys-00000000"), None);
    }
}
