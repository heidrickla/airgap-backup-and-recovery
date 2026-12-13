//! Fixed paths, names and limits. One place, so the units, the docs and the code agree.

/// The VMs the daily job backs up: the site file's `vms`. Every inventory refresh reads these,
/// so `vcenter.json` keeps its VM rows whichever command refreshed it.
pub fn default_vms() -> Result<Vec<String>, String> {
    crate::site::vms()
}

/// Every VM the engine creates starts with this, and only such VMs are ever powered on or destroyed.
pub const OWN_PREFIX: &str = "zz-";
pub const CLONE_PREFIX: &str = "zz-airgap-";
pub const BOOTCHECK_PREFIX: &str = "zz-bootcheck-";
pub const INSTANT_PREFIX: &str = "zz-instant-";
/// A VM restore while its disks are written; renamed `<vm>-restored-<stamp>` once checked.
pub const RESTORE_WORK_PREFIX: &str = "zz-restore-";

/// The standard port group, on a standard vSwitch with no physical uplinks, that restored VMs use.
pub const ISOLATED_PG: &str = "airgap-isolated";

pub const STATE_DIR: &str = "/var/lib/airgap-engine";
/// The backups VM's scratch file system, its own thin disk (`/dev/sdc`, ext4, label
/// `airgap-scratch`): each instant VM lives in `<SCRATCH_DIR>/<vm>`, exported read-write to one
/// host, so its writes never reach the backup disk or a production datastore.
pub const SCRATCH_DIR: &str = "/srv/airgap-scratch";
pub const MNT_DIR: &str = "/run/airgap-engine/mnt";
pub const GUEST_DIR: &str = "/run/airgap-engine/guest";
pub const STAGE_DIR: &str = "/var/backups/vmimages/airgap-engine";
pub const STORE_KEY: &str = "/etc/airgap-engine/store.key";
pub const WORKERS_CONF: &str = "/etc/airgap-engine/workers.json";

pub fn store_root() -> crate::util::Res<std::path::PathBuf> {
    crate::repository::root()
}

/// The worker list; `AIRGAP_WORKERS_CONF` names another for a trial run.
pub fn workers_conf() -> String {
    std::env::var("AIRGAP_WORKERS_CONF").unwrap_or_else(|_| WORKERS_CONF.into())
}

/// Where `workers.json` and `bench-history.jsonl` go; `AIRGAP_STATE_DIR` moves them for a
/// trial run, so a test binary leaves the dashboard's files alone.
pub fn worker_state_dir() -> std::path::PathBuf {
    std::env::var("AIRGAP_STATE_DIR")
        .unwrap_or_else(|_| STATE_DIR.into())
        .into()
}
pub const CREDS_ENV: &str = "/etc/backups/creds.env";

/// Chunks of these VMs are hashed on the backups VM only, never sent to a remote worker.
/// Empty: every backup method may handle every VM's data.
pub const LOCAL_ONLY_VMS: &[&str] = &[];

/// A VM name is used in inventory paths, snapshot names and file names, so it is held to a safe shape.
pub fn valid_vm_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        && !name.starts_with('.')
        && !name.starts_with('-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vm_names() {
        assert!(valid_vm_name("CertStore"));
        assert!(valid_vm_name("zz-airgap-Wiki"));
        assert!(!valid_vm_name(""));
        assert!(!valid_vm_name("../etc"));
        assert!(!valid_vm_name("a/b"));
        assert!(!valid_vm_name("-flag"));
        assert!(!valid_vm_name("has space"));
    }
}
