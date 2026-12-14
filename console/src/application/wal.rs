use super::Res;
use std::{
    fs::File,
    io::{self, BufReader, Read},
    path::Path,
};

pub fn page_size(path: &Path) -> Res<usize> {
    let mut head = [0; 100];
    let mut file = File::open(path).map_err(|_| "Cannot open the copied SQLite database.")?;
    file.read_exact(&mut head)
        .map_err(|_| "The database header is incomplete.")?;
    if &head[..16] != b"SQLite format 3\0" {
        return Err("The selected guest file is not a SQLite database.".into());
    }
    let size = u16::from_be_bytes([head[16], head[17]]);
    let page = if size == 1 { 65_536 } else { usize::from(size) };
    if !(512..=65_536).contains(&page) || !page.is_power_of_two() {
        return Err("The SQLite database has an invalid page size.".into());
    }
    Ok(page)
}

fn be(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().expect("four-byte WAL field"))
}

fn checksum(bytes: &[u8], big_endian: bool, sums: &mut (u32, u32)) {
    let word = |b| {
        if big_endian {
            u32::from_be_bytes(b)
        } else {
            u32::from_le_bytes(b)
        }
    };
    for pair in bytes.as_chunks::<8>().0 {
        sums.0 = sums
            .0
            .wrapping_add(word(pair[..4].try_into().unwrap()))
            .wrapping_add(sums.1);
        sums.1 = sums
            .1
            .wrapping_add(word(pair[4..].try_into().unwrap()))
            .wrapping_add(sums.0);
    }
}

fn read(reader: &mut impl Read, bytes: &mut [u8]) -> Res<()> {
    reader
        .read_exact(bytes)
        .map_err(|_| "The copied SQLite WAL is incomplete.".into())
}

pub fn verify(path: &Path, page: usize) -> Res<usize> {
    let file = File::open(path).map_err(|_| "Cannot open the copied SQLite WAL.")?;
    let length = file
        .metadata()
        .map_err(|_| "Cannot inspect the copied SQLite WAL.")?
        .len();
    if length == 0 {
        return Ok(0);
    }
    let Some(payload) = length.checked_sub(32) else {
        return Err("The copied SQLite WAL header is incomplete.".into());
    };
    let frame_size = (page + 24) as u64;
    if !payload.is_multiple_of(frame_size) {
        return Err("The copied SQLite WAL contains an incomplete frame.".into());
    }
    let mut reader = BufReader::new(file);
    let mut header = [0; 32];
    read(&mut reader, &mut header)?;
    let big_endian = match be(&header[..4]) {
        0x377f0682 => false,
        0x377f0683 => true,
        _ => return Err("The copied SQLite WAL has an unknown format.".into()),
    };
    if be(&header[4..8]) != 3_007_000 || be(&header[8..12]) as usize != page {
        return Err("The SQLite WAL page format differs from the copied database.".into());
    }
    let mut sums = (0, 0);
    checksum(&header[..24], big_endian, &mut sums);
    if sums != (be(&header[24..28]), be(&header[28..32])) {
        return Err("The copied SQLite WAL header checksum is invalid.".into());
    }
    let mut frame = [0; 24];
    let mut bytes = vec![0; page];
    let mut commits = 0;
    for _ in 0..payload / frame_size {
        read(&mut reader, &mut frame)?;
        read(&mut reader, &mut bytes)?;
        if be(&frame[..4]) == 0 || frame[8..16] != header[16..24] {
            return Err("The SQLite WAL has a stale or inconsistent frame. Use a checkpointed recovery point.".into());
        }
        checksum(&frame[..8], big_endian, &mut sums);
        checksum(&bytes, big_endian, &mut sums);
        if sums != (be(&frame[16..20]), be(&frame[20..24])) {
            return Err("The copied SQLite WAL has an invalid frame checksum.".into());
        }
        commits += usize::from(be(&frame[4..8]) != 0);
    }
    if io::Read::read(&mut reader, &mut [0; 1]).map_err(|_| "Cannot finish reading the WAL.")? != 0
    {
        return Err("The WAL changed during validation.".into());
    }
    Ok(commits)
}
