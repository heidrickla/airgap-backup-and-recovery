//! Process, time, logging and state-file helpers.

use crate::operation_lock::OperationLock;
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

pub type Res<T> = Result<T, String>;

pub fn unix_now() -> u64 {
    let real = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    #[cfg(test)]
    let real = real + CLOCK_SKEW.with(std::cell::Cell::get);
    real
}

#[cfg(test)]
thread_local! {
    /// Seconds a test has moved this thread's clock forward.
    static CLOCK_SKEW: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Moves this test thread's clock `secs` ahead of the real one (0 restores it).
#[cfg(test)]
pub fn skew_clock(secs: u64) {
    CLOCK_SKEW.with(|c| c.set(secs));
}

/// Days since 1970-01-01 to (year, month, day), Howard Hinnant's civil_from_days.
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn parts(t: u64) -> (i64, u32, u32, u64, u64, u64) {
    let (y, m, d) = civil((t / 86_400) as i64);
    let s = t % 86_400;
    (y, m, d, s / 3600, (s % 3600) / 60, s % 60)
}

/// RFC 3339 UTC, `2026-11-16T01:30:00Z`.
pub fn rfc3339(t: u64) -> String {
    let (y, m, d, hh, mm, ss) = parts(t);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

/// Run stamp, `20261116-013000`, the same shape as the weekly job's export directories.
pub fn stamp(t: u64) -> String {
    let (y, m, d, hh, mm, ss) = parts(t);
    format!("{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}")
}

pub fn valid_stamp(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 15
        && b[8] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 8 || c.is_ascii_digit())
}

pub fn log(msg: &str) {
    let t = unix_now();
    let (_, _, _, hh, mm, ss) = parts(t);
    println!("[{hh:02}:{mm:02}:{ss:02}] {msg}");
    let _ = std::io::stdout().flush();
}

/// Reads `KEY=value` lines (the shape of creds.env). Values are never logged.
pub fn read_env_file(path: &str) -> Res<BTreeMap<String, String>> {
    let text = fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    Ok(parse_env(&text))
}

/// The logins this server holds: `creds.env`, then those kept for systems and destinations
/// connected in the Console, which only add names that `creds.env` leaves unset.
pub fn read_credentials(path: &str) -> Res<BTreeMap<String, String>> {
    add_stored(read_env_file(path), &crate::credentials::Store::system())
}

fn add_stored(
    file: Res<BTreeMap<String, String>>,
    store: &crate::credentials::Store,
) -> Res<BTreeMap<String, String>> {
    let stored = store.load();
    // On stderr: some commands answer with JSON on stdout.
    for problem in stored.problems() {
        eprintln!("{problem}");
    }
    let names = stored.names();
    // Without a creds.env the stored logins are enough; with neither, its error stands.
    let mut all = match file {
        Err(e) if names.is_empty() => return Err(e),
        file => file.unwrap_or_default(),
    };
    for name in names {
        if all.get(name).is_some_and(|v| !v.is_empty()) {
            continue;
        }
        match stored.get(name) {
            Ok(Some(value)) => {
                all.insert(name.into(), value.into());
            }
            Ok(None) => {}
            Err(e) => eprintln!("{e}"),
        }
    }
    Ok(all)
}

pub fn parse_env(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        if let Some((k, v)) = line.split_once('=') {
            out.insert(k.trim().to_string(), unquote(v.trim()));
        }
    }
    out
}

/// A value as the shell reads it: `'...'` literal, `"..."` with `\"` and `\\`, `\x` outside
/// quotes, joined. A writer using Python's `shlex.quote` puts a single quote in a value as
/// `'"'"'`.
fn unquote(v: &str) -> String {
    let mut out = String::new();
    let mut it = v.chars();
    while let Some(c) = it.next() {
        match c {
            '\'' => out.extend(it.by_ref().take_while(|&x| x != '\'')),
            '"' => {
                while let Some(x) = it.next() {
                    match x {
                        '"' => break,
                        '\\' => match it.next() {
                            Some(y @ ('"' | '\\' | '$' | '`')) => out.push(y),
                            Some(y) => {
                                out.push('\\');
                                out.push(y);
                            }
                            None => out.push('\\'),
                        },
                        x => out.push(x),
                    }
                }
            }
            '\\' => out.extend(it.next()),
            c => out.push(c),
        }
    }
    out
}

pub struct Out {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Out {
    pub fn ok(&self) -> bool {
        self.code == 0
    }
    /// First 300 characters of stderr then stdout, for an error message.
    pub fn why(&self) -> String {
        let s = format!("{} {}", self.stderr.trim(), self.stdout.trim());
        let s = s.trim();
        s.chars().take(300).collect()
    }
}

/// Runs a prepared command to completion with stdout and stderr captured separately.
pub fn capture(cmd: &mut Command) -> Res<Out> {
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|e| crate::exec::not_started(cmd, &e))?;
    Ok(Out {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// Like `capture`, but a non-zero exit is an error naming `what`.
pub fn checked(cmd: &mut Command, what: &str) -> Res<Out> {
    let o = capture(cmd)?;
    if o.ok() {
        Ok(o)
    } else {
        Err(format!("{what} failed (exit {}): {}", o.code, o.why()))
    }
}

/// The per-file lock beside a state file, `<dir>/.<name>.lock`, held across one whole write or
/// read-modify-write so two writers never interleave and neither loses the other's update.
pub fn state_lock(path: &Path) -> Res<OperationLock> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("state");
    let lp = dir.join(format!(".{name}.lock"));
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lp)
        .map_err(|e| format!("lock file {}: {e}", lp.display()))?;
    let f = OperationLock::of(f);
    f.lock()
        .map_err(|e| format!("lock {}: {e}", lp.display()))?;
    Ok(f)
}

/// Writes bytes to a temp file with a random name in the target's directory, syncs it, renames
/// it into place and syncs the directory, so a reader sees the old file or the new one, whole,
/// even across a crash. A failed write leaves the old file and removes its temp file. The caller
/// holds the file's lock.
pub fn write_file_atomic(path: &Path, body: &[u8]) -> Res<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    // Preflight: the write's own size plus a little; no floor, since the state file that is
    // refused could be the one carrying the low-space alert.
    if let Ok(free) = crate::space::free_bytes(dir) {
        crate::space::require(
            crate::space::disk_of(path).label,
            free,
            body.len() as u64 + crate::space::STATE_SLACK,
            0,
        )
        .map_err(|e| format!("{e} (writing {})", path.display()))?;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("state");
    let tmp = dir.join(format!(
        ".{name}.{}.tmp",
        crate::store::crypto::to_hex(&crate::store::crypto::random::<8>())
    ));
    let written = (|| -> Res<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| crate::space::explain(&tmp, "create", &e))?;
        f.write_all(body)
            .map_err(|e| crate::space::explain(&tmp, "write", &e))?;
        f.sync_all()
            .map_err(|e| crate::space::explain(&tmp, "sync", &e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644));
        }
        fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
        return written;
    }
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Writes a state file whole; the caller holds its lock (`state_lock`).
pub fn write_json_locked(path: &Path, value: &serde_json::Value) -> Res<()> {
    let body = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    write_file_atomic(path, &body)
}

/// Writes a state file whole under its lock (see `write_file_atomic`).
pub fn write_json_atomic(path: &Path, value: &serde_json::Value) -> Res<()> {
    let _l = state_lock(path)?;
    write_json_locked(path, value)
}

/// Reads a state file: `Ok(None)` when it does not exist, an error naming the file when it
/// exists but cannot be read, is not JSON or is not a JSON object (every state file is one).
/// Unreadable is never taken for empty.
pub fn read_json(path: &Path) -> Res<Option<serde_json::Value>> {
    read_json_shaped(path, "a JSON object", |_| true)
}

/// `read_json` for a file whose value decides something: accepted only when it is an object and
/// `ok` holds; any other shape is unreadable, so nothing acts on it as if empty.
pub fn read_json_shaped(
    path: &Path,
    shape: &str,
    ok: impl Fn(&serde_json::Value) -> bool,
) -> Res<Option<serde_json::Value>> {
    let unreadable = |why: String| {
        format!(
            "state file {} is unreadable ({why}); nothing that depends on it is done until it is repaired or removed",
            path.display()
        )
    };
    match fs::read(path) {
        Ok(b) => match serde_json::from_slice::<serde_json::Value>(&b) {
            Ok(v) if v.is_object() && ok(&v) => Ok(Some(v)),
            Ok(_) => Err(unreadable(format!("not {shape}"))),
            Err(e) => Err(unreadable(format!("not JSON: {e}"))),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!(
            "state file {} is unreadable ({e}); nothing that depends on it is done until it is repaired or removed",
            path.display()
        )),
    }
}

/// Read-modify-write of a state file under its lock. `f` gets the current value (`None` when the
/// file does not exist); an unreadable file is an error and `f` is not called.
pub fn update_json(
    path: &Path,
    f: impl FnOnce(Option<serde_json::Value>) -> Res<serde_json::Value>,
) -> Res<serde_json::Value> {
    update_json_with(path, |cur| f(cur?))
}

/// As `update_json`, but `f` also sees an unreadable file's error and decides: for files that are
/// wholly derived and can be rebuilt (backups.json, mounts.json).
pub fn update_json_with(
    path: &Path,
    f: impl FnOnce(Res<Option<serde_json::Value>>) -> Res<serde_json::Value>,
) -> Res<serde_json::Value> {
    let _l = state_lock(path)?;
    let v = f(read_json(path))?;
    write_json_locked(path, &v)?;
    Ok(v)
}

/// Appends one record to a line-per-record file (`runs.jsonl`, `journal.jsonl`, ...). A torn last
/// line (a crash or a full disk mid-write) is ended first, so the new record starts on a line of
/// its own and is never lost with the torn one. `sync` syncs it before returning.
pub fn append_line(path: &Path, record: &[u8], sync: bool) -> Res<()> {
    use std::io::{Read, Seek, SeekFrom};
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    }
    let mut f = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut line = Vec::with_capacity(record.len() + 2);
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len > 0 {
        let mut last = [0u8; 1];
        if f.seek(SeekFrom::Start(len - 1)).is_ok()
            && f.read_exact(&mut last).is_ok()
            && last[0] != b'\n'
        {
            line.push(b'\n');
        }
    }
    line.extend_from_slice(record);
    line.push(b'\n');
    f.write_all(&line)
        .and_then(|_| if sync { f.sync_data() } else { Ok(()) })
        .map_err(|e| crate::space::explain(path, "append", &e))
}

/// Every line of a line-per-record file that parses as `T`, read as bytes, so a torn line, even
/// one cut inside a character, costs only itself. A missing file has none; a file that cannot be
/// read is an error naming it, never taken for empty.
pub fn read_lines<T: serde::de::DeserializeOwned>(path: &Path) -> Res<Vec<T>> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    Ok(bytes
        .split(|b| *b == b'\n')
        .filter_map(|l| serde_json::from_slice(l).ok())
        .collect())
}

/// Appends one JSON line to a history file.
pub fn append_jsonl(path: &Path, value: &serde_json::Value) -> Res<()> {
    let line = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    append_line(path, &line, false)
}

/// Opens (creating) a lock file and takes it, shared or exclusive. When it is busy, says so and
/// waits.
pub fn lock_at(path: &Path, shared: bool, what: &str) -> Res<OperationLock> {
    let f = lock_file(path)?;
    let got = if shared {
        f.try_lock_shared().is_ok()
    } else {
        f.try_lock().is_ok()
    };
    if !got {
        log(&format!("{what} is held elsewhere; waiting"));
        if shared { f.lock_shared() } else { f.lock() }
            .map_err(|e| format!("lock {}: {e}", path.display()))?;
    }
    Ok(f)
}

fn lock_file(path: &Path) -> Res<OperationLock> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    }
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|e| format!("lock file {}: {e}", path.display()))?;
    Ok(OperationLock::of(f))
}

/// Takes a lock for itself alone, or returns None at once while anyone has it.
pub fn try_lock_at(path: &Path) -> Res<Option<OperationLock>> {
    let f = lock_file(path)?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => Err(format!("lock {}: {e}", path.display())),
    }
}

/// One engine job at a time (backup, boot check, instant recovery): an exclusive lock on
/// `/run/airgap-engine/engine.lock`, waited for, released when the returned file drops.
pub fn engine_lock() -> Res<OperationLock> {
    lock_at(
        Path::new("/run/airgap-engine/engine.lock"),
        false,
        "the engine lock",
    )
}

pub const GC_LOCK: &str = "/run/airgap-engine/gc.lock";

/// The GC lock. GC holds it exclusively. Every reader of the store holds it shared for as long as
/// it reads (verify, check-restore, restore, list) or, for a mount, while it loads the snapshot
/// and the pack index; GC then pins the packs a mount reads through.
pub fn gc_lock(shared: bool) -> Res<OperationLock> {
    lock_at(Path::new(GC_LOCK), shared, "the GC lock")
}

pub fn gb(bytes: u64) -> f64 {
    (bytes as f64 / 1e9 * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_794_700_800), "2026-11-15T00:00:00Z");
        assert_eq!(stamp(1_794_706_200), "20261115-013000");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn stamps() {
        assert!(valid_stamp("20261116-013000"));
        assert!(!valid_stamp("2026/11/16 01:30"));
        assert!(!valid_stamp("20261116013000"));
        assert!(!valid_stamp("20261116-01300a"));
    }

    fn temp(tag: &str) -> crate::testdir::TempDir {
        crate::testdir::TempDir::new(&format!("util-{tag}"))
    }

    /// Many writers of one state file, each with its own descriptor, and a reader beside them:
    /// every write succeeds and every read parses (no torn or interleaved file is ever renamed
    /// into place).
    #[test]
    fn concurrent_writers_never_leave_a_torn_state_file() {
        let d = temp("writers");
        let path = d.join("proxies.json");
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader = {
            let (path, done) = (path.clone(), done.clone());
            std::thread::spawn(move || {
                let mut reads = 0;
                while !done.load(std::sync::atomic::Ordering::SeqCst) {
                    match read_json(&path) {
                        Ok(_) => reads += 1,
                        Err(e) => panic!("a reader saw a torn file: {e}"),
                    }
                }
                reads
            })
        };
        let writers: Vec<_> = (0..8)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for n in 0..40 {
                        let pad = format!("{i}").repeat(20_000 + n * 97);
                        write_json_atomic(
                            &path,
                            &serde_json::json!({"writer": i, "n": n, "pad": pad}),
                        )
                        .unwrap_or_else(|e| panic!("writer {i}: {e}"));
                    }
                })
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(reader.join().unwrap() > 0);
        let v = read_json(&path).unwrap().unwrap();
        let w = v["writer"].as_u64().unwrap().to_string();
        assert!(
            v["pad"]
                .as_str()
                .unwrap()
                .chars()
                .all(|c| c.to_string() == w)
        );
        // No temp file is left behind.
        let left: Vec<_> = fs::read_dir(&d)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    /// Read-modify-write under the per-file lock loses no update.
    #[test]
    fn concurrent_updates_lose_nothing() {
        let d = temp("updates");
        let path = d.join("instant.json");
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for _ in 0..25 {
                        update_json(&path, |cur| {
                            let mut v = cur.unwrap_or_else(|| serde_json::json!({"n": 0}));
                            let n = v["n"].as_u64().unwrap();
                            // Widen the window between the read and the write.
                            std::thread::yield_now();
                            v["n"] = serde_json::json!(n + 1);
                            v["last"] = serde_json::json!(i);
                            Ok(v)
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(read_json(&path).unwrap().unwrap()["n"], 200);
    }

    /// A missing state file reads as absent; an unreadable one is an error that names it, and an
    /// update of it neither runs nor overwrites it.
    #[test]
    fn unreadable_state_is_not_missing_state() {
        let d = temp("unreadable");
        let path = d.join("instant.json");
        assert_eq!(read_json(&path).unwrap(), None);
        fs::write(&path, b"{\"vms\": {\"secrets\": {\"status\": \"runn").unwrap();
        let e = read_json(&path).unwrap_err();
        assert!(
            e.contains("instant.json") && e.contains("unreadable"),
            "{e}"
        );
        let r = update_json(&path, |_| Ok(serde_json::json!({"vms": {}})));
        assert!(r.is_err());
        assert_eq!(
            fs::read(&path).unwrap(),
            b"{\"vms\": {\"secrets\": {\"status\": \"runn"
        );
        // A derived file may choose to rebuild.
        let v = update_json_with(&path, |cur| {
            assert!(cur.is_err());
            Ok(serde_json::json!({"rebuilt": true}))
        })
        .unwrap();
        assert_eq!(v["rebuilt"], true);
    }

    /// A line cut short by a crash or a full disk must not swallow the next row appended after
    /// it: runs.jsonl is what the console's run alerts and their clearing read.
    #[test]
    fn a_row_appended_after_a_torn_line_is_read() {
        let d = temp("jsonl");
        let p = d.join("runs.jsonl");
        append_jsonl(&p, &serde_json::json!({"run": "a"})).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&p)
            .unwrap()
            .write_all(b"{\"run\": \"b\", \"ok\": tr")
            .unwrap();
        append_jsonl(&p, &serde_json::json!({"run": "c"})).unwrap();
        let runs: Vec<String> = fs::read(&p)
            .unwrap()
            .split(|b| *b == b'\n')
            .filter_map(|l| serde_json::from_slice::<serde_json::Value>(l).ok())
            .filter_map(|v| v["run"].as_str().map(str::to_string))
            .collect();
        assert_eq!(runs, ["a", "c"]);
    }

    #[test]
    fn a_shared_lock_keeps_the_exclusive_one_out() {
        let d = temp("locks");
        let p = d.join("gc.lock");
        let reader = lock_at(&p, true, "test").unwrap();
        let second_reader = lock_at(&p, true, "test").unwrap();
        let gc = OperationLock::of(fs::OpenOptions::new().write(true).open(&p).unwrap());
        assert!(gc.try_lock().is_err(), "GC got the lock under a reader");
        drop((reader, second_reader));
        assert!(gc.try_lock().is_ok());
    }

    #[test]
    fn stored_logins_only_add_what_creds_env_leaves_unset() {
        let d = crate::testdir::TempDir::new("stored-logins");
        let store = crate::credentials::Store::at(d.join("credentials.d"));
        let missing = || Err::<BTreeMap<String, String>, _>("cannot read creds.env".to_string());
        let file = || parse_env("VCENTER_PASSWORD=file\nVCENTER_USERNAME=\nOTHER_KEY=x\n");
        // With nothing connected, both the values and the error are creds.env's own.
        assert_eq!(add_stored(Ok(file()), &store), Ok(file()));
        assert_eq!(add_stored(missing(), &store), missing());
        store
            .write(
                "sys-00000001",
                &[("VCENTER_PASSWORD", "stored"), ("VCENTER_USERNAME", "u")],
            )
            .unwrap();
        let all = add_stored(Ok(file()), &store).unwrap();
        assert_eq!(all["VCENTER_PASSWORD"], "file");
        assert_eq!(all["VCENTER_USERNAME"], "u");
        assert_eq!(all["OTHER_KEY"], "x");
        assert_eq!(
            add_stored(missing(), &store).unwrap()["VCENTER_PASSWORD"],
            "stored"
        );
    }

    #[test]
    fn env_lines() {
        let e = parse_env("# c\nA=1\nexport B=\"two words\"\nC='x'\n\nbad line\n");
        assert_eq!(e.get("A").map(String::as_str), Some("1"));
        assert_eq!(e.get("B").map(String::as_str), Some("two words"));
        assert_eq!(e.get("C").map(String::as_str), Some("x"));
        assert_eq!(e.len(), 3);
        // As a writer using Python's shlex.quote writes them: a quote, spaces, a dollar.
        let e = parse_env("P='it'\"'\"'s a $pw'\nQ=plain\nR=\"a\\\"b\"\n");
        assert_eq!(e.get("P").map(String::as_str), Some("it's a $pw"));
        assert_eq!(e.get("Q").map(String::as_str), Some("plain"));
        assert_eq!(e.get("R").map(String::as_str), Some("a\"b"));
    }
}
