//! Docker merges labels from a loaded image back into the new container.
//! Remove orchestrator ownership from the private restore copy as well as the
//! create request. The saved bundle and the original image are never edited.
use super::{METADATA_LIMIT, Res, image_id, strip_labels};
use crate::repository::checksum;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Seek, SeekFrom},
    os::unix::fs::FileExt,
};

#[cfg(test)]
mod tests;

const INVALID: &str = "Expected a single untagged Docker image with valid OCI metadata";
const IO: &str = "Cannot prepare the isolated Docker image";

#[derive(Clone, Copy)]
struct Member {
    offset: u64,
    size: u64,
}

type Members = BTreeMap<String, Member>;

fn members(file: &mut File, size: u64) -> Res<Members> {
    let base = file.stream_position().map_err(|_| IO)?;
    let mut entries = Members::new();
    let mut archive = tar::Archive::new((&mut *file).take(size));
    // Seek past layer payloads. No filesystem paths are extracted.
    for entry in archive.entries_with_seek().map_err(|_| INVALID)?.raw(true) {
        let entry = entry.map_err(|_| INVALID)?;
        if entry.header().entry_type().is_dir() {
            continue;
        }
        let at = entry.raw_file_position();
        if !entry.header().entry_type().is_file()
            || entries.len() >= 4096
            || at.checked_add(entry.size()).is_none_or(|end| end > size)
        {
            return Err(INVALID.into());
        }
        let name = String::from_utf8(entry.path_bytes().into_owned()).map_err(|_| INVALID)?;
        let member = Member {
            offset: base.checked_add(at).ok_or(INVALID)?,
            size: entry.size(),
        };
        if entries.insert(name, member).is_some() {
            return Err(INVALID.into());
        }
    }
    file.seek(SeekFrom::Start(base)).map_err(|_| IO)?;
    Ok(entries)
}

fn blob(id: &str) -> Res<String> {
    if !image_id(id) {
        return Err(INVALID.into());
    }
    Ok(format!("blobs/sha256/{}", &id[7..]))
}

impl Member {
    fn read(self, file: &File, descriptor: Option<&Value>) -> Res<Value> {
        if self.size > METADATA_LIMIT {
            return Err(INVALID.into());
        }
        let mut bytes = vec![0; self.size as usize];
        file.read_exact_at(&mut bytes, self.offset)
            .map_err(|_| IO)?;
        if let Some(info) = descriptor
            && (info["size"] != self.size
                || info["digest"] != format!("sha256:{}", checksum(&bytes)))
        {
            return Err("Docker image metadata failed verification".into());
        }
        serde_json::from_slice(&bytes).map_err(|_| INVALID.into())
    }

    fn write(self, file: &File, json: &Value, rename_blob: bool) -> Res<String> {
        let mut bytes = serde_json::to_vec(json).map_err(|_| INVALID)?;
        if bytes.len() as u64 > self.size {
            return Err(INVALID.into());
        }
        // JSON whitespace keeps all tar offsets and both descriptor sizes stable.
        bytes.resize(self.size as usize, b' ');
        file.write_all_at(&bytes, self.offset).map_err(|_| IO)?;
        let id = format!("sha256:{}", checksum(&bytes));
        if rename_blob {
            let mut header = tar::Header::new_gnu();
            let at = self.offset.checked_sub(512).ok_or(INVALID)?;
            file.read_exact_at(header.as_mut_bytes(), at)
                .map_err(|_| IO)?;
            header.set_path(blob(&id)?).map_err(|_| INVALID)?;
            header.set_cksum();
            file.write_all_at(header.as_bytes(), at).map_err(|_| IO)?;
        }
        Ok(id)
    }
}

pub(super) fn isolate(file: &mut File, size: u64, expected: &str) -> Res<String> {
    let entries = members(file, size)?;
    let member = |name: &str| entries.get(name).copied().ok_or(INVALID);
    let index_file = member("index.json")?;
    let legacy_file = member("manifest.json")?;
    let mut index = index_file.read(file, None)?;
    let mut legacy = legacy_file.read(file, None)?;
    if index["manifests"].as_array().map(Vec::len) != Some(1)
        || legacy.as_array().map(Vec::len) != Some(1)
        || !legacy[0]["RepoTags"].is_null()
        || !index["manifests"][0]["annotations"]["org.opencontainers.image.ref.name"].is_null()
    {
        return Err(INVALID.into());
    }
    let descriptor = &index["manifests"][0];
    let manifest_id = descriptor["digest"].as_str().ok_or(INVALID)?;
    let manifest_file = member(&blob(manifest_id)?)?;
    let mut manifest = manifest_file.read(file, Some(descriptor))?;
    let config_id = manifest["config"]["digest"].as_str().ok_or(INVALID)?;
    let config_path = blob(config_id)?;
    if (expected != manifest_id && expected != config_id) || legacy[0]["Config"] != config_path {
        return Err(INVALID.into());
    }
    let config_file = member(&config_path)?;
    let mut config = config_file.read(file, Some(&manifest["config"]))?;
    strip_labels(
        config
            .get_mut("config")
            .and_then(Value::as_object_mut)
            .ok_or(INVALID)?,
    );
    if let Some(previous) = config
        .get_mut("container_config")
        .and_then(Value::as_object_mut)
    {
        strip_labels(previous);
    }

    // Classic Docker identifies an image by its config, containerd by its manifest.
    let by_manifest = expected == manifest_id;
    let new_config = config_file.write(file, &config, true)?;
    manifest["config"]["digest"] = Value::String(new_config.clone());
    let new_manifest = manifest_file.write(file, &manifest, true)?;
    index["manifests"][0]["digest"] = Value::String(new_manifest.clone());
    legacy[0]["Config"] = Value::String(blob(&new_config)?);
    index_file.write(file, &index, false)?;
    legacy_file.write(file, &legacy, false)?;
    Ok(if by_manifest {
        new_manifest
    } else {
        new_config
    })
}
