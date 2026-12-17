//! Snapshot manifests: one per VM per run, named `<run>_<vm>`.
//!
//! Plaintext (before zstd and sealing): `u32 header_len`, the JSON header (VM, run, time,
//! hostname of the source, free-form `meta`, and per file its name, size and chunk count), then
//! every file's chunk list in order as `id(32) len(u32)` records.

use serde::{Deserialize, Serialize};

use crate::hash::Id;
use crate::util::{Res, valid_stamp};

#[derive(Debug, Clone, PartialEq)]
pub struct FileEntry {
    pub name: String,
    pub size: u64,
    pub chunks: Vec<(Id, u32)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub vm: String,
    pub run: String,
    pub time: String,
    pub meta: serde_json::Value,
    pub files: Vec<FileEntry>,
}

#[derive(Serialize, Deserialize)]
struct Header {
    schema: u32,
    vm: String,
    run: String,
    time: String,
    meta: serde_json::Value,
    files: Vec<HeaderFile>,
}

#[derive(Serialize, Deserialize)]
struct HeaderFile {
    name: String,
    size: u64,
    chunks: u64,
}

pub fn aad(name: &str) -> Vec<u8> {
    format!("airgap-snapshot:{name}").into_bytes()
}

/// `<run>_<vm>`; a run stamp has no `_`, so the first `_` splits it.
pub fn split_name(name: &str) -> Option<(&str, &str)> {
    let (run, vm) = name.split_once('_')?;
    (valid_stamp(run) && crate::paths::valid_vm_name(vm)).then_some((run, vm))
}

impl Snapshot {
    pub fn name(&self) -> String {
        format!("{}_{}", self.run, self.vm)
    }

    pub fn file(&self, name: &str) -> Option<&FileEntry> {
        self.files.iter().find(|f| f.name == name)
    }

    pub fn logical_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }

    pub fn encode(&self) -> Res<Vec<u8>> {
        let h = Header {
            schema: 1,
            vm: self.vm.clone(),
            run: self.run.clone(),
            time: self.time.clone(),
            meta: self.meta.clone(),
            files: self
                .files
                .iter()
                .map(|f| HeaderFile {
                    name: f.name.clone(),
                    size: f.size,
                    chunks: f.chunks.len() as u64,
                })
                .collect(),
        };
        let hj = serde_json::to_vec(&h).map_err(|e| e.to_string())?;
        let n: usize = self.files.iter().map(|f| f.chunks.len()).sum();
        let mut out = Vec::with_capacity(4 + hj.len() + n * 36);
        out.extend_from_slice(&(hj.len() as u32).to_le_bytes());
        out.extend_from_slice(&hj);
        for f in &self.files {
            for (id, len) in &f.chunks {
                out.extend_from_slice(id);
                out.extend_from_slice(&len.to_le_bytes());
            }
        }
        Ok(out)
    }

    pub fn decode(b: &[u8]) -> Res<Self> {
        let hl = u32::from_le_bytes(
            b.get(0..4)
                .ok_or("manifest truncated")?
                .try_into()
                .expect("4 bytes"),
        ) as usize;
        let h: Header = serde_json::from_slice(b.get(4..4 + hl).ok_or("manifest truncated")?)
            .map_err(|e| format!("manifest header: {e}"))?;
        let mut rest = &b[4 + hl..];
        let mut files = Vec::new();
        for hf in h.files {
            if hf.chunks > (rest.len() / 36) as u64 {
                return Err("manifest chunk list truncated".into());
            }
            let mut chunks = Vec::with_capacity(hf.chunks as usize);
            let mut total = 0u64;
            for _ in 0..hf.chunks {
                let rec = &rest[..36];
                let id: Id = rec[..32].try_into().expect("32 bytes");
                let len = u32::from_le_bytes(rec[32..36].try_into().expect("4 bytes"));
                total += u64::from(len);
                chunks.push((id, len));
                rest = &rest[36..];
            }
            if total != hf.size {
                return Err(format!("manifest: {} chunk sizes do not add up", hf.name));
            }
            files.push(FileEntry {
                name: hf.name,
                size: hf.size,
                chunks,
            });
        }
        if !rest.is_empty() {
            return Err("manifest has trailing bytes".into());
        }
        Ok(Snapshot {
            vm: h.vm,
            run: h.run,
            time: h.time,
            meta: h.meta,
            files,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncated_chunk_list_is_rejected_before_allocating() {
        let header = serde_json::to_vec(&serde_json::json!({
            "schema":1, "vm":"wiki","run":"20261217-000000","time":"","meta":{},
            "files":[{"name":"disk","size":1,"chunks":u64::MAX}]
        }))
        .unwrap();
        let mut bytes = (header.len() as u32).to_le_bytes().to_vec();
        bytes.extend(header);
        assert_eq!(
            Snapshot::decode(&bytes).unwrap_err(),
            "manifest chunk list truncated"
        );
    }

    #[test]
    fn manifest_round_trip() {
        let s = Snapshot {
            vm: "CertStore".into(),
            run: "20261116-070000".into(),
            time: "2026-11-16T07:00:00Z".into(),
            meta: serde_json::json!({"k": 1}),
            files: vec![
                FileEntry {
                    name: "disk0.raw".into(),
                    size: 30,
                    chunks: vec![([1; 32], 10), ([2; 32], 20)],
                },
                FileEntry {
                    name: "manifest.json".into(),
                    size: 0,
                    chunks: vec![],
                },
            ],
        };
        let d = Snapshot::decode(&s.encode().unwrap()).unwrap();
        assert_eq!(d, s);
        assert_eq!(s.name(), "20261116-070000_CertStore");
        let mut bad = s.encode().unwrap();
        bad.pop();
        assert!(Snapshot::decode(&bad).is_err());
    }

    #[test]
    fn names_split() {
        assert_eq!(
            split_name("20261116-070000_zz-x_y"),
            Some(("20261116-070000", "zz-x_y"))
        );
        assert_eq!(split_name("bad_vm"), None);
        assert_eq!(split_name("20261116-070000_../x"), None);
    }
}
