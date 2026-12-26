//! One way to run an external command (govc, curl): a whole-call limit and, for streams, a stall
//! limit, enforced by killing the command's process group; stdout and stderr always drained, so a
//! full pipe never blocks the child; bounded retries with backoff for idempotent reads only; and a
//! result that says whether the call was done, failed, or left its effect unknown.
//!
//! Errors carry a tag the backup path reads: `[local]` (the store or a hash worker on this VM),
//! `[unavailable]` (a remote read still failing after its retries) and `[unknown]` (a change whose
//! effect is not known). Only an untagged error lets the VADP path fall back to a full clone.

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::util::{Res, log};

pub const LOCAL: &str = "[local]";
pub const UNAVAILABLE: &str = "[unavailable]";
pub const UNKNOWN: &str = "[unknown]";
/// The VADP read itself succeeded or was never the problem; a clone download would not help.
pub const FINAL: &str = "[final]";

/// `msg` with `tag` in front, once.
pub fn tag(t: &str, msg: impl Into<String>) -> String {
    let m = msg.into();
    if m.contains(t) { m } else { format!("{t} {m}") }
}

pub fn has(msg: &str, t: &str) -> bool {
    msg.contains(t)
}

/// Whether a failed VADP read may fall back to the full clone download: not when the store or a
/// worker on this VM failed (the clone would fail the same way), and not when vCenter is down or a
/// change's effect is unknown (the clone needs vCenter too, and costs a whole-disk read).
pub fn may_fall_back(e: &str) -> bool {
    ![LOCAL, UNAVAILABLE, UNKNOWN, FINAL]
        .iter()
        .any(|t| has(e, t))
}

/// `e` without the given tags: a transport's own vCenter trouble must not decide the fallback
/// once every transport has been tried.
pub fn untag(e: &str, tags: &[&str]) -> String {
    let mut s = e.to_string();
    for t in tags {
        s = s.replace(&format!("{t} "), "").replace(t, "");
    }
    s
}

/// How a call is bounded and retried.
#[derive(Clone, Debug)]
pub struct Spec {
    pub what: String,
    /// The whole call, from spawn to exit.
    pub overall: Option<Duration>,
    /// Streams only: the longest time without a byte on stdout.
    pub stall: Option<Duration>,
    pub attempts: u32,
    /// The first retry's delay; each later one is four times longer, at most a minute.
    pub backoff: Duration,
    /// Safe to repeat (a read). A change is repeated only when it provably never left this VM.
    pub idempotent: bool,
}

impl Spec {
    /// A read: five attempts over about two minutes, enough to ride out a vpxd restart.
    pub fn read(what: &str, overall: Duration) -> Spec {
        Spec {
            what: what.to_string(),
            overall: Some(overall),
            stall: None,
            attempts: 5,
            backoff: Duration::from_secs(2),
            idempotent: true,
        }
    }

    /// A change: one attempt (repeated only if it was never sent).
    pub fn change(what: &str, overall: Duration) -> Spec {
        Spec {
            attempts: 2,
            idempotent: false,
            ..Spec::read(what, overall)
        }
    }
}

/// What one attempt produced.
#[derive(Clone, Debug, Default)]
pub struct Raw {
    /// None when a signal ended it.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    /// The last 64 KiB of stderr.
    pub stderr: String,
    /// Why the watchdog killed it, if it did.
    pub killed: Option<String>,
}

impl Raw {
    /// stderr only: stdout may carry a session cookie (curl's `include`).
    pub fn why(&self) -> String {
        if let Some(k) = &self.killed {
            return k.clone();
        }
        let s = self.stderr.trim();
        if s.is_empty() {
            return "no error output".into();
        }
        // The end of stderr holds the error; the start may be progress output.
        let n = s.chars().count();
        s.chars().skip(n.saturating_sub(300)).collect()
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Class {
    Done,
    /// The request never left this VM (no connection): safe to repeat, even a change.
    NotSent,
    /// A network or service fault, or a limit hit: a read may be repeated; a change's effect is
    /// unknown.
    Transient,
    /// The far side refused it (not found, bad argument, permission): repeating changes nothing.
    Permanent,
}

const NOT_SENT: &[&str] = &[
    "connection refused",
    "could not resolve",
    "no such host",
    "no route to host",
    "network is unreachable",
    "curl: (6)",
    "curl: (7)",
];

const TRANSIENT: &[&str] = &[
    "connection reset",
    "broken pipe",
    "i/o timeout",
    "timed out",
    "timeout",
    "tls handshake",
    "unexpected eof",
    ": eof",
    "service unavailable",
    "temporarily unavailable",
    "bad gateway",
    "gateway timeout",
    "too many requests",
    " 502",
    " 503",
    " 504",
    " 429",
    "empty reply",
    "context deadline exceeded",
    "curl: (18)",
    "curl: (28)",
    "curl: (35)",
    "curl: (52)",
    "curl: (55)",
    "curl: (56)",
];

pub fn classify(r: &Raw) -> Class {
    if r.killed.is_some() || r.code.is_none() {
        return Class::Transient;
    }
    if r.code == Some(0) {
        return Class::Done;
    }
    let e = r.stderr.to_ascii_lowercase();
    if NOT_SENT.iter().any(|p| e.contains(p)) {
        Class::NotSent
    } else if TRANSIENT.iter().any(|p| e.contains(p)) || e.trim_end().ends_with("eof") {
        Class::Transient
    } else {
        Class::Permanent
    }
}

#[derive(Debug)]
pub enum Outcome {
    Done(Raw),
    /// It did not happen; `transient` when a read kept failing on network or service faults.
    Failed {
        msg: String,
        transient: bool,
    },
    /// A change whose effect is not known: it may have happened.
    Unknown(String),
}

impl Outcome {
    /// Done as Ok; a failure with its tag.
    pub fn into_res(self) -> Res<Raw> {
        match self {
            Outcome::Done(r) => Ok(r),
            Outcome::Failed {
                msg,
                transient: true,
            } => Err(tag(UNAVAILABLE, msg)),
            Outcome::Failed { msg, .. } => Err(msg),
            Outcome::Unknown(m) => Err(tag(UNKNOWN, m)),
        }
    }
}

/// The decision after one attempt: the outcome, or another attempt.
pub fn decide(spec: &Spec, attempt: u32, r: Raw) -> Result<Outcome, Raw> {
    let last = attempt + 1 >= spec.attempts.max(1);
    let msg = |r: &Raw| {
        let exit = match (r.code, &r.killed) {
            (_, Some(_)) => "killed".to_string(),
            (Some(c), None) => format!("exit {c}"),
            (None, None) => "signal".to_string(),
        };
        let tries = if attempt > 0 {
            format!(", {} attempts", attempt + 1)
        } else {
            String::new()
        };
        format!("{} failed ({exit}{tries}): {}", spec.what, r.why())
    };
    match classify(&r) {
        Class::Done => Ok(Outcome::Done(r)),
        Class::NotSent if !last => Err(r),
        Class::NotSent => Ok(Outcome::Failed {
            msg: msg(&r),
            transient: true,
        }),
        Class::Transient if spec.idempotent && !last => Err(r),
        Class::Transient if spec.idempotent => Ok(Outcome::Failed {
            msg: msg(&r),
            transient: true,
        }),
        Class::Transient => Ok(Outcome::Unknown(msg(&r))),
        Class::Permanent => Ok(Outcome::Failed {
            msg: msg(&r),
            transient: false,
        }),
    }
}

fn delay(spec: &Spec, attempt: u32) -> Duration {
    let f = 4u32.saturating_pow(attempt).min(30);
    (spec.backoff * f).min(Duration::from_secs(60))
}

/// Runs `cmd` to completion within the spec, retrying as it allows. `stdin` is written whole
/// (curl's configuration); without it stdin is /dev/null.
pub fn run(cmd: &mut Command, stdin: Option<&[u8]>, spec: &Spec) -> Outcome {
    let mut attempt = 0;
    loop {
        let r = match run_once(cmd, stdin, spec) {
            Ok(r) => r,
            Err(e) => {
                return Outcome::Failed {
                    msg: format!("{}: {e}", spec.what),
                    transient: false,
                };
            }
        };
        match decide(spec, attempt, r) {
            Ok(o) => return o,
            Err(r) => {
                let d = delay(spec, attempt);
                log(&format!(
                    "{}: attempt {} failed ({}); again in {} s",
                    spec.what,
                    attempt + 1,
                    r.why(),
                    d.as_secs()
                ));
                std::thread::sleep(d);
                attempt += 1;
            }
        }
    }
}

/// The watchdog of one child: kills its process group when the overall or stall limit passes.
struct Watch {
    stop: mpsc::Sender<()>,
    handle: Option<JoinHandle<()>>,
    fired: Arc<Mutex<Option<String>>>,
}

fn kill_group(pgid: u32) {
    // SAFETY: kill(2) with a negative pid signals the group; it touches no memory of ours.
    unsafe {
        libc::kill(-(pgid as libc::pid_t), libc::SIGKILL);
    }
}

impl Watch {
    /// `progress` holds milliseconds since `t0` of the last byte read; ignored without `stall`.
    fn start(pgid: u32, spec: &Spec, t0: Instant, progress: Arc<AtomicU64>) -> Watch {
        let (tx, rx) = mpsc::channel::<()>();
        let fired = Arc::new(Mutex::new(None));
        let f2 = fired.clone();
        let (overall, stall) = (spec.overall, spec.stall);
        let handle = std::thread::spawn(move || {
            loop {
                match rx.recv_timeout(Duration::from_millis(100)) {
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    _ => return,
                }
                let el = t0.elapsed();
                let why = if let Some(o) = overall
                    && el > o
                {
                    Some(format!("killed after its limit of {} s", o.as_secs()))
                } else if let Some(s) = stall
                    && el.saturating_sub(Duration::from_millis(progress.load(Ordering::Relaxed)))
                        > s
                {
                    Some(format!("killed: no data for {} s", s.as_secs()))
                } else {
                    None
                };
                if let Some(w) = why {
                    // The leader is not reaped until this thread has stopped, so the group id
                    // still names our child's group.
                    kill_group(pgid);
                    *f2.lock().expect("watch") = Some(w);
                    return;
                }
            }
        });
        Watch {
            stop: tx,
            handle: Some(handle),
            fired,
        }
    }

    fn stop(mut self) -> Option<String> {
        let _ = self.stop.send(());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        self.fired.lock().expect("watch").clone()
    }
}

/// Waits until the child has exited without reaping it, so its process group id stays reserved
/// while stragglers in the group are killed.
fn wait_exited(pid: u32) {
    loop {
        // SAFETY: siginfo_t is plain data; waitid only writes into it.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let r = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if r == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return;
        }
    }
}

fn drain_stderr(mut e: impl Read + Send + 'static) -> JoinHandle<String> {
    std::thread::spawn(move || {
        let mut keep: Vec<u8> = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            match e.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    keep.extend_from_slice(&buf[..n]);
                    if keep.len() > 128 << 10 {
                        keep.drain(..keep.len() - (64 << 10));
                    }
                }
            }
        }
        let s = String::from_utf8_lossy(&keep).into_owned();
        let n = s.len().saturating_sub(64 << 10);
        s.get(n..).unwrap_or(&s).to_string()
    })
}

/// Kills the child's process group and reaps it unless it was reaped in order: a panic or an
/// early return never leaves the command running.
struct Reap(Option<Child>);

impl Reap {
    fn pid(&self) -> u32 {
        self.0.as_ref().map(Child::id).unwrap_or(0)
    }
    /// Reaps it in order: waits for its exit without reaping, kills what is left in its group,
    /// then reaps. Only after this may the group id be reused.
    fn finish(&mut self) -> Res<std::process::ExitStatus> {
        let mut c = self.0.take().ok_or("already reaped")?;
        wait_exited(c.id());
        kill_group(c.id());
        c.wait().map_err(|e| format!("wait: {e}"))
    }
}

impl Drop for Reap {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            kill_group(c.id());
            let _ = c.wait();
        }
    }
}

fn spawn(cmd: &mut Command, piped_stdin: bool) -> std::io::Result<Child> {
    cmd.stdin(if piped_stdin {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .process_group(0)
    .spawn()
}

/// Why `cmd` did not start: how to get the program when it is one that a new server may lack.
pub(crate) fn not_started(cmd: &Command, e: &std::io::Error) -> String {
    let program = cmd.get_program();
    program
        .to_str()
        .and_then(|name| crate::tools::missing(name, e))
        .unwrap_or_else(|| format!("cannot start {program:?}: {e}"))
}

/// One attempt: Err only when the command cannot start. Only the overall limit applies here; the
/// stall limit needs a reader that counts progress, which only `stream` has.
pub fn run_once(cmd: &mut Command, stdin: Option<&[u8]>, spec: &Spec) -> Res<Raw> {
    let mut child = spawn(cmd, stdin.is_some()).map_err(|e| not_started(cmd, &e))?;
    let input = stdin.map(|b| {
        let b = b.to_vec();
        let si = child.stdin.take();
        std::thread::spawn(move || {
            if let Some(mut si) = si {
                let _ = si.write_all(&b);
            }
        })
    });
    let out = child.stdout.take().map(|mut o| {
        std::thread::spawn(move || {
            let mut v = Vec::new();
            o.read_to_end(&mut v).map(|_| v)
        })
    });
    let err = child.stderr.take().map(drain_stderr);
    let mut child = Reap(Some(child));
    let overall_only = Spec {
        stall: None,
        ..spec.clone()
    };
    let watch = Watch::start(
        child.pid(),
        &overall_only,
        Instant::now(),
        Arc::new(AtomicU64::new(0)),
    );
    wait_exited(child.pid());
    let killed = watch.stop();
    let status = child.finish()?;
    if let Some(h) = input {
        let _ = h.join();
    }
    // A partial change report could make an incomplete backup look valid.
    let stdout = out
        .ok_or("child stdout was not piped")?
        .join()
        .map_err(|_| "child stdout reader panicked")?
        .map_err(|e| format!("child stdout: {e}"))?;
    let stderr = err.and_then(|h| h.join().ok()).unwrap_or_default();
    Ok(Raw {
        code: status.code(),
        stdout,
        stderr,
        killed,
    })
}

/// Counts time of the last byte for the stall watchdog.
struct Progress<R> {
    inner: R,
    t0: Instant,
    last: Arc<AtomicU64>,
}

impl<R: Read> Read for Progress<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.last
                .store(self.t0.elapsed().as_millis() as u64, Ordering::Relaxed);
        }
        Ok(n)
    }
}

/// Streams the command's stdout into `consume`. Whatever happens in `consume`, the command is
/// gone when this returns: on an error it is killed before anyone waits for it, so a child blocked
/// writing into a pipe no one reads can never hold the caller. A watchdog kill (stall or overall
/// limit) is reported in place of the reader's error it caused.
pub fn stream<T>(
    cmd: &mut Command,
    spec: &Spec,
    consume: impl FnOnce(&mut dyn Read) -> Res<T>,
) -> Res<T> {
    let mut child = spawn(cmd, false).map_err(|e| not_started(cmd, &e))?;
    let t0 = Instant::now();
    let last = Arc::new(AtomicU64::new(0));
    let err = child.stderr.take().map(drain_stderr);
    let out = child.stdout.take();
    let mut child = Reap(Some(child));
    let pid = child.pid();
    let watch = Watch::start(pid, spec, t0, last.clone());
    let stopped = AtomicBool::new(false);
    let r = match out {
        Some(o) => {
            let mut reader = Progress { inner: o, t0, last };
            let r = consume(&mut reader);
            if r.is_err() {
                // The fix for the clone-download deadlock: kill before waiting, since the child
                // may be blocked writing into a pipe that no one will read again.
                kill_group(pid);
                stopped.store(true, Ordering::Relaxed);
            }
            drop(reader);
            r
        }
        None => Err("stdout missing".to_string()),
    };
    wait_exited(pid);
    let killed = watch.stop();
    let status = child.finish()?;
    let stderr = err.and_then(|h| h.join().ok()).unwrap_or_default();
    if let Some(k) = killed {
        return Err(format!("{}: {k}", spec.what));
    }
    let v = r?;
    if !status.success() && !stopped.load(Ordering::Relaxed) {
        let raw = Raw {
            code: status.code(),
            stdout: Vec::new(),
            stderr,
            killed: None,
        };
        return Err(format!(
            "{} failed (exit {}): {}",
            spec.what,
            status.code().unwrap_or(-1),
            raw.why()
        ));
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(code: i32, err: &str) -> Raw {
        Raw {
            code: Some(code),
            stderr: err.into(),
            ..Default::default()
        }
    }

    fn quick(idempotent: bool, attempts: u32) -> Spec {
        Spec {
            what: "t".into(),
            overall: Some(Duration::from_secs(1)),
            stall: None,
            attempts,
            backoff: Duration::from_millis(1),
            idempotent,
        }
    }

    #[test]
    fn a_program_that_is_not_there_is_named_with_how_to_get_it() {
        for (program, how) in [
            ("/nowhere/govc", crate::tools::GOVC_PLACE),
            ("/nowhere/curl", "install the package curl"),
            ("/nowhere/other", "cannot start \"/nowhere/other\""),
        ] {
            let mut cmd = Command::new(program);
            let spec = quick(true, 3);
            let ran = run(&mut cmd, None, &spec).into_res().map(|_| ());
            let streamed = stream(&mut cmd, &spec, |_| Ok(()));
            let captured = crate::util::capture(&mut cmd).map(|_| ());
            for why in [ran, streamed, captured] {
                assert!(why.as_ref().is_err_and(|e| e.contains(how)), "{why:?}");
            }
        }
    }

    #[test]
    fn the_classifier_separates_done_not_sent_transient_and_permanent() {
        assert_eq!(classify(&raw(0, "")), Class::Done);
        assert_eq!(
            classify(&raw(
                1,
                "Post \"https://vc/sdk\": dial tcp 203.0.113.1:443: connect: connection refused"
            )),
            Class::NotSent
        );
        assert_eq!(
            classify(&raw(7, "curl: (7) Failed to connect to vc port 443")),
            Class::NotSent
        );
        assert_eq!(
            classify(&raw(
                1,
                "Post \"https://vc/sdk\": read tcp: connection reset by peer"
            )),
            Class::Transient
        );
        assert_eq!(
            classify(&raw(1, "govc: Post \"https://vc/sdk\": EOF")),
            Class::Transient
        );
        assert_eq!(
            classify(&raw(22, "curl: (22) The requested URL returned error: 503")),
            Class::Transient
        );
        assert_eq!(
            classify(&raw(28, "curl: (28) Operation timed out after 300000 ms")),
            Class::Transient
        );
        assert_eq!(
            classify(&raw(1, "govc: vm 'nope' not found")),
            Class::Permanent
        );
        assert_eq!(
            classify(&raw(22, "curl: (22) The requested URL returned error: 404")),
            Class::Permanent
        );
        let k = Raw {
            killed: Some("killed after its limit of 1 s".into()),
            ..Default::default()
        };
        assert_eq!(classify(&k), Class::Transient);
    }

    /// Reads are repeated on transient faults and then reported unavailable; a change hit by the
    /// same fault is unknown, never retried; one that was never sent is repeated.
    #[test]
    fn retries_only_what_is_safe_to_repeat() {
        let reset = || raw(1, "read: connection reset by peer");
        let read = quick(true, 3);
        assert!(decide(&read, 0, reset()).is_err(), "a read is retried");
        match decide(&read, 2, reset()) {
            Ok(Outcome::Failed {
                transient: true, ..
            }) => {}
            o => panic!("{o:?}"),
        }
        let change = quick(false, 2);
        match decide(&change, 0, reset()) {
            Ok(Outcome::Unknown(_)) => {}
            o => panic!("a change is never repeated after a reset: {o:?}"),
        }
        assert!(decide(&change, 0, raw(1, "connect: connection refused")).is_err());
        match decide(&read, 0, raw(1, "not found")) {
            Ok(Outcome::Failed {
                transient: false, ..
            }) => {}
            o => panic!("{o:?}"),
        }
        let e = Outcome::Unknown("x".into()).into_res().unwrap_err();
        assert!(e.starts_with(UNKNOWN) && !may_fall_back(&e));
        let u = Outcome::Failed {
            msg: "vm.info failed".into(),
            transient: true,
        }
        .into_res()
        .unwrap_err();
        assert!(!may_fall_back(&u));
        assert!(!may_fall_back(&tag(LOCAL, "store full")));
        assert!(may_fall_back("hotadd: no proxy; nbdssl: refused"));
    }

    /// Once every transport failed, a tag one of them carried does not block the fallback; a
    /// local failure still does.
    #[test]
    fn every_transport_failing_may_fall_back() {
        let joined = format!(
            "hotadd: {}; nbdssl: refused",
            tag(UNAVAILABLE, "vm.info failed")
        );
        assert!(!may_fall_back(&joined));
        assert!(may_fall_back(&untag(&joined, &[UNAVAILABLE, UNKNOWN])));
        let local = format!("hotadd: {}", tag(LOCAL, "store full"));
        assert!(!may_fall_back(&untag(&local, &[UNAVAILABLE, UNKNOWN])));
    }

    #[test]
    fn a_retried_read_succeeds_on_a_later_attempt() {
        let t = crate::testdir::TempDir::new("exec-retry");
        let marker = t.0.join("seen");
        // Fails with a reset the first time, succeeds the second.
        let script = format!(
            "if [ -e {m} ]; then echo ok; else touch {m}; echo 'connection reset by peer' >&2; exit 1; fi",
            m = marker.display()
        );
        let o = run(
            Command::new("sh").args(["-c", &script]),
            None,
            &quick(true, 3),
        );
        match o {
            Outcome::Done(r) => assert_eq!(String::from_utf8_lossy(&r.stdout).trim(), "ok"),
            o => panic!("{o:?}"),
        }
    }

    /// The timeout guard: a child that sleeps past the limit is killed and the call returns
    /// within a second or two, as unknown for a change.
    #[test]
    fn a_sleeping_child_is_killed_at_the_limit() {
        let t = Instant::now();
        let o = run(
            Command::new("sh").args(["-c", "sleep 30; echo late"]),
            None,
            &quick(false, 1),
        );
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "took {:?}",
            t.elapsed()
        );
        match o {
            Outcome::Unknown(m) => assert!(m.contains("limit"), "{m}"),
            o => panic!("{o:?}"),
        }
    }

    /// A stream that stops delivering is killed at the stall limit.
    #[test]
    fn a_stalled_stream_is_killed() {
        let mut s = quick(true, 1);
        s.overall = None;
        s.stall = Some(Duration::from_secs(1));
        let t = Instant::now();
        let r = stream(
            Command::new("sh").args(["-c", "printf abc; sleep 30"]),
            &s,
            |r| {
                let mut v = Vec::new();
                r.read_to_end(&mut v).map_err(|e| e.to_string())?;
                Ok(v)
            },
        );
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "took {:?}",
            t.elapsed()
        );
        assert!(r.unwrap_err().contains("no data"));
    }

    /// The pipe-deadlock guard: the consumer fails part way while the child is blocked writing
    /// into the pipe. The call must return the consumer's error at once, not wait on the child.
    #[test]
    fn a_consumer_failing_mid_stream_returns_at_once() {
        let mut s = quick(true, 1);
        s.overall = None;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let r: Res<()> = stream(
                Command::new("sh").args(["-c", "cat /dev/zero; echo done >&2"]),
                &s,
                |r| {
                    let mut buf = vec![0u8; 1 << 16];
                    r.read_exact(&mut buf).map_err(|e| e.to_string())?;
                    Err("the store is full".into())
                },
            );
            let _ = tx.send(r);
        });
        let r = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("stream() hung after its consumer failed");
        assert_eq!(r.unwrap_err(), "the store is full");
    }

    /// The kill guard: a child that ignores SIGPIPE and keeps writing after the reader is gone
    /// never exits on its own; a consumer error must still end the call at once.
    #[test]
    fn a_child_surviving_a_closed_pipe_is_killed_when_the_consumer_fails() {
        let mut s = quick(true, 1);
        s.overall = None;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let r: Res<()> = stream(
                Command::new("sh").args([
                    "-c",
                    "trap '' PIPE; while :; do echo xxxxxxxxxxxxxxxx 2>/dev/null; done",
                ]),
                &s,
                |r| {
                    let mut buf = vec![0u8; 1 << 16];
                    r.read_exact(&mut buf).map_err(|e| e.to_string())?;
                    Err("hash worker failed".into())
                },
            );
            let _ = tx.send(r);
        });
        let r = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("stream() waited on a child that never exits");
        assert_eq!(r.unwrap_err(), "hash worker failed");
    }

    /// A panic in the consumer kills and reaps the child.
    #[test]
    fn a_panicking_consumer_leaves_no_child() {
        let pid = std::sync::Arc::new(AtomicU64::new(0));
        let p2 = pid.clone();
        let mut s = quick(true, 1);
        s.overall = None;
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _: Res<()> = stream(
                Command::new("sh").args(["-c", "echo $$; exec sleep 30"]),
                &s,
                |r| {
                    let mut line = [0u8; 16];
                    let n = r.read(&mut line).map_err(|e| e.to_string())?;
                    let s = String::from_utf8_lossy(&line[..n]);
                    p2.store(s.trim().parse().unwrap_or(0), Ordering::Relaxed);
                    panic!("consumer panicked")
                },
            );
        }));
        assert!(r.is_err());
        let p = pid.load(Ordering::Relaxed) as libc::pid_t;
        assert!(p > 0);
        // SAFETY: signal 0 only checks that the process exists.
        let alive = unsafe { libc::kill(p, 0) } == 0;
        assert!(!alive, "the child {p} outlived the panic");
    }

    /// stderr is drained while stdout streams, so a chatty child never blocks on it.
    #[test]
    fn a_child_filling_stderr_does_not_block() {
        let mut s = quick(true, 1);
        s.overall = Some(Duration::from_secs(10));
        let r = stream(
            Command::new("sh").args(["-c", "head -c 300000 /dev/zero >&2; echo out"]),
            &s,
            |r| {
                let mut v = String::new();
                r.read_to_string(&mut v).map_err(|e| e.to_string())?;
                Ok(v)
            },
        );
        assert_eq!(r.unwrap().trim(), "out");
        let o = run(
            Command::new("sh").args(["-c", "head -c 300000 /dev/zero >&2; exit 3"]),
            None,
            &s,
        );
        assert!(matches!(o, Outcome::Failed { .. }));
    }

    #[test]
    fn stdin_reaches_the_child() {
        let o = run(
            Command::new("cat").arg("-"),
            Some(b"config"),
            &quick(true, 1),
        );
        match o {
            Outcome::Done(r) => assert_eq!(r.stdout, b"config"),
            o => panic!("{o:?}"),
        }
    }
}
