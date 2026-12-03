//! Remote hash workers: `airgap-engine hash-worker` on a GPU host, reached through ssh with a
//! dedicated key whose `authorized_keys` line forces that one command (no pty, no forwarding).
//!
//! Protocol on the worker's stdin and stdout, integers little-endian:
//!
//! - `S`: status. Reply `u32 len` and a JSON object `{free, reason, backend, measured}`.
//! - `H u32 n (u32 len, bytes){n}`: hash n chunks. Reply `u64 compute_nanos` then n 32-byte hashes.
//! - `T`: as `H`, but the worker flips a bit of the first hash: the self-test's wrong answer.
//! - `Q`: quit.
//!
//! The worker keeps one batch in memory and writes nothing to disk.

use std::io::{BufReader, BufWriter, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::hash::{Cpu, HashBackend, Id, cpu_hash};
use crate::util::{Res, log};

/// Largest chunk a worker accepts (the chunker's maximum is 4 MiB).
const MAX_CHUNK: usize = 16 << 20;
const MAX_BATCH: u32 = 4096;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerConf {
    pub name: String,
    /// `user@address`
    pub ssh: String,
    /// The private key whose `authorized_keys` line forces the worker command.
    pub key: String,
    /// How the host's availability is read: `status-command` (the worker runs the status command
    /// its own `--gate-command` names), `gpumonitor` (the engine reads `gpumonitor` below), or
    /// `none`.
    pub gate: String,
    #[serde(default)]
    pub gpumonitor: Option<String>,
    /// The card the worker would use, for the gpumonitor gate.
    #[serde(default)]
    pub card: Option<u32>,
    /// The voice bridge's health URL: a live call makes the host busy (gpumonitor gate).
    #[serde(default)]
    pub voice: Option<String>,
    /// The worker host's pinned key; default `KNOWN_HOSTS`.
    #[serde(default)]
    pub known_hosts: Option<String>,
    /// Sent as the ssh command, which the forced command reads: `backend=gpu` pins the worker's
    /// GPU, `backend=cpu` its CPU; absent, the worker's own `--backend` applies.
    #[serde(default)]
    pub request: Option<String>,
}

/// Where the worker keys and their hosts' pinned keys live on the backups VM (root, 0600).
pub const KNOWN_HOSTS: &str = "/var/lib/airgap-engine/hashkeys/known_hosts";

/// How a worker host's availability is judged.
#[derive(Debug, Clone)]
pub enum Gate {
    None,
    /// A status command on the worker's own host, whose JSON reports on `host`.
    Command {
        command: String,
        host: String,
    },
    /// gpumonitor's snapshot of one card, and optionally the voice bridge.
    Rack {
        gpumonitor: String,
        card: u32,
        voice: Option<String>,
    },
}

impl Gate {
    pub fn check(&self) -> (bool, String) {
        match self {
            Gate::None => (true, "free".into()),
            Gate::Command { command, host } => gate_command(command, host),
            Gate::Rack {
                gpumonitor,
                card,
                voice,
            } => rack_status(gpumonitor, *card, voice.as_deref()),
        }
    }
}

pub fn load_confs(path: &str) -> Vec<WorkerConf> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// A connection to one worker through ssh. A watchdog kills the session when a call overruns.
pub struct Remote {
    pub name: String,
    child: Child,
    stdin: BufWriter<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    deadline: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    started: Instant,
}

impl Remote {
    pub fn connect(c: &WorkerConf) -> Res<Self> {
        Self::connect_with(c, c.request.as_deref())
    }

    /// `request` is the one word the forced command accepts from the client: `backend=cpu`,
    /// `backend=gpu` or `backend=auto` (see `requested_backend`).
    pub fn connect_with(c: &WorkerConf, request: Option<&str>) -> Res<Self> {
        let mut cmd = Command::new("ssh");
        cmd.args([
            "-i",
            &c.key,
            "-o",
            "BatchMode=yes",
            "-o",
            "IdentitiesOnly=yes",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            &format!(
                "UserKnownHostsFile={}",
                c.known_hosts.as_deref().unwrap_or(KNOWN_HOSTS)
            ),
            "-o",
            "StrictHostKeyChecking=yes",
            "-T",
            &c.ssh,
        ]);
        if let Some(r) = request {
            cmd.arg(r);
        }
        Self::spawn(&c.name, cmd)
    }

    /// A worker run as a local process (tests and the self-test's corrupting worker).
    pub fn spawn(name: &str, mut cmd: Command) -> Res<Self> {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("{name}: cannot start: {e}"))?;
        let stdin = BufWriter::with_capacity(1 << 20, child.stdin.take().ok_or("stdin")?);
        let stdout = BufReader::new(child.stdout.take().ok_or("stdout")?);
        let deadline = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        let (d, s, pid) = (deadline.clone(), stop.clone(), child.id());
        std::thread::spawn(move || {
            while !s.load(Ordering::Relaxed) {
                let dl = d.load(Ordering::Relaxed);
                if dl != 0 && started.elapsed().as_millis() as u64 > dl {
                    // SAFETY: kill(2) on our own child's pid; no memory is touched.
                    unsafe {
                        libc::kill(pid as i32, libc::SIGKILL);
                    }
                    return;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        Ok(Remote {
            name: name.to_string(),
            child,
            stdin,
            stdout,
            deadline,
            stop,
            started,
        })
    }

    fn arm(&self, limit: Duration) {
        let at = self.started.elapsed() + limit;
        self.deadline
            .store(at.as_millis() as u64, Ordering::Relaxed);
    }

    fn disarm(&self) {
        self.deadline.store(0, Ordering::Relaxed);
    }

    pub fn status(&mut self) -> Res<Value> {
        self.arm(Duration::from_secs(30));
        let r = (|| {
            self.stdin.write_all(b"S").map_err(io)?;
            self.stdin.flush().map_err(io)?;
            let n = read_u32(&mut self.stdout)? as usize;
            if n > 1 << 16 {
                return Err("status reply too large".into());
            }
            let mut b = vec![0u8; n];
            self.stdout.read_exact(&mut b).map_err(io)?;
            serde_json::from_slice(&b).map_err(|e| format!("status JSON: {e}"))
        })();
        self.disarm();
        r.map_err(|e| format!("{}: {e}", self.name))
    }

    /// Hashes a batch remotely; returns the hashes and the worker's own compute time.
    pub fn hash(&mut self, chunks: &[&[u8]]) -> Res<(Vec<Id>, Duration)> {
        self.hash_op(b'H', chunks)
    }

    pub fn hash_op(&mut self, op: u8, chunks: &[&[u8]]) -> Res<(Vec<Id>, Duration)> {
        let bytes: usize = chunks.iter().map(|c| c.len()).sum();
        // Generous: 5 MB/s plus 30 s.
        self.arm(Duration::from_secs(30 + (bytes / 5_000_000) as u64));
        let r = (|| {
            self.stdin.write_all(&[op]).map_err(io)?;
            self.stdin
                .write_all(&(chunks.len() as u32).to_le_bytes())
                .map_err(io)?;
            for c in chunks {
                self.stdin
                    .write_all(&(c.len() as u32).to_le_bytes())
                    .map_err(io)?;
                self.stdin.write_all(c).map_err(io)?;
            }
            self.stdin.flush().map_err(io)?;
            let mut t = [0u8; 8];
            self.stdout.read_exact(&mut t).map_err(io)?;
            let mut out = Vec::with_capacity(chunks.len());
            for _ in chunks {
                let mut h = [0u8; 32];
                self.stdout.read_exact(&mut h).map_err(io)?;
                out.push(h);
            }
            Ok((out, Duration::from_nanos(u64::from_le_bytes(t))))
        })();
        self.disarm();
        r.map_err(|e: String| format!("{}: {e}", self.name))
    }

    pub fn close(mut self) {
        let _ = self.stdin.write_all(b"Q");
        let _ = self.stdin.flush();
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn io(e: std::io::Error) -> String {
    e.to_string()
}

fn read_u32(r: &mut impl Read) -> Res<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).map_err(io)?;
    Ok(u32::from_le_bytes(b))
}

/// Batches up to this size are re-hashed whole.
pub const CHECK_ALL_UP_TO: usize = 8;

/// Indices to re-hash on the CPU: all of a small batch, else a random quarter (at least 8).
pub fn sample_indices(n: usize) -> Vec<usize> {
    if n == 0 {
        return vec![];
    }
    let k = n.div_ceil(4).max(CHECK_ALL_UP_TO).min(n);
    let mut idx: Vec<usize> = (0..n).collect();
    let r: [u8; 32] = crate::store::crypto::random();
    let mut x = u64::from_le_bytes(r[..8].try_into().expect("8 bytes")) | 1;
    for i in 0..k {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let j = i + (x as usize) % (n - i);
        idx.swap(i, j);
    }
    idx.truncate(k);
    idx
}

/// Re-hashes the chosen chunks on the CPU; any difference is an error naming the chunk.
pub fn sample_check(chunks: &[&[u8]], got: &[Id], which: &[usize]) -> Res<usize> {
    if got.len() != chunks.len() {
        return Err(format!(
            "worker returned {} hashes for {} chunks",
            got.len(),
            chunks.len()
        ));
    }
    for &i in which {
        if cpu_hash(chunks[i]) != got[i] {
            return Err(format!("hash mismatch on chunk {i} of {}", chunks.len()));
        }
    }
    Ok(which.len())
}

/// The worker side. `backend` hashes; `measured` (the startup benchmark, if any) goes into the
/// status; `corrupt_one` (tests only) flips a bit of the first hash of every batch.
pub fn serve(
    backend: &dyn HashBackend,
    measured: &Value,
    gate: &Gate,
    corrupt_one: bool,
) -> Res<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut r = BufReader::with_capacity(1 << 20, stdin.lock());
    let mut w = BufWriter::new(stdout.lock());
    loop {
        let mut op = [0u8; 1];
        if r.read_exact(&mut op).is_err() {
            return Ok(());
        }
        match op[0] {
            b'S' => {
                let (free, reason) = gate.check();
                let body = serde_json::to_vec(&json!({
                    "free": free, "reason": reason, "backend": backend.name(),
                    "measured": measured,
                }))
                .map_err(|e| e.to_string())?;
                w.write_all(&(body.len() as u32).to_le_bytes())
                    .map_err(io)?;
                w.write_all(&body).map_err(io)?;
                w.flush().map_err(io)?;
            }
            op @ (b'H' | b'T') => {
                let n = read_u32(&mut r)?;
                if n > MAX_BATCH {
                    return Err("batch too large".into());
                }
                let mut chunks = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    let len = read_u32(&mut r)? as usize;
                    if len > MAX_CHUNK {
                        return Err("chunk too large".into());
                    }
                    let mut b = vec![0u8; len];
                    r.read_exact(&mut b).map_err(io)?;
                    chunks.push(b);
                }
                let refs: Vec<&[u8]> = chunks.iter().map(Vec::as_slice).collect();
                let t = Instant::now();
                let mut hashes = backend.hash_batch(&refs)?;
                let nanos = t.elapsed().as_nanos() as u64;
                if (corrupt_one || op == b'T')
                    && let Some(h) = hashes.first_mut()
                {
                    h[0] ^= 1;
                }
                w.write_all(&nanos.to_le_bytes()).map_err(io)?;
                for h in &hashes {
                    w.write_all(h).map_err(io)?;
                }
                w.flush().map_err(io)?;
            }
            b'Q' => return Ok(()),
            _ => return Err("unknown request".into()),
        }
    }
}

/// The backend a client asked for through ssh (`SSH_ORIGINAL_COMMAND` under a forced command):
/// nothing, or exactly `backend=cpu|gpu|auto`. Anything else is refused.
pub fn requested_backend(original: Option<&str>) -> Res<Option<&str>> {
    match original.map(str::trim) {
        None | Some("") => Ok(None),
        Some(r) => match r.strip_prefix("backend=") {
            Some(b @ ("cpu" | "gpu" | "auto")) => Ok(Some(b)),
            _ => Err(format!("refused request {r:?}")),
        },
    }
}

/// `<command> status --json` on the worker's own host must call `host` free with no GPU job and
/// no voice call; anything unreadable counts as busy.
fn gate_command(command: &str, host: &str) -> (bool, String) {
    match Command::new(command).args(["status", "--json"]).output() {
        Ok(o) if o.status.success() => match serde_json::from_slice::<Value>(&o.stdout) {
            Ok(v) => status_verdict(&v, host),
            Err(e) => (false, format!("status command output unreadable: {e}")),
        },
        Ok(o) => (false, format!("status command exited {}", o.status)),
        Err(e) => (false, format!("status command not run: {e}")),
    }
}

/// The status command's verdict on `host`: `{"hosts": [{"host", "verdict", "gpu": {"jobs": []},
/// "router": {"voice": 0}}]}`; free only with verdict `free`, no GPU job and no voice call.
pub fn status_verdict(v: &Value, host: &str) -> (bool, String) {
    let Some(h) = v["hosts"]
        .as_array()
        .and_then(|a| a.iter().find(|h| h["host"] == host))
    else {
        return (false, format!("{host} not in the status command's output"));
    };
    let jobs = h["gpu"]["jobs"].as_array().map(Vec::len).unwrap_or(1);
    let voice = h["router"]["voice"].as_u64().unwrap_or(1);
    let verdict = h["verdict"].as_str().unwrap_or("unknown");
    if verdict == "free" && jobs == 0 && voice == 0 {
        (true, "free".into())
    } else if voice > 0 {
        (false, "busy: voice call".into())
    } else if jobs > 0 {
        (false, format!("busy: {jobs} GPU job(s)"))
    } else {
        (false, format!("busy: status verdict {verdict}"))
    }
}

/// Free GPU memory a card must keep for the worker to use it.
pub const MIN_FREE_VRAM: u64 = 1 << 30;

/// gpumonitor's snapshot of one card, by the same rule as the status command: the
/// resident model servers (llama-server, vLLM) may be loaded but must be idle; any other
/// process, an active or unknown server, a gpumonitor error or under 1 GiB free means busy.
/// The worker's own process (`airgap-engine`) does not count.
pub fn gpumonitor_verdict(v: &Value, card: u32) -> (bool, String, Option<String>) {
    if v["errors"].as_array().is_some_and(|e| !e.is_empty()) {
        return (
            false,
            format!("gpumonitor unreadable: {}", v["errors"]),
            None,
        );
    }
    let Some(g) = v["gpus"].as_array().and_then(|a| {
        a.iter()
            .find(|g| g["index"].as_u64() == Some(u64::from(card)))
    }) else {
        return (false, format!("card {card} not in gpumonitor"), None);
    };
    let name = g["name"].as_str().map(str::to_string);
    let mut why = Vec::new();
    for p in g["processes"].as_array().into_iter().flatten() {
        let n = p["name"].as_str().unwrap_or("?");
        let low = n.to_lowercase();
        if low.contains("airgap-engine") {
            continue;
        }
        let m = p["models"][0]["name"].as_str().unwrap_or("");
        let label = if m.is_empty() {
            n.to_string()
        } else {
            format!("{n} ({m})")
        };
        let resident = low.contains("llama-server") || low.contains("vllm");
        match p["activity"].as_str() {
            Some("idle") if resident => {}
            Some(a) if resident => why.push(format!("{label} {a}")),
            _ if resident => why.push(format!("{label} activity unknown")),
            _ => why.push(format!("GPU job {label}")),
        }
    }
    let total = g["mem_total"].as_u64().unwrap_or(0);
    let used = g["mem_used"].as_u64().unwrap_or(u64::MAX);
    let free = total.saturating_sub(used);
    if free < MIN_FREE_VRAM {
        why.push(format!("{} MiB free on the card", free >> 20));
    }
    if why.is_empty() {
        (true, "free".into(), name)
    } else {
        (false, format!("busy: {}", why.join(", ")), name)
    }
}

/// The voice bridge's health: any live session means busy; unreadable means busy.
pub fn voice_verdict(v: &Value) -> (bool, String) {
    match v["live_sessions"].as_u64() {
        Some(0) => (true, "free".into()),
        Some(n) => (false, format!("busy: voice call ({n} live)")),
        None => (false, "voice bridge health unreadable".into()),
    }
}

/// A rack host's availability: gpumonitor's card, then the voice bridge.
pub fn rack_status(gpumonitor: &str, card: u32, voice: Option<&str>) -> (bool, String) {
    let (free, why) = match http_get_json(gpumonitor) {
        Ok(v) => {
            let (f, w, _) = gpumonitor_verdict(&v, card);
            (f, w)
        }
        Err(e) => (false, format!("gpumonitor unreadable: {e}")),
    };
    if !free {
        return (free, why);
    }
    match voice.map(http_get_json) {
        None => (true, why),
        Some(Ok(v)) => voice_verdict(&v),
        Some(Err(e)) => (false, format!("voice bridge unreadable: {e}")),
    }
}

/// A plain HTTP/1.0 GET, enough for gpumonitor on the LAN.
pub fn http_get_json(url: &str) -> Res<Value> {
    let rest = url.strip_prefix("http://").ok_or("only http:// URLs")?;
    let (hostport, path) = rest.split_once('/').unwrap_or((rest, ""));
    let addr = if hostport.contains(':') {
        hostport.to_string()
    } else {
        format!("{hostport}:80")
    };
    let sa = std::net::ToSocketAddrs::to_socket_addrs(&addr)
        .map_err(|e| format!("{addr}: {e}"))?
        .next()
        .ok_or("no address")?;
    let mut s = std::net::TcpStream::connect_timeout(&sa, Duration::from_secs(5))
        .map_err(|e| format!("{addr}: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(10))).ok();
    write!(s, "GET /{path} HTTP/1.0\r\nHost: {hostport}\r\n\r\n").map_err(io)?;
    let mut body = Vec::new();
    s.read_to_end(&mut body).map_err(io)?;
    let text = String::from_utf8_lossy(&body);
    let (head, json) = text.split_once("\r\n\r\n").ok_or("bad HTTP reply")?;
    if !head.starts_with("HTTP/1.") || !head.split_whitespace().nth(1).is_some_and(|c| c == "200") {
        return Err(format!("HTTP {}", head.lines().next().unwrap_or("")));
    }
    serde_json::from_str(json).map_err(|e| format!("JSON: {e}"))
}

/// A remote backend for one run: remote hashes are sample-checked; the first error, timeout,
/// mismatch or busy gate sends every later batch to the CPU.
pub struct RemoteBackend {
    pub conf: WorkerConf,
    conn: Mutex<Option<Remote>>,
    pub bad: Mutex<Option<String>>,
    last_gate: Mutex<Instant>,
    pub chunks: AtomicU64,
    pub checked: AtomicU64,
    pub mismatched: AtomicU64,
    /// `H`, or `T` in the self-test, which asks the worker for a wrong answer.
    pub op: u8,
}

impl RemoteBackend {
    pub fn new(conf: WorkerConf, conn: Remote) -> Self {
        RemoteBackend {
            conf,
            conn: Mutex::new(Some(conn)),
            bad: Mutex::new(None),
            last_gate: Mutex::new(Instant::now()),
            chunks: AtomicU64::new(0),
            checked: AtomicU64::new(0),
            mismatched: AtomicU64::new(0),
            op: b'H',
        }
    }

    fn fail(&self, why: String) {
        log(&format!(
            "!!! hash worker {}: {why}; the rest of this run hashes on the CPU",
            self.conf.name
        ));
        *self.bad.lock().expect("lock") = Some(why);
        if let Some(c) = self.conn.lock().expect("lock").take() {
            c.close();
        }
    }

    pub fn is_bad(&self) -> bool {
        self.bad.lock().expect("lock").is_some()
    }

    /// Re-reads availability at most every 30 s; busy means yield for the rest of the run.
    fn gate_ok(&self) -> bool {
        let mut last = self.last_gate.lock().expect("lock");
        if last.elapsed() < Duration::from_secs(30) {
            return true;
        }
        *last = Instant::now();
        drop(last);
        let (free, why) = availability(&self.conf, self.conn.lock().expect("lock").as_mut());
        if !free {
            self.fail(format!("yielded: {why}"));
        }
        free
    }

    pub fn close(&self) {
        if let Some(c) = self.conn.lock().expect("lock").take() {
            c.close();
        }
    }
}

impl HashBackend for RemoteBackend {
    fn name(&self) -> String {
        format!("remote:{}", self.conf.name)
    }
    fn hash_batch(&self, chunks: &[&[u8]]) -> Res<Vec<Id>> {
        if !self.is_bad() && self.gate_ok() {
            let res = {
                let mut g = self.conn.lock().expect("lock");
                match g.as_mut() {
                    Some(c) => c.hash_op(self.op, chunks).map(|(h, _)| h),
                    None => Err("no connection".into()),
                }
            };
            match res {
                Ok(h) => {
                    let which = sample_indices(chunks.len());
                    match sample_check(chunks, &h, &which) {
                        Ok(k) => {
                            self.checked.fetch_add(k as u64, Ordering::Relaxed);
                            self.chunks
                                .fetch_add(chunks.len() as u64, Ordering::Relaxed);
                            return Ok(h);
                        }
                        Err(e) => {
                            self.checked
                                .fetch_add(which.len() as u64, Ordering::Relaxed);
                            self.mismatched.fetch_add(1, Ordering::Relaxed);
                            self.fail(format!("SAMPLE CHECK FAILED: {e}"));
                        }
                    }
                }
                Err(e) => self.fail(e),
            }
        }
        Cpu.hash_batch(chunks)
    }
}

/// The gate a worker's configuration names.
pub fn conf_gate(c: &WorkerConf) -> Res<Gate> {
    match c.gate.as_str() {
        // The worker's own gate answers for a status-command host, asked in `availability`.
        "none" | "status-command" => Ok(Gate::None),
        "gpumonitor" => Ok(Gate::Rack {
            gpumonitor: c.gpumonitor.clone().ok_or("no gpumonitor URL configured")?,
            card: c.card.unwrap_or(0),
            voice: c.voice.clone(),
        }),
        g => Err(format!("unknown gate {g}")),
    }
}

/// Whether a worker may be used now, and why not. A rack gate is read from the backups VM; the
/// others ask the worker, whose own gate answers.
pub fn availability(c: &WorkerConf, conn: Option<&mut Remote>) -> (bool, String) {
    match conf_gate(c) {
        Err(e) => (false, e),
        Ok(g @ Gate::Rack { .. }) => g.check(),
        Ok(_) => match conn {
            Some(r) => match r.status() {
                Ok(v) => (
                    v["free"].as_bool().unwrap_or(false),
                    v["reason"].as_str().unwrap_or("unreadable").to_string(),
                ),
                Err(e) => (false, format!("unreachable: {e}")),
            },
            None => match Remote::connect(c) {
                Ok(mut r) => {
                    let a = availability(c, Some(&mut r));
                    r.close();
                    a
                }
                Err(e) => (false, format!("unreachable: {e}")),
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_are_a_quarter_and_distinct() {
        for n in [1usize, 2, 7, 8, 32, 100] {
            let s = sample_indices(n);
            assert_eq!(s.len(), n.div_ceil(4).max(CHECK_ALL_UP_TO).min(n));
            let mut d = s.clone();
            d.sort();
            d.dedup();
            assert_eq!(d.len(), s.len());
            assert!(s.iter().all(|i| *i < n));
        }
        assert!(sample_indices(0).is_empty());
    }

    #[test]
    fn a_wrong_hash_in_the_sample_is_caught() {
        let data: Vec<Vec<u8>> = (0..8).map(|i| vec![i as u8; 1000]).collect();
        let refs: Vec<&[u8]> = data.iter().map(Vec::as_slice).collect();
        let mut h: Vec<Id> = refs.iter().map(|c| cpu_hash(c)).collect();
        assert_eq!(sample_check(&refs, &h, &[0, 3]).unwrap(), 2);
        h[3][5] ^= 1;
        assert!(sample_check(&refs, &h, &[0, 3]).is_err());
        assert!(sample_check(&refs, &h[..7], &[0]).is_err());
    }

    #[test]
    fn a_client_may_ask_only_for_a_backend() {
        assert_eq!(requested_backend(None).unwrap(), None);
        assert_eq!(requested_backend(Some(" ")).unwrap(), None);
        assert_eq!(requested_backend(Some("backend=gpu")).unwrap(), Some("gpu"));
        assert!(requested_backend(Some("id")).is_err());
        assert!(requested_backend(Some("backend=gpu; id")).is_err());
        assert!(requested_backend(Some("backend=tpu")).is_err());
    }

    #[test]
    fn status_command_and_gpumonitor_verdicts() {
        let free = json!({"hosts": [{"host": "host-a", "verdict": "free",
            "gpu": {"jobs": []}, "router": {"voice": 0}}]});
        assert!(status_verdict(&free, "host-a").0);
        let voice = json!({"hosts": [{"host": "host-a", "verdict": "busy",
            "gpu": {"jobs": []}, "router": {"voice": 1}}]});
        assert_eq!(status_verdict(&voice, "host-a").1, "busy: voice call");
        assert!(!status_verdict(&free, "host-b").0);
        let gm = json!({"errors": [], "gpus": [
            {"index": 0, "name": "RTX 2000 Ada", "mem_total": 17_175_674_880u64,
             "mem_used": 8_709_537_792u64, "processes": [{"name": "llama-server",
              "activity": "idle", "models": [{"name": "example-model-27B"}]},
              {"name": "airgap-engine", "activity": "active"}]},
            {"index": 1, "name": "A2000", "mem_total": 6_033_506_304u64,
             "mem_used": 5_500_000_000u64, "processes": [{"name": "VLLM::EngineCore",
              "activity": "idle"}]},
            {"index": 2, "name": "x", "mem_total": 17_175_674_880u64, "mem_used": 0,
             "processes": [{"name": "llama-server", "activity": "active",
              "models": [{"name": "example-model-27B"}]}, {"name": "python3"}]}]});
        let (f0, why0, n0) = gpumonitor_verdict(&gm, 0);
        assert!(f0, "{why0}");
        assert_eq!(n0.as_deref(), Some("RTX 2000 Ada"));
        let (f1, why1, _) = gpumonitor_verdict(&gm, 1);
        assert!(!f1);
        assert!(why1.contains("MiB free"), "{why1}");
        let (f2, why2, _) = gpumonitor_verdict(&gm, 2);
        assert!(!f2);
        assert!(why2.contains("example-model-27B) active"), "{why2}");
        assert!(why2.contains("GPU job python3"), "{why2}");
        assert!(!gpumonitor_verdict(&gm, 3).0);
        let broken = json!({"errors": ["nvml"], "gpus": []});
        assert!(gpumonitor_verdict(&broken, 0).1.contains("unreadable"));
        assert!(voice_verdict(&json!({"live_sessions": 0})).0);
        assert!(!voice_verdict(&json!({"live_sessions": 1})).0);
        assert!(!voice_verdict(&json!({})).0);
    }
}
