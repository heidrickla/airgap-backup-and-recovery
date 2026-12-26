//! Reads the members of a tar stream as it passes, without holding it back: where each one
//! starts, how long it is and what it is called. A bundle holds one archive per filesystem of
//! the server, one after the other, each written by GNU tar in the POSIX format.

use crate::util::Res;

const BLOCK: usize = 512;
/// GNU tar pads an archive to a whole record, and the next archive starts right after it.
const RECORD: u64 = 10_240;
/// Extended headers carry names, ACLs and attributes. Anything larger is not from a real file.
const EXTENDED: u64 = 8 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    /// A further name of a file stored earlier in the same archive.
    Hard,
    Symbolic,
    Folder,
    /// A device or a named pipe.
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub archive: usize,
    pub kind: Kind,
    /// Relative to the top of its filesystem, empty for the top itself.
    pub path: Vec<u8>,
    pub link: Vec<u8>,
    /// The size a restored file has, with the holes of a sparse one.
    pub size: u64,
    pub modified: i64,
    /// Where the member starts in the bundle, its extended headers included.
    pub offset: u64,
    pub length: u64,
}

/// One archive in the bundle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Archive {
    pub offset: u64,
    pub length: u64,
    pub members: u64,
}

#[derive(Default)]
struct Extended {
    path: Option<Vec<u8>>,
    link: Option<Vec<u8>>,
    size: Option<u64>,
    real: Option<u64>,
    modified: Option<i64>,
}

enum State {
    Header,
    /// An extended header's own data, then its padding.
    Extended {
        kind: u8,
        left: u64,
        pad: u64,
    },
    /// A file's data and padding, which only have to be counted.
    Data(u64),
    /// The zeros after an archive's end.
    Tail,
}

pub struct Members {
    state: State,
    block: Vec<u8>,
    data: Vec<u8>,
    extended: Extended,
    /// The start of the member being read, once an extended header has begun it.
    begun: Option<u64>,
    zero: bool,
    at: u64,
    current: Archive,
    archives: Vec<Archive>,
}

impl Default for Members {
    fn default() -> Self {
        Self {
            state: State::Header,
            block: Vec::with_capacity(BLOCK),
            data: Vec::new(),
            extended: Extended::default(),
            begun: None,
            zero: false,
            at: 0,
            current: Archive::default(),
            archives: Vec::new(),
        }
    }
}

fn padding(size: u64) -> u64 {
    size.wrapping_neg() % BLOCK as u64
}

/// Digits in octal, or a big-endian number when the first byte says so.
fn number(field: &[u8]) -> Res<u64> {
    const BAD: &str = "a file header in the stream has a damaged number";
    if field[0] & 0x80 != 0 {
        let mut value = u64::from(field[0] & 0x3f);
        if field[0] & 0x40 != 0 {
            return Err(BAD.into());
        }
        for byte in &field[1..] {
            value = value
                .checked_mul(256)
                .ok_or(BAD)?
                .wrapping_add(u64::from(*byte));
        }
        return Ok(value);
    }
    let text = std::str::from_utf8(field).map_err(|_| BAD)?;
    let text = text.trim_matches(['\0', ' ']);
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8).map_err(|_| BAD.into())
}

fn text(field: &[u8]) -> &[u8] {
    &field[..field.iter().position(|b| *b == 0).unwrap_or(field.len())]
}

/// A member name relative to its archive's top. tar was started on `.`, so every honest name
/// starts there and none climbs.
fn relative(name: &[u8]) -> Res<Vec<u8>> {
    let mut name = name;
    while let Some(rest) = name.strip_suffix(b"/") {
        name = rest;
    }
    if name == b"." {
        return Ok(Vec::new());
    }
    let name = name
        .strip_prefix(b"./")
        .ok_or("the stream names a file outside the filesystem it came from")?;
    if name
        .split(|b| *b == b'/')
        .any(|part| part.is_empty() || part == b"." || part == b"..")
    {
        return Err("the stream names a file outside the filesystem it came from".into());
    }
    Ok(name.to_vec())
}

impl Extended {
    fn read(&mut self, mut data: &[u8]) -> Res<()> {
        const BAD: &str = "an extended file header in the stream is damaged";
        while !data.is_empty() {
            let space = data.iter().position(|b| *b == b' ').ok_or(BAD)?;
            let length: usize = std::str::from_utf8(&data[..space])
                .ok()
                .and_then(|n| n.parse().ok())
                .ok_or(BAD)?;
            if length <= space + 1 || length > data.len() || data[length - 1] != b'\n' {
                return Err(BAD.into());
            }
            let record = &data[space + 1..length - 1];
            data = &data[length..];
            let equals = record.iter().position(|b| *b == b'=').ok_or(BAD)?;
            let (key, value) = (&record[..equals], &record[equals + 1..]);
            let count = || -> Res<u64> {
                std::str::from_utf8(value)
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| BAD.into())
            };
            match key {
                // A sparse file's plain name is a made-up one; its own follows under this key.
                b"GNU.sparse.name" => self.path = Some(value.to_vec()),
                b"path" if self.path.is_none() => self.path = Some(value.to_vec()),
                b"linkpath" => self.link = Some(value.to_vec()),
                b"size" => self.size = Some(count()?),
                b"GNU.sparse.realsize" | b"GNU.sparse.size" => self.real = Some(count()?),
                b"mtime" => {
                    let whole = value.split(|b| *b == b'.').next().unwrap_or_default();
                    self.modified = std::str::from_utf8(whole).ok().and_then(|v| v.parse().ok());
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl Members {
    /// Takes the next bytes of the bundle and reports every member whose header they complete.
    pub fn feed(&mut self, mut bytes: &[u8], found: &mut dyn FnMut(Member) -> Res<()>) -> Res<()> {
        while !bytes.is_empty() {
            let used = match &mut self.state {
                State::Header => {
                    let take = (BLOCK - self.block.len()).min(bytes.len());
                    self.block.extend_from_slice(&bytes[..take]);
                    take
                }
                State::Extended { left, pad, .. } => {
                    let take = (*left).min(bytes.len() as u64) as usize;
                    self.data.extend_from_slice(&bytes[..take]);
                    *left -= take as u64;
                    let skip = if *left == 0 {
                        (*pad).min((bytes.len() - take) as u64) as usize
                    } else {
                        0
                    };
                    *pad -= skip as u64;
                    take + skip
                }
                State::Data(left) => {
                    let take = (*left).min(bytes.len() as u64) as usize;
                    *left -= take as u64;
                    take
                }
                State::Tail => {
                    let left = RECORD - (self.at - self.current.offset) % RECORD;
                    let take = left.min(bytes.len() as u64) as usize;
                    if bytes[..take].iter().any(|b| *b != 0) {
                        return Err("the stream has data after the end of an archive".into());
                    }
                    take
                }
            };
            self.at += used as u64;
            bytes = &bytes[used..];
            self.advance(found)?;
        }
        Ok(())
    }

    fn advance(&mut self, found: &mut dyn FnMut(Member) -> Res<()>) -> Res<()> {
        match self.state {
            State::Header if self.block.len() == BLOCK => {
                let block = std::mem::replace(&mut self.block, Vec::with_capacity(BLOCK));
                self.header(&block, found)
            }
            State::Extended {
                kind,
                left: 0,
                pad: 0,
            } => {
                let data = std::mem::take(&mut self.data);
                match kind {
                    b'x' => self.extended.read(&data)?,
                    b'L' => self.extended.path = Some(text(&data).to_vec()),
                    b'K' => self.extended.link = Some(text(&data).to_vec()),
                    _ => {}
                }
                self.state = State::Header;
                Ok(())
            }
            State::Data(0) => {
                self.state = State::Header;
                Ok(())
            }
            State::Tail if (self.at - self.current.offset).is_multiple_of(RECORD) => {
                self.current.length = self.at - self.current.offset;
                self.archives.push(self.current);
                self.current = Archive {
                    offset: self.at,
                    ..Archive::default()
                };
                self.state = State::Header;
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn header(&mut self, block: &[u8], found: &mut dyn FnMut(Member) -> Res<()>) -> Res<()> {
        if block.iter().all(|b| *b == 0) {
            if self.begun.is_some() {
                return Err("the stream ends in the middle of a file header".into());
            }
            if self.zero {
                self.zero = false;
                self.state = State::Tail;
                // The archive may end exactly on a record, with no zeros left to wait for.
                return self.advance(found);
            }
            self.zero = true;
            return Ok(());
        }
        if self.zero {
            return Err("the stream has data after the end of an archive".into());
        }
        let sum: u64 = block
            .iter()
            .enumerate()
            .map(|(i, b)| u64::from(if (148..156).contains(&i) { b' ' } else { *b }))
            .sum();
        if number(&block[148..156])? != sum {
            return Err("a file header in the stream is damaged".into());
        }
        let start = *self.begun.get_or_insert(self.at - BLOCK as u64);
        let stored = number(&block[124..136])?;
        let kind = match block[156] {
            kind @ (b'x' | b'g' | b'L' | b'K') => {
                if stored > EXTENDED {
                    return Err("an extended file header in the stream is too large".into());
                }
                self.state = State::Extended {
                    kind,
                    left: stored,
                    pad: padding(stored),
                };
                return self.advance(found);
            }
            b'0' | 0 | b'7' => Kind::File,
            b'1' => Kind::Hard,
            b'2' => Kind::Symbolic,
            b'5' => Kind::Folder,
            b'3' | b'4' | b'6' => Kind::Other,
            _ => return Err("the stream holds a kind of file Airgap does not know".into()),
        };
        self.begun = None;
        let extended = std::mem::take(&mut self.extended);
        let name = extended.path.unwrap_or_else(|| {
            let (name, prefix) = (text(&block[..100]), text(&block[345..500]));
            if &block[257..263] == b"ustar\0" && !prefix.is_empty() {
                [prefix, b"/", name].concat()
            } else {
                name.to_vec()
            }
        });
        let stored = if kind == Kind::File {
            extended.size.unwrap_or(stored)
        } else {
            0
        };
        let link = extended
            .link
            .unwrap_or_else(|| text(&block[157..257]).to_vec());
        let body = stored
            .checked_add(padding(stored))
            .ok_or("a file header in the stream is damaged")?;
        self.current.members += 1;
        found(Member {
            archive: self.archives.len(),
            path: relative(&name)?,
            link: if kind == Kind::Hard {
                relative(&link)?
            } else {
                link
            },
            kind,
            size: extended.real.unwrap_or(stored),
            modified: extended
                .modified
                .unwrap_or(number(&block[136..148])?.try_into().unwrap_or(0)),
            offset: start,
            length: self.at - start + body,
        })?;
        self.state = State::Data(body);
        self.advance(found)
    }

    /// The archives, once the bundle has ended. One that stops short is refused, whatever the
    /// program that sent it said about its success.
    pub fn finish(self) -> Res<Vec<Archive>> {
        if !matches!(self.state, State::Header)
            || !self.block.is_empty()
            || self.zero
            || self.begun.is_some()
            || self.current.members != 0
            || self.archives.is_empty()
        {
            return Err("the server's data stopped before the end of a filesystem".into());
        }
        Ok(self.archives)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::testdir::TempDir;
    use std::{
        io::Write,
        os::unix::fs::{FileExt, symlink},
        path::Path,
        process::Command,
    };

    /// What the source script's tar writes for a folder.
    pub fn tar(folder: &Path) -> Vec<u8> {
        let output = Command::new("/usr/bin/tar")
            .args([
                "--create",
                "--file=-",
                "--blocking-factor=20",
                "--format=posix",
                "--sparse",
                "--numeric-owner",
                "--acls",
                "--xattrs",
                "--xattrs-include=*",
                "--one-file-system",
                "--sort=name",
                "--directory",
            ])
            .arg(folder)
            .arg(".")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        output.stdout
    }

    fn read(bytes: &[u8], step: usize) -> Res<(Vec<Member>, Vec<Archive>)> {
        let mut members = Members::default();
        let mut found = Vec::new();
        for part in bytes.chunks(step) {
            members.feed(part, &mut |member| {
                found.push(member);
                Ok(())
            })?;
        }
        Ok((found, members.finish()?))
    }

    fn tree(root: &Path) {
        std::fs::create_dir_all(root.join("etc/deep")).unwrap();
        std::fs::write(root.join("etc/hostname"), "web\n").unwrap();
        std::fs::hard_link(root.join("etc/hostname"), root.join("etc/other")).unwrap();
        symlink("/etc/hostname", root.join("link")).unwrap();
        std::fs::write(root.join("x".repeat(180)), vec![7; 4000]).unwrap();
        std::fs::write(root.join("café 账\n"), "").unwrap();
        let sparse = std::fs::File::create(root.join("holes")).unwrap();
        sparse.write_all_at(b"middle", 5 << 20).unwrap();
        sparse.set_len(20 << 20).unwrap();
    }

    #[test]
    fn every_member_is_found_whatever_the_size_of_the_pieces() -> Res<()> {
        let root = TempDir::new("members");
        tree(&root.0);
        let one = tar(&root.0);
        let other = TempDir::new("members-second");
        std::fs::write(other.0.join("only"), "data").unwrap();
        let mut bundle = one.clone();
        bundle.extend(tar(&other.0));
        let whole = read(&bundle, bundle.len())?;
        for step in [1, 7, 511, 512, 513, 10_240, 65_536] {
            assert_eq!(read(&bundle, step)?, whole, "{step}");
        }
        let (found, archives) = whole;
        assert_eq!(archives.len(), 2);
        assert_eq!(archives[0].length, one.len() as u64);
        assert_eq!(archives[1].offset, one.len() as u64);
        let member = |path: &str| {
            found
                .iter()
                .find(|m| m.archive == 0 && m.path == path.as_bytes())
                .unwrap_or_else(|| panic!("{path} is missing"))
        };
        assert_eq!(member("").kind, Kind::Folder);
        assert_eq!(member("etc/deep").kind, Kind::Folder);
        assert_eq!(
            (member("etc/hostname").kind, member("etc/hostname").size),
            (Kind::File, 4)
        );
        assert_eq!(member("etc/other").kind, Kind::Hard);
        assert_eq!(member("etc/other").link, b"etc/hostname");
        assert_eq!(member("link").link, b"/etc/hostname");
        assert_eq!(member(&"x".repeat(180)).size, 4000);
        assert_eq!(member("café 账\n").size, 0);
        assert_eq!(member("holes").size, 20 << 20);
        assert!(member("holes").length < 1 << 20);
        assert_eq!(found.last().unwrap().path, b"only");
        // A member's own bytes are an archive that tar reads alone.
        let holes = member("holes");
        let mut child = Command::new("/usr/bin/tar")
            .args(["--extract", "--to-stdout", "--file=-"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let range = holes.offset as usize..(holes.offset + holes.length) as usize;
        let data = bundle[range].to_vec();
        std::thread::spawn(move || {
            input.write_all(&data).unwrap();
            input.write_all(&[0; 1024]).unwrap();
        });
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), 20 << 20);
        assert_eq!(&output.stdout[5 << 20..(5 << 20) + 6], b"middle");
        Ok(())
    }

    #[test]
    fn a_stream_that_stops_early_is_never_complete() {
        let root = TempDir::new("members-short");
        tree(&root.0);
        let bytes = tar(&root.0);
        assert!(read(&bytes, 4096).is_ok());
        assert!(read(&[], 1).is_err());
        for length in [
            1,
            511,
            512,
            1024,
            1536,
            bytes.len() / 2,
            bytes.len() - 10_240,
            bytes.len() - 512,
            bytes.len() - 1,
        ] {
            assert!(read(&bytes[..length], 4096).is_err(), "{length}");
        }
        let mut second = bytes.clone();
        second.extend(&bytes[..2048]);
        assert!(read(&second, 4096).is_err());
        let mut junk = bytes.clone();
        *junk.last_mut().unwrap() = 1;
        assert!(read(&junk, 4096).is_err());
    }

    #[test]
    fn damaged_headers_and_climbing_names_are_refused() {
        let root = TempDir::new("members-bad");
        std::fs::write(root.0.join("file"), "data").unwrap();
        let bytes = tar(&root.0);
        let mut flipped = bytes.clone();
        flipped[0] ^= 1;
        assert!(read(&flipped, 512).unwrap_err().contains("damaged"));
        for name in ["../up", "./a/../b", "/etc/passwd", "./a//b", "plain", "./."] {
            assert!(relative(name.as_bytes()).is_err(), "{name}");
        }
        assert_eq!(relative(b"./").unwrap(), b"");
        assert_eq!(relative(b"./a b/").unwrap(), b"a b");
        for record in ["9 path=a", "99 path=a\n", "0 \n", "x path=a\n", "7 path\n"] {
            assert!(
                Extended::default().read(record.as_bytes()).is_err(),
                "{record}"
            );
        }
    }
}
