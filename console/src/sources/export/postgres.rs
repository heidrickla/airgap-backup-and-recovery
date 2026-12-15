//! Read a PostgreSQL logical archive using a single, identity-checked MVCC snapshot.
#[cfg(test)]
mod tests;

use super::{Res, bounded, hash_copy, location, new_file, now};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions, symlink_metadata},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::{
            fs::{MetadataExt, OpenOptionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const TOOLCHAIN: &str = "/usr/lib/postgresql";
const BIN: &str = "/usr/bin";
const SYSTEM_TIMEOUT: &str = "/usr/bin/timeout";
const MAX_SERVICE: u64 = 65_536;
const MAX_IDENTITY: usize = 4_096;
const MAX_TOC: u64 = 32 << 20;
const BACKUP_TIMEOUT: &str = "4h";
const CHECK_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Database {
    service_file: PathBuf,
    service: String,
    database: String,
    database_oid: u32,
    user: String,
    server_major: u8,
    endpoint: Endpoint,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case", deny_unknown_fields)]
enum Endpoint {
    Tls {
        host: String,
        port: u16,
    },
    Socket {
        directory: PathBuf,
        port: u16,
        peer: String,
    },
}

impl Endpoint {
    fn connection(&self) -> (&str, u16, &str, Option<&str>) {
        match self {
            Self::Tls { host, port } => (host, *port, "verify-full", None),
            Self::Socket {
                directory,
                port,
                peer,
            } => (
                directory.to_str().unwrap_or(""),
                *port,
                "disable",
                Some(peer),
            ),
        }
    }
}

fn uuid(s: &str) -> bool {
    s.len() == 36
        && s != "00000000-0000-0000-0000-000000000000"
        && s.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
            }
        })
}

fn hostname(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|label| {
            let b = label.as_bytes();
            b.len() <= 63
                && b.first().is_some_and(u8::is_ascii_alphanumeric)
                && b.last().is_some_and(u8::is_ascii_alphanumeric)
                && b.iter().all(|x| x.is_ascii_alphanumeric() || *x == b'-')
        })
}

fn secure_file(path: &Path, private: bool, owner: u32) -> Res<File> {
    if !location(path) {
        return Err("Use an absolute PostgreSQL configuration file path".into());
    }
    for parent in path.ancestors().skip(1) {
        let md = symlink_metadata(parent)
            .map_err(|_| "Cannot inspect PostgreSQL configuration directory")?;
        if !md.is_dir() || (md.uid() != 0 && md.uid() != owner) || md.mode() & 0o022 != 0 {
            return Err("PostgreSQL configuration directories must be owned by the operator and closed to other writers".into());
        }
    }
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| "Cannot open provisioned PostgreSQL configuration file")?;
    let md = f
        .metadata()
        .map_err(|_| "Cannot inspect PostgreSQL configuration file")?;
    if !md.is_file()
        || md.uid() != owner
        || md.nlink() != 1
        || md.mode() & if private { 0o077 } else { 0o022 } != 0
    {
        return Err("PostgreSQL configuration file ownership or permissions are unsafe".into());
    }
    Ok(f)
}

fn selected_service<'a>(text: &'a str, service: &str) -> Res<BTreeMap<&'a str, &'a str>> {
    let mut found = false;
    let mut active = false;
    let mut values = BTreeMap::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            active = name == service;
            if active && std::mem::replace(&mut found, true) {
                return Err("PostgreSQL service is defined more than once".into());
            }
        } else if active {
            let (key, value) = line
                .split_once('=')
                .ok_or("Invalid PostgreSQL service setting")?;
            if !matches!(
                key,
                "host"
                    | "port"
                    | "dbname"
                    | "user"
                    | "sslmode"
                    | "sslrootcert"
                    | "passfile"
                    | "gssencmode"
                    | "requirepeer"
            ) || value.is_empty()
                || value.trim() != value
                || value.chars().any(char::is_control)
                || values.insert(key, value).is_some()
            {
                return Err(
                    "The PostgreSQL service contains an unsupported or duplicate setting".into(),
                );
            }
        }
    }
    if !found {
        return Err("The enrolled PostgreSQL service is absent from its provisioned file".into());
    }
    Ok(values)
}

fn conn_quote(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

struct Connection {
    service_file: PathBuf,
    conninfo: String,
}

impl Database {
    pub(super) fn check(&self, marker: &str) -> Res<()> {
        let endpoint_ok = match &self.endpoint {
            Endpoint::Tls { host, port } => hostname(host) && *port != 0,
            Endpoint::Socket {
                directory,
                port,
                peer,
            } => {
                location(directory)
                    && directory.to_str().is_some_and(|path| !path.contains(','))
                    && *port != 0
                    && crate::validate::name_ok(peer, 63)
            }
        };
        if !crate::validate::name_ok(&self.service, 63)
            || !location(&self.service_file)
            || !bounded(&self.database, 63)
            || self.database.trim() != self.database
            || !bounded(&self.user, 63)
            || self.user.trim() != self.user
            || !endpoint_ok
            || !uuid(marker)
            || self.database_oid == 0
            || !(12..=18).contains(&self.server_major)
        {
            return Err("Set a PostgreSQL service, exact endpoint, database, OID, role, major version and source UUID".into());
        }
        Ok(())
    }

    /// Credential and version changes retain lineage. Moving the identity to a
    /// different database or endpoint starts a different recovery history.
    pub(super) fn identity(&self, marker: &str) -> String {
        let data = serde_json::json!([marker, self.database, self.database_oid, self.endpoint]);
        format!(
            "pg:{}",
            crate::repository::checksum(data.to_string().as_bytes())
        )
    }

    fn connection(&self, owner: u32) -> Res<Connection> {
        let file = secure_file(&self.service_file, true, owner)?;
        let mut text = String::new();
        file.take(MAX_SERVICE + 1)
            .read_to_string(&mut text)
            .map_err(|_| "Cannot read the provisioned PostgreSQL service")?;
        if text.len() as u64 > MAX_SERVICE {
            return Err("The PostgreSQL service file exceeds its limit".into());
        }
        let values = selected_service(&text, &self.service)?;
        let (host, port, mode, peer) = self.endpoint.connection();
        let port = port.to_string();
        let required = [
            ("host", host),
            ("port", &port),
            ("dbname", &self.database),
            ("user", &self.user),
            ("sslmode", mode),
        ];
        if required
            .into_iter()
            .any(|(k, v)| values.get(k).copied() != Some(v))
            || values
                .get("gssencmode")
                .is_some_and(|mode| *mode != "disable")
            || values.get("requirepeer").copied() != peer
        {
            return Err("The provisioned PostgreSQL service does not match the enrolled endpoint, role or transport".into());
        }
        let root = match (peer, values.get("sslrootcert").copied()) {
            (None, Some("system")) => "system",
            (None, Some(ca)) => {
                secure_file(Path::new(ca), false, owner)?;
                ca
            }
            (Some(_), None) => "",
            _ => {
                return Err(
                    "Configure the PostgreSQL TLS root CA for the enrolled remote service".into(),
                );
            }
        };
        if let Some(pass) = values.get("passfile") {
            secure_file(Path::new(pass), true, owner)?;
        }
        // Explicit connection parameters override service defaults. The role and
        // database never become command options or SQL text.
        let mut params = vec![
            ("service", self.service.as_str()),
            ("host", host),
            ("port", port.as_str()),
            ("dbname", self.database.as_str()),
            ("user", self.user.as_str()),
            ("sslmode", mode),
            ("gssencmode", "disable"),
            ("connect_timeout", "6"),
            ("ssl_min_protocol_version", "TLSv1.2"),
            ("keepalives_idle", "20"),
            ("keepalives_interval", "10"),
            ("keepalives_count", "3"),
            ("tcp_user_timeout", "60000"),
            ("client_encoding", "UTF8"),
            ("application_name", "airgap-logical-backup"),
        ];
        if let Some(peer) = peer {
            params.push(("requirepeer", peer));
        } else {
            params.push(("sslrootcert", root));
        }
        let conninfo = params
            .into_iter()
            .map(|(k, v)| format!("{k}={}", conn_quote(v)))
            .collect::<Vec<_>>()
            .join(" ");
        Ok(Connection {
            service_file: self.service_file.clone(),
            conninfo,
        })
    }

    pub(super) fn probe(&self, marker: &str, budget: Duration) -> Res<()> {
        let tools = Tools::installed(Some(self.server_major));
        let conn = self.connection(0)?;
        let start = Instant::now();
        drop(self.lease(marker, &conn, &tools, budget)?);
        let left = budget.saturating_sub(start.elapsed());
        if left < Duration::from_secs(1) {
            return Err("PostgreSQL enrollment check exceeded its time budget".into());
        }
        tools.compatible(self.server_major, left)
    }

    pub(super) fn capture(&self, marker: &str, out: &Path, limit: u64) -> Res<i64> {
        self.capture_with(
            marker,
            out,
            limit,
            &Tools::installed(Some(self.server_major)),
            0,
        )
    }

    fn capture_with(
        &self,
        marker: &str,
        out: &Path,
        limit: u64,
        tools: &Tools,
        owner: u32,
    ) -> Res<i64> {
        let conn = self.connection(owner)?;
        tools.compatible(self.server_major, CHECK_TIMEOUT)?;
        let captured = now();
        let lease = self.lease(marker, &conn, tools, CHECK_TIMEOUT)?;
        let mut command = tools.command("pg_dump", BACKUP_TIMEOUT, Some(&conn));
        command
            .args([
                "--no-password",
                "--format=custom",
                "--encoding=UTF8",
                "--no-publications",
                "--no-subscriptions",
                "--lock-wait-timeout=10s",
            ])
            .arg(format!("--snapshot={}", lease.snapshot))
            .arg(format!("--dbname={}", conn.conninfo));
        let mut file = new_file(out)?;
        let mut child = Process::start(&mut command, false)?;
        let stdout = child
            .0
            .stdout
            .take()
            .ok_or("Missing PostgreSQL archive stream")?;
        hash_copy(stdout, &mut file, limit)?;
        child.success("PostgreSQL dump failed or was incomplete")?;
        file.sync_all()
            .map_err(|_| "Cannot sync the PostgreSQL archive")?;
        drop(lease);
        tools.verify(out, Some((&self.database, self.server_major)))?;
        Ok(captured)
    }

    fn lease(
        &self,
        marker: &str,
        conn: &Connection,
        tools: &Tools,
        budget: Duration,
    ) -> Res<Lease> {
        let mut command = tools.command("psql", BACKUP_TIMEOUT, Some(conn));
        command
            .args([
                "--no-psqlrc",
                "--no-password",
                "--quiet",
                "--tuples-only",
                "--no-align",
                "-v",
                "ON_ERROR_STOP=1",
            ])
            .arg(format!("--dbname={}", conn.conninfo));
        let mut process = Process::start(&mut command, true)?;
        let input = process
            .0
            .stdin
            .as_mut()
            .ok_or("Missing PostgreSQL session input")?;
        input
            .write_all(IDENTITY_QUERY.as_bytes())
            .map_err(|_| "Cannot request PostgreSQL source identity")?;
        let stdout = process
            .0
            .stdout
            .as_mut()
            .ok_or("Missing PostgreSQL session output")?;
        let bytes = identity_line(stdout, budget)?;
        let found: Identity = serde_json::from_slice(&bytes)
            .map_err(|_| "PostgreSQL did not return the enrolled identity")?;
        let tcp = matches!(self.endpoint, Endpoint::Tls { .. });
        if found.database != self.database
            || found.oid != self.database_oid
            || found.role != self.user
            || found.version / 10000 != u32::from(self.server_major)
            || found.marker != marker
            || found.tcp != tcp
            || found.tls != tcp
            || found.standby
            || !snapshot_id(&found.snapshot)
        {
            return Err("PostgreSQL primary identity, major version or negotiated transport does not match enrollment".into());
        }
        Ok(Lease {
            _session: process,
            snapshot: found.snapshot,
        })
    }
}

const IDENTITY_QUERY: &str = r#"
BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;
SET LOCAL search_path = pg_catalog;
SET LOCAL statement_timeout = '8s';
SET LOCAL lock_timeout = '4s';
SET LOCAL idle_in_transaction_session_timeout = '4h';
SELECT pg_catalog.json_build_object(
  'database', pg_catalog.current_database(), 'oid', d.oid::bigint, 'role', current_user,
  'version', pg_catalog.current_setting('server_version_num')::int,
  'marker', (SELECT source_id::text FROM airgap_backup.identity),
  'tcp', pg_catalog.inet_server_addr() IS NOT NULL,
  'tls', COALESCE((SELECT ssl FROM pg_catalog.pg_stat_ssl WHERE pid = pg_catalog.pg_backend_pid()), false),
  'standby', pg_catalog.pg_is_in_recovery(),
  'snapshot', pg_catalog.pg_export_snapshot()
) FROM pg_catalog.pg_database d WHERE d.datname = pg_catalog.current_database();
"#;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    database: String,
    oid: u32,
    role: String,
    version: u32,
    marker: String,
    tcp: bool,
    tls: bool,
    standby: bool,
    snapshot: String,
}

fn snapshot_id(value: &str) -> bool {
    value.len() <= 64
        && value.split('-').count() == 3
        && value
            .split('-')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn wait_read(fd: RawFd, until: Instant) -> Res<()> {
    loop {
        let ms = until
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(i32::MAX as u128) as i32;
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: pollfd is live and points to one initialized record.
        match unsafe { libc::poll(&mut pollfd, 1, ms) } {
            n if n > 0 => return Ok(()),
            0 => return Err("PostgreSQL source identity check timed out".into()),
            _ if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
            _ => return Err("Cannot read PostgreSQL source identity".into()),
        }
    }
}

fn identity_line(stdout: &mut std::process::ChildStdout, budget: Duration) -> Res<Vec<u8>> {
    let until = Instant::now() + budget;
    let mut out = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        wait_read(stdout.as_raw_fd(), until)?;
        let n = stdout
            .read(&mut buf)
            .map_err(|_| "Cannot read PostgreSQL source identity")?;
        if n == 0 {
            return Err("PostgreSQL source identity check failed".into());
        }
        if let Some(end) = buf[..n].iter().position(|b| *b == b'\n') {
            out.extend_from_slice(&buf[..end]);
            if out.len() <= MAX_IDENTITY {
                return Ok(out);
            }
            break;
        }
        out.extend_from_slice(&buf[..n]);
        if out.len() > MAX_IDENTITY {
            break;
        }
    }
    Err("PostgreSQL source identity exceeds its limit".into())
}

struct Lease {
    _session: Process,
    snapshot: String,
}

struct Process(Child);
impl Process {
    fn start(command: &mut Command, input: bool) -> Res<Self> {
        command
            .process_group(0)
            .stdin(if input { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map(Self)
            .map_err(|_| "Cannot start the installed PostgreSQL client".into())
    }

    fn success(&mut self, message: &str) -> Res<()> {
        if self.0.wait().is_ok_and(|status| status.success()) {
            Ok(())
        } else {
            Err(message.into())
        }
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        if self.0.try_wait().is_ok_and(|state| state.is_none()) {
            self.0.stdin.take();
            // SAFETY: the timeout wrapper owns this child PID and reaps the
            // PostgreSQL command after forwarding the signal to its group.
            unsafe {
                libc::kill(self.0.id() as i32, libc::SIGTERM);
            }
            let _ = self.0.wait();
        }
    }
}

struct ArchiveVersions {
    server: u8,
    writer: u8,
}

impl ArchiveVersions {
    fn from_toc(toc: &str) -> Res<Self> {
        let major = |prefix| {
            toc.lines()
                .find_map(|line| line.strip_prefix(prefix))
                .and_then(|v| v.split(['.', ' ']).next())
                .and_then(|v| v.parse::<u8>().ok())
                .filter(|&v| v > 0)
                .ok_or("Cannot identify the PostgreSQL source and archive writer versions")
        };
        let server = major(";     Dumped from database version: ")?;
        let writer = major(";     Dumped by pg_dump version: ")?;
        if writer < server {
            return Err("PostgreSQL archive writer is older than its reported source".into());
        }
        Ok(Self { server, writer })
    }

    fn recovery_hint(&self) -> String {
        format!(
            "Source PostgreSQL {}. Archive written by pg_dump {}. Rehearse with pg_restore {} on PostgreSQL {} or newer.",
            self.server, self.writer, self.writer, self.writer
        )
    }
}

struct Tools {
    bin: PathBuf,
    #[cfg(test)]
    library: Option<PathBuf>,
}
impl Tools {
    fn installed(preferred: Option<u8>) -> Self {
        let dir = |n: u8| Path::new(TOOLCHAIN).join(n.to_string()).join("bin");
        let available = |path: &Path| {
            ["psql", "pg_dump", "pg_restore"]
                .iter()
                .all(|name| path.join(name).is_file())
        };
        let bin = preferred
            .map(dir)
            .filter(|p| available(p))
            .or_else(|| (12..=19).rev().map(dir).find(|p| available(p)))
            .unwrap_or_else(|| PathBuf::from(BIN));
        Self {
            bin,
            #[cfg(test)]
            library: None,
        }
    }

    fn command(&self, name: &str, timeout: &str, connection: Option<&Connection>) -> Command {
        let mut command = crate::sys::isolated_cmd(SYSTEM_TIMEOUT);
        command
            .args(["--kill-after=5s", timeout])
            .arg(self.bin.join(name))
            .env("HOME", "/nonexistent")
            .env("PATH", "/usr/bin:/bin")
            .env("LC_ALL", "C")
            .env("PGSYSCONFDIR", "/nonexistent")
            .env("PGAPPNAME", "airgap-logical-backup");
        if let Some(conn) = connection {
            command.env("PGSERVICEFILE", &conn.service_file);
        }
        #[cfg(test)]
        if let Some(lib) = &self.library {
            command.env("LD_LIBRARY_PATH", lib);
        }
        command
    }

    fn compatible(&self, server: u8, budget: Duration) -> Res<()> {
        let until = Instant::now() + budget;
        let mut versions = Vec::new();
        for tool in ["pg_dump", "pg_restore"] {
            let seconds = until.saturating_duration_since(Instant::now()).as_secs();
            if seconds == 0 {
                return Err("PostgreSQL client version check timed out".into());
            }
            let timeout = format!("{seconds}s");
            let output = small_output(self.command(tool, &timeout, None).arg("--version"), 1_024)?;
            let major = std::str::from_utf8(&output)
                .ok()
                .and_then(|s| s.strip_prefix(&format!("{tool} (PostgreSQL) ")))
                .and_then(|s| s.split(['.', ' ']).next())
                .and_then(|s| s.parse::<u8>().ok())
                .ok_or("Cannot identify the installed PostgreSQL client version")?;
            versions.push(major);
        }
        if versions[0] < server || versions[0] != versions[1] {
            return Err("Install a matched pg_dump and pg_restore toolchain at least as new as the source server".into());
        }
        Ok(())
    }

    fn verify(&self, path: &Path, binding: Option<(&str, u8)>) -> Res<ArchiveVersions> {
        let mut header = [0; 5];
        File::open(path)
            .and_then(|mut f| f.read_exact(&mut header))
            .map_err(|_| "Cannot read the PostgreSQL archive header")?;
        if &header != b"PGDMP" {
            return Err("Invalid PostgreSQL custom archive header".into());
        }

        let toc = small_output(
            self.command("pg_restore", "2m", None)
                .arg("--list")
                .arg(path),
            MAX_TOC,
        )?;
        let toc =
            std::str::from_utf8(&toc).map_err(|_| "Cannot read the PostgreSQL archive catalog")?;
        if !toc.lines().any(|l| {
            l.split_whitespace()
                .collect::<Vec<_>>()
                .windows(4)
                .any(|w| w == ["TABLE", "DATA", "airgap_backup", "identity"])
        }) || !toc.lines().any(|l| l.trim_end() == ";     Format: CUSTOM")
        {
            return Err(
                "The PostgreSQL archive is missing its registered identity table data".into(),
            );
        }
        let versions = ArchiveVersions::from_toc(toc)?;
        if let Some((database, major)) = binding
            && (versions.server != major
                || !toc
                    .lines()
                    .any(|l| l.strip_prefix(";     dbname: ") == Some(database)))
        {
            return Err("The PostgreSQL archive catalog does not match the enrolled database and major version".into());
        }
        // Generate and discard the full restore script without connecting to a database.
        // This reads compressed table and large-object data as well as the table of contents.
        let status = self
            .command("pg_restore", BACKUP_TIMEOUT, None)
            .args(["--exit-on-error", "--file=/dev/null"])
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if status.is_ok_and(|s| s.success()) {
            Ok(versions)
        } else {
            Err("PostgreSQL archive data could not be decoded completely".into())
        }
    }
}

fn small_output(command: &mut Command, max: u64) -> Res<Vec<u8>> {
    let mut process = Process::start(command, false)?;
    let output = process
        .0
        .stdout
        .take()
        .ok_or("Missing PostgreSQL command output")?;
    let mut data = Vec::new();
    output
        .take(max + 1)
        .read_to_end(&mut data)
        .map_err(|_| "Cannot read PostgreSQL client output")?;
    if data.len() as u64 > max {
        return Err("PostgreSQL client output exceeds its limit".into());
    }
    process.success("PostgreSQL client could not verify the input")?;
    Ok(data)
}

pub(crate) fn verify(path: &Path) -> Res<()> {
    Tools::installed(None).verify(path, None).map(drop)
}

pub(super) fn recovery_hint(path: &Path) -> Res<String> {
    Ok(Tools::installed(None).verify(path, None)?.recovery_hint())
}
