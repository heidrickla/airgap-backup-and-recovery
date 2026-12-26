//! Fixed locations on the backups VM. One place, so the units, the polkit rule and the code agree.

pub const STATE_DIR: &str = "/var/lib/airgap-console";
pub const BACKUP_PROGRESS: &str = "/var/lib/airgap-backup-progress";
pub const INVENTORY: &str = "/var/lib/airgap-console/inventory.json";
/// Facts the inventory keeps between runs (first sight of a recovery point and its disk figures).
pub const POINTS_STATE: &str = "/var/lib/airgap-console/points-state.json";
/// The alerts the last delivered alert mail left open, and how the last mail went (root, 640).
pub const ALERT_STATE: &str = "/var/lib/airgap-console/alerts-sent.json";
/// The mail relay script the shell jobs use; it reads GMAIL_ADDRESS and GMAIL_APP_PASSWORD.
pub const SEND_MAIL: &str = "/opt/backups/send_mail.py";
/// Written by the web process (user airgap); read by `act` as root.
pub const REQUESTS: &str = "/var/lib/airgap-console/requests";
/// Written by root only, so the web process cannot plant a link where root writes.
pub const RESULTS: &str = "/var/lib/airgap-console/results";
/// Made by the root action that needs them, gone with it: the one-time sockets a typed login
/// arrives through (root:airgap 0750) and those ssh reads it from (root 0700).
pub const INTAKE: &str = "/run/airgap-console/secret";
pub const ASKPASS: &str = "/run/airgap-console/askpass";
pub const DOWNLOADS: &str = "/var/lib/airgap-console/downloads";
pub const WORK: &str = "/var/lib/airgap-console/work";
/// Restores and downloads go beside the working store: `workspace`.
pub const BACKUP_DISK: &str = "/var/backups/vmimages";

/// The backup credentials, `NAME=value` per line, which the root units source; the console reads
/// only its names (`sys`), never a value from the file.
pub const CREDS_ENV: &str = "/etc/backups/creds.env";
/// The installed job scripts whose default retention the recovery points page states.
pub const VM_IMAGE_BACKUP: &str = "/opt/backups/vm_image_backup.py";
pub const VCSA_OFFSITE: &str = "/opt/backups/vcsa_offsite.py";
pub const UCM_BACKUP_PULL: &str = "/usr/local/bin/ucm-backup-pull.sh";

pub const RUNS: &str = "/var/lib/backup-history/runs.jsonl";
/// The backup jobs' GitHub credential watch (kind, expires_at, checked_at, last_status); no secret.
pub const GITHUB_TOKEN_STATE: &str = "/var/lib/backups/github-token.json";
pub const MIRRORS: &str = "/srv/git-mirrors";
pub const HA_REPO: &str = "/opt/ha-config";
pub const CA_DIR: &str = "/var/backups/ucm";

pub const OIDC_ENV: &str = "/etc/airgap-console/oidc.env";
/// Console settings: `{"out_of_scope_groups": [..]}`; optional.
/// SHA-256, in hex, of the token that may read `/api/status` (root:airgap, 640); absent, nobody may.
pub const STATUS_TOKEN_SHA256: &str = "/etc/airgap-console/status-token.sha256";
pub const CONSOLE_CONFIG: &str = "/etc/airgap-console/console.json";
pub const TLS_CERT: &str = "/etc/airgap-console/tls.crt";
pub const TLS_KEY: &str = "/etc/airgap-console/tls.key";

pub const HA_KEY: &str = "/etc/backups/ha_server_ed25519";
pub const HA_CONFIG_DIR: &str = "/homeassistant";

pub const GROUP: &str = "airgap";

/// The backup engine (ENGINE.md): its binary, state files, store and mounts.
pub const ENGINE_BIN: &str = "/usr/bin/airgap-engine";
pub const CONSOLE_BIN: &str = "/usr/bin/airgap-console";

/// A site can roll out the new import and conversion code independently of
/// scheduled VM jobs, their reconciler and the matching mount services.
pub fn adapter_engine() -> &'static str {
    const ADAPTER: &str = "/usr/local/libexec/airgap/engine-adapters";
    if std::path::Path::new(ADAPTER).is_file() {
        ADAPTER
    } else {
        ENGINE_BIN
    }
}
pub const ENGINE_STATE: &str = "/var/lib/airgap-engine";
pub fn snapshot_dir() -> std::io::Result<std::fs::ReadDir> {
    let pinned = crate::repository::pin_active().map_err(std::io::Error::other)?;
    std::fs::read_dir(pinned.io_path().join("snapshots"))
}
pub const ENGINE_MNT: &str = "/run/airgap-engine/mnt";
/// The instant VMs' scratch disk (`/dev/sdc`, mounted with nofail).
pub const ENGINE_SCRATCH: &str = crate::repository::SCRATCH_DIR;
pub const ENGINE_GUEST: &str = "/run/airgap-engine/guest";
