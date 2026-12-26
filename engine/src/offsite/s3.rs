//! S3 requests are signed here and use path-style URLs. Bounded reads reuse a TLS connection.
//! Curl receives its configuration on stdin so credentials never appear on a command line.

use std::fs::File;
use std::io::{Read, Seek, Write, pipe};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use super::digest::base64;
use super::sigv4::{self, Creds, EMPTY_SHA256};
use crate::util::{Res, log, unix_now};

pub(crate) const MAX_GET_BYTES: usize = 16 << 20;
const READ_ATTEMPTS: u32 = 8;
const READ_RETRY_BUDGET: Duration = Duration::from_secs(180);

fn retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    httpdate::parse_http_date(value)
        .ok()
        .map(|date| date.duration_since(now).unwrap_or_default())
}

fn read_backoff(attempt: u32, jitter: u16) -> Duration {
    let base_ms = 1_000 * (1u64 << attempt.min(5)).min(30);
    Duration::from_millis(base_ms + base_ms * u64::from(jitter) / (2 * u64::from(u16::MAX)))
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    /// The S3 error code and message, for an error line.
    pub fn why(&self) -> String {
        let t = self.text();
        let code = xml_tag(&t, "Code").unwrap_or("");
        let msg = xml_tag(&t, "Message").unwrap_or("");
        format!("HTTP {} {code} {msg}", self.status)
            .trim()
            .to_string()
    }
}

pub enum Body<'a> {
    Empty,
    /// A file streamed by curl, with its SHA-256 (hex) for the signature.
    Fd(&'a File, &'a str),
    /// A small body held in memory (the retention XML).
    Bytes(&'a [u8]),
}

pub struct Client {
    scheme: String,
    host: String,
    region: String,
    bucket: String,
    key_id: String,
    secret: String,
    reads: Option<ureq::Agent>,
    retry_events: AtomicU64,
}

pub(crate) enum PutReply {
    Http(Response),
    FoundVersion(String),
}

struct Signed {
    url: String,
    headers: Vec<(String, String)>,
    authorization: String,
}

impl Signed {
    fn curl_config(&self) -> String {
        let mut cfg = format!(
            "url = {}\nsilent\nshow-error\ninclude\nsuppress-connect-headers\nconnect-timeout = 20\nspeed-limit = 10240\nspeed-time = 120\n",
            cfg_quote(&self.url)
        );
        for (k, v) in self.headers.iter().filter(|(k, _)| k != "host") {
            cfg.push_str(&format!("header = {}\n", cfg_quote(&format!("{k}: {v}"))));
        }
        cfg.push_str(&format!(
            "header = {}\n",
            cfg_quote(&format!("Authorization: {}", self.authorization))
        ));
        cfg
    }
}

fn pooled_reads() -> Option<ureq::Agent> {
    // Leave curl's proxy selection and explicit CA overrides intact.
    let curl_environment = [
        "https_proxy",
        "HTTPS_PROXY",
        "http_proxy",
        "HTTP_PROXY",
        "all_proxy",
        "ALL_PROXY",
        "CURL_CA_BUNDLE",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
    ];
    if curl_environment
        .iter()
        .any(|key| std::env::var_os(key).is_some_and(|v| !v.is_empty()))
    {
        return None;
    }
    let tls = ureq::tls::TlsConfig::builder()
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .unversioned_rustls_crypto_provider(std::sync::Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .build();
    Some(
        ureq::config::Config::builder()
            .https_only(!cfg!(test))
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(20)))
            .timeout_per_read(Some(Duration::from_secs(120)))
            .max_idle_connections_per_host(12)
            .tls_config(tls)
            .build()
            .into(),
    )
}

fn read_pooled(
    agent: &ureq::Agent,
    url: &str,
    headers: &[(String, String)],
    authorization: &str,
) -> Res<Response> {
    let mut request = agent.get(url).header("authorization", authorization);
    for (key, value) in headers {
        request = request.header(key.as_str(), value.as_str());
    }
    let mut response = request.call().map_err(|error| error.to_string())?;
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .map(|(key, value)| {
            (
                key.to_string(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect();
    let mut body = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(MAX_GET_BYTES as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|error| error.to_string())?;
    if body.len() > MAX_GET_BYTES {
        return Err("B2 response exceeded its read limit".into());
    }
    Ok(Response {
        status,
        headers,
        body,
    })
}

/// A string inside double quotes in a curl config file.
pub(crate) fn cfg_quote(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '\\' => o.push_str("\\\\"),
            '"' => o.push_str("\\\""),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// Splits curl's `--include` output: header blocks (1xx ones skipped), then the body.
pub fn parse_response(raw: &[u8]) -> Res<Response> {
    let mut rest = raw;
    loop {
        let end = rest
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or("no HTTP header block in the reply")?;
        let head = String::from_utf8_lossy(&rest[..end]).into_owned();
        rest = &rest[end + 4..];
        let mut lines = head.split("\r\n");
        let status_line = lines.next().unwrap_or("");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| format!("bad status line {status_line:?}"))?;
        if (100..200).contains(&status) {
            continue;
        }
        let headers = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
            .collect();
        return Ok(Response {
            status,
            headers,
            body: rest.to_vec(),
        });
    }
}

pub fn xml_tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let i = xml.find(&open)? + open.len();
    let j = xml[i..].find(&format!("</{name}>"))? + i;
    Some(&xml[i..j])
}

pub fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Runs curl with `config` on stdin and returns its `--include` output.
pub(crate) fn curl(config: &str, file: Option<&File>) -> Result<Vec<u8>, String> {
    let mut opened = file
        .map(File::try_clone)
        .transpose()
        .map_err(|e| e.to_string())?;
    if let Some(f) = &mut opened {
        f.rewind().map_err(|e| e.to_string())?;
    }
    let mut c = Command::new("curl");
    c.args(["-q", "-K", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(f) = &opened {
        let source = f.as_raw_fd();
        unsafe {
            c.pre_exec(move || {
                if libc::dup2(source, 100) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::fcntl(100, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let mut c = c.spawn().map_err(|e| crate::exec::not_started(&c, &e))?;
    {
        let mut si = c.stdin.take().ok_or("curl stdin")?;
        si.write_all(config.as_bytes())
            .map_err(|e| format!("curl config: {e}"))?;
    }
    let o = c.wait_with_output().map_err(|e| format!("curl: {e}"))?;
    if !o.status.success() {
        return Err(format!(
            "curl exit {}: {}",
            o.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&o.stderr)
                .trim()
                .chars()
                .take(300)
                .collect::<String>()
        ));
    }
    Ok(o.stdout)
}

fn watched_put(
    config: &str,
    mut body: File,
    size: u64,
    delay: Duration,
    mut find_version: impl FnMut() -> Option<String>,
) -> Res<PutReply> {
    body.rewind().map_err(|e| e.to_string())?;
    let (config_in, mut config_out) = pipe().map_err(|e| e.to_string())?;
    let mut command = Command::new("curl");
    command
        .args(["-q", "-K", "/proc/self/fd/100"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let fd = config_in.as_raw_fd();
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(fd, 100) < 0 || libc::fcntl(100, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .map_err(|e| crate::exec::not_started(&command, &e))?;
    drop(config_in);
    let configured = config_out.write_all(config.as_bytes());
    drop(config_out);
    if let Err(error) = configured {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("curl config: {error}"));
    }
    let mut input = child.stdin.take().expect("piped upload input");
    let stdout = child.stdout.take().expect("piped upload response");
    let stderr = child.stderr.take().expect("piped upload errors");
    std::thread::scope(|scope| {
        let (sent, received) = std::sync::mpsc::channel();
        scope.spawn(move || {
            if std::io::copy(&mut body.take(size), &mut input).is_ok_and(|n| n == size) {
                let _ = sent.send(Instant::now());
            }
        });
        let output = scope.spawn(|| read_curl_output(stdout));
        let errors = scope.spawn(|| read_curl_output(stderr));
        let mut probe_at = None;
        let mut probes = 0;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {}
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(error.to_string());
                }
            }
            if let Ok(sent_at) = received.try_recv() {
                probe_at = Some(sent_at + delay);
            }
            if probes < 2 && probe_at.is_some_and(|at| Instant::now() >= at) {
                probes += 1;
                if let Some(version) = find_version() {
                    let _ = child.kill();
                    child.wait().map_err(|e| e.to_string())?;
                    return Ok(PutReply::FoundVersion(version));
                }
                probe_at = Some(Instant::now() + delay);
            }
            std::thread::sleep(Duration::from_millis(25));
        }?;
        let output = output
            .join()
            .map_err(|_| "curl response reader panicked")??;
        let errors = errors.join().map_err(|_| "curl error reader panicked")??;
        if !status.success() {
            return Err(format!(
                "curl exit {}: {}",
                status.code().unwrap_or(-1),
                String::from_utf8_lossy(&errors)
                    .trim()
                    .chars()
                    .take(300)
                    .collect::<String>()
            ));
        }
        parse_response(&output).map(PutReply::Http)
    })
}

fn read_curl_output(input: impl Read) -> Res<Vec<u8>> {
    const LIMIT: usize = 64 << 10;
    let mut output = Vec::new();
    input
        .take((LIMIT + 1) as u64)
        .read_to_end(&mut output)
        .map_err(|e| e.to_string())?;
    if output.len() > LIMIT {
        return Err("curl upload response exceeded its read limit".into());
    }
    Ok(output)
}

/// The region from an S3 endpoint host, `s3.us-west-004.backblazeb2.com` to `us-west-004`.
pub fn region_of(host: &str) -> Option<String> {
    let rest = host.strip_prefix("s3.")?;
    let (region, _) = rest.split_once('.')?;
    (!region.is_empty()).then(|| region.to_string())
}

impl Client {
    pub fn new(endpoint: &str, bucket: &str, key_id: &str, secret: &str) -> Res<Self> {
        let (scheme, raw) = if cfg!(test) && endpoint.starts_with("http://127.0.0.1:") {
            ("http", endpoint.trim_start_matches("http://"))
        } else {
            (
                "https",
                endpoint.strip_prefix("https://").unwrap_or(endpoint),
            )
        };
        let host = raw.trim_end_matches('/').to_string();
        if host.is_empty() || host.contains('/') {
            return Err(format!("bad S3 endpoint {endpoint}"));
        }
        let region = if scheme == "http" {
            "test-region".to_string()
        } else {
            region_of(&host).ok_or_else(|| format!("no region in {host}"))?
        };
        Ok(Client {
            scheme: scheme.to_string(),
            host,
            region,
            bucket: bucket.to_string(),
            key_id: key_id.to_string(),
            secret: secret.to_string(),
            reads: None,
            retry_events: AtomicU64::new(0),
        })
    }

    pub(crate) fn with_pooled_reads(mut self) -> Self {
        self.reads = pooled_reads();
        self
    }

    pub(crate) fn retry_events(&self) -> u64 {
        self.retry_events.load(Ordering::Relaxed)
    }

    pub(crate) fn record_retry(&self) {
        self.retry_events.fetch_add(1, Ordering::Relaxed);
    }

    pub fn endpoint(&self) -> String {
        format!("{}://{}", self.scheme, self.host)
    }

    pub fn authorize_account(&self) -> Res<serde_json::Value> {
        let url = if self.scheme == "http" {
            format!(
                "{}://{}/b2api/v4/b2_authorize_account",
                self.scheme, self.host
            )
        } else {
            "https://api.backblazeb2.com/b2api/v4/b2_authorize_account".to_string()
        };
        let basic = base64(format!("{}:{}", self.key_id, self.secret).as_bytes());
        let config = format!(
            "url = {}\nsilent\nshow-error\ninclude\nmax-filesize = 1048576\nconnect-timeout = 20\nmax-time = 60\nheader = {}\n",
            cfg_quote(&url),
            cfg_quote(&format!("Authorization: Basic {basic}"))
        );
        let response = parse_response(&curl(&config, None).map_err(|e| self.redact(&e))?)?;
        if response.status != 200 || response.body.len() > 1 << 20 {
            return Err(format!(
                "B2 key authorization: {}",
                self.redact(&response.why())
            ));
        }
        serde_json::from_slice(&response.body).map_err(|e| format!("B2 key authorization: {e}"))
    }

    /// Takes the bucket name and the key out of an error before it is shown.
    pub fn redact(&self, s: &str) -> String {
        let mut s = s.to_string();
        for (secret, name) in [
            (&self.secret, "<app key>"),
            (&self.key_id, "<key id>"),
            (&self.bucket, "<bucket>"),
        ] {
            if !secret.is_empty() {
                s = s.replace(secret.as_str(), name);
            }
        }
        s
    }

    /// One signed request. `key` is the object key ("" for the bucket). Reads can wait longer
    /// for transient failures. Writes keep their existing retry and reconciliation behavior.
    pub fn send(
        &self,
        method: &str,
        key: &str,
        query: &[(&str, &str)],
        extra: &[(String, String)],
        body: Body,
    ) -> Res<Response> {
        let read = matches!(method, "GET" | "HEAD");
        let attempts = if read { READ_ATTEMPTS } else { 3 };
        let started = Instant::now();
        let operation = if query.iter().any(|(name, _)| *name == "retention") {
            " retention"
        } else if extra
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("range"))
        {
            " range"
        } else {
            ""
        };
        let mut last = String::new();
        for attempt in 0..attempts {
            let wait = match self.send_once(method, key, query, extra, &body) {
                Ok(r) if r.status >= 500 || r.status == 429 || r.status == 408 => {
                    last = r.why();
                    if let Some(id) = r.header("x-amz-request-id").filter(|id| {
                        id.len() <= 128
                            && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
                    }) {
                        last.push_str(&format!(" (request {id})"));
                    }
                    r.header("retry-after")
                        .and_then(|value| retry_after(value, SystemTime::now()))
                }
                Ok(r) => return Ok(r),
                Err(e) => {
                    last = e;
                    None
                }
            };
            self.record_retry();
            log(&format!(
                "{method}{operation} {} attempt {} failed: {}",
                if key.is_empty() { "<bucket>" } else { key },
                attempt + 1,
                self.redact(&last)
            ));
            if attempt + 1 == attempts {
                break;
            }
            let delay = if read {
                wait.unwrap_or_else(|| {
                    read_backoff(attempt, u16::from_ne_bytes(crate::store::crypto::random()))
                })
            } else {
                Duration::from_secs(4u64 << attempt)
            };
            if read && delay > READ_RETRY_BUDGET.saturating_sub(started.elapsed()) {
                last.push_str(&format!(
                    "; retry delay of {} s exceeds the read retry budget",
                    delay.as_secs_f64()
                ));
                break;
            }
            std::thread::sleep(delay);
        }
        Err(self.redact(&last))
    }

    fn sign(
        &self,
        method: &str,
        key: &str,
        query: &[(&str, &str)],
        extra: &[(String, String)],
        body: &Body,
    ) -> Res<Signed> {
        let path = if key.is_empty() {
            format!("/{}", self.bucket)
        } else {
            format!("/{}/{key}", self.bucket)
        };
        let q: Vec<(String, String)> = query
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let payload = match body {
            Body::Empty => EMPTY_SHA256.to_string(),
            Body::Fd(_, sha) => sha.to_string(),
            Body::Bytes(b) => sigv4::sha256_hex(b),
        };
        let mut headers = vec![
            ("host".to_string(), self.host.clone()),
            ("x-amz-date".to_string(), sigv4::amz_date(unix_now())),
            ("x-amz-content-sha256".to_string(), payload.clone()),
        ];
        headers.extend(extra.iter().cloned());
        let req = sigv4::Request {
            method,
            path: &path,
            query: &q,
            headers: &headers,
            payload_sha256: &payload,
        };
        let auth = sigv4::authorization(
            &Creds {
                key_id: &self.key_id,
                secret: &self.secret,
            },
            &self.region,
            "s3",
            &req,
        )?;
        let qs = sigv4::canonical_query(&q);
        let url = format!(
            "{}://{}{}{}{qs}",
            self.scheme,
            self.host,
            sigv4::uri_encode(&path, true),
            if qs.is_empty() { "" } else { "?" }
        );
        Ok(Signed {
            url,
            headers,
            authorization: auth,
        })
    }

    fn send_once(
        &self,
        method: &str,
        key: &str,
        query: &[(&str, &str)],
        extra: &[(String, String)],
        body: &Body,
    ) -> Res<Response> {
        let signed = self.sign(method, key, query, extra, body)?;
        if method == "GET"
            && matches!(body, Body::Empty)
            && let Some(agent) = &self.reads
        {
            return read_pooled(agent, &signed.url, &signed.headers, &signed.authorization);
        }
        let mut cfg = signed.curl_config();
        if method == "GET" {
            cfg.push_str(&format!("max-filesize = {MAX_GET_BYTES}\n"));
        }
        match body {
            Body::Empty if method == "HEAD" => cfg.push_str("head\n"),
            Body::Empty => cfg.push_str(&format!("request = {}\n", cfg_quote(method))),
            Body::Fd(_, _) => {
                cfg.push_str("upload-file = \"/proc/self/fd/100\"\n");
                cfg.push_str(&format!("request = {}\n", cfg_quote(method)));
            }
            Body::Bytes(b) => {
                let text = std::str::from_utf8(b).map_err(|_| "body is not text")?;
                cfg.push_str(&format!("data-binary = {}\n", cfg_quote(text)));
                cfg.push_str("header = \"Content-Type:\"\n");
                cfg.push_str(&format!("request = {}\n", cfg_quote(method)));
            }
        }
        parse_response(&curl(
            &cfg,
            match body {
                Body::Fd(f, _) => Some(*f),
                _ => None,
            },
        )?)
    }

    /// Every object under `prefix`: (key, size).
    pub fn list(&self, prefix: &str) -> Res<Vec<(String, u64)>> {
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut q = vec![("list-type", "2"), ("prefix", prefix), ("max-keys", "1000")];
            if let Some(t) = &token {
                q.push(("continuation-token", t.as_str()));
            }
            let r = self.send("GET", "", &q, &[], Body::Empty)?;
            if r.status != 200 {
                return Err(format!("list {prefix}: {}", self.redact(&r.why())));
            }
            let t = r.text();
            out.extend(parse_list(&t)?);
            if xml_tag(&t, "IsTruncated") == Some("true") {
                token = Some(xml_unescape(
                    xml_tag(&t, "NextContinuationToken").ok_or("truncated list without a token")?,
                ));
            } else {
                return Ok(out);
            }
        }
    }

    /// The bucket's Object Lock setting, as `GetObjectLockConfiguration` reports it.
    pub fn lock_state(&self) -> super::Lock {
        match self.send("GET", "", &[("object-lock", "")], &[], Body::Empty) {
            Ok(r) => super::lock_from_reply(r.status, &r.text()),
            Err(e) => super::Lock::Unreadable(format!("request failed: {e}")),
        }
    }

    pub fn put_fd(
        &self,
        key: &str,
        file: &File,
        md5: &[u8; 16],
        sha256: &str,
        extra: &[(String, String)],
    ) -> Res<Response> {
        let mut h = vec![("content-md5".to_string(), base64(md5))];
        h.extend(extra.iter().cloned());
        self.send("PUT", key, &[], &h, Body::Fd(file, sha256))
    }

    pub fn put_fd_once(
        &self,
        key: &str,
        file: &File,
        md5: &[u8; 16],
        sha256: &str,
        extra: &[(String, String)],
    ) -> Res<Response> {
        let mut h = vec![("content-md5".to_string(), base64(md5))];
        h.extend(extra.iter().cloned());
        self.send_once("PUT", key, &[], &h, &Body::Fd(file, sha256))
            .map_err(|e| self.redact(&e))
    }

    pub(crate) fn put_watched(
        &self,
        key: &str,
        file: &File,
        digest: &super::digest::FileDigest,
        extra: &[(String, String)],
        delay: Duration,
        find_version: impl FnMut() -> Option<String>,
    ) -> Res<PutReply> {
        let mut headers = vec![
            ("content-md5".into(), base64(&digest.md5)),
            ("content-length".into(), digest.size.to_string()),
        ];
        headers.extend_from_slice(extra);
        let signed = self.sign("PUT", key, &[], &headers, &Body::Fd(file, &digest.sha256))?;
        let mut cfg = signed.curl_config();
        cfg.push_str("upload-file = \"-\"\nheader = \"Transfer-Encoding:\"\n");
        let body = file.try_clone().map_err(|e| e.to_string())?;
        watched_put(&cfg, body, digest.size, delay, find_version)
            .map_err(|error| self.redact(&error))
    }

    pub(crate) fn probe(&self, query: &[(&str, &str)]) -> Res<Response> {
        let mut cfg = self
            .sign("GET", "", query, &[], &Body::Empty)?
            .curl_config();
        cfg.push_str("max-time = 4\nmax-filesize = 65536\n");
        parse_response(&curl(&cfg, None).map_err(|error| self.redact(&error))?)
    }

    pub fn head(&self, key: &str) -> Res<Response> {
        self.send("HEAD", key, &[], &[], Body::Empty)
    }

    pub fn get_range(&self, key: &str, from: u64, to: u64, version: Option<&str>) -> Res<Response> {
        let query = version.map(|v| ("versionId", v));
        self.send(
            "GET",
            key,
            query.as_slice(),
            &[("range".to_string(), format!("bytes={from}-{to}"))],
            Body::Empty,
        )
    }

    /// `PutObjectRetention` in compliance mode until `until` (RFC 3339).
    pub fn put_retention(&self, key: &str, version: &str, until: &str) -> Res<Response> {
        let xml = retention_xml(until);
        let h = vec![(
            "content-md5".to_string(),
            base64(&super::digest::md5(xml.as_bytes())),
        )];
        self.send(
            "PUT",
            key,
            &[("retention", ""), ("versionId", version)],
            &h,
            Body::Bytes(xml.as_bytes()),
        )
    }
}

pub fn retention_xml(until: &str) -> String {
    format!(
        "<Retention xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Mode>COMPLIANCE</Mode><RetainUntilDate>{until}</RetainUntilDate></Retention>"
    )
}

/// The (key, size) pairs of one ListObjectsV2 page.
pub fn parse_list(xml: &str) -> Res<Vec<(String, u64)>> {
    let mut out = Vec::new();
    for part in xml.split("<Contents>").skip(1) {
        let key = xml_tag(part, "Key").ok_or("list entry without a Key")?;
        let size = xml_tag(part, "Size")
            .and_then(|s| s.trim().parse().ok())
            .ok_or("list entry without a Size")?;
        out.push((xml_unescape(key), size));
    }
    Ok(out)
}

pub(crate) fn basic(key_id: &str, secret: &str) -> String {
    format!("Basic {}", base64(format!("{key_id}:{secret}").as_bytes()))
}

/// One call to B2's native API. The authorization goes in the curl config on stdin, like every
/// other request here.
pub(crate) fn native(url: &str, authorization: &str, body: Option<&str>) -> Res<Response> {
    let mut cfg = format!(
        "url = {}\nsilent\nshow-error\ninclude\nmax-filesize = 8388608\nconnect-timeout = 20\nmax-time = 60\nheader = {}\n",
        cfg_quote(url),
        cfg_quote(&format!("Authorization: {authorization}"))
    );
    if !cfg!(test) {
        cfg.push_str("proto = \"=https\"\n");
    }
    if let Some(body) = body {
        cfg.push_str(&format!(
            "header = \"Content-Type: application/json\"\ndata-binary = {}\n",
            cfg_quote(body)
        ));
    }
    parse_response(&curl(&cfg, None)?)
}

pub(crate) const B2_API: &str = "https://api.backblazeb2.com";

/// B2's native authorize call, for the S3 endpoint of the key's account. Basic auth goes in the
/// curl config on stdin; the reply's token is not kept.
pub fn b2_s3_endpoint(key_id: &str, secret: &str) -> Res<String> {
    b2_s3_endpoint_at(B2_API, key_id, secret)
}

pub(crate) fn b2_s3_endpoint_at(api: &str, key_id: &str, secret: &str) -> Res<String> {
    let cfg = format!(
        "url = {}\nsilent\nshow-error\ninclude\nconnect-timeout = 20\nmax-time = 60\nheader = {}\n",
        cfg_quote(&format!("{api}/b2api/v3/b2_authorize_account")),
        cfg_quote(&format!("Authorization: {}", basic(key_id, secret)))
    );
    let r = parse_response(&curl(&cfg, None)?)?;
    let v: serde_json::Value = serde_json::from_slice(&r.body)
        .map_err(|_| format!("b2_authorize_account: HTTP {}, reply not JSON", r.status))?;
    if r.status != 200 {
        return Err(format!(
            "b2_authorize_account: HTTP {} {}",
            r.status,
            v["code"].as_str().unwrap_or("")
        ));
    }
    v["apiInfo"]["storageApi"]["s3ApiUrl"]
        .as_str()
        .or(v["s3ApiUrl"].as_str())
        .map(str::to_string)
        .ok_or_else(|| "b2_authorize_account: no s3ApiUrl in the reply".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_split_skips_continue() {
        let raw = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nETag: \"abc\"\r\nContent-Length: 2\r\n\r\nhi";
        let r = parse_response(raw).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.header("etag"), Some("\"abc\""));
        assert_eq!(r.body, b"hi");
        let r = parse_response(b"HTTP/2 404 \r\nx: y\r\n\r\n").unwrap();
        assert_eq!(r.status, 404);
        assert!(parse_response(b"garbage").is_err());
    }

    #[test]
    fn signed_ranges_reuse_one_connection() {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut stream = BufReader::new(stream);
            for range in ["bytes=0-1", "bytes=2-3"] {
                let mut request = String::new();
                loop {
                    let mut line = String::new();
                    assert_ne!(stream.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    request.push_str(&line.to_ascii_lowercase());
                }
                assert!(
                    request.starts_with("get /bucket/folder/a%20b?versionid=v%2b2 http/1.1\r\n")
                );
                assert!(request.contains(&format!("range: {range}\r\n")));
                assert!(
                    request.contains("signedheaders=host;range;x-amz-content-sha256;x-amz-date")
                );
                stream
                    .get_mut()
                    .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 2\r\n\r\nok")
                    .unwrap();
            }
        });
        let mut client = Client::new(&endpoint, "bucket", "fixture", "fixture").unwrap();
        client.reads = Some(ureq::config::Config::builder().proxy(None).build().into());
        for range in ["bytes=0-1", "bytes=2-3"] {
            let response = client
                .send_once(
                    "GET",
                    "folder/a b",
                    &[("versionId", "v+2")],
                    &[("range".into(), range.into())],
                    &Body::Empty,
                )
                .unwrap();
            assert_eq!(response.status, 206);
            assert_eq!(response.body, b"ok");
        }
        server.join().unwrap();
    }

    #[test]
    fn legacy_put_retries_the_same_hashed_file_descriptor() {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;

        let local = crate::testdir::TempDir::new("archive-put");
        let path = local.join("source.pack");
        let contents = b"verified archive bytes";
        std::fs::write(&path, contents).unwrap();
        let file = File::open(&path).unwrap();
        let digest = super::super::digest::reader(&file).unwrap();
        std::fs::rename(&path, local.join("pinned.pack")).unwrap();
        std::fs::write(&path, b"replacement").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for status in ["503 Service Unavailable", "200 OK"] {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut stream = BufReader::new(stream);
                let mut request = String::new();
                loop {
                    let mut line = String::new();
                    assert_ne!(stream.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    request.push_str(&line.to_ascii_lowercase());
                }
                assert!(request.starts_with("put /bucket/archive/packs/ab/ab.pack http/1.1\r\n"));
                assert!(request.contains(&format!("content-length: {}\r\n", contents.len())));
                let mut uploaded = vec![0; contents.len()];
                stream.read_exact(&mut uploaded).unwrap();
                assert_eq!(uploaded, contents);
                write!(
                    stream.get_mut(),
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                )
                .unwrap();
            }
        });
        let client = Client::new(&endpoint, "bucket", "fixture", "fixture").unwrap();
        let response = client
            .put_fd(
                "archive/packs/ab/ab.pack",
                &file,
                &digest.md5,
                &digest.sha256,
                &[],
            )
            .unwrap();
        assert_eq!(response.status, 200);
        server.join().unwrap();
    }

    #[test]
    fn list_page() {
        let x = "<ListBucketResult><IsTruncated>true</IsTruncated><Contents><Key>p/a&amp;b.pack</Key><Size>12</Size></Contents><Contents><Key>p/c.snap</Key><LastModified>x</LastModified><Size>7</Size></Contents><NextContinuationToken>t</NextContinuationToken></ListBucketResult>";
        assert_eq!(
            parse_list(x).unwrap(),
            vec![("p/a&b.pack".to_string(), 12), ("p/c.snap".to_string(), 7)]
        );
        assert!(parse_list("<Contents><Key>k</Key></Contents>").is_err());
    }

    #[test]
    fn an_exact_version_read_recovers_after_three_unavailable_responses() {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(15)))
                .unwrap();
            let mut stream = BufReader::new(stream);
            for attempt in 0..4 {
                let mut request = String::new();
                loop {
                    let mut line = String::new();
                    assert_ne!(stream.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    request.push_str(&line.to_ascii_lowercase());
                }
                assert!(request.starts_with("get /bucket/pack?versionid=retained http/1.1\r\n"));
                assert!(request.contains("range: bytes=0-1\r\n"));
                let response: &[u8] = if attempt < 3 {
                    b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: 0\r\n\r\n"
                } else {
                    b"HTTP/1.1 206 Partial Content\r\nContent-Length: 2\r\n\r\nok"
                };
                stream.get_mut().write_all(response).unwrap();
            }
        });
        let mut client = Client::new(&endpoint, "bucket", "fixture", "fixture").unwrap();
        client.reads = Some(
            ureq::config::Config::builder()
                .proxy(None)
                .http_status_as_error(false)
                .build()
                .into(),
        );
        let response = client
            .send(
                "GET",
                "pack",
                &[("versionId", "retained")],
                &[("range".into(), "bytes=0-1".into())],
                Body::Empty,
            )
            .unwrap();
        assert_eq!(response.status, 206);
        assert_eq!(response.body, b"ok");
        assert_eq!(client.retry_events(), 3);
        server.join().unwrap();
    }

    #[test]
    fn read_retry_accepts_seconds_and_http_dates_and_bounds_backoff() {
        let now = httpdate::parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT").unwrap();
        assert_eq!(retry_after(" 75 ", now), Some(Duration::from_secs(75)));
        assert_eq!(
            retry_after("Sun, 06 Nov 1994 08:50:37 GMT", now),
            Some(Duration::from_secs(60))
        );
        assert_eq!(
            retry_after("Sun, 06 Nov 1994 08:49:36 GMT", now),
            Some(Duration::ZERO)
        );
        assert!(retry_after("later", now).is_none());
        assert_eq!(read_backoff(0, 0), Duration::from_secs(1));
        assert_eq!(read_backoff(1, u16::MAX), Duration::from_secs(3));
        assert_eq!(read_backoff(7, u16::MAX), Duration::from_secs(45));
    }

    #[test]
    fn regions_and_redaction() {
        assert_eq!(
            region_of("s3.us-west-004.backblazeb2.com").as_deref(),
            Some("us-west-004")
        );
        assert_eq!(region_of("example.com"), None);
        let c = Client::new(
            "https://s3.eu-central-003.backblazeb2.com",
            "bkt-name",
            "KEYID",
            "SECRETVALUE",
        )
        .unwrap();
        assert_eq!(
            c.redact("bkt-name KEYID SECRETVALUE"),
            "<bucket> <key id> <app key>"
        );
        let bare = Client::new("s3.eu-central-003.backblazeb2.com", "b", "k", "s").unwrap();
        assert_eq!(bare.endpoint(), c.endpoint());
        assert!(Client::new("http://s3.eu-central-003.backblazeb2.com", "b", "k", "s").is_err());
        assert!(Client::new("https://h/x", "b", "k", "s").is_err());
    }
}
