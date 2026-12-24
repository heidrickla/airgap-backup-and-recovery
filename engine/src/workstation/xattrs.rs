use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::util::Res;

const LIMIT: usize = 64 << 10;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attribute {
    pub name: Vec<u8>,
    pub value: Vec<u8>,
}

pub fn valid(attrs: &[Attribute]) -> bool {
    attrs.iter().all(|attr| {
        !attr.name.is_empty()
            && attr.name.len() <= 255
            && !attr.name.contains(&0)
            && attr.value.len() <= LIMIT
    }) && attrs.windows(2).all(|pair| pair[0].name < pair[1].name)
}

fn bytes(call: impl Fn(*mut libc::c_void, usize) -> isize) -> io::Result<Vec<u8>> {
    let len = call(std::ptr::null_mut(), 0);
    if len < 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize > LIMIT {
        return Err(io::Error::other(
            "extended attribute exceeds Linux size limit",
        ));
    }
    let mut data = vec![0_u8; len as usize];
    if len != 0 {
        let got = call(data.as_mut_ptr().cast(), data.len());
        if got < 0 {
            return Err(io::Error::last_os_error());
        }
        if got != len {
            return Err(io::Error::other(
                "extended attribute changed while it was read",
            ));
        }
    }
    Ok(data)
}

pub fn read(node: &File, parent: Option<(&File, &OsStr)>) -> Res<Vec<Attribute>> {
    let (path, follow) = if let Some((dir, name)) = parent {
        let mut path = format!("/proc/self/fd/{}/", dir.as_raw_fd()).into_bytes();
        path.extend_from_slice(name.as_bytes());
        (CString::new(path).map_err(|e| e.to_string())?, false)
    } else {
        // The scan starts from an already opened snapshot directory.
        (
            CString::new(format!("/proc/self/fd/{}", node.as_raw_fd())).unwrap(),
            true,
        )
    };
    let names = match bytes(|out, len| unsafe {
        if follow {
            libc::listxattr(path.as_ptr(), out.cast(), len)
        } else {
            libc::llistxattr(path.as_ptr(), out.cast(), len)
        }
    }) {
        Ok(names) => names,
        Err(e) if e.raw_os_error() == Some(libc::EOPNOTSUPP) => return Ok(Vec::new()),
        Err(e) => return Err(format!("list extended attributes: {e}")),
    };
    let mut attrs = Vec::new();
    for name in names.split_inclusive(|byte| *byte == 0) {
        let name = CStr::from_bytes_with_nul(name).map_err(|e| e.to_string())?;
        let value = bytes(|out, len| unsafe {
            if follow {
                libc::getxattr(path.as_ptr(), name.as_ptr(), out, len)
            } else {
                libc::lgetxattr(path.as_ptr(), name.as_ptr(), out, len)
            }
        })
        .map_err(|e| format!("read extended attribute: {e}"))?;
        attrs.push(Attribute {
            name: name.to_bytes().to_vec(),
            value,
        });
    }
    attrs.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    Ok(attrs)
}

/// Drops the attributes in `have` that `keep` does not name.
pub fn remove_others(path: &Path, have: &[Attribute], keep: &[Attribute]) -> Res<()> {
    let path = CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    for attr in have {
        if keep.iter().any(|kept| kept.name == attr.name) {
            continue;
        }
        let name = CString::new(attr.name.as_slice()).map_err(|e| e.to_string())?;
        if unsafe { libc::lremovexattr(path.as_ptr(), name.as_ptr()) } != 0 {
            return Err(format!(
                "remove extended attribute {}: {}",
                String::from_utf8_lossy(&attr.name),
                io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

pub fn write(path: &Path, attrs: &[Attribute]) -> Res<()> {
    let path = CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    for attr in attrs {
        let name = CString::new(attr.name.as_slice()).map_err(|e| e.to_string())?;
        let result = unsafe {
            libc::lsetxattr(
                path.as_ptr(),
                name.as_ptr(),
                attr.value.as_ptr().cast(),
                attr.value.len(),
                0,
            )
        };
        if result != 0 {
            return Err(format!(
                "write extended attribute {}: {}",
                String::from_utf8_lossy(&attr.name),
                io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}
