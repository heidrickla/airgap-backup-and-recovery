//! The site file: this deployment's own values (vCenter, the VMs backed up, the backups VM's
//! address, guest logins). `/etc/airgap/site.json`, or the file `AIRGAP_SITE` names; the console
//! reads the same file. Shared keys sit at the top level, the engine's own under `"engine"`.
//! Each value is read where it is used, so a command that needs none of them runs without the
//! file, and a missing file or key is an error that names both.

use std::path::PathBuf;

use serde_json::Value;

pub const SITE_FILE: &str = "/etc/airgap/site.json";

pub fn path() -> PathBuf {
    std::env::var_os("AIRGAP_SITE")
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| SITE_FILE.into())
        .into()
}

/// The site file, parsed; an error names the file and the key that was wanted.
fn load(key: &str) -> Result<(PathBuf, Value), String> {
    let p = path();
    let err = |e: String| format!("site file {} (for {key}): {e}", p.display());
    let b = std::fs::read(&p).map_err(|e| err(e.to_string()))?;
    let v = serde_json::from_slice(&b).map_err(|e| err(e.to_string()))?;
    Ok((p, v))
}

/// The value at `key` (`a.b` for a nested key); absent or null is an error naming file and key.
pub fn get(key: &str) -> Result<Value, String> {
    let (p, root) = load(key)?;
    let v = key.split('.').fold(&root, |v, k| &v[k]);
    if v.is_null() {
        return Err(format!("site file {}: no key {key}", p.display()));
    }
    Ok(v.clone())
}

pub fn string(key: &str) -> Result<String, String> {
    match get(key)? {
        Value::String(s) if !s.is_empty() => Ok(s),
        _ => Err(format!(
            "site file {}: {key} must be a non-empty string",
            path().display()
        )),
    }
}

/// `vcenter_fqdn`: the vCenter the engine works through.
pub fn vcenter_fqdn() -> Result<String, String> {
    string("vcenter_fqdn")
}

/// `backups_vm_address`: the backups VM's address as the ESXi hosts reach it (the NFS server of
/// an instant VM's datastores).
pub fn backups_vm_address() -> Result<String, String> {
    string("backups_vm_address")
}

/// `vms`: the VMs backed up.
pub fn vms() -> Result<Vec<String>, String> {
    let bad = || {
        format!(
            "site file {}: vms must be a list of names",
            path().display()
        )
    };
    get("vms")?
        .as_array()
        .ok_or_else(bad)?
        .iter()
        .map(|v| v.as_str().map(str::to_string).ok_or_else(bad))
        .collect()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::Mutex;

    /// `AIRGAP_SITE` is process-wide, so tests that set it take this first.
    pub static SITE_ENV: Mutex<()> = Mutex::new(());

    /// Runs `f` with `AIRGAP_SITE` pointing at a file holding `json` (or at no file for `None`).
    pub fn with_site<T>(name: &str, json: Option<&str>, f: impl FnOnce() -> T) -> T {
        let _g = SITE_ENV.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("airgap-site-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("site.json");
        let _ = std::fs::remove_file(&p);
        if let Some(j) = json {
            std::fs::write(&p, j).unwrap();
        }
        // SAFETY: every test that touches AIRGAP_SITE holds SITE_ENV.
        unsafe { std::env::set_var("AIRGAP_SITE", &p) };
        let out = f();
        unsafe { std::env::remove_var("AIRGAP_SITE") };
        let _ = std::fs::remove_dir_all(&dir);
        out
    }

    #[test]
    fn values_come_from_the_site_file_and_a_gap_names_file_and_key() {
        let site = r#"{"vcenter_fqdn": "vcenter.example.com", "backups_vm_address": "192.0.2.10",
            "vms": ["app-a", "app-b"], "engine": {"x": {"y": 1}}, "console": {"z": 2}}"#;
        with_site("ok", Some(site), || {
            assert_eq!(vcenter_fqdn().unwrap(), "vcenter.example.com");
            assert_eq!(backups_vm_address().unwrap(), "192.0.2.10");
            assert_eq!(vms().unwrap(), ["app-a", "app-b"]);
            assert_eq!(get("engine.x.y").unwrap(), 1);
            let e = get("engine.nope").unwrap_err();
            assert!(e.contains("site.json") && e.contains("engine.nope"), "{e}");
        });
        with_site(
            "bad",
            Some(r#"{"vms": "app-a", "vcenter_fqdn": ""}"#),
            || {
                assert!(vms().unwrap_err().contains("vms"));
                assert!(vcenter_fqdn().unwrap_err().contains("vcenter_fqdn"));
            },
        );
        with_site("none", None, || {
            let e = vms().unwrap_err();
            assert!(e.contains("site.json") && e.contains("vms"), "{e}");
        });
    }
}
