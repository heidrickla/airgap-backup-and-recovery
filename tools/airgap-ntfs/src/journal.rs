use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Window {
    pub id: u64,
    pub first: i64,
    pub lowest_valid: i64,
    pub next: i64,
}

impl Window {
    pub fn floor(self) -> i64 {
        self.first.max(self.lowest_valid)
    }

    pub fn valid(self) -> bool {
        self.id != 0 && self.first >= 0 && self.lowest_valid >= 0 && self.floor() <= self.next
    }

    pub fn follows(self, previous: Self) -> bool {
        previous.valid()
            && self.valid()
            && self.id == previous.id
            && self.lowest_valid == previous.lowest_valid
            && (self.floor()..=self.next).contains(&previous.next)
    }
}

pub trait Journal {
    fn query(&self) -> Result<Window>;
    fn read(&self, id: u64, start: i64, buffer: &mut [u8]) -> Result<usize>;
}

// Keep the last CLOSE bit for each changed file. NTFS can coalesce writes until close.
pub type Changes = HashMap<u64, bool>;

pub fn scan(source: &impl Journal, window: Window, mut start: i64) -> Result<Changes> {
    let mut changes = Changes::new();
    let mut buffer = vec![0; 1024 * 1024];
    while start < window.next {
        let size = source.read(window.id, start, &mut buffer)?;
        ensure!(size <= buffer.len(), "invalid journal read size");
        start = page(&buffer[..size], start, window.next, &mut changes)?;
    }
    ensure!(source.query()? == window, "snapshot journal moved");
    Ok(changes)
}

// FSCTL_READ_USN_JOURNAL emits a continuation USN and variable-length records.
// We only consume the fixed USN_RECORD_V2 fields, never paths from the journal.
fn page(bytes: &[u8], start: i64, end: i64, changes: &mut Changes) -> Result<i64> {
    ensure!(bytes.len() > 8, "empty journal page");
    let next = i64::from_le_bytes(bytes[..8].try_into()?);
    ensure!(next > start && next <= end, "invalid journal cursor");
    let mut records = &bytes[8..];
    let mut minimum = start;
    while !records.is_empty() {
        ensure!(records.len() >= 60, "truncated USN record");
        let size = u32::from_le_bytes(records[..4].try_into()?) as usize;
        let version = u16::from_le_bytes(records[4..6].try_into()?);
        let file_id = u64::from_le_bytes(records[8..16].try_into()?);
        let usn = i64::from_le_bytes(records[24..32].try_into()?);
        let reason = u32::from_le_bytes(records[40..44].try_into()?);
        let name_size = u16::from_le_bytes(records[56..58].try_into()?) as usize;
        let name = u16::from_le_bytes(records[58..60].try_into()?) as usize;
        ensure!(
            version == 2
                && size <= records.len()
                && size.is_multiple_of(8)
                && name >= 60
                && name.is_multiple_of(2)
                && name_size.is_multiple_of(2)
                && name + name_size <= size
                && (minimum..next).contains(&usn),
            "unsupported or malformed journal record"
        );
        minimum = usn + 1;
        changes.insert(file_id, reason & 0x8000_0000 != 0);
        records = &records[size..];
    }
    Ok(next)
}
