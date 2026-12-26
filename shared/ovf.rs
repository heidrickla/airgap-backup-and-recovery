//! When an export of a VM is complete, as its own OVF descriptor says.

use std::collections::HashMap;

/// The files an OVF descriptor references (`<File ovf:href="...-disk-0.vmdk" .../>`).
pub fn ovf_hrefs(ovf: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = ovf;
    while let Some(i) = rest.find("ovf:href") {
        rest = &rest[i + "ovf:href".len()..];
        let t = rest.trim_start();
        let Some(t) = t.strip_prefix('=') else {
            continue;
        };
        let t = t.trim_start();
        let Some(t) = t.strip_prefix('"') else {
            continue;
        };
        if let Some(end) = t.find('"') {
            out.push(t[..end].to_string());
        }
    }
    out
}

/// The `.ovf` file of a point, when there is exactly one.
pub fn single_ovf(files: &[(String, u64)]) -> Option<&str> {
    let ovfs: Vec<&str> = files
        .iter()
        .map(|(p, _)| p.as_str())
        .filter(|p| p.ends_with(".ovf"))
        .collect();
    if ovfs.len() == 1 { Some(ovfs[0]) } else { None }
}

/// vm_image_backup.export_complete's rule: exactly one `.ovf`, and every file it references is
/// present beside it with a size.
pub fn export_complete(files: &[(String, u64)], ovf_text: &str) -> bool {
    let Some(ovf) = single_ovf(files) else {
        return false;
    };
    let refs = ovf_hrefs(ovf_text);
    if refs.is_empty() {
        return false;
    }
    let sizes: HashMap<&str, u64> = files.iter().map(|(p, s)| (p.as_str(), *s)).collect();
    let folder = ovf.rsplit_once('/').map(|(f, _)| f).unwrap_or("");
    refs.iter().all(|h| {
        let key = if folder.is_empty() {
            h.clone()
        } else {
            format!("{folder}/{h}")
        };
        sizes.get(key.as_str()).copied().unwrap_or(0) > 0
    })
}
