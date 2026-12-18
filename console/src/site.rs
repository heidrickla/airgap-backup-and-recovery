//! The site file: the values that differ from one installation to the next (the forge, vCenter,
//! the alert recipient, the sign-in addresses), in `/etc/airgap/site.json` or the file
//! `AIRGAP_SITE` names. The engine reads the same file; each binary takes its own keys. A key is
//! a top-level name (`forge_url`) or one in the console's section (`console.alert_to`). The file
//! is read where a value is used, so an operation that needs none runs without it, and a missing
//! file or key is an error naming both.

use serde_json::Value;

pub const SITE_DEFAULT: &str = "/etc/airgap/site.json";

pub(crate) fn path() -> String {
    #[cfg(test)]
    if let Some(p) = TEST_PATH.with(|t| t.borrow().clone()) {
        return p;
    }
    std::env::var("AIRGAP_SITE")
        .ok()
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| SITE_DEFAULT.into())
}

/// The value at `key` (dotted: `console.alert_to`).
pub(crate) fn value(key: &str) -> Result<Value, String> {
    let file = path();
    let text = std::fs::read_to_string(&file)
        .map_err(|e| format!("site file {file} (needed for {key}): {e}"))?;
    let root: Value = serde_json::from_str(&text).map_err(|e| format!("site file {file}: {e}"))?;
    key.split('.')
        .try_fold(&root, |v, part| v.get(part))
        .cloned()
        .ok_or_else(|| format!("site file {file} has no {key}"))
}

/// Fresh installations discover optional inventory sources. Older sites keep
/// their configured monitoring expectations, including sources that disappear.
pub(crate) fn auto_inventory() -> bool {
    value("console.inventory").is_ok_and(|v| v == "auto")
}

/// A nonempty string at `key`.
pub fn string(key: &str) -> Result<String, String> {
    match value(key)? {
        Value::String(s) if !s.trim().is_empty() => Ok(s.trim().to_string()),
        _ => Err(format!(
            "site file {}: {key} is not a nonempty string",
            path()
        )),
    }
}

/// A list of nonempty strings at `key` (it may be empty).
pub fn string_list(key: &str) -> Result<Vec<String>, String> {
    let bad = || format!("site file {}: {key} is not a list of strings", path());
    let Value::Array(a) = value(key)? else {
        return Err(bad());
    };
    a.into_iter()
        .map(|v| match v {
            Value::String(s) if !s.trim().is_empty() => Ok(s.trim().to_string()),
            _ => Err(bad()),
        })
        .collect()
}

/// A nonempty object of strings at `key`, sorted by key.
pub fn string_map(key: &str) -> Result<Vec<(String, String)>, String> {
    let bad = || format!("site file {}: {key} is not an object of strings", path());
    let Value::Object(m) = value(key)? else {
        return Err(bad());
    };
    let out = m
        .into_iter()
        .map(|(k, v)| match v {
            Value::String(s) if !s.trim().is_empty() => Ok((k, s.trim().to_string())),
            _ => Err(bad()),
        })
        .collect::<Result<Vec<_>, _>>()?;
    if out.is_empty() {
        return Err(format!("site file {}: {key} is empty", path()));
    }
    Ok(out)
}

// A test's own site file, for this thread only, so tests never change the process environment.
#[cfg(test)]
thread_local! {
    static TEST_PATH: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Points this thread's site file at one holding `json` for as long as the guard lives; `None`
/// points it at a file that does not exist.
#[cfg(test)]
pub struct TestSite {
    _dir: crate::testdir::TempDir,
}

#[cfg(test)]
impl TestSite {
    pub fn new(json: Option<&str>) -> Self {
        let dir = crate::testdir::TempDir::new("site");
        let p = dir.join(if json.is_some() {
            "site.json"
        } else {
            "absent.json"
        });
        if let Some(j) = json {
            std::fs::write(&p, j).unwrap();
        }
        TEST_PATH.with(|t| *t.borrow_mut() = Some(p.to_string_lossy().into()));
        TestSite { _dir: dir }
    }
}

#[cfg(test)]
impl Drop for TestSite {
    fn drop(&mut self) {
        TEST_PATH.with(|t| *t.borrow_mut() = None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_top_level_and_section_keys() {
        let _s = TestSite::new(Some(
            r#"{"forge_url": "https://forge.example.com", "console": {"alert_to": "user@example.com",
                "callbacks": {"b.example.com": "https://b.example.com/auth/callback"}}}"#,
        ));
        assert_eq!(string("forge_url").unwrap(), "https://forge.example.com");
        assert_eq!(string("console.alert_to").unwrap(), "user@example.com");
        assert_eq!(
            string_map("console.callbacks").unwrap(),
            [(
                "b.example.com".to_string(),
                "https://b.example.com/auth/callback".to_string()
            )]
        );
    }

    #[test]
    fn a_missing_file_or_key_names_both() {
        let s = TestSite::new(Some(r#"{"console": {"alert_to": ""}}"#));
        let e = string("forge_owner").unwrap_err();
        assert!(e.contains("site.json") && e.contains("forge_owner"), "{e}");
        let e = string("console.alert_to").unwrap_err();
        assert!(e.contains("console.alert_to"), "{e}");
        assert!(string_map("console.alert_to").is_err());
        drop(s);
        let _s = TestSite::new(None);
        let e = string("vcenter_fqdn").unwrap_err();
        assert!(
            e.contains("absent.json") && e.contains("vcenter_fqdn"),
            "{e}"
        );
    }
}
