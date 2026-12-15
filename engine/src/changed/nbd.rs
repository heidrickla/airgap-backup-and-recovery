use std::io::{self, Read, Write};
use std::{
    net::SocketAddr,
    os::{
        fd::OwnedFd,
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Child, Command, Stdio},
    time::Duration,
};

/// Use a site-managed SSH host on the provider's private backup network. The
/// forward target has already been matched to the cloud's registered hosts.
pub(super) struct Tunnel {
    pub stream: UnixStream,
    child: Child,
}

impl Tunnel {
    pub(super) fn connect(alias: &str, endpoint: SocketAddr) -> io::Result<Self> {
        require(
            !alias.is_empty()
                && alias.len() <= 64
                && !alias.starts_with(['-', '.'])
                && alias
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
        )?;
        let (stream, peer) = UnixStream::pair()?;
        stream.set_read_timeout(Some(Duration::from_secs(90)))?;
        stream.set_write_timeout(Some(Duration::from_secs(90)))?;
        let stdin: OwnedFd = peer.try_clone()?.into();
        let stdout: OwnedFd = peer.into();
        let mut command = Command::new("/usr/bin/ssh");
        command
            .env_clear()
            .env("LC_ALL", "C")
            .args([
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=15",
                "-o",
                "ControlPath=none",
                "-o",
                "ForwardAgent=no",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=2",
                "-W",
                &endpoint.to_string(),
                "--",
                alias,
            ])
            .stdin(Stdio::from(stdin))
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::null());
        let parent = std::process::id();
        // SAFETY: the child calls only the Linux prctl and getppid syscalls before exec.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() as u32 != parent {
                    return Err(io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
        Ok(Self {
            stream,
            child: command.spawn()?,
        })
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// Fixed newstyle NBD with structured replies. A single outstanding request needs one cookie.
// https://github.com/NetworkBlockDevice/nbd/blob/master/doc/proto.md
fn bytes<const N: usize>(s: &mut impl Read) -> io::Result<[u8; N]> {
    let mut b = [0; N];
    s.read_exact(&mut b)?;
    Ok(b)
}

fn require(valid: bool) -> io::Result<()> {
    if valid {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected NBD reply",
        ))
    }
}

fn option(s: &mut impl Write, kind: u32, data: &[u8]) -> io::Result<()> {
    s.write_all(b"IHAVEOPT")?;
    s.write_all(&kind.to_be_bytes())?;
    s.write_all(&(data.len() as u32).to_be_bytes())?;
    s.write_all(data)?;
    s.flush()
}

fn reply(s: &mut impl Read, kind: u32, expected: u32, len: usize) -> io::Result<()> {
    require(
        u64::from_be_bytes(bytes(s)?) == 0x0003_e889_0455_65a9
            && u32::from_be_bytes(bytes(s)?) == kind
            && u32::from_be_bytes(bytes(s)?) == expected
            && u32::from_be_bytes(bytes(s)?) as usize == len,
    )
}

pub(super) fn hello(s: &mut (impl Read + Write)) -> io::Result<()> {
    require(&bytes::<16>(s)? == b"NBDMAGICIHAVEOPT" && u16::from_be_bytes(bytes(s)?) & 3 == 3)?;
    s.write_all(&3u32.to_be_bytes())?; // fixed newstyle, no zero padding
    s.flush()
}

pub(super) fn negotiate(
    s: &mut (impl Read + Write),
    size: u64,
    bitmap: Option<&str>,
) -> io::Result<Option<u32>> {
    hello(s)?;
    let query = bitmap.map(|name| format!("qemu:dirty-bitmap:{name}"));
    export(s, size, "", query.as_deref())
}

pub(super) fn export(
    s: &mut (impl Read + Write),
    size: u64,
    export_name: &str,
    context: Option<&str>,
) -> io::Result<Option<u32>> {
    require(export_name.len() <= 4096 && context.is_none_or(|name| name.len() <= 4096))?;
    option(s, 8, &[])?; // structured replies
    reply(s, 8, 1, 0)?;
    let mut id = None;
    if let Some(query) = context {
        let mut data = Vec::new();
        data.extend_from_slice(&(export_name.len() as u32).to_be_bytes());
        data.extend_from_slice(export_name.as_bytes());
        data.extend_from_slice(&1u32.to_be_bytes()); // one context
        data.extend_from_slice(&(query.len() as u32).to_be_bytes());
        data.extend_from_slice(query.as_bytes());
        option(s, 10, &data)?;
        reply(s, 10, 4, 4 + query.len())?;
        id = Some(u32::from_be_bytes(bytes(s)?));
        let mut echoed = vec![0; query.len()];
        s.read_exact(&mut echoed)?;
        require(echoed == query.as_bytes())?;
        reply(s, 10, 1, 0)?;
    }
    option(s, 1, export_name.as_bytes())?;
    require(u64::from_be_bytes(bytes(s)?) == size)?;
    let flags = u16::from_be_bytes(bytes(s)?);
    require(flags & 0x83 == 0x83)?; // has flags, read-only, don't fragment
    Ok(id)
}

fn request(
    s: &mut (impl Read + Write),
    command: u16,
    flags: u16,
    offset: u64,
    len: u32,
) -> io::Result<(u16, u32)> {
    s.write_all(&0x2560_9513u32.to_be_bytes())?;
    s.write_all(&flags.to_be_bytes())?;
    s.write_all(&command.to_be_bytes())?;
    s.write_all(&offset.to_be_bytes())?; // cookie
    s.write_all(&offset.to_be_bytes())?;
    s.write_all(&len.to_be_bytes())?;
    s.flush()?;
    require(u32::from_be_bytes(bytes(s)?) == 0x668e_33ef && u16::from_be_bytes(bytes(s)?) == 1)?;
    let kind = u16::from_be_bytes(bytes(s)?);
    require(u64::from_be_bytes(bytes(s)?) == offset)?;
    Ok((kind, u32::from_be_bytes(bytes(s)?)))
}

pub(super) fn read_data(
    s: &mut (impl Read + Write),
    offset: u64,
    buf: &mut [u8],
) -> io::Result<()> {
    let (kind, len) = request(s, 0, 4, offset, buf.len() as u32)?;
    require(matches!(kind, 1 | 2) && len >= 8 && u64::from_be_bytes(bytes(s)?) == offset)?;
    match kind {
        1 if len as usize == 8 + buf.len() => s.read_exact(buf),
        2 if len == 12 && u32::from_be_bytes(bytes(s)?) as usize == buf.len() => {
            buf.fill(0);
            Ok(())
        }
        _ => Err(io::Error::other("invalid NBD guest read")),
    }
}

pub(super) fn dirty_ranges(
    s: &mut (impl Read + Write),
    id: u32,
    size: u64,
) -> io::Result<Vec<(u64, u64)>> {
    let mut ranges = Vec::new();
    let mut pos = 0;
    while pos < size {
        let count = (size - pos).min(1 << 30) as u32;
        let (kind, len) = request(s, 7, 0, pos, count)?;
        require(kind == 5 && (12..=4 + (8 << 20)).contains(&len) && (len - 4).is_multiple_of(8))?;
        let mut payload = vec![0; len as usize];
        s.read_exact(&mut payload)?;
        pos = append_extents(&payload, id, pos, size, &mut ranges)?;
    }
    Ok(ranges)
}

pub(super) fn append_extents(
    mut raw: &[u8],
    id: u32,
    mut pos: u64,
    size: u64,
    ranges: &mut Vec<(u64, u64)>,
) -> io::Result<u64> {
    require(u32::from_be_bytes(bytes(&mut raw)?) == id && !raw.is_empty())?;
    while !raw.is_empty() {
        let len = u32::from_be_bytes(bytes(&mut raw)?) as u64;
        let flags = u32::from_be_bytes(bytes(&mut raw)?);
        require(len > 0 && len <= size - pos && flags <= 1)?;
        if flags == 1 {
            if let Some((start, prior)) = ranges.last_mut()
                && *start + *prior == pos
            {
                *prior += len;
            } else {
                require(ranges.len() < 4_000_000)?;
                ranges.push((pos, len));
            }
        }
        pos += len;
    }
    Ok(pos)
}
