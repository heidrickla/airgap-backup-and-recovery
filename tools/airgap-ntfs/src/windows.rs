use crate::journal::{Journal, Window};
use crate::{Identity, Metadata, Snapshot, validate_name, validate_source};
use anyhow::{Context, Result, ensure};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{ERROR_HANDLE_EOF, FILETIME, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL};
use windows_sys::Win32::System::SystemServices::FILE_READ_ONLY_VOLUME;

pub struct Shadow {
    root: String,
    id: Identity,
    volume: Option<File>,
}

fn combine(high: u32, low: u32) -> u64 {
    ((high as u64) << 32) | low as u64
}

fn ticks(t: FILETIME) -> u64 {
    combine(t.dwHighDateTime, t.dwLowDateTime)
}

fn describe(path: &str) -> Result<(File, BY_HANDLE_FILE_INFORMATION)> {
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // The handle remains open while Windows fills the fixed-size structure.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    ensure!(
        info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_ENCRYPTED) == 0,
        "subtree contains a reparse point or EFS data"
    );
    Ok((file, info))
}

fn require_shadow(file: &File) -> Result<()> {
    let mut name = [0u16; 32];
    let mut flags = 0;
    // The file belongs to the selected subtree. Only request filesystem type and flags.
    if unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            &mut flags,
            name.as_mut_ptr(),
            name.len() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error().into());
    }
    ensure!(
        flags & FILE_READ_ONLY_VOLUME != 0 && name.starts_with(&[78, 84, 70, 83, 0]),
        "expected a read-only NTFS volume"
    );
    Ok(())
}

struct StreamSearch(HANDLE);

impl Drop for StreamSearch {
    fn drop(&mut self) {
        // Constructed only after a successful FindFirstStreamW.
        unsafe { FindClose(self.0) };
    }
}

fn end_of_streams() -> Result<()> {
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(ERROR_HANDLE_EOF as i32) {
        return Ok(());
    }
    Err(e.into())
}

fn streams(path: &str) -> Result<BTreeMap<String, u64>> {
    let mut result = BTreeMap::new();
    let wide: Vec<u16> = path.encode_utf16().chain([0]).collect();
    let mut data = WIN32_FIND_STREAM_DATA::default();
    // Keep the terminated name and result buffer live for the synchronous call.
    let handle = unsafe {
        FindFirstStreamW(
            wide.as_ptr(),
            FindStreamInfoStandard,
            (&raw mut data).cast(),
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        end_of_streams()?;
        return Ok(result);
    }
    let search = StreamSearch(handle);
    loop {
        let end = data
            .cStreamName
            .iter()
            .position(|c| *c == 0)
            .context("missing stream terminator")?;
        let raw = String::from_utf16(&data.cStreamName[..end])?;
        let name = raw
            .strip_prefix(':')
            .and_then(|s| s.strip_suffix(":$DATA"))
            .context("unexpected stream type")?;
        ensure!(
            result
                .insert(name.to_owned(), data.StreamSize.try_into()?)
                .is_none(),
            "duplicate data stream"
        );
        // Search owns the live enumeration and data has the requested type.
        if unsafe { FindNextStreamW(search.0, (&raw mut data).cast()) } == 0 {
            end_of_streams()?;
            return Ok(result);
        }
    }
}

impl Shadow {
    pub fn new(device: &str, subtree: &str) -> Result<Self> {
        validate_source(device, subtree)?;
        let mut root = device.to_string();
        for component in subtree.split('/') {
            root.push('\\');
            root.push_str(component);
            let (_, info) = describe(&root)?;
            ensure!(
                info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0,
                "expected a directory"
            );
        }
        let (dir, info) = describe(&root)?;
        require_shadow(&dir)?;
        let id = Identity {
            volume: info.dwVolumeSerialNumber,
            root_id: combine(info.nFileIndexHigh, info.nFileIndexLow),
            subtree: subtree.to_owned(),
        };
        // A caller may have ordinary file access without journal access.
        let volume = File::open(device).ok();
        Ok(Self { root, id, volume })
    }

    fn path(&self, relative: &str) -> String {
        if relative.is_empty() {
            self.root.clone()
        } else {
            format!(r"{}\{}", self.root, relative.replace('/', "\\"))
        }
    }

    fn control(&self, code: u32, input: &[u8], output: &mut [u8]) -> Result<usize> {
        let file = self.volume.as_ref().context("journal unavailable")?;
        let mut returned = 0;
        // DeviceIoControl is synchronous. Both buffers and the handle outlive the call.
        if unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                code,
                if input.is_empty() {
                    std::ptr::null()
                } else {
                    input.as_ptr().cast()
                },
                input.len().try_into()?,
                output.as_mut_ptr().cast(),
                output.len().try_into()?,
                &mut returned,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        Ok(returned as usize)
    }
}

impl Journal for Shadow {
    fn query(&self) -> Result<Window> {
        let mut data = [0; 128];
        let len = self.control(FSCTL_QUERY_USN_JOURNAL, &[], &mut data)?;
        ensure!(len >= 56, "truncated USN_JOURNAL_DATA_V0");
        Ok(Window {
            id: u64::from_le_bytes(data[..8].try_into()?),
            first: i64::from_le_bytes(data[8..16].try_into()?),
            next: i64::from_le_bytes(data[16..24].try_into()?),
            lowest_valid: i64::from_le_bytes(data[24..32].try_into()?),
        })
    }

    fn read(&self, id: u64, start: i64, buffer: &mut [u8]) -> Result<usize> {
        // READ_USN_JOURNAL_DATA_V0, all reasons, include open changes, no waiting.
        let mut request = [0; 40];
        request[..8].copy_from_slice(&start.to_le_bytes());
        request[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        request[32..].copy_from_slice(&id.to_le_bytes());
        self.control(FSCTL_READ_USN_JOURNAL, &request, buffer)
    }
}

impl Snapshot for Shadow {
    fn identity(&self) -> Result<Identity> {
        let (_, info) = describe(&self.root)?;
        Ok(Identity {
            volume: info.dwVolumeSerialNumber,
            root_id: combine(info.nFileIndexHigh, info.nFileIndexLow),
            subtree: self.id.subtree.clone(),
        })
    }

    fn walk(&self, visit: &mut dyn FnMut(String, Metadata) -> Result<()>) -> Result<()> {
        let mut pending = vec![String::new()];
        while let Some(relative) = pending.pop() {
            let path = self.path(&relative);
            let (_, info) = describe(&path)?;
            ensure!(
                info.dwVolumeSerialNumber == self.id.volume,
                "volume changed"
            );
            let directory = info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
            let lengths = streams(&path)?;
            if directory {
                for entry in fs::read_dir(&path)? {
                    let name = entry?
                        .file_name()
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("invalid UTF-16 filename"))?;
                    validate_name(&name)?;
                    pending.push(if relative.is_empty() {
                        name
                    } else {
                        format!("{relative}/{name}")
                    });
                }
            } else {
                ensure!(
                    lengths.get("") == Some(&combine(info.nFileSizeHigh, info.nFileSizeLow)),
                    "missing or inconsistent unnamed stream"
                );
            }
            visit(
                relative,
                Metadata {
                    file_id: combine(info.nFileIndexHigh, info.nFileIndexLow),
                    directory,
                    links: info.nNumberOfLinks,
                    attributes: info.dwFileAttributes,
                    created: ticks(info.ftCreationTime),
                    modified: ticks(info.ftLastWriteTime),
                    lengths,
                },
            )?;
        }
        Ok(())
    }

    fn open(&self, relative: &str, stream: &str) -> Result<File> {
        let mut path = self.path(relative);
        if !stream.is_empty() {
            path.push(':');
            path.push_str(stream);
        }
        Ok(File::open(path)?)
    }
}
