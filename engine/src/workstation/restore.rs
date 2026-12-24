use std::collections::BTreeMap;
use std::ffi::{CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use super::manifest::{Chunk, Entry, Kind, Manifest, PackRef, safe_path};
use crate::store::{authenticate_chunk, crypto::Keys};
use crate::util::Res;

fn cpath(path: &Path) -> Res<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())
}

pub(super) fn metadata(path: &Path, e: &Entry, symlink_entry: bool) -> Res<()> {
    let c = cpath(path)?;
    let rc = unsafe { libc::lchown(c.as_ptr(), e.uid, e.gid) };
    if rc != 0 {
        return Err(format!(
            "ownership {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    if !symlink_entry {
        fs::set_permissions(path, fs::Permissions::from_mode(e.mode & 0o7777))
            .map_err(|e| format!("mode: {e}"))?;
    }
    super::xattrs::write(path, &e.xattrs)?;
    let times = [
        libc::timespec {
            tv_sec: e.atime_sec,
            tv_nsec: e.atime_nsec,
        },
        libc::timespec {
            tv_sec: e.mtime_sec,
            tv_nsec: e.mtime_nsec,
        },
    ];
    let flags = if symlink_entry {
        libc::AT_SYMLINK_NOFOLLOW
    } else {
        0
    };
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), flags) };
    if rc != 0 {
        return Err(format!(
            "times {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

struct Scratch(PathBuf);
impl Scratch {
    fn cleanup(&mut self) -> Res<()> {
        fs::remove_dir_all(&self.0).map_err(|e| format!("restore cleanup: {e}"))?;
        Ok(())
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
pub fn restore(
    m: &Manifest,
    selected: &OsStr,
    dest: &Path,
    keys: &Keys,
    read: impl FnMut(&Chunk, &PackRef) -> Res<Vec<u8>>,
) -> Res<()> {
    m.validate()?;
    restore_validated(m, selected, dest, keys, read)
}

pub(super) fn restore_validated(
    m: &Manifest,
    selected: &OsStr,
    dest: &Path,
    keys: &Keys,
    mut read: impl FnMut(&Chunk, &PackRef) -> Res<Vec<u8>>,
) -> Res<()> {
    if dest.exists() {
        return Err("restore destination already exists".into());
    }
    let selected = selected.as_bytes();
    let (dataset, raw) = selected
        .iter()
        .position(|b| *b == b'/')
        .map(|n| (&selected[..n], &selected[n + 1..]))
        .unwrap_or((selected, b"".as_slice()));
    let dataset = std::str::from_utf8(dataset).map_err(|_| "dataset name is not UTF-8")?;
    if dataset.is_empty() || !safe_path(raw) {
        return Err("unsafe restore path".into());
    }
    let root = m
        .entries
        .iter()
        .find(|e| e.dataset == dataset && e.path == raw)
        .ok_or("restore path absent from tree")?;
    let parent = dest.parent().ok_or("destination has no parent")?;
    let meta = fs::symlink_metadata(parent).map_err(|e| e.to_string())?;
    if !meta.is_dir() {
        return Err("destination parent is not a directory".into());
    }
    let tmp = parent.join(format!(
        ".airgap-restore-{}",
        crate::store::crypto::to_hex(&crate::store::crypto::random::<16>())
    ));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&tmp)
        .map_err(|e| format!("restore staging: {e}"))?;
    let mut guard = Scratch(tmp.clone());
    let payload = tmp.join("payload");
    let result = (|| -> Res<()> {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&payload)
            .map_err(|e| format!("restore payload: {e}"))?;
        let entries: Vec<&Entry> = if matches!(root.kind, Kind::Directory) {
            m.entries
                .iter()
                .filter(|e| {
                    e.dataset == dataset
                        && (e.path == root.path
                            || e.path.starts_with(&[root.path.as_slice(), b"/"].concat())
                            || root.path.is_empty())
                })
                .collect()
        } else {
            vec![root]
        };
        let packs: BTreeMap<_, _> = m.packs.iter().map(|p| (p.name.as_str(), p)).collect();
        let originals: BTreeMap<_, _> = if entries
            .iter()
            .any(|e| matches!(e.kind, Kind::Hardlink { .. }))
        {
            m.entries
                .iter()
                .filter(|e| e.dataset == dataset)
                .map(|e| (e.path.as_slice(), e))
                .collect()
        } else {
            BTreeMap::new()
        };
        let mut directories = Vec::new();
        let mut linked: BTreeMap<Vec<u8>, PathBuf> = BTreeMap::new();
        for e in entries {
            let rel = if matches!(root.kind, Kind::Directory) {
                if root.path.is_empty() {
                    e.path.as_slice()
                } else if e.path == root.path {
                    b"".as_slice()
                } else {
                    &e.path[root.path.len() + 1..]
                }
            } else {
                e.path
                    .rsplit(|b| *b == b'/')
                    .next()
                    .ok_or("empty file name")?
            };
            let path = payload.join(std::ffi::OsStr::from_bytes(rel));
            match &e.kind {
                Kind::Directory => {
                    if path != payload {
                        fs::DirBuilder::new()
                            .mode(0o700)
                            .create(&path)
                            .map_err(|e| format!("restore mkdir: {e}"))?;
                    }
                    directories.push((path, e));
                }
                Kind::Symlink { target } => {
                    symlink(std::ffi::OsStr::from_bytes(target), &path)
                        .map_err(|e| format!("restore symlink: {e}"))?;
                    metadata(&path, e, true)?;
                }
                Kind::File { .. } => {
                    write_file(&path, e, &packs, keys, &mut read)?;
                    metadata(&path, e, false)?;
                    OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_NOATIME)
                        .open(&path)
                        .and_then(|f| f.sync_all())
                        .map_err(|e| format!("sync restored file: {e}"))?;
                    linked.insert(e.path.clone(), path);
                }
                Kind::Hardlink { first } => {
                    if let Some(source) = linked.get(first) {
                        fs::hard_link(source, &path)
                            .map_err(|e| format!("restore hard link: {e}"))?;
                    } else {
                        let original = originals
                            .get(first.as_slice())
                            .ok_or("hard link source missing")?;
                        write_file(&path, original, &packs, keys, &mut read)?;
                        metadata(&path, original, false)?;
                        OpenOptions::new()
                            .read(true)
                            .custom_flags(libc::O_NOATIME)
                            .open(&path)
                            .and_then(|f| f.sync_all())
                            .map_err(|e| format!("sync restored hard link source: {e}"))?;
                        linked.insert(first.clone(), path.clone());
                    }
                }
            }
        }
        let payload_dir = File::open(&payload).map_err(|e| format!("open restore payload: {e}"))?;
        for (path, e) in directories.into_iter().rev() {
            let directory = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOATIME)
                .open(&path)
                .map_err(|e| format!("open restore directory: {e}"))?;
            metadata(&path, e, false)?;
            directory
                .sync_all()
                .map_err(|e| format!("sync restore directory: {e}"))?;
        }
        payload_dir
            .sync_all()
            .map_err(|e| format!("sync restore payload: {e}"))?;
        let a = cpath(&payload)?;
        let b = cpath(dest)?;
        // The kernel supports no-replace publication on Linux even when the static libc has no wrapper.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::c_long::from(libc::AT_FDCWD),
                a.as_ptr(),
                libc::c_long::from(libc::AT_FDCWD),
                b.as_ptr(),
                libc::c_long::from(libc::RENAME_NOREPLACE),
            )
        };
        if rc != 0 {
            return Err(format!(
                "publish restore: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    })();
    let cleanup = guard.cleanup();
    if let Err(error) = result {
        return Err(match cleanup {
            Ok(()) => error,
            Err(cleanup_error) => format!("{error}; {cleanup_error}"),
        });
    }
    cleanup?;
    File::open(parent)
        .and_then(|f| f.sync_all())
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn write_file(
    path: &Path,
    e: &Entry,
    packs: &BTreeMap<&str, &PackRef>,
    keys: &Keys,
    read: &mut impl FnMut(&Chunk, &PackRef) -> Res<Vec<u8>>,
) -> Res<()> {
    let Kind::File { size, hash, chunks } = &e.kind else {
        return Err("hard link target is not a file".into());
    };
    let out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| e.to_string())?;
    let mut hasher = blake3::Hasher::new();
    let mut total = 0u64;
    for c in chunks {
        let p = packs.get(c.pack.as_str()).ok_or("missing pack")?;
        let sealed = read(c, p)?;
        let plain = authenticate_chunk(keys, &c.id, c.len, &sealed)?;
        write_sparse_chunk(&out, total, &plain).map_err(|e| e.to_string())?;
        hasher.update(&plain);
        total += plain.len() as u64;
    }
    if total != *size || hasher.finalize().as_bytes() != hash {
        return Err("restored file hash mismatch".into());
    }
    out.set_len(*size)
        .and_then(|_| out.sync_all())
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn write_sparse_chunk(out: &File, offset: u64, plain: &[u8]) -> std::io::Result<()> {
    const BLOCK: usize = 4096;
    // The manifest supplies logical bytes. Coalesce adjacent data blocks and
    // leave zero blocks unwritten in the newly created file.
    let mut data_start = 0;
    for (index, block) in plain.chunks(BLOCK).enumerate() {
        if block.iter().all(|&byte| byte == 0) {
            let zero_start = index * BLOCK;
            out.write_all_at(&plain[data_start..zero_start], offset + data_start as u64)?;
            data_start = zero_start + block.len();
        }
    }
    out.write_all_at(&plain[data_start..], offset + data_start as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn tree_restore_reconstructs_sparse_files_from_authenticated_chunks() {
        let scratch = TempDir::new("sparse-restore");
        let keys = Keys::new(&[29; 32]);
        let mut plain = vec![0; 1 << 20];
        plain[17_001] = 0xa5;
        plain[578_823] = 0x5a;
        let zeros = vec![0; 256 << 10];
        let root = Entry {
            dataset: "fixture".into(),
            path: vec![],
            uid: unsafe { libc::geteuid() },
            gid: unsafe { libc::getegid() },
            mode: 0o700,
            atime_sec: 0,
            atime_nsec: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
            xattrs: vec![],
            kind: Kind::Directory,
        };
        let mut pack_bytes = Vec::new();
        let mut file = |name: &[u8], contents: &[u8]| {
            let chunks = contents
                .chunks((128 << 10) + 17)
                .map(|data| {
                    let id = *blake3::hash(data).as_bytes();
                    let sealed = keys
                        .seal_compressed(data, &id, crate::store::ZSTD_LEVEL)
                        .unwrap();
                    let offset = pack_bytes.len() as u64;
                    pack_bytes.extend_from_slice(&sealed);
                    Chunk {
                        id,
                        len: data.len() as u32,
                        pack: "pack".into(),
                        offset,
                        sealed_len: sealed.len() as u32,
                    }
                })
                .collect();
            Entry {
                path: name.to_vec(),
                mode: 0o600,
                kind: Kind::File {
                    size: contents.len() as u64,
                    hash: *blake3::hash(contents).as_bytes(),
                    chunks,
                },
                ..root.clone()
            }
        };
        let entries = vec![root.clone(), file(b"mixed", &plain), file(b"zero", &zeros)];
        let manifest = Manifest {
            schema: 1,
            repository: "fixture".into(),
            run: "sparse".into(),
            sources: None,
            packs: vec![PackRef {
                name: "pack".into(),
                version: "v1".into(),
                size: pack_bytes.len() as u64,
                sha256: "a".repeat(64),
            }],
            entries,
        };
        let dest = scratch.join("restored");
        restore(
            &manifest,
            OsStr::new("fixture"),
            &dest,
            &keys,
            |chunk, _| {
                let start = chunk.offset as usize;
                Ok(pack_bytes[start..start + chunk.sealed_len as usize].to_vec())
            },
        )
        .unwrap();

        for (name, expected) in [("mixed", plain), ("zero", zeros)] {
            let path = dest.join(name);
            assert_eq!(fs::read(&path).unwrap(), expected);
            let allocated_bytes = path.metadata().unwrap().blocks() * 512;
            assert!(
                allocated_bytes < 64 << 10,
                "{name} allocated {allocated_bytes} bytes"
            );
        }
    }
}
