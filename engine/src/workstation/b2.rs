use std::io::{Read, Seek, SeekFrom};
use std::time::Duration;

use crate::offsite::{
    digest, parse_rfc3339,
    s3::{Body, Client, MAX_GET_BYTES, PutReply, Response, b2_s3_endpoint, xml_tag, xml_unescape},
};
use crate::store::crypto::to_hex;
use crate::util::Res;

use super::manifest::PackRef;
use super::pack_storage::{PackStore, PackVersion, SubmittedPack};
use super::staging::Sealed;

pub enum Access {
    Backup,
    Restore,
}

pub struct Publisher {
    client: Client,
    prefix: String,
    identity: String,
}

pub struct Verified {
    publisher: String,
    key: String,
    version: String,
    size: u64,
    sha256: String,
    retained_until: String,
}

enum Uploaded {
    Version(PackVersion),
    AlreadyVerified(Verified),
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Retained {
    pub version: String,
    pub until: String,
}

impl Verified {
    pub fn pack_ref(&self, name: String) -> PackRef {
        PackRef {
            name,
            version: self.version.clone(),
            size: self.size,
            sha256: self.sha256.clone(),
        }
    }
    pub fn retained(&self) -> Retained {
        Retained {
            version: self.version.clone(),
            until: self.retained_until.clone(),
        }
    }
    pub fn version(&self) -> &str {
        &self.version
    }
    pub fn size(&self) -> u64 {
        self.size
    }
    pub fn digest(&self) -> &str {
        &self.sha256
    }
    pub fn check_bytes(&self, data: &[u8]) -> Res<()> {
        if data.len() as u64 != self.size
            || to_hex(ring::digest::digest(&ring::digest::SHA256, data).as_ref()) != self.sha256
        {
            return Err("receipt digest differs from exact object".into());
        }
        Ok(())
    }
}

fn good(r: Response, action: &str, expected: u16) -> Res<Response> {
    if r.status != expected {
        Err(format!("{action}: {}", r.why()))
    } else {
        Ok(r)
    }
}

impl Publisher {
    pub fn new(
        endpoint: &str,
        bucket: &str,
        prefix: &str,
        key_id: &str,
        secret: &str,
        access: Access,
    ) -> Res<Self> {
        if prefix.is_empty()
            || !prefix.ends_with('/')
            || prefix.contains("..")
            || prefix.starts_with('/')
        {
            return Err("unsafe B2 prefix".into());
        }
        let named;
        let endpoint = if endpoint.is_empty() {
            named = b2_s3_endpoint(key_id, secret)?;
            &named
        } else {
            endpoint
        };
        let client = Client::new(endpoint, bucket, key_id, secret)?;
        let authority = client.authorize_account()?;
        let storage = &authority["apiInfo"]["storageApi"];
        let allowed = if storage["allowed"].is_object() {
            &storage["allowed"]
        } else {
            &authority["allowed"]
        };
        let buckets = allowed["buckets"]
            .as_array()
            .ok_or("B2 key has no restricted bucket list")?;
        let caps = allowed["capabilities"]
            .as_array()
            .ok_or("B2 key has no capability list")?;
        let has = |needed| caps.iter().any(|c| c.as_str() == Some(needed));
        if buckets.len() != 1
            || buckets[0]["name"].as_str() != Some(bucket)
            || allowed["namePrefix"].as_str() != Some(prefix)
            || caps.iter().any(|c| {
                matches!(
                    c.as_str(),
                    Some("deleteFiles" | "bypassGovernance" | "writeBucketRetentions")
                )
            })
            || !["readFiles", "listFiles", "readFileRetentions"]
                .into_iter()
                .all(has)
            || (matches!(access, Access::Backup)
                && !["writeFiles", "writeFileRetentions"].into_iter().all(has))
        {
            return Err("B2 key authority exceeds or misses workstation scope".into());
        }
        Ok(Self {
            client: client.with_pooled_reads(),
            prefix: prefix.to_string(),
            identity: format!("{endpoint}/{bucket}/{prefix}/{key_id}"),
        })
    }

    #[cfg(test)]
    pub(super) fn fixture_unchecked(endpoint: &str, bucket: &str, prefix: &str) -> Res<Self> {
        Ok(Self {
            client: Client::new(endpoint, bucket, "id", "secret")?,
            prefix: prefix.into(),
            identity: format!("{endpoint}/{bucket}/{prefix}/id"),
        })
    }

    pub fn check_receipt(&self, rel: &str, v: &Verified) -> Res<()> {
        if v.publisher != self.identity || v.key != self.key(rel)? {
            return Err("receipt names another publisher or object".into());
        }
        Ok(())
    }

    fn key(&self, rel: &str) -> Res<String> {
        if rel.is_empty()
            || rel.starts_with('/')
            || rel
                .split('/')
                .any(|p| p.is_empty() || p == "." || p == "..")
        {
            return Err("unsafe object name".into());
        }
        Ok(format!("{}{}", self.prefix, rel))
    }

    pub fn list_keys(&self, rel_prefix: &str) -> Res<Vec<String>> {
        let prefix = self.key(rel_prefix.trim_end_matches('/'))?;
        let prefix = if rel_prefix.ends_with('/') {
            format!("{prefix}/")
        } else {
            prefix
        };
        let mut marker: Option<(String, String)> = None;
        let mut keys = std::collections::BTreeSet::new();
        loop {
            let mut q = vec![("versions", ""), ("prefix", prefix.as_str())];
            if let Some((k, v)) = &marker {
                q.push(("key-marker", k));
                q.push(("version-id-marker", v));
            }
            let r = good(
                self.client.send("GET", "", &q, &[], Body::Empty)?,
                "list keys",
                200,
            )?;
            let body = r.text();
            for part in body.split("<Version>").skip(1) {
                let key = xml_unescape(xml_tag(part, "Key").ok_or("version without key")?);
                if let Some(rel) = key.strip_prefix(&self.prefix) {
                    keys.insert(rel.to_string());
                }
            }
            match xml_tag(&body, "IsTruncated") {
                Some("false") => return Ok(keys.into_iter().collect()),
                Some("true") => (),
                _ => return Err("incomplete object key list".into()),
            }
            let next = (
                xml_unescape(xml_tag(&body, "NextKeyMarker").ok_or("list lacks key cursor")?),
                xml_unescape(
                    xml_tag(&body, "NextVersionIdMarker").ok_or("list lacks version cursor")?,
                ),
            );
            if marker.as_ref() == Some(&next) {
                return Err("list repeated cursor".into());
            }
            marker = Some(next);
        }
    }

    pub fn list_versions(&self, rel: &str) -> Res<Vec<String>> {
        let key = self.key(rel)?;
        let mut marker: Option<(String, String)> = None;
        let mut versions = Vec::new();
        loop {
            let mut q = vec![("versions", ""), ("prefix", key.as_str())];
            if let Some((key_marker, version_marker)) = &marker {
                q.push(("key-marker", key_marker));
                q.push(("version-id-marker", version_marker));
            }
            let r = good(
                self.client.send("GET", "", &q, &[], Body::Empty)?,
                "list versions",
                200,
            )?;
            let body = r.text();
            versions.extend(versions_on_page(&body, &key)?);
            match xml_tag(&body, "IsTruncated") {
                Some("false") => return Ok(versions),
                Some("true") => (),
                _ => return Err("incomplete version list".into()),
            }
            let next = (
                xml_unescape(
                    xml_tag(&body, "NextKeyMarker").ok_or("version list lacks key cursor")?,
                ),
                xml_unescape(
                    xml_tag(&body, "NextVersionIdMarker")
                        .ok_or("version list lacks version cursor")?,
                ),
            );
            if marker.as_ref() == Some(&next) {
                return Err("version list repeated cursor".into());
            }
            marker = Some(next);
        }
    }

    fn probe_version(&self, key: &str, size: u64) -> Option<String> {
        let response = self
            .client
            .probe(&[("versions", ""), ("prefix", key), ("max-keys", "2")])
            .ok()?;
        let body = response.text();
        if response.status != 200 || xml_tag(&body, "IsTruncated") != Some("false") {
            return None;
        }
        let mut rows = matching_version_rows(&body, key);
        let row = rows.next()?;
        if rows.next().is_some() || xml_tag(row, "Size")?.parse::<u64>().ok()? != size {
            return None;
        }
        Some(xml_unescape(
            xml_tag(row, "VersionId").filter(|id| !id.is_empty())?,
        ))
    }

    pub fn terminal_version(&self, rel: &str, size: u64, sha256: &str) -> Res<Option<String>> {
        let mut found = None;
        for version in self.list_versions(rel)? {
            let data = self.read(rel, &version)?;
            if data.len() as u64 != size
                || to_hex(ring::digest::digest(&ring::digest::SHA256, &data).as_ref()) != sha256
            {
                return Err("conflicting terminal version".into());
            }
            found.get_or_insert(version);
        }
        Ok(found)
    }

    pub fn read(&self, rel: &str, version: &str) -> Res<Vec<u8>> {
        let key = self.key(rel)?;
        if version.is_empty() {
            return Err("missing version ID".into());
        }
        let r = good(
            self.client
                .send("GET", &key, &[("versionId", version)], &[], Body::Empty)?,
            "read exact version",
            200,
        )?;
        if r.body.len() > MAX_GET_BYTES {
            return Err("small object exceeds 16 MiB".into());
        }
        Ok(r.body)
    }

    pub fn read_range(&self, rel: &str, version: &str, from: u64, len: usize) -> Res<Vec<u8>> {
        self.read_range_with_length(rel, version, from, len)
            .map(|(body, _)| body)
    }

    fn read_range_with_length(
        &self,
        rel: &str,
        version: &str,
        from: u64,
        len: usize,
    ) -> Res<(Vec<u8>, u64)> {
        if len == 0 || len > MAX_GET_BYTES {
            return Err("invalid bounded object range".into());
        }
        let key = self.key(rel)?;
        let to = from.checked_add(len as u64 - 1).ok_or("range overflow")?;
        let r = self.client.send(
            "GET",
            &key,
            &[("versionId", version)],
            &[("range".into(), format!("bytes={from}-{to}"))],
            Body::Empty,
        )?;
        if r.status != 206 || r.body.len() != len {
            return Err(format!("exact version range: {}", r.why()));
        }
        let span = format!("{from}-{to}");
        let object_length = r
            .header("content-range")
            .and_then(|value| value.strip_prefix("bytes "))
            .and_then(|value| value.split_once('/'))
            .filter(|(received, _)| *received == span)
            .and_then(|(_, length)| length.parse::<u64>().ok())
            .filter(|length| *length > to)
            .ok_or("exact version returned an invalid Content-Range")?;
        Ok((r.body, object_length))
    }

    pub fn read_index(
        &self,
        p: &PackRef,
        keys: &crate::store::crypto::Keys,
    ) -> Res<Vec<crate::store::pack::PackEntry>> {
        let rel = format!("packs/{}.pack", p.name);
        // The footer and typical encrypted index fit in one bounded range.
        let tail_size = p.size.min(16 << 10);
        let (tail, size) =
            self.read_range_with_length(&rel, &p.version, p.size - tail_size, tail_size as usize)?;
        if size != p.size {
            return Err("exact pack version has the wrong size".into());
        }
        let mut reader = RangeReader {
            publisher: self,
            rel,
            version: &p.version,
            size: p.size,
            pos: 0,
            tail,
        };
        let (entries, bytes) = crate::store::pack::read_index_from(&mut reader, &p.name, keys)
            .map_err(|e| e.text().to_string())?;
        if bytes != p.size {
            return Err("pack index size mismatch".into());
        }
        Ok(entries)
    }

    pub fn object_reader<'a>(&'a self, rel: String, version: &'a str, size: u64) -> impl Read + 'a {
        std::io::BufReader::with_capacity(
            4 << 20,
            RangeReader {
                publisher: self,
                rel,
                version,
                size,
                pos: 0,
                tail: Vec::new(),
            },
        )
    }

    pub fn retention(&self, rel: &str, version: &str) -> Res<String> {
        super::fault::hit("retention_before")?;
        let key = self.key(rel)?;
        let r = good(
            self.client.send(
                "GET",
                &key,
                &[("retention", ""), ("versionId", version)],
                &[],
                Body::Empty,
            )?,
            "read retention",
            200,
        )?;
        let body = r.text();
        if xml_tag(&body, "Mode") != Some("COMPLIANCE") {
            return Err("version is not in compliance mode".into());
        }
        let until = xml_tag(&body, "RetainUntilDate")
            .map(str::to_string)
            .ok_or_else(|| "retention has no date".to_string())?;
        super::fault::hit("retention_after")?;
        Ok(until)
    }

    pub fn ensure_retention(&self, rel: &str, version: &str, until: &str) -> Res<String> {
        let mut actual = self.retention(rel, version)?;
        let target = parse_rfc3339(until).ok_or("invalid retention deadline")?;
        if parse_rfc3339(&actual).ok_or("invalid actual retention")? < target {
            let key = self.key(rel)?;
            let xml = crate::offsite::s3::retention_xml(until);
            let headers = [(
                "content-md5".into(),
                digest::base64(&digest::md5(xml.as_bytes())),
            )];
            good(
                self.client.send(
                    "PUT",
                    &key,
                    &[("retention", ""), ("versionId", version)],
                    &headers,
                    Body::Bytes(xml.as_bytes()),
                )?,
                "extend retention",
                200,
            )?;
            actual = self.retention(rel, version)?;
        }
        if parse_rfc3339(&actual).ok_or("invalid actual retention")? < target {
            return Err("retention read-back is short".into());
        }
        Ok(actual)
    }

    pub(super) fn matches_digest(
        &self,
        rel: &str,
        version: &str,
        size: u64,
        sha256: &str,
    ) -> Res<bool> {
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        if size == 0 && !self.read(rel, version)?.is_empty() {
            return Ok(false);
        }
        let mut offset = 0;
        while offset < size {
            let n = (size - offset).min(MAX_GET_BYTES as u64) as usize;
            let (body, object_length) = self.read_range_with_length(rel, version, offset, n)?;
            if object_length != size {
                return Ok(false);
            }
            hash.update(&body);
            offset += n as u64;
        }
        Ok(to_hex(hash.finish().as_ref()) == sha256)
    }

    pub fn verify(
        &self,
        rel: &str,
        version: &str,
        size: u64,
        sha256: &str,
        until: &str,
    ) -> Res<Verified> {
        if !self.matches_digest(rel, version, size, sha256)? {
            return Err("exact object version failed full digest check".into());
        }
        let retained_until = self.ensure_retention(rel, version, until)?;
        Ok(Verified {
            publisher: self.identity.clone(),
            key: self.key(rel)?,
            version: version.to_string(),
            size,
            sha256: sha256.to_string(),
            retained_until,
        })
    }

    pub fn reconcile(
        &self,
        rel: &str,
        size: u64,
        sha256: &str,
        until: &str,
    ) -> Res<Option<Verified>> {
        for version in self.list_versions(rel)? {
            if self.matches_digest(rel, &version, size, sha256)? {
                let retained_until = self.ensure_retention(rel, &version, until)?;
                return Ok(Some(Verified {
                    publisher: self.identity.clone(),
                    key: self.key(rel)?,
                    version,
                    size,
                    sha256: sha256.to_string(),
                    retained_until,
                }));
            }
        }
        Ok(None)
    }

    pub fn put(&self, rel: &str, sealed: &Sealed, until: &str) -> Res<Verified> {
        let uploaded = self.begin_put(rel, sealed, until, None)?;
        self.verify_upload(rel, uploaded, until)
    }

    fn verify_upload(&self, rel: &str, uploaded: Uploaded, until: &str) -> Res<Verified> {
        match uploaded {
            Uploaded::Version(v) => self.verify(rel, &v.version, v.size, &v.sha256, until),
            Uploaded::AlreadyVerified(verified) => Ok(verified),
        }
    }

    fn begin_put(
        &self,
        rel: &str,
        sealed: &Sealed,
        until: &str,
        delay: Option<Duration>,
    ) -> Res<Uploaded> {
        super::fault::hit("put_before")?;
        let d = digest_sealed(sealed)?;
        let key = self.key(rel)?;
        let headers = [
            ("x-amz-object-lock-mode".into(), "COMPLIANCE".into()),
            ("x-amz-object-lock-retain-until-date".into(), until.into()),
        ];
        for _ in 0..3 {
            let reply = match delay {
                Some(delay) => {
                    self.client
                        .put_watched(&key, sealed.file(), &d, &headers, delay, || {
                            self.probe_version(&key, d.size)
                        })
                }
                None => self
                    .client
                    .put_fd_once(&key, sealed.file(), &d.md5, &d.sha256, &headers)
                    .map(PutReply::Http),
            };
            match reply {
                Ok(PutReply::FoundVersion(id)) => {
                    self.client.record_retry();
                    crate::util::log("B2 found the stored pack while its PUT response was pending");
                    super::fault::hit("put_after")?;
                    return Ok(Uploaded::Version(PackVersion {
                        version: id,
                        size: d.size,
                        sha256: d.sha256,
                    }));
                }
                Ok(PutReply::Http(r)) if r.status == 200 || r.status == 201 => {
                    super::fault::hit("put_after")?;
                    let id = r
                        .header("x-amz-version-id")
                        .ok_or("PUT lacks version ID")?
                        .to_string();
                    return Ok(Uploaded::Version(PackVersion {
                        version: id,
                        size: d.size,
                        sha256: d.sha256,
                    }));
                }
                Ok(PutReply::Http(r)) if r.status < 500 && r.status != 429 => {
                    return Err(format!("PUT: {}", r.why()));
                }
                Ok(_) | Err(_) => {
                    self.client.record_retry();
                    if let Some(v) = self.reconcile(rel, d.size, &d.sha256, until)? {
                        return Ok(Uploaded::AlreadyVerified(v));
                    }
                }
            }
        }
        Err("PUT remained ambiguous or unavailable after reconciliation".into())
    }

    pub fn verify_existing(&self, rel: &str, p: &PackRef, until: &str) -> Res<Verified> {
        let retained_until = self.ensure_retention(rel, &p.version, until)?;
        Ok(Verified {
            publisher: self.identity.clone(),
            key: self.key(rel)?,
            version: p.version.clone(),
            size: p.size,
            sha256: p.sha256.clone(),
            retained_until,
        })
    }
}

fn versions_on_page(body: &str, key: &str) -> Res<Vec<String>> {
    matching_version_rows(body, key)
        .map(|part| {
            xml_tag(part, "VersionId")
                .filter(|id| !id.is_empty())
                .map(xml_unescape)
                .ok_or_else(|| "version without ID".into())
        })
        .collect()
}

fn matching_version_rows<'a, 'k>(
    body: &'a str,
    key: &'k str,
) -> impl Iterator<Item = &'a str> + use<'a, 'k> {
    body.split("<Version>")
        .skip(1)
        .filter_map(|part| part.split_once("</Version>").map(|(row, _)| row))
        .filter(|part| xml_tag(part, "Key").map(xml_unescape).as_deref() == Some(key))
}

struct RangeReader<'a> {
    publisher: &'a Publisher,
    rel: String,
    version: &'a str,
    size: u64,
    pos: u64,
    tail: Vec<u8>,
}

impl Read for RangeReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() || self.pos >= self.size {
            return Ok(0);
        }
        let n = buf
            .len()
            .min((self.size - self.pos) as usize)
            .min(MAX_GET_BYTES);
        let tail_start = self.size - self.tail.len() as u64;
        if self.pos >= tail_start {
            let start = (self.pos - tail_start) as usize;
            buf[..n].copy_from_slice(&self.tail[start..start + n]);
        } else {
            let (bytes, size) = self
                .publisher
                .read_range_with_length(&self.rel, self.version, self.pos, n)
                .map_err(std::io::Error::other)?;
            if size != self.size {
                return Err(std::io::Error::other("exact version has the wrong size"));
            }
            buf[..n].copy_from_slice(&bytes);
        }
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for RangeReader<'_> {
    fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
        let base: i128 = match from {
            SeekFrom::Start(n) => n.into(),
            SeekFrom::End(n) => self.size as i128 + n as i128,
            SeekFrom::Current(n) => self.pos as i128 + n as i128,
        };
        if base < 0 || base > self.size as i128 {
            return Err(std::io::Error::other("pack seek outside object"));
        }
        self.pos = base as u64;
        Ok(self.pos)
    }
}

fn digest_sealed(sealed: &Sealed) -> Res<digest::FileDigest> {
    let mut f = sealed.file().try_clone().map_err(|e| e.to_string())?;
    f.rewind().map_err(|e| e.to_string())?;
    digest::reader(f)
}

impl From<Verified> for PackVersion {
    fn from(verified: Verified) -> Self {
        Self {
            version: verified.version,
            size: verified.size,
            sha256: verified.sha256,
        }
    }
}

impl PackStore for Publisher {
    fn send_pack(&self, rel: &str, sealed: &Sealed, until: &str) -> Res<SubmittedPack> {
        match self.begin_put(rel, sealed, until, Some(Duration::from_secs(15)))? {
            Uploaded::Version(version) => Ok(SubmittedPack::Identified(version)),
            Uploaded::AlreadyVerified(verified) => Ok(SubmittedPack::Checked(verified.into())),
        }
    }

    fn verify_pack(&self, rel: &str, upload: SubmittedPack, until: &str) -> Res<PackVersion> {
        match upload {
            SubmittedPack::Identified(v) => self
                .verify(rel, &v.version, v.size, &v.sha256, until)
                .map(Into::into),
            SubmittedPack::Checked(v) => Ok(v),
        }
    }

    fn retry_events(&self) -> u64 {
        self.client.retry_events()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::offsite::sigv4::{self, Creds, Request};
    use crate::testdir::TempDir;
    use crate::workstation::staging::Owner;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::AsRawFd;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    #[derive(Default)]
    struct State {
        puts: usize,
        pack_body_gets: usize,
        retention_writes: Vec<String>,
        ignore_extension: Option<String>,
        pack_ranges: Vec<(usize, usize)>,
        objects: Vec<(String, String, Vec<u8>, String)>,
        auth_caps: Option<Vec<String>>,
        auth_prefix: Option<String>,
        auth_bucket: Option<String>,
        delay_pack_reply: Option<Duration>,
        inspect_pack_overlap: bool,
        overlapped_pack: bool,
        track_pack_verification: bool,
        first_pack_unavailable: bool,
        verification_reads: std::collections::BTreeMap<String, usize>,
    }

    struct Server {
        addr: std::net::SocketAddr,
        state: Arc<Mutex<State>>,
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }
    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
            if let Some(thread) = self.thread.take() {
                thread.join().unwrap();
            }
        }
    }

    fn decode(s: &str) -> String {
        let mut out = Vec::new();
        let b = s.as_bytes();
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'%'
                && i + 2 < b.len()
                && let Ok(x) = u8::from_str_radix(&s[i + 1..i + 3], 16)
            {
                out.push(x);
                i += 3;
                continue;
            }
            out.push(if b[i] == b'+' { b' ' } else { b[i] });
            i += 1;
        }
        String::from_utf8(out).unwrap()
    }

    fn handle(mut stream: TcpStream, state: &Arc<Mutex<State>>) {
        let mut raw = Vec::new();
        let mut b = [0; 8192];
        let (head, body) = loop {
            let n = stream.read(&mut b).unwrap_or(0);
            if n == 0 {
                return;
            }
            raw.extend_from_slice(&b[..n]);
            if let Some(i) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8(raw[..i].to_vec()).unwrap();
                let len: usize = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|v| v.trim().parse().ok())
                    })
                    .unwrap_or(0);
                if head
                    .lines()
                    .any(|line| line.eq_ignore_ascii_case("Expect: 100-continue"))
                {
                    let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
                }
                while raw.len() < i + 4 + len {
                    let n = stream.read(&mut b).unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&b[..n]);
                }
                break (head, raw[i + 4..i + 4 + len].to_vec());
            }
        };
        let mut lines = head.lines();
        let first = lines.next().unwrap();
        let mut words = first.split_whitespace();
        let method = words.next().unwrap();
        let uri = words.next().unwrap();
        let (path, query) = uri.split_once('?').unwrap_or((uri, ""));
        let q: Vec<(String, String)> = query
            .split('&')
            .filter(|s| !s.is_empty())
            .map(|s| {
                let (k, v) = s.split_once('=').unwrap_or((s, ""));
                (decode(k), decode(v))
            })
            .collect();
        let headers: Vec<(String, String)> = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_string()))
            .collect();
        if path == "/b2api/v4/b2_authorize_account" {
            let st = state.lock().unwrap();
            let caps = st.auth_caps.clone().unwrap_or_else(|| {
                [
                    "readFiles",
                    "writeFiles",
                    "listFiles",
                    "readFileRetentions",
                    "writeFileRetentions",
                ]
                .iter()
                .map(|s| s.to_string())
                .collect()
            });
            let prefix = st.auth_prefix.as_deref().unwrap_or("prefix/");
            let bucket = st.auth_bucket.as_deref().unwrap_or("bucket");
            let body = serde_json::json!({"apiInfo":{"storageApi":{"allowed":{"buckets":[{"id":"bucket-id","name":bucket}],"namePrefix":prefix,"capabilities":caps}}}}).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            return;
        }
        let h = |key: &str| {
            headers
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
        };
        let signed = h("authorization")
            .and_then(|s| s.split("SignedHeaders=").nth(1))
            .and_then(|s| s.split(',').next())
            .unwrap_or("");
        let signed_headers: Vec<(String, String)> = signed
            .split(';')
            .filter_map(|k| h(k).map(|v| (k.to_string(), v.to_string())))
            .collect();
        let payload = h("x-amz-content-sha256").unwrap_or("");
        let expected = sigv4::authorization(
            &Creds {
                key_id: "id",
                secret: "secret",
            },
            "test-region",
            "s3",
            &Request {
                method,
                path: &decode(path),
                query: &q,
                headers: &signed_headers,
                payload_sha256: payload,
            },
        )
        .unwrap_or_default();
        let valid =
            h("authorization") == Some(expected.as_str()) && payload == sigv4::sha256_hex(&body);
        let key = decode(path).trim_start_matches("/bucket/").to_string();
        let version = q
            .iter()
            .find(|(k, _)| k == "versionId")
            .map(|(_, v)| v.as_str());
        let until = h("x-amz-object-lock-retain-until-date")
            .unwrap_or("2099-01-01T00:00:00Z")
            .to_string();
        let mut st = state.lock().unwrap();
        let (code, extra, response, lose_ack) = if !valid || method == "DELETE" {
            (403, vec![], vec![], false)
        } else if method == "PUT" && q.iter().any(|(k, _)| k == "retention") {
            let xml = String::from_utf8_lossy(&body);
            let target = crate::offsite::s3::xml_tag(&xml, "RetainUntilDate").unwrap_or("");
            st.retention_writes.push(key.clone());
            let ignore = st.ignore_extension.as_ref() == Some(&key);
            let obj = st
                .objects
                .iter_mut()
                .find(|(k, v, _, _)| k == &key && Some(v.as_str()) == version);
            if let Some(obj) = obj {
                if target < obj.3.as_str() {
                    (403, vec![], vec![], false)
                } else {
                    if !ignore {
                        obj.3 = target.to_string();
                    }
                    (200, vec![], vec![], false)
                }
            } else {
                (404, vec![], vec![], false)
            }
        } else if method == "PUT" {
            st.puts += 1;
            if st.puts == 1 {
                (500, vec![], vec![], false)
            } else {
                let v = format!("v{}", st.puts);
                st.objects.push((key.clone(), v.clone(), body, until));
                (200, vec![("x-amz-version-id", v)], vec![], st.puts == 2)
            }
        } else if method == "GET" && q.iter().any(|(k, _)| k == "versions") {
            let prefix = q
                .iter()
                .find(|(k, _)| k == "prefix")
                .map(|(_, v)| v.as_str())
                .unwrap_or("");
            let rows = st
                .objects
                .iter()
                .filter(|(k, _, _, _)| k.starts_with(prefix))
                .map(|(k, v, body, _)| {
                    format!("<Version><Key>{k}</Key><VersionId>{v}</VersionId><Size>{}</Size></Version>", body.len())
                })
                .collect::<String>();
            (200,vec![],format!("<ListVersionsResult><IsTruncated>false</IsTruncated>{rows}</ListVersionsResult>").into_bytes(),false)
        } else if method == "GET" {
            let range = h("range").map(|range| {
                let (start, end) = range
                    .strip_prefix("bytes=")
                    .and_then(|value| value.split_once('-'))
                    .unwrap();
                (
                    start.parse::<usize>().unwrap(),
                    end.parse::<usize>().unwrap(),
                )
            });
            if key.contains("/packs/")
                && let Some(range) = range
            {
                st.pack_ranges.push(range);
            }
            let unavailable = st.track_pack_verification
                && range.is_some()
                && key.starts_with("prefix/packs/")
                && st
                    .objects
                    .iter()
                    .any(|(k, _, _, _)| k.ends_with("/tree.manifest"))
                && {
                    *st.verification_reads.entry(key.clone()).or_default() += 1;
                    st.first_pack_unavailable
                        && st
                            .objects
                            .iter()
                            .filter(|(k, _, _, _)| k.starts_with("prefix/packs/"))
                            .map(|(k, _, _, _)| k)
                            .min()
                            == Some(&key)
                };
            if key.contains("/packs/")
                && range.is_none()
                && !q.iter().any(|(k, _)| k == "retention")
            {
                st.pack_body_gets += 1;
            }
            let obj = st
                .objects
                .iter()
                .find(|(k, v, _, _)| k == &key && Some(v.as_str()) == version);
            if unavailable {
                (
                    503,
                    vec![("retry-after", "0".into())],
                    b"<Error><Code>ServiceUnavailable</Code></Error>".to_vec(),
                    false,
                )
            } else if let Some(obj) = obj {
                if q.iter().any(|(k, _)| k == "retention") {
                    (200,vec![],format!("<Retention><Mode>COMPLIANCE</Mode><RetainUntilDate>{}</RetainUntilDate></Retention>",obj.3).into_bytes(),false)
                } else if let Some((a, b)) = range {
                    if b < obj.2.len() && a <= b {
                        (
                            206,
                            vec![("content-range", format!("bytes {a}-{b}/{}", obj.2.len()))],
                            obj.2[a..=b].to_vec(),
                            false,
                        )
                    } else {
                        (416, vec![], vec![], false)
                    }
                } else {
                    (200, vec![], obj.2.clone(), false)
                }
            } else {
                (404, vec![], vec![], false)
            }
        } else {
            (400, vec![], vec![], false)
        };
        let delayed_pack = method == "PUT" && code == 200 && key == "prefix/packs/late.pack";
        let delay = delayed_pack.then_some(st.delay_pack_reply).flatten();
        let watch_overlap = key.starts_with("prefix/packs/")
            && method == "GET"
            && code == 206
            && st.inspect_pack_overlap;
        if watch_overlap {
            st.inspect_pack_overlap = false;
        }
        drop(st);
        if watch_overlap {
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_secs(2) {
                let mut st = state.lock().unwrap();
                if st
                    .objects
                    .iter()
                    .filter(|(key, _, _, _)| key.starts_with("prefix/packs/"))
                    .count()
                    >= 2
                {
                    st.overlapped_pack = true;
                    break;
                }
                drop(st);
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        if lose_ack {
            return;
        }
        if let Some(delay) = delay {
            std::thread::sleep(delay);
        }
        let mut reply = format!(
            "HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n",
            response.len()
        );
        for (k, v) in extra {
            reply.push_str(&format!("{k}: {v}\r\n"));
        }
        reply.push_str("\r\n");
        let _ = stream
            .write_all(reply.as_bytes())
            .and_then(|()| stream.write_all(&response));
    }

    impl Server {
        fn start() -> Self {
            Self::accept(false)
        }

        fn accept(parallel: bool) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let state = Arc::new(Mutex::new(State::default()));
            let stop = Arc::new(AtomicBool::new(false));
            let s = Arc::clone(&state);
            let done = Arc::clone(&stop);
            let thread = std::thread::spawn(move || {
                std::thread::scope(|scope| {
                    while !done.load(Ordering::SeqCst) {
                        match listener.accept() {
                            Ok(_) if done.load(Ordering::SeqCst) => break,
                            Ok((stream, _)) if parallel => {
                                let state = Arc::clone(&s);
                                scope.spawn(move || handle(stream, &state));
                            }
                            Ok((stream, _)) => handle(stream, &s),
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                // Wake on incoming requests. Recheck stop even if Drop's
                                // loopback connection failed (for example, out of fds).
                                let mut event = libc::pollfd {
                                    fd: listener.as_raw_fd(),
                                    events: libc::POLLIN,
                                    revents: 0,
                                };
                                // SAFETY: one initialized pollfd borrows a live listener.
                                if unsafe { libc::poll(&mut event, 1, 100) } < 0 {
                                    let error = std::io::Error::last_os_error();
                                    assert_eq!(
                                        error.kind(),
                                        std::io::ErrorKind::Interrupted,
                                        "{error}"
                                    );
                                }
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                            Err(error) => panic!("fixture listener accept failed: {error}"),
                        }
                    }
                })
            });
            Self {
                addr,
                state,
                stop,
                thread: Some(thread),
            }
        }
    }

    #[test]
    fn recovers_a_stored_pack_while_the_put_reply_is_held() {
        let server = Server::accept(true);
        {
            let mut state = server.state.lock().unwrap();
            state.puts = 2;
            state.delay_pack_reply = Some(Duration::from_secs(2));
        }
        let scratch = TempDir::new("b2-late-put");
        let stage = Owner::open(&scratch.join("stage"), "fixture").unwrap();
        let (mut file, name) = stage.create("pack").unwrap();
        file.write_all(b"keep these bytes").unwrap();
        file.sync_all().unwrap();
        drop(file);
        let pack = stage.seal(name).unwrap();
        let publisher = Publisher::new(
            &format!("http://{}", server.addr),
            "bucket",
            "prefix/",
            "id",
            "secret",
            Access::Backup,
        )
        .unwrap();
        let key = "packs/late.pack";
        let until = "2099-01-01T00:00:00Z";
        let result = publisher
            .begin_put(key, &pack, until, Some(Duration::from_millis(50)))
            .unwrap();
        assert_eq!(
            publisher.retry_events(),
            1,
            "the stalled response was recovered by lookup"
        );
        {
            let state = server.state.lock().unwrap();
            assert_eq!(state.puts, 3, "one PUT only");
            assert!(state.pack_ranges.is_empty(), "readback runs separately");
        }
        let verified = publisher.verify_upload(key, result, until).unwrap();
        assert_eq!(verified.version(), "v3");
        assert_eq!(
            publisher.read(key, verified.version()).unwrap(),
            b"keep these bytes"
        );
    }

    #[test]
    fn reconcile_rejects_a_longer_version_with_a_matching_prefix() {
        let server = Server::accept(true);
        let until = "2099-01-01T00:00:00Z";
        let key = "packs/size.pack";
        let expected = b"stored pack";
        {
            let mut state = server.state.lock().unwrap();
            state.objects.push((
                format!("prefix/{key}"),
                "longer".into(),
                b"stored pack followed by extra bytes".to_vec(),
                until.into(),
            ));
        }
        let publisher = Publisher::new(
            &format!("http://{}", server.addr),
            "bucket",
            "prefix/",
            "id",
            "secret",
            Access::Backup,
        )
        .unwrap();
        let sha = to_hex(ring::digest::digest(&ring::digest::SHA256, expected).as_ref());
        assert!(
            publisher
                .reconcile(key, expected.len() as u64, &sha, until)
                .unwrap()
                .is_none(),
            "a matching prefix does not prove the exact object length"
        );
    }

    #[test]
    fn signed_put_reconciles_lost_ack_and_checks_exact_locked_version() {
        let t = TempDir::new("b2-standin");
        let server = Server::start();
        let stage = Owner::open(&t.join("stage"), "fixture").unwrap();
        let (mut f, name) = stage.create("pack").unwrap();
        f.write_all(b"pack body").unwrap();
        f.sync_all().unwrap();
        drop(f);
        let sealed = stage.seal(name).unwrap();
        let p = Publisher::new(
            &format!("http://{}", server.addr),
            "bucket",
            "prefix/",
            "id",
            "secret",
            Access::Backup,
        )
        .unwrap();
        let v = p
            .put("packs/a.pack", &sealed, "2099-01-01T00:00:00Z")
            .unwrap();
        assert_eq!(v.version(), "v2");
        assert_eq!(p.read("packs/a.pack", v.version()).unwrap(), b"pack body");
        assert_eq!(server.state.lock().unwrap().puts, 2);
        let key = "prefix/packs/a.pack";
        let short = "<Retention><Mode>COMPLIANCE</Mode><RetainUntilDate>2098-01-01T00:00:00Z</RetainUntilDate></Retention>";
        let r = p
            .client
            .send(
                "PUT",
                key,
                &[("retention", ""), ("versionId", v.version())],
                &[],
                Body::Bytes(short.as_bytes()),
            )
            .unwrap();
        assert_eq!(r.status, 403);
        let r = p
            .client
            .send(
                "DELETE",
                key,
                &[("versionId", v.version())],
                &[],
                Body::Empty,
            )
            .unwrap();
        assert_eq!(r.status, 403);
        assert!(
            p.verify("packs/a.pack", v.version(), 9, "0", "2099-01-01T00:00:00Z")
                .is_err()
        );

        server.state.lock().unwrap().auth_caps = Some(
            ["listFiles", "readFiles", "readFileRetentions"]
                .map(str::to_string)
                .to_vec(),
        );
        let endpoint = format!("http://{}", server.addr);
        assert!(
            Publisher::new(
                &endpoint,
                "bucket",
                "prefix/",
                "id",
                "secret",
                Access::Backup
            )
            .is_err()
        );
        let restore = Publisher::new(
            &endpoint,
            "bucket",
            "prefix/",
            "id",
            "secret",
            Access::Restore,
        )
        .unwrap();
        restore
            .verify(
                "packs/a.pack",
                v.version(),
                v.size(),
                v.digest(),
                "2099-01-01T00:00:00Z",
            )
            .unwrap();
        assert_eq!(
            restore
                .read_range("packs/a.pack", v.version(), 0, 9)
                .unwrap(),
            b"pack body"
        );
        assert_eq!(server.state.lock().unwrap().puts, 2);
    }

    #[test]
    fn verification_batches_the_full_digest_within_the_transport_limit() {
        let server = Server::start();
        let publisher = Publisher::new(
            &format!("http://{}", server.addr),
            "bucket",
            "prefix/",
            "id",
            "secret",
            Access::Backup,
        )
        .unwrap();
        let cap = 16 << 20;
        let size = cap + 173;
        let mut data = vec![0x5a; size];
        data[cap] = 0x3c;
        let digest = to_hex(ring::digest::digest(&ring::digest::SHA256, &data).as_ref());
        let key = "prefix/packs/range-fixture.pack";
        let rel = "packs/range-fixture.pack";
        let deadline = "2099-01-01T00:00:00Z";
        {
            let mut state = server.state.lock().unwrap();
            state
                .objects
                .push((key.into(), "original".into(), data.clone(), deadline.into()));
            data[size - 1] ^= 1;
            state
                .objects
                .push((key.into(), "changed".into(), data, deadline.into()));
        }

        let verified = publisher
            .verify(rel, "original", size as u64, &digest, deadline)
            .unwrap();
        assert_eq!(verified.version(), "original");
        assert_eq!(verified.retained_until, deadline);
        assert_eq!(
            server.state.lock().unwrap().pack_ranges,
            [(0, cap - 1), (cap, size - 1)]
        );
        assert!(
            publisher
                .verify(rel, "changed", size as u64, &digest, deadline)
                .err()
                .unwrap()
                .contains("full digest check")
        );
    }

    #[test]
    fn pack_index_reads_a_tail_and_falls_back_for_larger_indexes() {
        use crate::store::{crypto::Keys, pack::PackWriter};
        let t = TempDir::new("pack-index-tail");
        let server = Server::start();
        let publisher =
            Publisher::fixture_unchecked(&format!("http://{}", server.addr), "bucket", "prefix/")
                .unwrap();
        let keys = Keys::new(&[7; 32]);
        for (name, chunks, expected_requests) in [("short", 1, 1), ("wide", 500, 3)] {
            let path = t.join(name);
            let mut writer =
                PackWriter::on_file(name.into(), std::fs::File::create(&path).unwrap()).unwrap();
            for index in 0..chunks as u32 {
                let data = index.to_le_bytes();
                let id = *blake3::hash(&data).as_bytes();
                writer
                    .append(id, data.len() as u32, &keys.seal(&data, &id))
                    .unwrap();
            }
            let (_, file, expected, size) = writer.seal(&keys).unwrap();
            drop(file);
            {
                let mut state = server.state.lock().unwrap();
                state.pack_ranges.clear();
                state.objects.push((
                    format!("prefix/packs/{name}.pack"),
                    "v1".into(),
                    std::fs::read(&path).unwrap(),
                    "2099-01-01T00:00:00Z".into(),
                ));
            }
            let pack = PackRef {
                name: name.into(),
                version: "v1".into(),
                size,
                sha256: String::new(),
            };
            let actual = publisher.read_index(&pack, &keys).unwrap();
            assert!(actual == expected);
            assert_eq!(
                server.state.lock().unwrap().pack_ranges.len(),
                expected_requests
            );
        }
    }

    #[test]
    fn provider_authority_rejects_broad_keys_and_accepts_the_restricted_key() {
        let server = Server::start();
        let endpoint = format!("http://{}", server.addr);
        assert!(
            Publisher::new(
                &endpoint,
                "bucket",
                "prefix/",
                "id",
                "secret",
                Access::Backup
            )
            .is_ok()
        );
        {
            let mut state = server.state.lock().unwrap();
            state.auth_caps = Some(
                [
                    "readFiles",
                    "writeFiles",
                    "listFiles",
                    "readFileRetentions",
                    "writeFileRetentions",
                    "deleteFiles",
                ]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            );
        }
        assert!(
            Publisher::new(
                &endpoint,
                "bucket",
                "prefix/",
                "id",
                "secret",
                Access::Restore
            )
            .is_err()
        );
        assert!(
            Publisher::new(
                &endpoint,
                "bucket",
                "prefix/",
                "id",
                "secret",
                Access::Backup
            )
            .is_err()
        );
        {
            let mut state = server.state.lock().unwrap();
            let caps = state.auth_caps.as_mut().unwrap();
            caps.retain(|cap| cap != "deleteFiles" && cap != "readFileRetentions");
        }
        assert!(
            Publisher::new(
                &endpoint,
                "bucket",
                "prefix/",
                "id",
                "secret",
                Access::Restore
            )
            .is_err()
        );
        assert!(
            Publisher::new(
                &endpoint,
                "bucket",
                "prefix/",
                "id",
                "secret",
                Access::Backup
            )
            .is_err()
        );
        {
            let mut state = server.state.lock().unwrap();
            state.auth_caps = None;
            state.auth_prefix = Some("".into());
        }
        assert!(
            Publisher::new(
                &endpoint,
                "bucket",
                "prefix/",
                "id",
                "secret",
                Access::Backup
            )
            .is_err()
        );
        {
            let mut state = server.state.lock().unwrap();
            state.auth_prefix = None;
            state.auth_bucket = Some("other".into());
        }
        assert!(
            Publisher::new(
                &endpoint,
                "bucket",
                "prefix/",
                "id",
                "secret",
                Access::Backup
            )
            .is_err()
        );
    }

    #[test]
    fn pack_identity_receipt_binds_publisher_and_object_key() {
        let server = Server::start();
        let t = TempDir::new("bound-receipt");
        let stage = Owner::open(&t.join("stage"), "fixture").unwrap();
        let (mut f, name) = stage.create("pack").unwrap();
        f.write_all(b"pack body").unwrap();
        f.sync_all().unwrap();
        drop(f);
        let sealed = stage.seal(name).unwrap();
        let endpoint = format!("http://{}", server.addr);
        let publisher = Publisher::new(
            &endpoint,
            "bucket",
            "prefix/",
            "id",
            "secret",
            Access::Backup,
        )
        .unwrap();
        let receipt = publisher
            .put("packs/a.pack", &sealed, "2099-01-01T00:00:00Z")
            .unwrap();
        assert!(publisher.check_receipt("packs/a.pack", &receipt).is_ok());
        assert!(publisher.check_receipt("packs/b.pack", &receipt).is_err());
        let other = Publisher::fixture_unchecked(&endpoint, "bucket", "other/").unwrap();
        assert!(other.check_receipt("packs/a.pack", &receipt).is_err());
    }

    #[test]
    fn locked_object_reader_handles_more_than_a_single_get_allows() {
        let server = Server::start();
        let scratch = TempDir::new("large-version-reader");
        let stage = Owner::open(&scratch.join("stage"), "fixture").unwrap();
        let (mut file, name) = stage.create("manifest").unwrap();
        for byte in 0..17 {
            file.write_all(&vec![byte; 1 << 20]).unwrap();
        }
        file.sync_all().unwrap();
        drop(file);
        let sealed = stage.seal(name).unwrap();
        let publisher = Publisher::new(
            &format!("http://{}", server.addr),
            "bucket",
            "prefix/",
            "id",
            "secret",
            Access::Backup,
        )
        .unwrap();
        let rel = "runs/run/tree.manifest";
        let receipt = publisher.put(rel, &sealed, "2099-01-01T00:00:00Z").unwrap();
        let reader = publisher.object_reader(rel.into(), receipt.version(), receipt.size());
        let observed = digest::reader(reader).unwrap();
        assert_eq!(observed.size, 17 << 20);
        assert_eq!(observed.sha256, receipt.digest());
    }

    #[test]
    fn run_plan_terminal_intent_refuses_a_conflicting_version() {
        let server = Server::start();
        let t = TempDir::new("terminal-intent");
        let stage = Owner::open(&t.join("stage"), "fixture").unwrap();
        let (mut f, name) = stage.create("terminal").unwrap();
        f.write_all(b"expected terminal").unwrap();
        f.sync_all().unwrap();
        drop(f);
        let sealed = stage.seal(name).unwrap();
        let publisher = Publisher::new(
            &format!("http://{}", server.addr),
            "bucket",
            "prefix/",
            "id",
            "secret",
            Access::Backup,
        )
        .unwrap();
        let rel = "runs/run/success.json";
        let (size, digest) = sealed.sha256().unwrap();
        publisher.put(rel, &sealed, "2099-01-01T00:00:00Z").unwrap();
        assert!(
            publisher
                .terminal_version(rel, size, &digest)
                .unwrap()
                .is_some()
        );
        let mut state = server.state.lock().unwrap();
        state
            .objects
            .iter_mut()
            .find(|(k, _, _, _)| k.ends_with("success.json"))
            .unwrap()
            .2[0] ^= 1;
        drop(state);
        assert!(publisher.terminal_version(rel, size, &digest).is_err());
    }

    #[test]
    fn sealed_upload_ignores_replaced_directory_entry() {
        let t = TempDir::new("sealed-replacement");
        let server = Server::start();
        let stage = Owner::open(&t.join("stage"), "fixture").unwrap();
        let (mut f, name) = stage.create("pack").unwrap();
        f.write_all(b"original body").unwrap();
        f.sync_all().unwrap();
        drop(f);
        let sealed = stage.seal(name.clone()).unwrap();
        std::fs::remove_file(t.join("stage").join(&name)).unwrap();
        std::fs::write(t.join("replacement"), b"substituted body").unwrap();
        std::os::unix::fs::symlink(t.join("replacement"), t.join("stage").join(&name)).unwrap();
        let p = Publisher::new(
            &format!("http://{}", server.addr),
            "bucket",
            "prefix/",
            "id",
            "secret",
            Access::Backup,
        )
        .unwrap();
        let v = p
            .put("packs/a.pack", &sealed, "2099-01-01T00:00:00Z")
            .unwrap();
        assert_eq!(
            p.read("packs/a.pack", v.version()).unwrap(),
            b"original body"
        );
        let (mut f, name) = stage.create("pack").unwrap();
        f.write_all(b"second original").unwrap();
        f.sync_all().unwrap();
        drop(f);
        let sealed = stage.seal(name.clone()).unwrap();
        std::fs::remove_file(t.join("stage").join(&name)).unwrap();
        std::fs::write(t.join("stage").join(&name), b"second substitute").unwrap();
        let v = p
            .put("packs/b.pack", &sealed, "2099-01-01T00:00:00Z")
            .unwrap();
        assert_eq!(
            p.read("packs/b.pack", v.version()).unwrap(),
            b"second original"
        );
    }

    #[test]
    fn pack_identity_and_index_only_commit_survive_shared_pack_extension() {
        shared_or_independent(false, 9);
    }

    #[test]
    fn independent_baseline_survives_interruptions_and_supplies_the_next_incremental() {
        shared_or_independent(true, 9);
    }

    #[test]
    #[ignore = "allocates a multi-pack source and both complete generations on loopback"]
    fn independent_256_mib_rollover_restores_both_generations() {
        shared_or_independent(true, 268);
    }

    fn fixture_bytes(len: usize) -> Vec<u8> {
        let mut bytes = vec![0u8; len];
        let mut seed = 1u64;
        for byte in &mut bytes {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            *byte = seed as u8;
        }
        bytes
    }

    fn tree_snapshot_stub(t: &TempDir, mount: &std::path::Path) -> crate::workstation::zfs::Owner {
        use crate::testdir::stub;
        let script = t.join("zfs");
        stub(
            &script,
            &format!(
                r#"#!/bin/sh
set -eu
mount='{}'
case "$1" in
  get) echo "$mount" ;;
  list) for p in "$mount"/.zfs/snapshot/*; do test -d "$p" && echo "pool/files@${{p##*/}}"; done; exit 0 ;;
  snapshot)
    test "$#" -eq 2
    cd "$mount"
    snap=".zfs/snapshot/${{2#*@}}"
    mkdir -p "$snap"
    # Some cp implementations bind Unix sockets at the destination pathname.
    cp -a ./* "$snap/"
    ;;
  holds) : ;;
  hold|release) : ;;
  destroy) snap="${{2#*@}}"; rm -r "$mount/.zfs/snapshot/$snap" ;;
  *) exit 1 ;;
esac
"#,
                mount.display()
            ),
        );
        crate::workstation::zfs::Owner::stub(&script)
    }

    fn shared_or_independent(independent: bool, source_mib: usize) {
        use crate::workstation::{
            key::StoreKey,
            txn::{self, Config, Root},
        };
        let t = TempDir::new("tree");
        // Exercise Unix socket capture even with a long CI scratch directory.
        let mount = t.join("mount".repeat(22));
        std::fs::create_dir(&mount).unwrap();
        std::fs::create_dir(mount.join("data")).unwrap();
        std::fs::create_dir(mount.join("app-copy")).unwrap();
        std::fs::create_dir(mount.join("out-of-scope")).unwrap();
        std::fs::write(mount.join("app-copy/application"), b"selected app backup").unwrap();
        // Keep the bind path short without moving the socket out of the source tree.
        let data = std::fs::File::open(mount.join("data")).unwrap();
        let _socket =
            std::os::unix::net::UnixListener::bind(format!("/proc/self/fd/{}/s", data.as_raw_fd()))
                .unwrap();
        std::fs::write(mount.join("out-of-scope/excluded"), b"unselected material").unwrap();
        std::fs::write(mount.join("data/file"), fixture_bytes(source_mib << 20)).unwrap();
        let server = Server::start();
        let stage = Owner::open(&t.join("stage"), "fixture").unwrap();
        let publisher = Publisher::new(
            &format!("http://{}", server.addr),
            "bucket",
            "prefix/",
            "id",
            "secret",
            Access::Backup,
        )
        .unwrap();
        let cfg = Config {
            zfs_incremental: false,
            repository: "fixture".into(),
            bucket: "bucket".into(),
            prefix: "prefix/".into(),
            endpoint: format!("http://{}", server.addr),
            app_key_file: t.join("unused"),
            store_key_file: t.join("unused"),
            staging: "/var/lib/airgap-engine/workstation-staging".into(),
            roots: vec![
                Root {
                    name: "files".into(),
                    dataset: "pool/files".into(),
                    path: mount.join("data"),
                    ..Root::default()
                },
                Root {
                    name: "app".into(),
                    dataset: "pool/files".into(),
                    path: mount.join("app-copy"),
                    ..Root::default()
                },
            ],
            retention_days: 14,
            pack_target: if source_mib >= 256 { 32 << 20 } else { 1 << 20 },
        };
        let explicit_target = cfg.pack_target;
        let config_path = t.join("workstation.json");
        let mut defaults = serde_json::to_value(&cfg).unwrap();
        defaults.as_object_mut().unwrap().remove("pack_target");
        std::fs::write(&config_path, serde_json::to_vec(&defaults).unwrap()).unwrap();
        assert_eq!(Config::load(&config_path).unwrap().pack_target, 256 << 20);
        let mut overlap = cfg.clone();
        overlap.roots[1].path = mount.join("data/child");
        std::fs::write(&config_path, serde_json::to_vec(&overlap).unwrap()).unwrap();
        assert!(
            Config::load(&config_path).is_err(),
            "overlapping roots must be rejected"
        );
        std::fs::write(&config_path, serde_json::to_vec(&cfg).unwrap()).unwrap();
        let mut cfg = Config::load(&config_path).unwrap();
        assert_eq!(cfg.pack_target, explicit_target);
        cfg.staging = t.join("stage");
        let key = StoreKey::fixture([3; 32]);
        let zfs = tree_snapshot_stub(&t, &mount);
        let preparation = txn::Preparation::new(Some("2"), "cpu", None).unwrap();
        let (run, proof) = txn::backup(&cfg, &zfs, &publisher, &key, &stage, &preparation).unwrap();
        let (point, version) =
            crate::workstation::commit_point::read(&publisher, "fixture", &run).unwrap();
        let terminal = publisher
            .read(&format!("runs/{run}/success.json"), &version)
            .unwrap();
        assert_eq!(
            proof,
            Some(to_hex(
                ring::digest::digest(&ring::digest::SHA256, &terminal).as_ref()
            ))
        );
        assert!(!t.join("stage/checkpoint").exists());
        assert!(
            !mount
                .join(".zfs/snapshot")
                .join(format!("airgap-{run}"))
                .exists()
        );
        let pack_until = server
            .state
            .lock()
            .unwrap()
            .objects
            .iter()
            .find(|(k, _, _, _)| k.starts_with("prefix/packs/"))
            .unwrap()
            .3
            .clone();
        assert!(
            crate::offsite::parse_rfc3339(&pack_until).unwrap()
                > crate::offsite::parse_rfc3339(&point.deadline).unwrap()
        );
        let packs = server
            .state
            .lock()
            .unwrap()
            .objects
            .iter()
            .filter(|(k, _, _, _)| k.starts_with("prefix/packs/"))
            .count();
        assert!(packs >= 5, "expected many packs, got {packs}");
        if independent {
            use crate::workstation::{commit_point, fault};
            use std::time::Duration;
            // Run IDs use second-resolution timestamps and a random suffix.
            std::thread::sleep(Duration::from_secs(1));
            let mut full = txn::Preparation::new(Some("2"), "cpu", None).unwrap();
            let mut new_cfg = cfg.clone();
            new_cfg.pack_target = crate::store::pack::default_pack_target();
            full.full_after = Some("20000101-000000-11111111".into());
            let start = |prep: &txn::Preparation| {
                txn::backup(&new_cfg, &zfs, &publisher, &key, &stage, prep)
            };
            assert!(start(&full).unwrap_err().contains("latest committed"));
            assert!(stage.checkpoint_bytes().unwrap().is_none());
            full.full_after = Some(run.clone());
            fault::arm(Some(("receipt_after", 1)));
            let interrupted = start(&full);
            fault::arm(None);
            assert!(interrupted.unwrap_err().contains("receipt_after"));
            let saved = stage.checkpoint_bytes().unwrap().unwrap();
            let cp: serde_json::Value = serde_json::from_slice(&saved).unwrap();
            assert_eq!(cp["schema"], 5);
            assert_eq!(cp["full_after"], run);
            assert_eq!(cp["plan"]["pack_target"], 256 << 20);
            assert!(!cp["pending_packs"].as_array().unwrap().is_empty());
            assert!(txn::check_request(&stage, Some("20000101-000000-11111111")).is_err());
            assert_eq!(stage.checkpoint_bytes().unwrap().unwrap(), saved);
            fault::arm(Some(("commit_after", 1)));
            let interrupted = start(&preparation);
            fault::arm(None);
            assert!(interrupted.unwrap_err().contains("commit_after"));
            let (new_run, proof) = start(&preparation).unwrap();
            assert!(proof.is_none());
            assert_eq!(cp["run"], new_run);
            assert!(stage.checkpoint_bytes().unwrap().is_none());
            let (fresh, _) = commit_point::read(&publisher, "fixture", &new_run).unwrap();
            let baseline =
                crate::workstation::audit::inspect(&publisher, &key.keys(), "fixture", &new_run)
                    .unwrap();
            assert_eq!(baseline["points"][1]["shared_with_earlier"], 0);
            assert_eq!(baseline["points"][1]["exclusive"], fresh.packs.len());
            assert_eq!(baseline["points"][0]["shared_with_later"], 0);
            assert_eq!(
                baseline["distinct_pack_versions"],
                point.packs.len() + fresh.packs.len()
            );
            if source_mib >= 256 {
                assert_eq!(fresh.packs.len(), 2);
                let largest = fresh.packs.iter().map(|p| p.size).max().unwrap();
                assert!((256 << 20..261 << 20).contains(&largest));
            } else {
                assert_eq!(fresh.packs.len(), 1);
            }
            assert!(
                fresh
                    .packs
                    .iter()
                    .all(|p| point.packs.iter().all(|old| old.name != p.name))
            );
            assert!(start(&full).unwrap_err().contains("latest committed"));
            assert!(stage.checkpoint_bytes().unwrap().is_none());
            for (n, (id, record)) in [(&run, &point), (&new_run, &fresh)].into_iter().enumerate() {
                let tree = crate::workstation::manifest::Manifest::read(
                    publisher.object_reader(
                        format!("runs/{id}/tree.manifest"),
                        &record.manifest.version,
                        record.manifest.size,
                    ),
                    &key.keys(),
                    "fixture",
                    id,
                )
                .unwrap();
                let dest = t.join(format!("restored-{n}"));
                crate::workstation::restore::restore(
                    &tree,
                    std::ffi::OsStr::new("files"),
                    &dest,
                    &key.keys(),
                    |chunk, _| {
                        let p = record
                            .packs
                            .iter()
                            .find(|p| p.name == chunk.pack)
                            .ok_or("missing pack")?;
                        publisher.read_range(
                            &format!("packs/{}.pack", p.name),
                            &p.version,
                            chunk.offset,
                            chunk.sealed_len as usize,
                        )
                    },
                )
                .unwrap();
                assert_eq!(
                    std::fs::read(dest.join("file")).unwrap(),
                    std::fs::read(mount.join("data/file")).unwrap()
                );
            }
            let (inc, _) = start(&preparation).unwrap();
            let (next, _) = commit_point::read(&publisher, "fixture", &inc).unwrap();
            assert!(next.packs == fresh.packs);
            let state = server.state.lock().unwrap();
            assert_eq!(
                state
                    .objects
                    .iter()
                    .filter(|(k, _, _, _)| k.starts_with("prefix/packs/"))
                    .count(),
                packs + fresh.packs.len()
            );
            return;
        }
        let mut later = cfg;
        later.retention_days += 8;
        let (second, _) =
            txn::backup(&later, &zfs, &publisher, &key, &stage, &preparation).unwrap();
        let (second_record, _) =
            crate::workstation::commit_point::read(&publisher, "fixture", &second).unwrap();
        let second_manifest = crate::workstation::manifest::Manifest::read(
            publisher.object_reader(
                format!("runs/{second}/tree.manifest"),
                &second_record.manifest.version,
                second_record.manifest.size,
            ),
            &key.keys(),
            "fixture",
            &second,
        )
        .unwrap();
        let names = second_manifest
            .entries
            .iter()
            .map(|entry| (entry.dataset.as_str(), entry.path.as_slice()))
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            names,
            [
                ("app", b"".as_slice()),
                ("app", b"application".as_slice()),
                ("files", b"".as_slice()),
                ("files", b"file".as_slice()),
            ]
            .into_iter()
            .collect()
        );
        assert_eq!(
            serde_json::to_value(&second_record.packs).unwrap(),
            serde_json::to_value(&second_manifest.packs).unwrap(),
            "shared pack identity survives retention extension"
        );
        assert!(
            serde_json::to_value(&second_manifest.packs).unwrap()[0]
                .get("retained_until")
                .is_none()
        );
        assert_eq!(second_record.retained.len(), second_record.packs.len());
        let needed_until =
            crate::offsite::parse_rfc3339(&txn::pack_deadline(&second_record.deadline).unwrap())
                .unwrap();
        assert!(
            second_record
                .retained
                .iter()
                .all(|proof| crate::offsite::parse_rfc3339(&proof.until).unwrap() >= needed_until)
        );
        let restored = t.join("restored");
        crate::workstation::restore::restore(
            &second_manifest,
            std::ffi::OsStr::new("files"),
            &restored,
            &key.keys(),
            |chunk, _| {
                let pack = second_record
                    .packs
                    .iter()
                    .find(|p| p.name == chunk.pack)
                    .ok_or("missing pack")?;
                publisher.read_range(
                    &format!("packs/{}.pack", pack.name),
                    &pack.version,
                    chunk.offset,
                    chunk.sealed_len as usize,
                )
            },
        )
        .unwrap();
        assert_eq!(
            std::fs::read(restored.join("file")).unwrap(),
            std::fs::read(mount.join("data/file")).unwrap()
        );
        assert_eq!(
            server
                .state
                .lock()
                .unwrap()
                .objects
                .iter()
                .filter(|(k, _, _, _)| k.starts_with("prefix/packs/"))
                .count(),
            packs
        );
        assert_eq!(server.state.lock().unwrap().pack_body_gets, 0);
        let keys = key.keys();
        let (record, _) =
            crate::workstation::commit_point::read(&publisher, "fixture", &run).unwrap();
        let descriptor = publisher
            .verify(
                "repository.json",
                &record.descriptor.version,
                record.descriptor.size,
                &record.descriptor.sha256,
                &record.deadline,
            )
            .unwrap();
        let rel = format!("runs/{run}/tree.manifest");
        let manifest = publisher
            .verify(
                &rel,
                &record.manifest.version,
                record.manifest.size,
                &record.manifest.sha256,
                &record.deadline,
            )
            .unwrap();
        let tree = crate::workstation::commit_point::read_manifest(
            &publisher, &manifest, &keys, "fixture", &run,
        )
        .unwrap();
        assert!(
            crate::workstation::commit_point::read_restore_manifest(&publisher, &record, &keys)
                .unwrap()
                == tree
        );
        let mut wrong_receipt = record.clone();
        wrong_receipt.manifest.sha256 = "00".repeat(32);
        let error = crate::workstation::commit_point::read_restore_manifest(
            &publisher,
            &wrong_receipt,
            &keys,
        )
        .err()
        .unwrap();
        assert!(error.contains("full digest check"));
        let proofs = crate::workstation::commit_point::extent_proofs(&tree).unwrap();
        assert!(!proofs.is_empty());
        server.state.lock().unwrap().pack_ranges.clear();
        assert!(
            crate::workstation::commit_point::build(
                &publisher,
                &tree,
                &keys,
                &record.deadline,
                crate::workstation::commit_point::Evidence {
                    descriptor: &descriptor,
                    manifest: &manifest,
                    packs: &tree
                        .packs
                        .iter()
                        .map(|p| (p.name.clone(), p.clone()))
                        .collect(),
                    prior_checks: &proofs,
                    verification: None,
                },
                &preparation.workers,
                |_| {}
            )
            .is_ok()
        );
        assert_eq!(server.state.lock().unwrap().pack_body_gets, 0);
        assert!(server.state.lock().unwrap().pack_ranges.is_empty());
        crate::workstation::commit_point::scrub(&publisher, &keys, "fixture").unwrap();
        assert!(!server.state.lock().unwrap().pack_ranges.is_empty());
        {
            let mut state = server.state.lock().unwrap();
            state
                .objects
                .retain(|(k, _, _, _)| !k.starts_with("prefix/packs/"));
        }
        assert!(
            crate::workstation::commit_point::build(
                &publisher,
                &tree,
                &keys,
                &record.deadline,
                crate::workstation::commit_point::Evidence {
                    descriptor: &descriptor,
                    manifest: &manifest,
                    packs: &tree
                        .packs
                        .iter()
                        .map(|p| (p.name.clone(), p.clone()))
                        .collect(),
                    prior_checks: &proofs,
                    verification: None,
                },
                &preparation.workers,
                |_| {}
            )
            .is_err()
        );
    }

    fn check_rollup(
        server: &Server,
        publisher: &Publisher,
        keys: &crate::store::crypto::Keys,
        previous: &crate::workstation::commit_point::Record,
        point: &crate::workstation::commit_point::Record,
        shared: &PackRef,
    ) {
        use crate::util::{rfc3339, unix_now};
        use crate::workstation::{fault, rollup, txn};

        let id = &point.run;
        let previous = previous
            .packs
            .iter()
            .map(|p| (p.name.clone(), p.clone()))
            .collect();
        let summary = rollup::Report::new(point, Some(&previous), &point.deadline).unwrap();
        let doc = serde_json::to_value(summary).unwrap();
        assert_eq!(doc["run"], *id);
        let reused: Vec<_> = point
            .packs
            .iter()
            .filter(|p| previous.get(&p.name) == Some(*p))
            .collect();
        assert_eq!(doc["inherited"], reused.len());
        assert_eq!(
            doc["inherited_bytes"],
            reused.iter().map(|p| p.size).sum::<u64>()
        );
        assert_eq!(
            doc["bytes"],
            point.packs.iter().map(|p| p.size).sum::<u64>()
        );
        let wanted = rollup::target(id, "90", unix_now()).unwrap();
        let until = rfc3339(wanted);
        let pack_until = txn::pack_deadline(&until).unwrap();
        let protect = |until| rollup::protect(publisher, keys, &point.repository, id, until);
        let terminal = format!("prefix/runs/{id}/success.json");
        let tree = format!("prefix/runs/{id}/tree.manifest");
        let pack = format!("prefix/packs/{}.pack", shared.name);
        let before = {
            let mut state = server.state.lock().unwrap();
            state.retention_writes.clear();
            state.pack_ranges.clear();
            let (_, _, body, _) = state.objects.iter_mut().find(|(k, ..)| k == &pack).unwrap();
            let len = body.len();
            body[len - 21] ^= 1;
            state.puts
        };
        // A corrupt authenticated index must not lengthen the commit or its dependencies.
        assert!(protect(wanted).is_err());
        {
            let mut state = server.state.lock().unwrap();
            assert!(state.retention_writes.is_empty());
            let (_, _, body, _) = state.objects.iter_mut().find(|(k, ..)| k == &pack).unwrap();
            let len = body.len();
            body[len - 21] ^= 1;
            state.ignore_extension = Some(pack.clone());
        }
        assert!(protect(wanted).unwrap_err().contains("read-back is short"));
        {
            let mut state = server.state.lock().unwrap();
            assert!(!state.retention_writes.contains(&tree));
            assert!(!state.retention_writes.contains(&terminal));
            state.ignore_extension = None;
        }

        // Interrupt before terminal extension and immediately after the storage acknowledgment.
        fault::arm(Some(("rollup_before_terminal", 1)));
        assert!(
            protect(wanted)
                .unwrap_err()
                .contains("rollup_before_terminal")
        );
        {
            let state = server.state.lock().unwrap();
            assert!(!state.retention_writes.contains(&terminal));
            assert_eq!(
                state
                    .objects
                    .iter()
                    .find(|(k, ..)| k == &terminal)
                    .unwrap()
                    .3,
                point.deadline
            );
            for p in &point.packs {
                let key = format!("prefix/packs/{}.pack", p.name);
                let (_, _, _, held) = state
                    .objects
                    .iter()
                    .find(|(k, v, ..)| k == &key && v == &p.version)
                    .unwrap();
                assert_eq!(held, &pack_until);
            }
        }
        fault::arm(Some(("rollup_after_terminal", 1)));
        assert!(
            protect(wanted)
                .unwrap_err()
                .contains("rollup_after_terminal")
        );
        fault::arm(None);
        let changes = {
            let state = server.state.lock().unwrap();
            assert_eq!(state.retention_writes.last(), Some(&terminal));
            assert!(state.retention_writes.contains(&tree));
            assert!(state.retention_writes.iter().all(|key| {
                key == "prefix/repository.json"
                    || key == &tree
                    || key == &terminal
                    || point
                        .packs
                        .iter()
                        .any(|p| key == &format!("prefix/packs/{}.pack", p.name))
            }));
            state.retention_writes.len()
        };
        protect(wanted).unwrap();
        protect(rollup::target(id, "30", unix_now()).unwrap()).unwrap();
        let state = server.state.lock().unwrap();
        assert_eq!(state.puts, before, "roll-up uploaded a new backup object");
        assert_eq!(state.retention_writes.len(), changes);
        for name in ["prefix/repository.json", &tree, &terminal] {
            assert_eq!(
                state.objects.iter().find(|(k, ..)| k == name).unwrap().3,
                until
            );
        }
        assert!(state.pack_ranges.iter().all(|(a, b)| b - a < 16 << 10));
    }

    #[test]
    fn live_paths_are_collected_once_per_run_and_restore_as_ordinary_files() {
        use crate::workstation::{
            commit_point, fault,
            key::StoreKey,
            restore,
            txn::{self, Config, Root},
        };
        use std::ffi::OsStr;
        use std::fs;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let t = TempDir::new("collect-tree");
        let mount = t.join("mount");
        fs::create_dir_all(mount.join(".zfs/snapshot")).unwrap();
        let live = t.join("live");
        fs::create_dir_all(live.join("etc/ssh")).unwrap();
        let private = live.join("etc/ssh/ssh_host_key");
        fs::write(&private, b"first key").unwrap();
        fs::set_permissions(&private, fs::Permissions::from_mode(0o600)).unwrap();
        let zfs = tree_snapshot_stub(&t, &mount);
        let server = Server::start();
        let mut cfg = Config {
            zfs_incremental: false,
            repository: "fixture".into(),
            bucket: "bucket".into(),
            prefix: "prefix/".into(),
            endpoint: format!("http://{}", server.addr),
            app_key_file: t.join("unused"),
            store_key_file: t.join("unused"),
            staging: t.join("stage"),
            roots: vec![Root {
                name: "system".into(),
                dataset: "pool/files".into(),
                path: mount.join("system"),
                include: vec!["/etc".into()],
                exclude: vec![],
            }],
            retention_days: 14,
            pack_target: 1 << 20,
        };
        let publisher = Publisher::new(
            &cfg.endpoint,
            &cfg.bucket,
            &cfg.prefix,
            "id",
            "secret",
            Access::Backup,
        )
        .unwrap();
        let stage = Owner::open(&cfg.staging, &cfg.repository).unwrap();
        let key = StoreKey::fixture([3; 32]);
        let mut prep = txn::Preparation::new(Some("2"), "cpu", None).unwrap();
        prep.live = live.clone();
        let backup = |cfg: &Config| txn::backup(cfg, &zfs, &publisher, &key, &stage, &prep);
        let restored = |run: &str, dest: &str| {
            let (record, _) = commit_point::read(&publisher, "fixture", run).unwrap();
            let tree =
                commit_point::read_restore_manifest(&publisher, &record, &key.keys()).unwrap();
            let dest = t.join(dest);
            restore::restore(
                &tree,
                OsStr::new("system/etc/ssh/ssh_host_key"),
                &dest,
                &key.keys(),
                |chunk, pack| {
                    publisher.read_range(
                        &format!("packs/{}.pack", pack.name),
                        &pack.version,
                        chunk.offset,
                        chunk.sealed_len as usize,
                    )
                },
            )
            .unwrap();
            dest.join("ssh_host_key")
        };

        // A failed collection leaves no run to resume, so a corrected configuration applies.
        cfg.roots[0].include.push("/link/file".into());
        std::os::unix::fs::symlink("etc", live.join("link")).unwrap();
        assert!(backup(&cfg).unwrap_err().contains("symbolic link"));
        assert!(stage.checkpoint_bytes().unwrap().is_none());
        cfg.roots[0].include.pop();

        fault::arm(Some(("receipt_after", 1)));
        let interrupted = backup(&cfg);
        fault::arm(None);
        assert!(interrupted.unwrap_err().contains("receipt_after"));
        assert!(stage.checkpoint_bytes().unwrap().is_some());
        let copy = mount.join("system/etc/ssh/ssh_host_key");
        assert_eq!(
            fs::metadata(mount.join("system")).unwrap().mode() & 0o7777,
            0o700
        );
        let first_copy = fs::metadata(&copy).unwrap().ino();

        let original = fs::metadata(&private).unwrap();
        fs::write(&private, b"second, longer key").unwrap();
        let (first, _) = backup(&cfg).unwrap();
        assert_eq!(fs::metadata(&copy).unwrap().ino(), first_copy);
        assert_eq!(fs::read(&copy).unwrap(), b"first key");
        let key_file = restored(&first, "restored-first");
        assert_eq!(fs::read(&key_file).unwrap(), b"first key");
        let m = fs::metadata(&key_file).unwrap();
        assert_eq!(
            (m.mode() & 0o7777, m.uid(), m.gid()),
            (0o600, original.uid(), original.gid())
        );
        assert_eq!(m.modified().unwrap(), original.modified().unwrap());

        std::thread::sleep(Duration::from_secs(1));
        let (second, _) = backup(&cfg).unwrap();
        let key_file = restored(&second, "restored-second");
        assert_eq!(fs::read(&key_file).unwrap(), b"second, longer key");
        assert_eq!(fs::metadata(&key_file).unwrap().mode() & 0o7777, 0o600);
    }

    #[test]
    fn latest_tree_restores_with_only_its_exact_pack_versions() {
        use crate::util::stamp;
        use crate::workstation::{
            commit_point,
            key::StoreKey,
            restore,
            txn::{self, Config, Root},
        };
        use std::collections::{BTreeSet, HashSet};
        use std::ffi::OsStr;
        use std::fs;
        use std::os::unix::fs::MetadataExt;
        use std::path::Path;
        use std::time::{SystemTime, UNIX_EPOCH};

        let t = TempDir::new("synthetic-tree");
        let mount = t.join("mount");
        let data = mount.join("data");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("changed"), b"initial contents").unwrap();
        fs::write(data.join("deleted"), b"removed contents").unwrap();
        fs::write(data.join("old-name"), b"renamed contents").unwrap();
        fs::write(data.join("stable"), b"same contents").unwrap();
        fs::hard_link(data.join("stable"), data.join("stable-link")).unwrap();

        let zfs = tree_snapshot_stub(&t, &mount);
        let server = Server::start();
        let cfg = Config {
            zfs_incremental: false,
            repository: "fixture".into(),
            bucket: "bucket".into(),
            prefix: "prefix/".into(),
            endpoint: format!("http://{}", server.addr),
            app_key_file: t.join("unused"),
            store_key_file: t.join("unused"),
            staging: t.join("stage"),
            roots: vec![Root {
                name: "files".into(),
                dataset: "pool/files".into(),
                path: data.clone(),
                ..Root::default()
            }],
            retention_days: 14,
            pack_target: 1 << 20,
        };
        let connect = |access| {
            Publisher::new(
                &cfg.endpoint,
                &cfg.bucket,
                &cfg.prefix,
                "id",
                "secret",
                access,
            )
            .unwrap()
        };
        let publisher = connect(Access::Backup);
        let stage = Owner::open(&cfg.staging, &cfg.repository).unwrap();
        let key = StoreKey::fixture([3; 32]);
        let prep = txn::Preparation::new(Some("2"), "cpu", None).unwrap();
        let backup = |previous: Option<&str>| {
            // Run IDs use second-resolution timestamps as their sort key.
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            if previous.is_some_and(|run| run.starts_with(&stamp(now.as_secs()))) {
                let fraction = Duration::from_nanos(u64::from(now.subsec_nanos()));
                std::thread::sleep(Duration::from_secs(1) - fraction);
            }
            let (run, _) = txn::backup(&cfg, &zfs, &publisher, &key, &stage, &prep).unwrap();
            assert!(previous.is_none_or(|id| run.as_str() > id));
            commit_point::read(&publisher, &cfg.repository, &run).unwrap()
        };

        let (first, _) = backup(None);
        // Scan the large temporary contents before the retained addition so they fill a pack.
        fs::write(data.join("changed"), fixture_bytes(2 << 20)).unwrap();
        fs::write(data.join("retained"), b"added in the second generation").unwrap();
        fs::remove_file(data.join("deleted")).unwrap();
        fs::rename(data.join("old-name"), data.join("middle-name")).unwrap();
        let (second, _) = backup(Some(&first.run));
        fs::write(data.join("changed"), b"final contents").unwrap();
        fs::rename(data.join("middle-name"), data.join("new-name")).unwrap();
        let (last, terminal_version) = backup(Some(&second.run));

        let shared = first
            .packs
            .iter()
            .find(|p| second.packs.contains(p) && last.packs.contains(p))
            .expect("both incrementals must reference an exact initial pack version");
        assert!(
            last.packs
                .iter()
                .any(|p| second.packs.contains(p) && !first.packs.contains(p))
        );
        assert!(last.packs.iter().any(|p| !second.packs.contains(p)));
        assert!(second.packs.iter().any(|p| !last.packs.contains(p)));

        check_rollup(&server, &publisher, &key.keys(), &second, &last, shared);
        let audit = || {
            crate::workstation::audit::inspect(&publisher, &key.keys(), &cfg.repository, &last.run)
        };
        let report = audit().unwrap();
        assert_eq!(report["points"].as_array().unwrap().len(), 3);
        assert_eq!(report["points"][2]["run"], last.run);
        assert_eq!(
            report["points"][2]["shared_with_earlier"],
            last.packs
                .iter()
                .filter(|p| second.packs.contains(p) || first.packs.contains(p))
                .count()
        );
        assert_eq!(
            report["points"][0]["shared_with_later"],
            first
                .packs
                .iter()
                .filter(|p| second.packs.contains(p) || last.packs.contains(p))
                .count()
        );
        assert!(report["points"][2]["max_index_bytes"].as_u64().unwrap() > 0);
        assert!(
            report["points"][2]["last_pack_until"].as_str().unwrap()
                > report["points"][2]["terminal_until"].as_str().unwrap()
        );
        assert!(
            crate::workstation::audit::inspect(&publisher, &key.keys(), &cfg.repository, "absent")
                .is_err()
        );
        {
            let mut state = server.state.lock().unwrap();
            let pack = state
                .objects
                .iter_mut()
                .find(|(k, v, ..)| {
                    k == &format!("prefix/packs/{}.pack", shared.name) && v == &shared.version
                })
                .unwrap();
            let saved = std::mem::replace(&mut pack.3, "2001-01-01T00:00:00Z".into());
            let writes = state.retention_writes.len();
            drop(state);
            assert!(audit().unwrap_err().contains("short retention"));
            let mut state = server.state.lock().unwrap();
            assert_eq!(writes, state.retention_writes.len());
            state
                .objects
                .iter_mut()
                .find(|(k, v, ..)| {
                    k == &format!("prefix/packs/{}.pack", shared.name) && v == &shared.version
                })
                .unwrap()
                .3 = saved;
        }
        let manifest_name = format!("runs/{}/tree.manifest", last.run);
        let terminal_name = format!("runs/{}/success.json", last.run);
        let mut needed = BTreeSet::from([
            (
                format!("prefix/{manifest_name}"),
                last.manifest.version.clone(),
            ),
            (format!("prefix/{terminal_name}"), terminal_version),
            (
                "prefix/repository.json".into(),
                last.descriptor.version.clone(),
            ),
        ]);
        needed.extend(
            last.packs
                .iter()
                .map(|p| (format!("prefix/packs/{}.pack", p.name), p.version.clone())),
        );
        {
            // Apply simulated expiry to the fixture's object versions.
            let mut state = server.state.lock().unwrap();
            state
                .objects
                .retain(|(k, v, _, _)| needed.remove(&(k.clone(), v.clone())));
            assert!(
                needed.is_empty(),
                "every retained object version must exist"
            );
        }
        let publisher = connect(Access::Restore);
        let keys = key.keys();
        let restore_last = |dest: &Path| {
            let (record, _) = commit_point::read(&publisher, &cfg.repository, &last.run)?;
            let descriptor = publisher.verify(
                "repository.json",
                &record.descriptor.version,
                record.descriptor.size,
                &record.descriptor.sha256,
                &record.deadline,
            )?;
            let bytes = publisher.read("repository.json", descriptor.version())?;
            txn::check_descriptor(&bytes, &keys, &cfg.repository)?;
            let tree = commit_point::read_restore_manifest(&publisher, &record, &keys)?;
            assert!(tree.packs == record.packs);
            let until = txn::pack_deadline(&record.deadline)?;
            let mut checked = HashSet::new();
            restore::restore_validated(&tree, OsStr::new("files"), dest, &keys, |chunk, pack| {
                let rel = format!("packs/{}.pack", pack.name);
                if checked.insert(pack.name.clone()) {
                    publisher.verify_existing(&rel, pack, &until)?;
                }
                publisher.read_range(&rel, &pack.version, chunk.offset, chunk.sealed_len as usize)
            })
        };
        assert_eq!(
            publisher.list_keys("runs/").unwrap(),
            [terminal_name, manifest_name]
        );
        let remaining = audit().unwrap();
        assert_eq!(remaining["points"][0]["exclusive"], last.packs.len());
        assert_eq!(remaining["points"][0]["shared_with_earlier"], 0);
        let dest = t.join("restored");
        restore_last(&dest).unwrap();
        let paths = fs::read_dir(&dest)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<BTreeSet<_>>();
        let expected: [(&str, &[u8]); 5] = [
            ("changed", b"final contents"),
            ("new-name", b"renamed contents"),
            ("retained", b"added in the second generation"),
            ("stable", b"same contents"),
            ("stable-link", b"same contents"),
        ];
        assert_eq!(
            paths,
            expected.iter().map(|(name, _)| name.to_string()).collect()
        );
        for (name, bytes) in expected {
            assert_eq!(fs::read(dest.join(name)).unwrap(), bytes, "{name}");
        }
        assert_eq!(
            fs::metadata(dest.join("stable")).unwrap().ino(),
            fs::metadata(dest.join("stable-link")).unwrap().ino()
        );

        let shared_key = format!("prefix/packs/{}.pack", shared.name);
        server
            .state
            .lock()
            .unwrap()
            .objects
            .retain(|(k, v, _, _)| (k, v) != (&shared_key, &shared.version));
        let requested =
            crate::workstation::rollup::target(&last.run, "365", crate::util::unix_now()).unwrap();
        let error = crate::workstation::rollup::protect(
            &publisher,
            &keys,
            &cfg.repository,
            &last.run,
            requested,
        )
        .unwrap_err();
        assert!(error.contains("HTTP 404"), "{error}");
        let incomplete = t.join("incomplete");
        let error = restore_last(&incomplete).unwrap_err();
        assert!(error.contains("read retention: HTTP 404"), "{error}");
        assert!(!incomplete.exists());
    }

    #[test]
    fn every_durable_boundary_resumes_without_duplicate_packs() {
        use crate::testdir::stub;
        use crate::workstation::{
            fault,
            key::StoreKey,
            txn::{self, Config, Root},
            zfs,
        };

        fn run_case(
            target: Option<(&'static str, usize)>,
            pack_count: usize,
            unavailable: bool,
        ) -> std::collections::BTreeMap<&'static str, usize> {
            let (kind, ordinal) = target.unwrap_or(("baseline", 0));
            let t = TempDir::new(&format!("boundary-restart-{kind}-{ordinal}"));
            let mount = t.join("mount");
            std::fs::create_dir(&mount).unwrap();
            std::fs::create_dir(mount.join("data")).unwrap();
            for index in 0..pack_count {
                std::fs::write(
                    mount.join(format!("data/file-{index}")),
                    vec![index as u8; 30_000],
                )
                .unwrap();
            }
            let script = t.join("zfs");
            stub(
                &script,
                &format!(
                    r#"#!/bin/sh
set -eu
mount='{}'
case "$1" in
  get) test ! -e "$mount/no-rescan"; echo "$mount" ;;
  list) for p in "$mount"/.zfs/snapshot/*; do test -d "$p" && echo "pool/files@${{p##*/}}"; done; exit 0 ;;
  snapshot) snap="${{2#*@}}"; mkdir -p "$mount/.zfs/snapshot/$snap"; cp -a "$mount/data" "$mount/.zfs/snapshot/$snap/data" ;;
  holds|hold|release) : ;;
  destroy) test ! -e "$mount/no-cleanup"; snap="${{2#*@}}"; rm -r "$mount/.zfs/snapshot/$snap" ;;
  *) exit 1 ;;
esac
"#,
                    mount.display()
                ),
            );
            let server = if pack_count > 1 {
                Server::accept(true)
            } else {
                Server::start()
            };
            if pack_count > 1 {
                server.state.lock().unwrap().inspect_pack_overlap = true;
            }
            if unavailable {
                let mut state = server.state.lock().unwrap();
                state.track_pack_verification = true;
                state.first_pack_unavailable = true;
            }
            let stage = Owner::open(&t.join("stage"), "fixture").unwrap();
            let publisher = Publisher::new(
                &format!("http://{}", server.addr),
                "bucket",
                "prefix/",
                "id",
                "secret",
                Access::Backup,
            )
            .unwrap();
            let cfg = Config {
                zfs_incremental: false,
                repository: "fixture".into(),
                bucket: "bucket".into(),
                prefix: "prefix/".into(),
                endpoint: format!("http://{}", server.addr),
                app_key_file: t.join("unused"),
                store_key_file: t.join("unused"),
                staging: t.join("stage"),
                roots: vec![Root {
                    name: "files".into(),
                    dataset: "pool/files".into(),
                    path: mount.join("data"),
                    ..Root::default()
                }],
                retention_days: 30,
                pack_target: 1,
            };
            let key = StoreKey::fixture([3; 32]);
            let zfs = zfs::Owner::stub(&script);
            let mut preparation = txn::Preparation::new(Some("2"), "cpu", None).unwrap();
            if pack_count > 1 {
                preparation.set_upload_jobs("1").unwrap();
            }
            let cleanup_failure = target == Some(("cleanup", 1));
            if cleanup_failure {
                std::fs::write(mount.join("no-cleanup"), b"").unwrap();
            }
            fault::arm(target);
            let first = txn::backup(&cfg, &zfs, &publisher, &key, &stage, &preparation);
            let counts = fault::counts();
            fault::arm(None);
            if cleanup_failure {
                assert!(first.is_err());
                assert!(t.join("stage/checkpoint").is_file());
                assert!(
                    server
                        .state
                        .lock()
                        .unwrap()
                        .objects
                        .iter()
                        .any(|(name, ..)| name.ends_with("/success.json"))
                );
                std::fs::remove_file(mount.join("no-cleanup")).unwrap();
            }
            let verification_reads = if unavailable {
                assert!(
                    first
                        .as_ref()
                        .unwrap_err()
                        .contains("503 ServiceUnavailable")
                );
                assert!(t.join("stage/verification").is_file());
                std::fs::write(mount.join("no-rescan"), b"").unwrap();
                let mut state = server.state.lock().unwrap();
                assert_eq!(state.verification_reads.len(), pack_count);
                assert!(
                    !state
                        .objects
                        .iter()
                        .any(|(name, ..)| name.ends_with("/success.json"))
                );
                state.first_pack_unavailable = false;
                Some(state.verification_reads.clone())
            } else {
                None
            };
            if target.is_some() {
                assert!(first.is_err(), "fault was not reached: {target:?}");
                if pack_count > 1 {
                    // Stop while both exact objects exist but the first receipt is not published.
                    let uploaded = server
                        .state
                        .lock()
                        .unwrap()
                        .objects
                        .iter()
                        .filter(|(k, _, _, _)| k.starts_with("prefix/packs/"))
                        .count();
                    assert_eq!(uploaded, pack_count);
                }
                if target.is_some_and(|(kind, _)| kind == "create" || kind == "checkpoint_write") {
                    assert!(first.as_ref().unwrap_err().contains("No space left"));
                }
            } else if !unavailable {
                assert!(first.unwrap().1.is_some());
            }
            let resuming = t.join("stage/checkpoint").is_file();
            let (run, proof) = txn::backup(&cfg, &zfs, &publisher, &key, &stage, &preparation)
                .unwrap_or_else(|e| panic!("restart at {target:?}: {e}"));
            assert_eq!(
                proof.is_some(),
                !resuming,
                "unexpected request proof at {target:?}"
            );
            crate::workstation::commit_point::read(&publisher, "fixture", &run).unwrap();
            let state = server.state.lock().unwrap();
            if let Some(before) = verification_reads {
                for (index, (pack, count)) in before.iter().enumerate() {
                    let extra = usize::from(index == 0);
                    assert_eq!(state.verification_reads[pack], count + extra, "{pack}");
                }
            }
            if pack_count > 1 {
                assert!(
                    state.overlapped_pack,
                    "second pack PUT must finish while first pack readback is held"
                );
            }
            assert_eq!(
                state
                    .objects
                    .iter()
                    .filter(|(k, _, _, _)| k.starts_with("prefix/packs/"))
                    .count(),
                pack_count,
                "duplicate pack at {target:?}"
            );
            let left: Vec<_> = std::fs::read_dir(t.join("stage"))
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(left.len(), 2, "leftovers at {target:?}: {left:?}");
            assert!(left.contains(&"lock".into()) && left.contains(&"repository".into()));
            counts
        }

        let baseline = run_case(None, 1, false);
        let mut boundaries = Vec::new();
        for kind in [
            "create",
            "checkpoint_write",
            "checkpoint_before",
            "checkpoint_after",
            "receipt_before",
            "receipt_partial",
            "receipt_after",
            "put_before",
            "put_after",
            "retention_before",
            "retention_after",
            "commit_before",
            "commit_after",
        ] {
            let count = baseline.get(kind).copied().unwrap_or(0);
            assert!(count > 0, "boundary not exercised: {kind}");
            boundaries.extend((1..=count).map(|n| (kind, n)));
        }
        // Each replay owns its files, server and thread-local fault context.
        let replay = &|lane| {
            for &target in boundaries.iter().skip(lane).step_by(4) {
                run_case(Some(target), 1, false);
            }
        };
        std::thread::scope(|scope| {
            for lane in 1..4 {
                scope.spawn(move || replay(lane));
            }
            replay(0);
        });
        run_case(Some(("receipt_after", 1)), 2, false);
        run_case(Some(("cleanup", 1)), 1, false);
        run_case(None, 3, true);
    }
}
