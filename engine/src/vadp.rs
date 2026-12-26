//! VADP reads: Changed Block Tracking on the source VM, a snapshot per run, and only the changed
//! 1 MiB blocks read.
//!
//! A running VM's base disk is locked (`NFC_FILE_LOCKED` from both vCenter's and the host's
//! `/folder`), so the snapshot is full-cloned on its own datastore first. For thin disks on local
//! VMFS that takes seconds. The changed extents are then read from the clone's flat file with
//! HTTP Range requests through vCenter's `/folder` URL. Blocks outside the changed areas are
//! carried from the previous manifest unread; on a first run (`*`), blocks outside the
//! allocated areas are zero.

use std::collections::BTreeMap;
use std::process::Command;
use std::sync::Mutex;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::exec::{self, FINAL, LOCAL, Spec, UNAVAILABLE, UNKNOWN};
use crate::govc::{BackupSource, Capture, Govc, Hardware, Quiesce, SourceState, VmPlace, disks};
use crate::hash::{HashBackend, Id};
use crate::journal::{self, Resource};
use crate::paths::{CLONE_PREFIX, CREDS_ENV};
use crate::store::snapshot::{FileEntry, Snapshot};
use crate::store::{IngestStats, Writer};
use crate::util::{Res, gb, log, read_credentials, rfc3339, unix_now};

pub const BLOCK: u64 = 1 << 20;
/// Largest single Range request: 32 blocks.
const MAX_RUN: u64 = 32;
/// Concurrent Range requests. Each costs about 0.4 s of vCenter set-up, so a fragmented
/// incremental is latency-bound without parallel requests.
const FETCHERS: usize = 6;
pub const SNAP_PREFIX: &str = "airgap-engine-";

// ---------------------------------------------------------------- vCenter SOAP over curl

/// A linked child disk to add: its parent and where the child goes.
pub struct ChildDisk {
    pub child_ds: String,
    pub parent: String,
    pub controller_key: i64,
    pub unit: i64,
    pub capacity_kb: u64,
}

/// The `spec` of a ReconfigVM call that adds `d`. The child's file name is the datastore alone,
/// so ESXi creates it in the VM's folder there, never beside the parent.
pub fn child_disk_spec(d: &ChildDisk) -> String {
    format!(
        "<urn:spec><urn:deviceChange><urn:operation>add</urn:operation>\
         <urn:fileOperation>create</urn:fileOperation>\
         <urn:device xsi:type=\"urn:VirtualDisk\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\">\
         <urn:key>-1</urn:key><urn:backing xsi:type=\"urn:VirtualDiskFlatVer2BackingInfo\">\
         <urn:fileName>[{}]</urn:fileName><urn:diskMode>persistent</urn:diskMode>\
         <urn:parent><urn:fileName>{}</urn:fileName><urn:diskMode>persistent</urn:diskMode></urn:parent>\
         </urn:backing><urn:controllerKey>{}</urn:controllerKey><urn:unitNumber>{}</urn:unitNumber>\
         <urn:capacityInKB>{}</urn:capacityInKB></urn:device></urn:deviceChange></urn:spec>",
        xml_escape(&d.child_ds),
        xml_escape(&d.parent),
        d.controller_key,
        d.unit,
        d.capacity_kb
    )
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// A string inside double quotes in a curl config file.
fn cfg_quote(s: &str) -> String {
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

/// curl's own limits, so a stall comes back as curl's exit 28 (a transient fault) and the
/// watchdog in `exec` is only the backstop.
const CONNECT_TIMEOUT_S: u64 = 30;
const SOAP_MAX_S: u64 = 300;
const RANGE_MAX_S: u64 = 600;
/// A Range read slower than 64 KiB/s for two minutes is cut off and tried again.
const RANGE_SPEED_LIMIT: u64 = 65_536;
const RANGE_SPEED_TIME_S: u64 = 120;

/// Runs curl with its whole configuration on stdin, so no credential or session cookie is on
/// a command line or on disk; bounded and retried as `spec` says.
fn curl(config: &str, spec: &Spec) -> Res<Vec<u8>> {
    exec::run(
        Command::new("curl").args(["-K", "-"]),
        Some(config.as_bytes()),
        spec,
    )
    .into_res()
    .map(|r| r.stdout)
}

/// The limits every curl call carries, before its own lines.
fn curl_limits(max_s: u64) -> String {
    format!("connect-timeout = {CONNECT_TIMEOUT_S}\nmax-time = {max_s}\n")
}

pub fn tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let i = xml.find(&open)? + open.len();
    let j = xml[i..].find(&format!("</{name}>"))? + i;
    Some(&xml[i..j])
}

/// The parsed `DiskChangeInfo`: (startOffset, length, changed areas).
/// (startOffset, length, changed areas as (start, length)).
pub type ChangeInfo = (u64, u64, Vec<(u64, u64)>);

pub fn parse_changed(xml: &str) -> Res<ChangeInfo> {
    let rv = tag(xml, "returnval").ok_or("no returnval in QueryChangedDiskAreas reply")?;
    let head = rv.split("<changedArea>").next().unwrap_or("");
    let num = |s: Option<&str>, what: &str| -> Res<u64> {
        s.and_then(|x| x.trim().parse().ok())
            .ok_or_else(|| format!("bad {what} in DiskChangeInfo"))
    };
    let start = num(tag(head, "startOffset"), "startOffset")?;
    let length = num(tag(head, "length"), "length")?;
    let mut areas = Vec::new();
    for a in rv.split("<changedArea>").skip(1) {
        areas.push((
            num(tag(a, "start"), "start")?,
            num(tag(a, "length"), "length")?,
        ));
    }
    Ok((start, length, areas))
}

fn checked_window(
    cursor: u64,
    capacity: u64,
    start: u64,
    len: u64,
    areas: &[(u64, u64)],
) -> Res<u64> {
    let end = start.checked_add(len).ok_or("CBT window overflow")?;
    if start != cursor
        || end <= cursor
        || end > capacity
        || areas
            .iter()
            .any(|&(o, n)| o < start || o >= end || n == 0 || n > end - o)
    {
        return Err("CBT window is incomplete or out of bounds".into());
    }
    Ok(end)
}

pub struct Vc {
    fqdn: String,
    user: String,
    pass: String,
    cookie: String,
}

impl Vc {
    pub fn login() -> Res<Self> {
        let c = read_credentials(CREDS_ENV)?;
        let get = |k: &str| c.get(k).cloned().filter(|v| !v.is_empty());
        let fqdn = match get("VCENTER_FQDN") {
            Some(v) => v,
            None => crate::site::vcenter_fqdn()?,
        };
        let mut vc = Vc {
            fqdn,
            user: get("VCENTER_USERNAME").ok_or("VCENTER_USERNAME missing")?,
            pass: get("VCENTER_PASSWORD").ok_or("VCENTER_PASSWORD missing")?,
            cookie: String::new(),
        };
        let body = format!(
            "<urn:Login><urn:_this type=\"SessionManager\">SessionManager</urn:_this>\
             <urn:userName>{}</urn:userName><urn:password>{}</urn:password></urn:Login>",
            xml_escape(&vc.user),
            xml_escape(&vc.pass)
        );
        // Login is safe to repeat: a brief vCenter fault is ridden out, not a fallback.
        let raw = vc.post(&body, true, true)?;
        let text = String::from_utf8_lossy(&raw);
        let cookie = text
            .lines()
            .find_map(|l| {
                let l = l.trim();
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("set-cookie")
                    .then(|| v.trim().split(';').next().unwrap_or("").to_string())
            })
            .filter(|c| c.starts_with("vmware_soap_session="))
            .ok_or("vCenter login returned no session cookie")?;
        if !text.contains("LoginResponse") {
            return Err(format!("vCenter login failed: {}", fault(&text)));
        }
        vc.cookie = cookie;
        Ok(vc)
    }

    /// One SOAP call. `read`: safe to repeat (login, queries), so retried on transient faults.
    fn post(&self, body: &str, include: bool, read: bool) -> Res<Vec<u8>> {
        let env = format!(
            "<soapenv:Envelope xmlns:soapenv=\"http://schemas.xmlsoap.org/soap/envelope/\" \
             xmlns:urn=\"urn:vim25\"><soapenv:Body>{body}</soapenv:Body></soapenv:Envelope>"
        );
        let mut cfg = format!(
            "{}url = {}\nsilent\nshow-error\ninsecure\nheader = \"Content-Type: text/xml\"\n\
             header = \"SOAPAction: urn:vim25/8.0.3.0\"\ndata-binary = {}\n",
            curl_limits(SOAP_MAX_S),
            cfg_quote(&format!("https://{}/sdk", self.fqdn)),
            cfg_quote(&env)
        );
        if include {
            cfg.push_str("include\n");
        }
        if !self.cookie.is_empty() {
            cfg.push_str(&format!(
                "header = {}\n",
                cfg_quote(&format!("Cookie: {}", self.cookie))
            ));
        }
        let what = if include {
            "vCenter login"
        } else {
            "vCenter SOAP call"
        };
        let limit = Duration::from_secs(SOAP_MAX_S + 30);
        let spec = if read {
            Spec::read(what, limit)
        } else {
            Spec::change(what, limit)
        };
        curl(&cfg, &spec)
    }

    /// A SOAP call that changes something: tried once (again only if it never reached vCenter).
    pub fn soap(&self, body: &str) -> Res<String> {
        self.soap_as(body, false)
    }

    /// A SOAP call that only reads: retried on transient faults.
    pub fn soap_read(&self, body: &str) -> Res<String> {
        self.soap_as(body, true)
    }

    fn soap_as(&self, body: &str, read: bool) -> Res<String> {
        let t = String::from_utf8_lossy(&self.post(body, false, read)?).into_owned();
        if t.contains("<soapenv:Fault>") || t.contains("<faultstring>") {
            return Err(fault(&t));
        }
        Ok(t)
    }

    /// `ReconfigVM_Task` with `changeTrackingEnabled = true`; returns the task id.
    pub fn enable_cbt(&self, vm: &str) -> Res<String> {
        let t = self.soap(&format!(
            "<urn:ReconfigVM_Task><urn:_this type=\"VirtualMachine\">{}</urn:_this><urn:spec>\
             <urn:changeTrackingEnabled>true</urn:changeTrackingEnabled></urn:spec></urn:ReconfigVM_Task>",
            xml_escape(vm)
        ))?;
        tag(&t, "returnval")
            .map(|s| s.to_string())
            .or_else(|| {
                let i = t.find("type=\"Task\">")? + 12;
                Some(t[i..i + t[i..].find('<')?].to_string())
            })
            .ok_or_else(|| "ReconfigVM_Task returned no task".into())
    }

    /// `ReconfigVM_Task` adding a linked child disk whose parent is `parent` (`[ds] path`); the
    /// child is created in the VM's folder on `child_ds`. Returns the task id.
    pub fn add_child_disk(&self, vm: &str, d: &ChildDisk) -> Res<String> {
        let t = self.soap(&format!(
            "<urn:ReconfigVM_Task><urn:_this type=\"VirtualMachine\">{}</urn:_this>{}</urn:ReconfigVM_Task>",
            xml_escape(vm),
            child_disk_spec(d)
        ))?;
        t.find("type=\"Task\">")
            .and_then(|i| {
                let r = &t[i + 12..];
                r.find('<').map(|e| r[..e].to_string())
            })
            .ok_or_else(|| "ReconfigVM_Task returned no task".into())
    }

    /// `RelocateVM_Task` onto `datastore` with every disk consolidated: a linked child and its
    /// parents become one disk there. Works while the VM runs (Storage vMotion).
    pub fn relocate_consolidate(&self, vm: &str, datastore: &str) -> Res<String> {
        let t = self.soap(&format!(
            "<urn:RelocateVM_Task><urn:_this type=\"VirtualMachine\">{}</urn:_this><urn:spec>\
             <urn:datastore type=\"Datastore\">{}</urn:datastore>\
             <urn:diskMoveType>moveAllDiskBackingsAndConsolidate</urn:diskMoveType></urn:spec>\
             </urn:RelocateVM_Task>",
            xml_escape(vm),
            xml_escape(datastore)
        ))?;
        t.find("type=\"Task\">")
            .and_then(|i| {
                let r = &t[i + 12..];
                r.find('<').map(|e| r[..e].to_string())
            })
            .ok_or_else(|| "RelocateVM_Task returned no task".into())
    }

    /// Every changed area of one disk since `change_id` (`*`: every allocated area).
    pub fn changed_areas(
        &self,
        vm: &str,
        snapshot: &str,
        device_key: i64,
        change_id: &str,
        capacity: u64,
    ) -> Res<Vec<(u64, u64)>> {
        let mut out = Vec::new();
        let mut start = 0u64;
        while start < capacity {
            let t = self.soap_read(&format!(
                "<urn:QueryChangedDiskAreas><urn:_this type=\"VirtualMachine\">{}</urn:_this>\
                 <urn:snapshot type=\"VirtualMachineSnapshot\">{}</urn:snapshot>\
                 <urn:deviceKey>{device_key}</urn:deviceKey><urn:startOffset>{start}</urn:startOffset>\
                 <urn:changeId>{}</urn:changeId></urn:QueryChangedDiskAreas>",
                xml_escape(vm),
                xml_escape(snapshot),
                xml_escape(change_id)
            ))?;
            let (s, len, areas) = parse_changed(&t)?;
            start = checked_window(start, capacity, s, len, &areas)?;
            out.extend(areas);
        }
        Ok(out)
    }

    pub fn folder_url(&self, dc: &str, ds: &str, path: &str) -> String {
        format!(
            "https://{}/folder/{}?dcPath={}&dsName={}",
            self.fqdn,
            pct(path, true),
            pct(dc, false),
            pct(ds, false)
        )
    }

    /// One HTTP Range read of a datastore file; exactly `len` bytes or an error.
    pub fn read_range(&self, url: &str, start: u64, len: u64) -> Res<Vec<u8>> {
        let cfg = format!(
            "{}speed-limit = {RANGE_SPEED_LIMIT}\nspeed-time = {RANGE_SPEED_TIME_S}\n\
             url = {}\nrange = \"{}-{}\"\nuser = {}\nsilent\nshow-error\ninsecure\nfail\n",
            curl_limits(RANGE_MAX_S),
            cfg_quote(url),
            start,
            start + len - 1,
            cfg_quote(&format!("{}:{}", self.user, self.pass))
        );
        let d = curl(
            &cfg,
            &Spec::read("range read", Duration::from_secs(RANGE_MAX_S + 60)),
        )?;
        if d.len() as u64 != len {
            return Err(format!("range {start}+{len}: got {} bytes", d.len()));
        }
        Ok(d)
    }

    /// An NFC ticket for a VM's files: the NfcService from `RetrieveInternalContent`, then
    /// `NfcGetVmFiles` (neither is in the public WSDL; both are what VDDK calls).
    pub fn nfc_ticket(&self, vm_moref: &str) -> Res<crate::nfc::Ticket> {
        let svc = self
            .soap_read("<urn:RetrieveInternalContent><urn:_this type=\"ServiceInstance\">ServiceInstance</urn:_this></urn:RetrieveInternalContent>")
            .ok()
            .and_then(|t| crate::nfc::parse_nfc_service(&t))
            .unwrap_or_else(|| "nfcService".to_string());
        let t = self.soap_read(&format!(
            "<urn:NfcGetVmFiles><urn:_this type=\"NfcService\">{}</urn:_this>\
             <urn:vm type=\"VirtualMachine\">{}</urn:vm></urn:NfcGetVmFiles>",
            xml_escape(&svc),
            xml_escape(vm_moref)
        ))?;
        crate::nfc::parse_ticket(&t)
    }

    pub fn logout(self) {
        let _ = self.soap(
            "<urn:Logout><urn:_this type=\"SessionManager\">SessionManager</urn:_this></urn:Logout>",
        );
    }
}

fn fault(t: &str) -> String {
    tag(t, "faultstring")
        .map(|s| s.replace("&apos;", "'").replace("&quot;", "\""))
        .unwrap_or_else(|| t.chars().take(300).collect())
}

fn pct(s: &str, keep_slash: bool) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        let c = b as char;
        if c.is_ascii_alphanumeric() || "-_.~".contains(c) || (keep_slash && c == '/') {
            o.push(c);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

/// `transports.json` for the dashboard: each read transport, whether it works here, and its
/// last measured rate, updated with each disk read.
pub fn record_transport(via: &str, vm: &str, read_bytes: u64, seconds: f64) {
    let path = std::path::Path::new(crate::paths::STATE_DIR).join("transports.json");
    // Under the file's lock; an unreadable file is rebuilt from this transport on.
    let r = crate::util::update_json_with(&path, |cur| {
        if let Err(e) = &cur {
            log(&format!("transports.json rebuilt: {e}"));
        }
        let v = cur.ok().flatten().unwrap_or_else(|| json!({"schema": 1}));
        Ok(transport_record(v, via, vm, read_bytes, seconds))
    });
    if let Err(e) = r {
        log(&format!("transports.json: {e}"));
    }
}

fn transport_record(mut v: Value, via: &str, vm: &str, read_bytes: u64, seconds: f64) -> Value {
    v["schema"] = json!(2);
    v["updated"] = json!(rfc3339(unix_now()));
    v["default"] = json!("hotadd, then nbdssl, then http-range");
    let how = match via {
        "hotadd" => {
            "the host's airgap-proxy hot-adds the snapshot's disk read-only and sends hashed zstd blocks over ssh"
        }
        "nbdssl" => "NFC over TLS to the host's port 902, our own client",
        _ => "vCenter /folder Range reads of a full clone of the engine's snapshot",
    };
    v["transports"][via] = json!({
        "status": "works",
        "how": how,
        "last": {"vm": vm, "time": rfc3339(unix_now()), "read_bytes": read_bytes,
                 "seconds": seconds,
                 "mb_per_s": if seconds > 0.0 { read_bytes as f64 / seconds / 1e6 } else { 0.0 }},
    });
    v["transports"]["base-disk-range"] = json!({"status": "refused",
        "reason": "the running VM's base disk answers NFC_FILE_LOCKED through vCenter's and the host's /folder"});
    v
}

// ---------------------------------------------------------------- block planning

/// The 1 MiB block indices the areas touch, sorted and unique.
pub fn blocks_touched(areas: &[(u64, u64)], capacity: u64) -> Vec<u64> {
    let n = capacity.div_ceil(BLOCK);
    let mut v = Vec::new();
    for &(s, l) in areas {
        if l == 0 || s >= capacity {
            continue;
        }
        let e = s.saturating_add(l).min(capacity);
        v.extend(s / BLOCK..e.div_ceil(BLOCK).min(n));
    }
    v.sort_unstable();
    v.dedup();
    v
}

/// Contiguous runs of block indices, each at most `max` blocks: (first, count).
pub fn runs(blocks: &[u64], max: u64) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    for &b in blocks {
        match out.last_mut() {
            Some((f, c)) if *f + *c == b && *c < max => *c += 1,
            _ => out.push((b, 1)),
        }
    }
    out
}

pub fn block_len(i: u64, capacity: u64) -> u64 {
    BLOCK.min(capacity - i * BLOCK)
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct DiskRead {
    pub base_change_id: String,
    pub change_id: String,
    pub areas: usize,
    pub changed_bytes: u64,
    pub blocks_read: u64,
    pub read_bytes: u64,
    pub seconds: f64,
}

/// What a source delivers for one run of blocks.
pub enum Arrived {
    /// The run's bytes, starting at block `.0` (HTTP Range reads).
    Plain(u64, Vec<u8>),
    /// One hashed zstd frame per block, starting at block `.0` (a proxy's HotAdd reads).
    Packed(u64, Vec<(Id, u32, Vec<u8>)>),
}

/// A read transport: delivers every run `(first block, count)` to the channel, in any order,
/// and stops when the channel closes.
pub type Produce<'a> = dyn Fn(&[(u64, u64)], &SyncSender<Res<Arrived>>) + Sync + 'a;

/// HTTP Range reads, `FETCHERS` at a time, each run fetched with `fetch(offset, len)`.
pub fn fetcher<'a>(
    fetch: &'a (dyn Fn(u64, u64) -> Res<Vec<u8>> + Sync),
    capacity: u64,
) -> impl Fn(&[(u64, u64)], &SyncSender<Res<Arrived>>) + Sync + 'a {
    move |todo: &[(u64, u64)], tx: &SyncSender<Res<Arrived>>| {
        let queue = Mutex::new(todo.iter().copied());
        std::thread::scope(|s| {
            for _ in 0..FETCHERS {
                let queue = &queue;
                s.spawn(move || {
                    loop {
                        let next = queue.lock().expect("queue").next();
                        let Some((first, count)) = next else { break };
                        let off = first * BLOCK;
                        let len = (count * BLOCK).min(capacity - off);
                        let r = fetch(off, len).map(|d| Arrived::Plain(first, d));
                        let failed = r.is_err();
                        if tx.send(r).is_err() || failed {
                            // Stop the other fetchers too.
                            while queue.lock().expect("queue").next().is_some() {}
                            break;
                        }
                    }
                });
            }
        });
    }
}

/// A failure of the store or the hasher on this VM: no other transport and no clone would do
/// better, so it is tagged to stop the fallbacks.
pub fn local(e: String) -> String {
    exec::tag(LOCAL, e)
}

/// A proxy frame that fails its check is the proxy's fault (another transport may do better);
/// anything else from storing it is local.
fn packed_fault(e: String) -> String {
    if e.contains("does not match") || e.starts_with("zstd:") {
        e
    } else {
        local(e)
    }
}

/// Builds a disk's block list: blocks in `read` come from `produce`, every other block comes
/// from `prev` or, without one, is the zero block.
#[allow(clippy::too_many_arguments)]
pub fn read_disk(
    w: &mut Writer<'_>,
    name: &str,
    capacity: u64,
    read: &[u64],
    prev: Option<&FileEntry>,
    produce: &Produce<'_>,
    hasher: &dyn HashBackend,
    st: &mut IngestStats,
) -> Res<FileEntry> {
    let n = capacity.div_ceil(BLOCK) as usize;
    let mut ids: Vec<Option<Id>> = vec![None; n];
    match prev {
        Some(p) => {
            if p.size != capacity || p.chunks.len() != n {
                return Err(format!(
                    "{name}: the previous manifest does not match the disk"
                ));
            }
            for (i, (id, len)) in p.chunks.iter().enumerate() {
                if u64::from(*len) != block_len(i as u64, capacity) {
                    return Err(format!(
                        "{name}: the previous manifest is not block-aligned"
                    ));
                }
                ids[i] = Some(*id);
            }
        }
        None => {
            // Zero blocks for everything unallocated: stored once each (full and tail size).
            let full = vec![0u8; BLOCK as usize];
            let z = w.put_blocks(&[full], hasher, st).map_err(local)?[0];
            for (i, slot) in ids.iter_mut().enumerate() {
                *slot = Some(z);
                if i == n - 1 && !capacity.is_multiple_of(BLOCK) {
                    let tail = vec![0u8; (capacity % BLOCK) as usize];
                    *slot = Some(w.put_blocks(&[tail], hasher, st).map_err(local)?[0]);
                }
            }
        }
    }
    let todo = runs(read, MAX_RUN);
    let mut arrived = vec![false; n];
    let (tx, rx) = sync_channel::<Res<Arrived>>(FETCHERS);
    let result: Res<()> = std::thread::scope(|s| {
        let todo = &todo;
        s.spawn(move || produce(todo, &tx));
        // The receiver is dropped on the way out, which stops the producer.
        let rx = rx;
        for r in rx.iter() {
            let (first, got) = match r? {
                Arrived::Plain(first, data) => {
                    let blocks: Vec<Vec<u8>> =
                        data.chunks(BLOCK as usize).map(<[u8]>::to_vec).collect();
                    (first, w.put_blocks(&blocks, hasher, st).map_err(local)?)
                }
                Arrived::Packed(first, frames) => {
                    for (k, (_, len, _)) in frames.iter().enumerate() {
                        if u64::from(*len) != block_len(first + k as u64, capacity) {
                            return Err(format!(
                                "{name}: block {} has the wrong length",
                                first + k as u64
                            ));
                        }
                    }
                    (first, w.put_packed(frames, st).map_err(packed_fault)?)
                }
            };
            for (k, id) in got.into_iter().enumerate() {
                let i = first as usize + k;
                if i >= n {
                    return Err(format!("{name}: block {i} is past the end of the disk"));
                }
                ids[i] = Some(id);
                arrived[i] = true;
            }
        }
        Ok(())
    });
    result?;
    // Every block to be read must have arrived: a producer that stopped early would otherwise
    // leave the previous run's block in place.
    if let Some(b) = read
        .iter()
        .find(|b| !arrived.get(**b as usize).copied().unwrap_or(false))
    {
        return Err(format!("{name}: block {b} was never delivered"));
    }
    let mut entry = FileEntry {
        name: name.to_string(),
        size: capacity,
        chunks: Vec::with_capacity(n),
    };
    for (i, id) in ids.into_iter().enumerate() {
        let id = id.ok_or_else(|| format!("{name}: block {i} has no data"))?;
        entry
            .chunks
            .push((id, block_len(i as u64, capacity) as u32));
    }
    Ok(entry)
}

// ---------------------------------------------------------------- the run

#[derive(Debug, Clone)]
pub struct VmSnap {
    pub name: String,
    pub moref: String,
    quiesced: Option<bool>,
}

/// Every snapshot of a VM, flattened from `vm.info -json`.
pub fn snapshots(info: &Value) -> Vec<VmSnap> {
    fn walk(v: &Value, out: &mut Vec<VmSnap>) {
        for s in v.as_array().into_iter().flatten() {
            let moref = s["snapshot"]["value"]
                .as_str()
                .or_else(|| s["snapshot"].as_str())
                .unwrap_or("")
                .to_string();
            out.push(VmSnap {
                name: s["name"].as_str().unwrap_or("").to_string(),
                moref,
                quiesced: s["quiesced"].as_bool(),
            });
            walk(&s["childSnapshotList"], out);
        }
    }
    let mut out = Vec::new();
    walk(&info["snapshot"]["rootSnapshotList"], &mut out);
    out
}

/// No CBT base while a readiness fix snapshot is on the VM: a person may have reverted to it by
/// hand (keeping it), which CBT does not account for, so the disk is read whole until it is gone.
fn base_unless_fix_snapshot<'a>(
    vm: &str,
    prev: Option<&'a Snapshot>,
    info: &Value,
) -> Option<&'a Snapshot> {
    let snaps = snapshots(info);
    match crate::readyfix::fix_snapshot_among(snaps.iter().map(|s| s.name.as_str())) {
        Some(n) if prev.is_some() => {
            log(&format!(
                "{vm}: the fix snapshot {n} is on the VM; reading the whole disk"
            ));
            None
        }
        _ => prev,
    }
}

/// Removes only the engine's own snapshots (`airgap-engine-*`) left by a failed run.
pub fn remove_own_snapshots(g: &Govc, vm: &str, info: &Value) -> Res<usize> {
    let mut n = 0;
    for s in snapshots(info)
        .iter()
        .filter(|s| s.name.starts_with(SNAP_PREFIX))
    {
        g.run(&["snapshot.remove", "-vm", vm, &s.moref], "snapshot.remove")?;
        log(&format!(
            "{vm}: removed leftover snapshot {} ({})",
            s.name, s.moref
        ));
        n += 1;
    }
    Ok(n)
}

/// The extraConfig key prefix of a disk: `scsi0:0`, `nvme0:1`, `sata0:2`.
pub fn disk_slot(info: &Value, controller_key: i64, unit: i64) -> Option<String> {
    let devs = crate::govc::devices(info);
    let c = devs
        .iter()
        .find(|d| d["key"].as_i64() == Some(controller_key))?;
    let label = c["deviceInfo"]["label"].as_str()?.to_ascii_lowercase();
    let bus = c["busNumber"].as_i64()?;
    let kind = ["scsi", "nvme", "sata", "ide"]
        .into_iter()
        .find(|k| label.starts_with(k))?;
    Some(format!("{kind}{bus}:{unit}"))
}

/// Turns CBT on where it is off and primes it with a snapshot create and remove. Returns the
/// changes made, for the record.
pub fn ensure_cbt(g: &Govc, vc: &Vc, vm: &str, moref: &str, info: &Value) -> Res<Vec<String>> {
    let mut changed = Vec::new();
    let extra: BTreeMap<String, String> = info["config"]["extraConfig"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| {
            Some((
                e["key"].as_str()?.to_string(),
                e["value"].as_str()?.to_string(),
            ))
        })
        .collect();
    let mut args: Vec<String> = vec!["vm.change".into(), "-vm".into(), vm.into()];
    let on = |k: &str| extra.get(k).is_some_and(|v| v.eq_ignore_ascii_case("true"));
    if !on("ctkEnabled") {
        args.extend(["-e".into(), "ctkEnabled=TRUE".into()]);
        changed.push("ctkEnabled=TRUE".to_string());
    }
    for d in disks(info) {
        let slot = disk_slot(info, d.controller_key, d.unit)
            .ok_or_else(|| format!("{vm}: cannot name the controller slot of {}", d.label))?;
        let k = format!("{slot}.ctkEnabled");
        if !on(&k) {
            args.extend(["-e".into(), format!("{k}=TRUE")]);
            changed.push(format!("{k}=TRUE"));
        }
    }
    if args.len() > 3 {
        g.run(
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
            "vm.change ctk",
        )?;
    }
    if info["config"]["changeTrackingEnabled"].as_bool() != Some(true) {
        let task = vc.enable_cbt(moref)?;
        changed.push(format!("changeTrackingEnabled=true ({task})"));
    }
    if !changed.is_empty() {
        let prime = format!("{SNAP_PREFIX}cbt-prime");
        let res = Resource::Snapshot {
            vm: vm.to_string(),
            name: prime.clone(),
        };
        journal::acquire(res.clone())?;
        if let Err(e) = g.run(
            &["snapshot.create", "-vm", vm, "-m=false", "-q=false", &prime],
            "prime snapshot",
        ) {
            if !exec::has(&e, UNKNOWN) {
                journal::release(&res, "never created");
            }
            return Err(e);
        }
        g.run(
            &["snapshot.remove", "-vm", vm, &prime],
            "prime snapshot remove",
        )?;
        journal::release(&res, "removed");
        let now = g.vm_info(vm)?.ok_or("VM vanished")?;
        if now["config"]["changeTrackingEnabled"].as_bool() != Some(true) {
            return Err(format!(
                "{vm}: changeTrackingEnabled is still off after enabling it"
            ));
        }
        log(&format!("{vm}: CBT enabled: {}", changed.join(", ")));
        crate::util::append_jsonl(
            &std::path::Path::new(crate::paths::STATE_DIR).join("cbt-changes.jsonl"),
            &json!({"time": rfc3339(unix_now()), "vm": vm, "changes": changed,
                    "reversal": "vm.change -e ctkEnabled=FALSE and each <slot>.ctkEnabled=FALSE, ReconfigVM changeTrackingEnabled=false, then a snapshot create and remove"}),
        )?;
    }
    Ok(changed)
}

/// `airgap-engine cbt-enable <vm>`: turns CBT on for one VM outside a backup, under the engine
/// lock, then rewrites vcenter.json so the dashboard shows it. Prints one line per change and a
/// final line; a VM vCenter does not know is refused.
pub fn cbt_enable(vm: &str) -> Res<bool> {
    if !crate::paths::valid_vm_name(vm) {
        return Err(format!("bad VM name {vm:?}"));
    }
    // Journaled, so a prime snapshot left behind by a failure or a kill is removed.
    let _job = journal::job("cbt-enable", None)?;
    let g = Govc::from_creds()?;
    let info = g
        .vm_info(vm)?
        .ok_or_else(|| format!("vCenter does not know a VM named {vm}; refused"))?;
    let moref = info["self"]["value"]
        .as_str()
        .ok_or("vm.info has no moref")?
        .to_string();
    // A prime snapshot left by an interrupted run would otherwise stay.
    remove_own_snapshots(&g, vm, &info)?;
    let vc = Vc::login()?;
    let r = ensure_cbt(&g, &vc, vm, &moref, &info);
    vc.logout();
    let changed = r?;
    if changed.is_empty() {
        println!("{vm}: CBT was already on; nothing changed");
    }
    for c in &changed {
        println!("{vm}: {c}");
    }
    let mut listed = crate::paths::default_vms()?;
    if !listed.iter().any(|v| v == vm) {
        listed.push(vm.to_string());
    }
    crate::inventory::refresh(&g, &listed)?;
    let off = info["runtime"]["powerState"].as_str() != Some("poweredOn");
    if off && !changed.is_empty() {
        println!("CBT on for {vm}; takes effect at next power-on");
    } else {
        println!("CBT on for {vm}");
    }
    Ok(true)
}

struct FrozenDisk {
    disk: crate::govc::Disk,
    change_id: String,
}

fn disks_by_key<'a>(devices: &'a Value, inventory: &str) -> Res<BTreeMap<i64, &'a Value>> {
    let devices = devices
        .as_array()
        .ok_or_else(|| format!("cannot read {inventory} devices"))?;
    let mut disks = BTreeMap::new();
    for device in devices.iter().filter(|d| {
        d["_typeName"] == "VirtualDisk"
            || !d["capacityInBytes"].is_null()
            || !d["capacityInKB"].is_null()
            || !d["backing"]["changeId"].is_null()
            || d["backing"]["fileName"]
                .as_str()
                .is_some_and(|file| file.ends_with(".vmdk"))
    }) {
        let key = device["key"]
            .as_i64()
            .ok_or_else(|| format!("a disk in {inventory} has no device key"))?;
        if disks.insert(key, device).is_some() {
            return Err(format!("duplicate disk key {key} in {inventory}"));
        }
    }
    Ok(disks)
}

fn same_disk_binding(disk: &crate::govc::Disk, before: &Value, frozen: &Value) -> bool {
    let matches_hardware = |row: &Value| {
        let capacity = if row["capacityInBytes"].is_null() {
            row["capacityInKB"]
                .as_u64()
                .and_then(|kb| kb.checked_mul(1024))
        } else {
            row["capacityInBytes"].as_u64()
        };
        capacity == Some(disk.capacity)
            && row["backing"]["fileName"].as_str() == Some(disk.file.as_str())
            && row["controllerKey"].as_i64() == Some(disk.controller_key)
            && row["unitNumber"].as_i64() == Some(disk.unit)
    };
    let identity = |old: &Value, new: &Value| {
        old.as_str()
            .filter(|id| !id.is_empty())
            .zip(new.as_str().filter(|id| !id.is_empty()))
            .is_none_or(|(old, new)| old == new)
    };
    disk.capacity > 0
        && !disk.file.trim().is_empty()
        && matches_hardware(before)
        && matches_hardware(frozen)
        && identity(&before["backing"]["uuid"], &frozen["backing"]["uuid"])
        && identity(&before["diskObjectId"], &frozen["diskObjectId"])
        && identity(&before["vDiskId"]["id"], &frozen["vDiskId"]["id"])
}

fn snapshot_disks(
    g: &Govc,
    moref: &str,
    before: &Value,
    expected: &[crate::govc::Disk],
) -> Res<Vec<FrozenDisk>> {
    let reply = g.json(
        &[
            "object.collect",
            "-json",
            &format!("VirtualMachineSnapshot:{moref}"),
            "config.hardware.device",
        ],
        "snapshot devices",
    )?;
    // An unchanged VM without CBT can use the ordinary full-clone path. Never
    // decide this from the first disk before checking the rest of the snapshot.
    match_snapshot_disks(&reply, before, expected)
        .map_err(|e| exec::tag(FINAL, e))?
        .into_iter()
        .map(|(disk, snapshot)| {
            let change_id = snapshot["backing"]["changeId"]
                .as_str()
                .filter(|id| !id.trim().is_empty() && *id != "*")
                .ok_or_else(|| format!("snapshot has no changeId for disk {}", disk.key))?;
            Ok(FrozenDisk {
                disk: disk.clone(),
                change_id: change_id.into(),
            })
        })
        .collect()
}

fn match_snapshot_disks<'a>(
    reply: &'a Value,
    before: &Value,
    expected: &'a [crate::govc::Disk],
) -> Res<Vec<(&'a crate::govc::Disk, &'a Value)>> {
    let Some([property]) = reply.as_array().map(Vec::as_slice) else {
        return Err("expected one hardware device listing from the snapshot".into());
    };
    if !property["name"].is_null() && property["name"] != "config.hardware.device" {
        return Err("snapshot returned a different property than its hardware devices".into());
    }
    let value = &property["val"];
    let listed = if value.is_array() {
        value
    } else {
        &value["_value"]
    };
    let mut before = disks_by_key(
        &before["config"]["hardware"]["device"],
        "pre-snapshot inventory",
    )?;
    let mut frozen = disks_by_key(listed, "snapshot inventory")?;
    if expected.is_empty() {
        return Err("no disks in the pre-snapshot hardware record".into());
    }
    let mut matched = Vec::with_capacity(expected.len());
    for disk in expected {
        let live = before.remove(&disk.key).ok_or_else(|| {
            format!(
                "disk {} is missing from the pre-snapshot inventory",
                disk.key
            )
        })?;
        let snapshot = frozen
            .remove(&disk.key)
            .ok_or_else(|| format!("disk {} is missing from the snapshot inventory", disk.key))?;
        if !same_disk_binding(disk, live, snapshot) {
            return Err(format!(
                "disk {} changed size, backing or controller slot during capture",
                disk.key
            ));
        }
        matched.push((disk, snapshot));
    }
    if let Some(key) = before.keys().next() {
        return Err(format!(
            "disk {key} is missing from the pre-snapshot hardware record"
        ));
    }
    if let Some(key) = frozen.keys().next() {
        return Err(format!(
            "snapshot contains disk {key} outside the pre-snapshot inventory"
        ));
    }
    Ok(matched)
}

/// How the changed blocks are read.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ReadVia {
    /// HotAdd through the host's proxy, then NBDSSL, then HTTP Range on a clone.
    Auto,
    HotAdd,
    Nbdssl,
    Http,
}

pub struct VadpOut {
    pub files: Vec<FileEntry>,
    pub meta: Value,
    pub read_bytes: u64,
    pub seconds: f64,
    pub hw: Hardware,
    pub place: VmPlace,
}

/// What one VADP run needs beyond the VM: the hasher, the stats, the proxies of this run.
pub struct Ctx<'a> {
    pub hasher: &'a dyn HashBackend,
    pub st: &'a mut IngestStats,
    pub verify_full: bool,
    pub via: ReadVia,
    pub proxies: &'a mut crate::proxy::Session,
}

/// One VM through VADP. The engine's snapshot, any disk a proxy hot-added and the clone are
/// journaled before they are made and removed whatever happens in between; a removal that fails
/// stays in the journal for reconcile and is reported as a cleanup error, and never throws away a
/// read that succeeded.
pub fn backup_vm(
    g: &Govc,
    w: &mut Writer<'_>,
    source: &BackupSource<'_>,
    run: &str,
    prev: Option<&Snapshot>,
    cx: &mut Ctx<'_>,
) -> Res<VadpOut> {
    let vm = source.name;
    let target = source.selector.as_str();
    let info = source.info(g)?;
    let moref = info["self"]["value"]
        .as_str()
        .ok_or("vm.info has no moref")?
        .to_string();
    let mut place = VmPlace::of(&info)?;
    place.host_path = g.host_path_of_ref(&place.host_ref)?;
    let clone = format!("{CLONE_PREFIX}{vm}");
    let snap = format!("{SNAP_PREFIX}{run}");
    let snap_res = Resource::Snapshot {
        vm: target.to_string(),
        name: snap.clone(),
    };
    let clone_res = Resource::Vm {
        name: clone.clone(),
    };
    let prev = base_unless_fix_snapshot(vm, prev, &info);
    remove_own_snapshots(g, target, &info)?;
    g.destroy_if_present(&clone)?;
    let vc = Vc::login()?;
    let r = (|| {
        crate::backup::step("vadp: CBT check");
        let cbt_changes = ensure_cbt(g, &vc, target, &moref, &info)?;
        let devls = g.run(&["device.ls", "-vm", target], "device.ls")?;
        let info = source.info(g)?;
        let hw = Hardware::of(&info, &devls);
        let before = SourceState::of(&info);
        crate::backup::step("vadp: snapshot");
        journal::acquire(snap_res.clone())?;
        let mut captured_at = unix_now();
        let quiesce = if before.can_quiesce() {
            match g.run(
                &[
                    "snapshot.create",
                    "-vm",
                    target,
                    "-m=false",
                    "-q=true",
                    &snap,
                ],
                "snapshot",
            ) {
                Ok(_) => Quiesce::Unconfirmed,
                // A snapshot that may exist must not get a twin of the same name.
                Err(e) if exec::has(&e, UNKNOWN) => return Err(e),
                Err(e) => {
                    log(&format!(
                        "{vm}: quiesce failed ({e}); retrying without quiesce"
                    ));
                    Quiesce::Failed
                }
            }
        } else {
            Quiesce::NotRequested
        };
        if !matches!(quiesce, Quiesce::Unconfirmed) {
            captured_at = unix_now();
            g.run(
                &[
                    "snapshot.create",
                    "-vm",
                    target,
                    "-m=false",
                    "-q=false",
                    &snap,
                ],
                "snapshot",
            )?;
        }
        let r = (|| {
            let now = source.info(g)?;
            let s = snapshots(&now)
                .into_iter()
                .find(|s| s.name == snap)
                .ok_or_else(|| format!("snapshot {snap} not found after creation"))?;
            let capture = Capture {
                before,
                after: SourceState::of(&now),
                quiesce: quiesce.with_confirmation(s.quiesced),
            };
            let vmx_path = now["config"]["files"]["vmPathName"].as_str().unwrap_or("");
            let frozen =
                snapshot_disks(g, &s.moref, &info, &hw.disks).map_err(|e| format!("{vm}: {e}"))?;
            let mut out = with_snapshot(
                g,
                &vc,
                w,
                source,
                captured_at,
                vmx_path,
                &moref,
                &s,
                &place,
                &hw,
                frozen,
                prev,
                cx,
            )?;
            capture.write_meta(&mut out.meta);
            out.meta["captured_at"] = json!(captured_at);
            Ok(out)
        })();
        let cleanup = finish(g, target, &snap, &clone);
        let mut out = match (r, cleanup) {
            (Ok(mut out), Err(c)) => {
                // The read is good; only the cleanup failed. The snapshot stays journaled.
                journal::failed(&snap_res, &c);
                out.meta["cleanup_errors"] = json!([c]);
                out
            }
            (Ok(out), Ok(())) => out,
            (Err(e), c) => {
                if let Err(c) = c {
                    journal::failed(&snap_res, &c);
                }
                return Err(e);
            }
        };
        out.meta["guest"] = crate::inventory::guest_identity(&info["guest"]);
        out.meta["cbt_enabled_now"] = json!(cbt_changes);
        out.hw = hw;
        Ok(out)
    })();
    vc.logout();
    // Whatever failed above, one more try at leaving nothing of ours on the source VM; what is
    // still there is a cleanup error and stays in the journal for reconcile.
    if journal::is_held(&snap_res) || journal::current_job().is_none() {
        let left = g.vm_info(target).and_then(|i| match i {
            Some(i) => remove_own_snapshots(g, target, &i).map(|_| ()),
            None => Ok(()),
        });
        match left {
            Ok(()) => journal::release(&snap_res, "removed"),
            Err(e) => journal::failed(&snap_res, &e),
        }
    }
    match g.destroy_if_present(&clone) {
        Ok(_) => journal::release(&clone_res, "destroyed"),
        Err(e) => journal::failed(&clone_res, &e),
    }
    r.map(|mut o| {
        o.place = place;
        o
    })
}

fn finish(g: &Govc, vm: &str, snap: &str, clone: &str) -> Res<()> {
    let a = g.destroy_if_present(clone).map(|_| ());
    if a.is_ok() {
        journal::release(
            &Resource::Vm {
                name: clone.to_string(),
            },
            "destroyed",
        );
    }
    let b = g
        .run(&["snapshot.remove", "-vm", vm, snap], "snapshot.remove")
        .map(|_| ());
    let left = g
        .vm_info(vm)?
        .map(|i| {
            snapshots(&i)
                .into_iter()
                .filter(|s| s.name.starts_with(SNAP_PREFIX))
                .count()
        })
        .unwrap_or(0);
    a?;
    b?;
    if left > 0 {
        return Err(format!("{vm}: {left} engine snapshot(s) still present"));
    }
    journal::release(
        &Resource::Snapshot {
            vm: vm.to_string(),
            name: snap.to_string(),
        },
        "removed",
    );
    log(&format!("{vm}: snapshot {snap} removed"));
    Ok(())
}

/// The previous snapshot's image of disk `d` and the changeId to ask for changes since, when it
/// may serve as `d`'s CBT base; None means a full read. `cid` is `d`'s changeId at this run's
/// snapshot. Unchanged blocks are taken from the base unread, so it must be this very disk: the
/// same device key in the base's hardware record (parts are numbered by key, so a removed disk
/// shifts them) and the same change-tracking instance (the changeId before its `/`), which CBT
/// turned off and on again replaces.
pub fn disk_base<'a>(
    prev: Option<&'a Snapshot>,
    d: &crate::govc::Disk,
    cid: &str,
) -> Result<(&'a FileEntry, &'a str), String> {
    let p = prev.ok_or("no previous snapshot")?;
    let entry = p
        .file(&format!("{}.raw", d.part))
        .filter(|f| f.size == d.capacity)
        .ok_or_else(|| format!("{} has no {} of {} bytes", p.name(), d.part, d.capacity))?;
    let base_cid = p.meta["vadp"]["disks"][&d.part]["change_id"]
        .as_str()
        .ok_or_else(|| format!("{} recorded no changeId for {}", p.name(), d.part))?;
    let same_key = p.meta["hardware"]["disks"].as_array().is_some_and(|a| {
        a.iter().any(|x| {
            x["part"].as_str() == Some(d.part.as_str()) && x["key"].as_i64() == Some(d.key)
        })
    });
    if !same_key {
        return Err(format!(
            "{}'s {} is not device key {}",
            p.name(),
            d.part,
            d.key
        ));
    }
    let instance = |c: &str| c.rsplit_once('/').map(|(i, _)| i.trim().to_string());
    if let (Some(a), Some(b)) = (instance(base_cid), instance(cid))
        && a != b
    {
        return Err(format!(
            "change tracking was restarted (changeId {base_cid} then {cid})"
        ));
    }
    Ok((entry, base_cid))
}

/// One disk's plan: what changed since the previous run and which blocks to read.
struct DiskPlan {
    disk: crate::govc::Disk,
    name: String,
    change_id: String,
    base: String,
    areas: Vec<(u64, u64)>,
    blocks: Vec<u64>,
}

#[allow(clippy::too_many_arguments)]
fn with_snapshot(
    g: &Govc,
    vc: &Vc,
    w: &mut Writer<'_>,
    source: &BackupSource<'_>,
    captured_at: u64,
    vmx_path: &str,
    moref: &str,
    s: &VmSnap,
    place: &VmPlace,
    hw: &Hardware,
    frozen: Vec<FrozenDisk>,
    prev: Option<&Snapshot>,
    cx: &mut Ctx<'_>,
) -> Res<VadpOut> {
    let vm = source.name;
    let target = source.selector.as_str();
    let snap = s.name.as_str();
    let mut plans = Vec::new();
    for FrozenDisk { disk: d, change_id } in frozen {
        let name = format!("{}.raw", d.part);
        let prev_cid = match disk_base(prev, &d, &change_id) {
            Ok((_, c)) => Some(c),
            Err(why) => {
                if prev.is_some() {
                    log(&format!("{vm}: {}: no CBT base: {why}", d.part));
                }
                None
            }
        };
        let (base, areas) = match prev_cid {
            Some(pc) => match vc.changed_areas(moref, &s.moref, d.key, pc, d.capacity) {
                Ok(a) => (pc.to_string(), a),
                Err(e) => {
                    log(&format!(
                        "{vm}: {}: changes since {pc} unavailable ({e}); reading all",
                        d.part
                    ));
                    (
                        "*".into(),
                        vc.changed_areas(moref, &s.moref, d.key, "*", d.capacity)?,
                    )
                }
            },
            None => (
                "*".into(),
                vc.changed_areas(moref, &s.moref, d.key, "*", d.capacity)?,
            ),
        };
        let blocks = blocks_touched(&areas, d.capacity);
        log(&format!(
            "{vm}: {} ({} GB): {} areas since {base}, {} blocks to read",
            d.part,
            gb(d.capacity),
            areas.len(),
            blocks.len()
        ));
        plans.push(DiskPlan {
            disk: d,
            name,
            change_id,
            base,
            areas,
            blocks,
        });
    }
    let prev_of = |p: &DiskPlan| {
        if p.base == "*" {
            None
        } else {
            prev.and_then(|x| x.file(&p.name))
        }
    };
    let mut tried = Vec::new();
    crate::backup::step("vadp: read disks");
    let mut read: Option<(&str, Vec<(FileEntry, f64)>)> = None;
    if matches!(cx.via, ReadVia::Auto | ReadVia::HotAdd) {
        match read_hotadd(g, w, vm, place, &plans, &prev_of, cx) {
            Ok(f) => read = Some(("hotadd", f)),
            Err(e) if exec::has(&e, LOCAL) => return Err(e),
            Err(e) => {
                log(&format!("{vm}: HotAdd read failed: {e}"));
                tried.push(format!("hotadd: {e}"));
            }
        }
    }
    if read.is_none() && matches!(cx.via, ReadVia::Auto | ReadVia::Nbdssl) {
        match read_nbdssl(g, vc, w, vm, moref, place, &plans, &prev_of, cx) {
            Ok(f) => read = Some(("nbdssl", f)),
            Err(e) if exec::has(&e, LOCAL) => return Err(e),
            Err(e) => {
                log(&format!("{vm}: NBDSSL read failed: {e}"));
                tried.push(format!("nbdssl: {e}"));
            }
        }
    }
    let mut clone_secs = None;
    if read.is_none() && matches!(cx.via, ReadVia::Auto | ReadVia::Http) {
        let clone = format!("{CLONE_PREFIX}{vm}");
        let t = Instant::now();
        let r = clone_snapshot(g, target, &s.moref, place, &clone).and_then(|cdisks| {
            clone_secs = Some(t.elapsed().as_secs_f64());
            read_http(vc, w, vm, place, &plans, &cdisks, &prev_of, cx)
        });
        destroy_clone(g, &clone);
        match r {
            Ok(f) => read = Some(("http-range", f)),
            Err(e) if exec::has(&e, LOCAL) => return Err(e),
            Err(e) => tried.push(format!("http-range: {e}")),
        }
    }
    // Every transport failed: that alone decides the fallback, not a tag one of them carried.
    let (via, files) =
        read.ok_or_else(|| exec::untag(&tried.join("; "), &[UNAVAILABLE, UNKNOWN]))?;
    let mut reads = serde_json::Map::new();
    let mut total_read = 0u64;
    let mut seconds = 0f64;
    let mut out_files = Vec::new();
    for (p, (entry, secs)) in plans.iter().zip(files) {
        let read_bytes: u64 = p
            .blocks
            .iter()
            .map(|b| block_len(*b, p.disk.capacity))
            .sum();
        total_read += read_bytes;
        seconds += secs;
        record_transport(via, vm, read_bytes, secs);
        if via == "hotadd" {
            crate::proxy::record(
                &crate::proxy::name_for(&place.host_path),
                json!({"last_run": {"run": snap.strip_prefix(SNAP_PREFIX).unwrap_or(snap),
                                    "time": rfc3339(unix_now()), "vm": vm,
                                    "read_mb_per_s": if secs > 0.0 { read_bytes as f64 / secs / 1e6 } else { 0.0 }}}),
            );
        }
        let dr = DiskRead {
            base_change_id: p.base.clone(),
            change_id: p.change_id.clone(),
            areas: p.areas.len(),
            changed_bytes: p.areas.iter().map(|a| a.1).sum(),
            blocks_read: p.blocks.len() as u64,
            read_bytes,
            seconds: secs,
        };
        reads.insert(
            p.disk.part.clone(),
            serde_json::to_value(&dr).map_err(|e| e.to_string())?,
        );
        out_files.push(entry);
    }
    let vmx_dir = crate::govc::ds_relative(vmx_path);
    let vmx_dir = vmx_dir
        .rsplit_once('/')
        .map(|x| x.0)
        .unwrap_or(vm)
        .to_string();
    // The disks are read; from here a failure is not a transport's, so no clone would help.
    let fin = |e: String| exec::tag(FINAL, e);
    let small = small_files(g, source, captured_at, &vmx_dir, place, hw).map_err(fin)?;
    for (n, data) in &small {
        out_files.push(
            w.ingest(n, &data[..], &crate::hash::Cpu, cx.st)
                .map_err(local)?,
        );
    }
    let mut hashes = serde_json::Map::new();
    if cx.verify_full {
        // The proof run: each disk of the same snapshot read whole through a clone, for
        // check-restore to compare against the image assembled from CBT blocks.
        let clone = format!("{CLONE_PREFIX}{vm}");
        let r = clone_snapshot(g, target, &s.moref, place, &clone).and_then(|cdisks| {
            for (d, cd) in hw.disks.iter().zip(&cdisks) {
                let (h, n) = hash_whole(g, place, &cd.flat_path())?;
                if n != d.capacity {
                    return Err(format!("{}: full read gave {n} bytes", d.part));
                }
                log(&format!(
                    "{vm}: {} read whole for the proof: BLAKE3 {h}",
                    d.part
                ));
                hashes.insert(format!("{}.raw", d.part), json!(h));
            }
            Ok(())
        });
        destroy_clone(g, &clone);
        r.map_err(fin)?;
    }
    for (n, data) in &small {
        hashes.insert(
            n.clone(),
            json!(crate::store::crypto::to_hex(blake3::hash(data).as_bytes())),
        );
    }
    let how = match via {
        "hotadd" => "vadp: cbt + snapshot + hotadd through the host's proxy",
        "nbdssl" => "vadp: cbt + snapshot + nbdssl",
        _ => "vadp: cbt + snapshot clone + http range",
    };
    Ok(VadpOut {
        files: out_files,
        meta: json!({
            "transport": how,
            "read_via": via,
            "fallbacks": tried,
            "vadp": {"snapshot": snap, "clone_seconds": clone_secs, "disks": reads},
            "blake3": hashes,
            "read_bytes": total_read,
        }),
        read_bytes: total_read,
        seconds,
        hw: hw.clone(),
        place: place.clone(),
    })
}

/// Full-clones the snapshot onto its own host and datastore; returns the clone's disks.
fn clone_snapshot(
    g: &Govc,
    vm: &str,
    snap_moref: &str,
    place: &VmPlace,
    clone: &str,
) -> Res<Vec<crate::govc::Disk>> {
    g.destroy_if_present(clone)?;
    let res = Resource::Vm {
        name: clone.to_string(),
    };
    journal::acquire(res.clone())?;
    if let Err(e) = g.run(
        &[
            "vm.clone",
            "-vm",
            vm,
            "-snapshot",
            snap_moref,
            "-on=false",
            "-link=false",
            "-host",
            &place.host_path,
            "-ds",
            &place.datastore,
            clone,
        ],
        "vm.clone from snapshot",
    ) {
        if !exec::has(&e, UNKNOWN) {
            journal::release(&res, "never created");
        }
        return Err(e);
    }
    let cinfo = g.vm_info(clone)?.ok_or("clone vanished")?;
    Ok(disks(&cinfo))
}

/// Destroys a snapshot clone; a failure stays journaled and is a cleanup error.
fn destroy_clone(g: &Govc, clone: &str) {
    let res = Resource::Vm {
        name: clone.to_string(),
    };
    match g.destroy_if_present(clone) {
        Ok(_) => journal::release(&res, "destroyed"),
        Err(e) => journal::failed(&res, &e),
    }
}

type PrevOf<'a> = dyn Fn(&DiskPlan) -> Option<&'a FileEntry> + 'a;

/// HTTP Range reads of a snapshot clone's flat files through vCenter's `/folder`.
#[allow(clippy::too_many_arguments)]
fn read_http(
    vc: &Vc,
    w: &mut Writer<'_>,
    vm: &str,
    place: &VmPlace,
    plans: &[DiskPlan],
    cdisks: &[crate::govc::Disk],
    prev_of: &PrevOf<'_>,
    cx: &mut Ctx<'_>,
) -> Res<Vec<(FileEntry, f64)>> {
    if cdisks.len() != plans.len() {
        return Err(format!(
            "{vm}: the clone has {} disks, the VM {}",
            cdisks.len(),
            plans.len()
        ));
    }
    let dc = place.host_path.split('/').nth(1).unwrap_or("").to_string();
    let mut out = Vec::new();
    for (p, cd) in plans.iter().zip(cdisks) {
        let url = vc.folder_url(&dc, &place.datastore, &cd.flat_path());
        let t = Instant::now();
        let fetch = |off: u64, len: u64| vc.read_range(&url, off, len);
        let e = read_disk(
            w,
            &p.name,
            p.disk.capacity,
            &p.blocks,
            prev_of(p),
            &fetcher(&fetch, p.disk.capacity),
            cx.hasher,
            cx.st,
        )?;
        out.push((e, t.elapsed().as_secs_f64()));
    }
    Ok(out)
}

/// A proxy's reads as a block source: one ssh session, requests pipelined.
fn proxy_source<'a>(
    conn: &'a Mutex<crate::proxyproto::ProxyConn>,
    dev: &'a str,
    capacity: u64,
) -> impl Fn(&[(u64, u64)], &SyncSender<Res<Arrived>>) + Sync + 'a {
    move |todo: &[(u64, u64)], tx: &SyncSender<Res<Arrived>>| {
        let runs: Vec<(u64, u32)> = todo
            .iter()
            .map(|(f, n)| (f * BLOCK, (n * BLOCK).min(capacity - f * BLOCK) as u32))
            .collect();
        let mut c = conn.lock().expect("proxy connection");
        let r = c.c.read_runs(dev, &runs, BLOCK as u32, &mut |i, pieces| {
            tx.send(Ok(Arrived::Packed(todo[i].0, pieces)))
                .map_err(|_| "the reader stopped".to_string())
        });
        if let Err(e) = r {
            let _ = tx.send(Err(e));
        }
    }
}

/// HotAdd: each snapshot disk attached to the host's proxy as a child delta (the snapshot's
/// disk is opened read-only), its changed blocks read, hashed and compressed there, then
/// detached. Any error detaches everything and powers the proxy off.
fn read_hotadd(
    g: &Govc,
    w: &mut Writer<'_>,
    vm: &str,
    place: &VmPlace,
    plans: &[DiskPlan],
    prev_of: &PrevOf<'_>,
    cx: &mut Ctx<'_>,
) -> Res<Vec<(FileEntry, f64)>> {
    let p = cx.proxies.get(g, &place.host_path)?;
    let ops = crate::proxy::GovcOps(g);
    let (hasher, st) = (cx.hasher, &mut *cx.st);
    crate::proxy::guarded(&ops, &p.name, || {
        let mut out = Vec::new();
        for d in plans {
            let a = crate::proxy::attach(g, &p, &d.disk.file, true)?;
            log(&format!(
                "{vm}: {} hot-added to {} read-only (delta {})",
                d.disk.part, p.name, a.file
            ));
            let r = (|| -> Res<(FileEntry, f64)> {
                let mut c = p.connect()?;
                let dev = crate::proxy::find_device(&mut c, &a)?;
                let conn = Mutex::new(c);
                let t = Instant::now();
                let e = read_disk(
                    w,
                    &d.name,
                    d.disk.capacity,
                    &d.blocks,
                    prev_of(d),
                    &proxy_source(&conn, &dev, d.disk.capacity),
                    hasher,
                    st,
                )?;
                let secs = t.elapsed().as_secs_f64();
                if let Ok(c) = conn.into_inner() {
                    c.close();
                }
                Ok((e, secs))
            })();
            crate::proxy::detach(g, &p, &a)?;
            out.push(r?);
        }
        Ok(out)
    })
}

/// NBDSSL: NFC over TLS straight from the host, the fallback when a proxy is down.
#[allow(clippy::too_many_arguments)]
fn read_nbdssl(
    g: &Govc,
    vc: &Vc,
    w: &mut Writer<'_>,
    vm: &str,
    moref: &str,
    place: &VmPlace,
    plans: &[DiskPlan],
    prev_of: &PrevOf<'_>,
    cx: &mut Ctx<'_>,
) -> Res<Vec<(FileEntry, f64)>> {
    let _ = g;
    let host_ip = place.host_path.rsplit('/').next().unwrap_or("").to_string();
    let mut out = Vec::new();
    for d in plans {
        // A ticket per disk: each is good for one NFC session.
        let t = vc.nfc_ticket(moref)?;
        let mut n = crate::nfc::Nfc::connect(&t, &host_ip)?;
        let h = n.open(&d.disk.file)?;
        log(&format!(
            "{vm}: {} opened over NBDSSL on {} (NFC version {})",
            d.disk.part,
            if t.host.is_empty() { &host_ip } else { &t.host },
            n.host_version
        ));
        let conn = Mutex::new(n);
        let cap = d.disk.capacity;
        let produce = |todo: &[(u64, u64)], tx: &SyncSender<Res<Arrived>>| {
            // NFC moves at most 16 MiB per IO, so longer runs go out in pieces of that size.
            let per = (crate::nfc::MAX_IO as u64 / BLOCK).max(1);
            let todo: Vec<(u64, u64)> = todo
                .iter()
                .flat_map(|&(f, k)| {
                    (0..k.div_ceil(per)).map(move |j| (f + j * per, per.min(k - j * per)))
                })
                .collect();
            let runs: Vec<(u64, u32)> = todo
                .iter()
                .map(|(f, k)| (f * BLOCK, (k * BLOCK).min(cap - f * BLOCK) as u32))
                .collect();
            let mut n = conn.lock().expect("nfc");
            // A disk's tail that is not a whole sector is read rounded up and trimmed.
            let r = n.read_runs(
                h,
                &runs
                    .iter()
                    .map(|(o, l)| (*o, l.div_ceil(512) * 512))
                    .collect::<Vec<_>>(),
                &mut |i, mut data| {
                    data.truncate(runs[i].1 as usize);
                    tx.send(Ok(Arrived::Plain(todo[i].0, data)))
                        .map_err(|_| "the reader stopped".to_string())
                },
            );
            if let Err(e) = r {
                let _ = tx.send(Err(e));
            }
        };
        let t0 = Instant::now();
        let e = read_disk(
            w,
            &d.name,
            cap,
            &d.blocks,
            prev_of(d),
            &produce,
            cx.hasher,
            cx.st,
        )?;
        let secs = t0.elapsed().as_secs_f64();
        if let Ok(mut n) = conn.into_inner() {
            let _ = n.close_file(h);
            n.close();
        }
        out.push((e, secs));
    }
    Ok(out)
}

/// The hardware manifest and the VM's .vmx and .nvram from `<dir>/<stem>.vmx`.
fn small_files(
    g: &Govc,
    source: &BackupSource<'_>,
    captured_at: u64,
    dir: &str,
    place: &VmPlace,
    hw: &Hardware,
) -> Res<Vec<(String, Vec<u8>)>> {
    let vm = source.name;
    let manifest = serde_json::to_vec_pretty(&json!({
        "schema": 1, "vm": vm, "taken": rfc3339(captured_at),
        "source_datastore": place.datastore, "source_host": place.host_path, "hardware": hw,
        "vmware_identity": source.identity,
    }))
    .map_err(|e| e.to_string())?;
    let mut out = vec![("manifest.json".to_string(), manifest)];
    for (ext, b) in vm_files(g, vm, &place.datastore, dir, vm, &hw.firmware)? {
        out.push((format!("{vm}.{ext}"), b));
    }
    Ok(out)
}

/// The VM's .vmx and .nvram, each read with retries. The .vmx is always required, and so is the
/// .nvram of an EFI VM, whose boot entries live there: a snapshot without it would not boot.
/// A BIOS VM's missing .nvram is logged and left out.
pub fn vm_files(
    g: &Govc,
    vm: &str,
    ds: &str,
    dir: &str,
    stem: &str,
    firmware: &str,
) -> Res<Vec<(&'static str, Vec<u8>)>> {
    let mut out = Vec::new();
    for ext in ["vmx", "nvram"] {
        match g.download_small(ds, &format!("{dir}/{stem}.{ext}")) {
            Ok(b) => out.push((ext, b)),
            Err(why) if ext == "nvram" && firmware != "efi" => {
                log(&format!("{vm}: nvram not saved (BIOS VM): {why}"))
            }
            Err(why) => return Err(format!("{vm}: the .{ext} could not be read: {why}")),
        }
    }
    Ok(out)
}

/// Streams a whole datastore file through BLAKE3 (the full-read proof of a CBT image).
pub fn hash_whole(g: &Govc, place: &VmPlace, path: &str) -> Res<(String, u64)> {
    let mut spec = Spec::read(
        &format!("download of {path}"),
        Duration::from_secs(8 * 3600),
    );
    spec.stall = Some(Duration::from_secs(600));
    exec::stream(
        g.cmd().args([
            "datastore.download",
            "-ds",
            &place.datastore,
            "-host",
            &place.host_path,
            path,
            "-",
        ]),
        &spec,
        |out| {
            let mut h = blake3::Hasher::new();
            let n = std::io::copy(out, &mut h).map_err(|e| e.to_string())?;
            Ok((crate::store::crypto::to_hex(h.finalize().as_bytes()), n))
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::{Cpu, pseudo_random};
    use crate::store::tests::small_repo;
    use crate::testdir::TempDir;

    fn fixture_device(key: i64, unit: i64) -> Value {
        json!({
            "key": key,
            "controllerKey": 1000,
            "unitNumber": unit,
            "deviceInfo": {"label": format!("Hard disk {unit}")},
            "capacityInBytes": 4 * BLOCK,
            "capacityInKB": 4 * BLOCK / 1024,
            "diskObjectId": format!("disk-object-{key}"),
            "backing": {
                "fileName": format!("[VMFS] vm/disk{unit}-000003.vmdk"),
                "uuid": format!("backing-{key}"),
                "changeId": format!("tracking-{key}/5"),
            }
        })
    }

    fn fixture_frozen_disks(
        before: &[Value],
        frozen: Value,
        wrapped: bool,
    ) -> Res<BTreeMap<i64, (String, String)>> {
        let work = TempDir::new("vadp-frozen-inventory");
        let bin = work.join("govc");
        crate::testdir::stub(
            &bin,
            r#"#!/bin/sh
test "$#" = 4 && test "$1:$2:$3:$4" = 'object.collect:-json:VirtualMachineSnapshot:snapshot-8:config.hardware.device' || exit 2
cat "$FROZEN_RESPONSE"
"#,
        );
        let value = if wrapped {
            json!({"_value": frozen})
        } else {
            frozen
        };
        let reply = work.join("frozen.json");
        std::fs::write(
            &reply,
            json!([{"name":"config.hardware.device","val":value}]).to_string(),
        )
        .unwrap();
        let fake = Govc::fake(
            bin.to_str().unwrap(),
            BTreeMap::from([(
                "FROZEN_RESPONSE".into(),
                reply.to_string_lossy().into_owned(),
            )]),
        );
        let info = json!({"config":{"hardware":{"device":before}}});
        let hw = Hardware::of(&info, "pvscsi-1000 ParaVirtualSCSIController");
        snapshot_disks(&fake, "snapshot-8", &info, &hw.disks).map(|disks| {
            disks
                .into_iter()
                .map(|entry| (entry.disk.key, (entry.change_id, entry.disk.file)))
                .collect()
        })
    }

    #[test]
    fn frozen_vadp_matches_both_govc_formats_and_keeps_the_frozen_change_id() {
        let first = fixture_device(2000, 0);
        let mut frozen_first = first.clone();
        frozen_first["backing"]["changeId"] = json!("tracking-2000/6");
        let second = fixture_device(2001, 1);
        let cd = json!({"key":3000,"backing":{"fileName":"[ISO] install.iso"}});
        let before = [first, second.clone(), cd.clone()];
        for wrapped in [false, true] {
            let frozen = json!([cd, second, frozen_first]);
            let out = fixture_frozen_disks(&before, frozen, wrapped).unwrap();
            assert_eq!(out.len(), 2);
            assert_eq!(
                out[&2000],
                (
                    "tracking-2000/6".into(),
                    "[VMFS] vm/disk0-000003.vmdk".into()
                )
            );
            assert_eq!(out[&2001].0, "tracking-2001/5");
        }
        let mut legacy = second;
        legacy["capacityInBytes"] = Value::Null;
        legacy["backing"]["uuid"] = Value::Null;
        legacy["diskObjectId"] = Value::Null;
        let compatible = fixture_frozen_disks(&before, json!([frozen_first, legacy]), true);
        assert!(
            compatible.is_ok(),
            "govc may omit optional disk IDs or return capacity in KiB"
        );
    }

    #[test]
    fn missing_cbt_allows_a_full_clone_only_after_matching_every_disk() {
        let first = fixture_device(2000, 0);
        let second = fixture_device(2001, 1);
        let before = [first.clone(), second.clone()];
        let mut no_cbt = first;
        no_cbt["backing"]
            .as_object_mut()
            .unwrap()
            .remove("changeId");
        let failure = |devices| fixture_frozen_disks(&before, devices, true).unwrap_err();
        for missing in [Value::Null, json!(""), json!("*")] {
            no_cbt["backing"]["changeId"] = missing;
            let unavailable = failure(json!([no_cbt, second]));
            assert!(exec::may_fall_back(&unavailable), "{unavailable}");
        }
        assert!(!exec::may_fall_back(&failure(json!([no_cbt]))));
        assert!(!exec::may_fall_back(&failure(json!([
            no_cbt,
            second,
            fixture_device(2002, 2)
        ]))));
        let mut moved = second;
        moved["controllerKey"] = json!(1001);
        assert!(!exec::may_fall_back(&failure(json!([no_cbt, moved]))));
    }

    #[test]
    fn frozen_vadp_rejects_inventory_changes_before_falling_back() {
        let first = fixture_device(2000, 0);
        let second = fixture_device(2001, 1);
        let mut resized = second.clone();
        resized["capacityInBytes"] = json!(5 * BLOCK);
        let mut rebound = second.clone();
        rebound["backing"]["fileName"] = json!("[VMFS] vm/wrong-disk.vmdk");
        let mut moved = second.clone();
        moved["unitNumber"] = json!(2);
        let mut other_uuid = second.clone();
        other_uuid["backing"]["uuid"] = json!("replacement-backing");
        let mut other_object = second.clone();
        other_object["diskObjectId"] = json!("replacement-object");
        let mut size_missing = second.clone();
        size_missing["capacityInBytes"] = Value::Null;
        size_missing["capacityInKB"] = Value::Null;
        let incomplete_new = json!({"_typeName":"VirtualDisk","key":2002});
        let cases = [
            ("missing", json!([first])),
            ("duplicate", json!([first, second, second])),
            ("new", json!([first, second, fixture_device(2002, 2)])),
            (
                "unreadable new disk",
                json!([first, second, incomplete_new]),
            ),
            ("resize", json!([first, resized])),
            ("unknown size", json!([first, size_missing])),
            ("different backing", json!([first, rebound])),
            ("different slot", json!([first, moved])),
            ("different backing UUID", json!([first, other_uuid])),
            ("different disk object", json!([first, other_object])),
        ];
        let before = [first, second];
        let unprotected: Vec<_> = cases
            .into_iter()
            .filter_map(
                |(case, devices)| match fixture_frozen_disks(&before, devices, true) {
                    Err(error) if !exec::may_fall_back(&error) => None,
                    _ => Some(case),
                },
            )
            .collect();
        assert!(
            unprotected.is_empty(),
            "VADP accepted or could retry as a clone: {unprotected:?}"
        );
    }

    #[test]
    fn changed_windows_require_complete_coverage() {
        assert_eq!(checked_window(4, 8, 4, 4, &[(4, 4)]), Ok(8));
        assert_eq!(checked_window(4, 8, 4, 4, &[]), Ok(8));
        for (start, len) in [(0, 4), (5, 3), (4, 0), (4, u64::MAX), (4, 5)] {
            assert!(checked_window(4, 8, start, len, &[]).is_err());
        }
        for range in [(3, 2), (4, 0), (8, 1), (6, u64::MAX)] {
            assert!(checked_window(4, 8, 4, 4, &[range]).is_err());
        }
    }

    #[test]
    fn parses_disk_change_info() {
        let x = "<soapenv:Body><QueryChangedDiskAreasResponse xmlns=\"urn:vim25\"><returnval>\
                 <startOffset>0</startOffset><length>42949672960</length>\
                 <changedArea><start>0</start><length>37748736</length></changedArea>\
                 <changedArea><start>136314880</start><length>3145728</length></changedArea>\
                 </returnval></QueryChangedDiskAreasResponse></soapenv:Body>";
        let (s, l, a) = parse_changed(x).unwrap();
        assert_eq!((s, l), (0, 42_949_672_960));
        assert_eq!(a, vec![(0, 37_748_736), (136_314_880, 3_145_728)]);
        let empty = "<returnval><startOffset>0</startOffset><length>4096</length></returnval>";
        assert!(parse_changed(empty).unwrap().2.is_empty());
    }

    /// The CBT guard for disks: a base image is only ever the same disk's. A disk removed shifts
    /// the parts (disk1 becomes disk0), and CBT turned off and on again starts a new tracking
    /// instance; either way the previous blocks and changeId belong to another disk, so the
    /// read is a full one.
    #[test]
    fn a_cbt_base_from_another_disk_is_never_used() {
        let cap = 3 * BLOCK;
        let file = |n: &str| FileEntry {
            name: n.into(),
            size: cap,
            chunks: vec![([0u8; 32], BLOCK as u32); 3],
        };
        let hwd = |part: &str, key: i64| crate::govc::Disk {
            part: part.into(),
            key,
            label: format!("Hard disk {}", key - 1999),
            capacity: cap,
            file: format!("[local-ds-4] vm/vm_{}.vmdk", key - 2000),
            thin: true,
            controller_key: 1000,
            unit: key - 2000,
            controller: "pvscsi".into(),
        };
        let prev = Snapshot {
            vm: "vm".into(),
            run: "20261115-070000".into(),
            time: String::new(),
            meta: json!({
                "hardware": {"disks": [hwd("disk0", 2000), hwd("disk1", 2001)]},
                "vadp": {"disks": {
                    "disk0": {"change_id": "52 aa 01 02 03 04 05 06-07 08 09 0a 0b 0c 0d 0e/10"},
                    "disk1": {"change_id": "52 bb 01 02 03 04 05 06-07 08 09 0a 0b 0c 0d 0e/7"}}},
            }),
            files: vec![file("disk0.raw"), file("disk1.raw")],
        };
        let aa = "52 aa 01 02 03 04 05 06-07 08 09 0a 0b 0c 0d 0e";
        let bb = "52 bb 01 02 03 04 05 06-07 08 09 0a 0b 0c 0d 0e";
        // The same disk, tracked on: its own base.
        let same = disk_base(Some(&prev), &hwd("disk0", 2000), &format!("{aa}/12"));
        assert_eq!(same.map(|x| x.1), Ok(format!("{aa}/10").as_str()));
        // disk0 was removed: the old disk1 (key 2001) is disk0 now.
        let shifted = disk_base(Some(&prev), &hwd("disk0", 2001), &format!("{bb}/9"));
        assert!(shifted.is_err(), "another disk's base: {shifted:?}");
        // CBT was reset on disk0: a new tracking instance.
        let reset = disk_base(
            Some(&prev),
            &hwd("disk0", 2000),
            "52 cc 01 02 03 04 05 06-07 08 09 0a 0b 0c 0d 0e/1",
        );
        assert!(reset.is_err(), "a base from before a CBT reset: {reset:?}");
        // A manifest without the hardware record cannot prove the disk: a full read.
        let mut bare = prev.clone();
        bare.meta["hardware"] = Value::Null;
        assert!(disk_base(Some(&bare), &hwd("disk0", 2000), &format!("{aa}/12")).is_err());
    }

    #[test]
    fn blocks_and_runs() {
        let cap = 10 * BLOCK + 100;
        assert_eq!(blocks_touched(&[(0, 1)], cap), vec![0]);
        assert_eq!(blocks_touched(&[(BLOCK - 1, 2)], cap), vec![0, 1]);
        assert_eq!(blocks_touched(&[(10 * BLOCK + 50, 500)], cap), vec![10]);
        assert_eq!(blocks_touched(&[(3 * BLOCK, 0)], cap), Vec::<u64>::new());
        assert_eq!(
            runs(&[0, 1, 2, 5, 6, 9], 2),
            vec![(0, 2), (2, 1), (5, 2), (9, 1)]
        );
        assert_eq!(block_len(10, cap), 100);
    }

    #[test]
    fn config_quoting_and_escaping() {
        assert_eq!(cfg_quote("a\"b\\c"), "\"a\\\"b\\\\c\"");
        assert_eq!(xml_escape("<a&'\">"), "&lt;a&amp;&apos;&quot;&gt;");
        assert_eq!(
            pct("zz-airgap-x/zz x-flat.vmdk", true),
            "zz-airgap-x/zz%20x-flat.vmdk"
        );
    }

    /// The CBT path's guard: an incremental built from the previous manifest plus only the
    /// changed blocks equals a full read of the new image, and reads only those blocks.
    #[test]
    fn incremental_equals_full_and_reads_only_changes() {
        let cap = 12 * BLOCK + 4096;
        let mut v1 = vec![0u8; cap as usize];
        // Allocated: blocks 0-2 and 7.
        v1[..3 * BLOCK as usize].copy_from_slice(&pseudo_random(1, 3 * BLOCK as usize));
        v1[7 * BLOCK as usize..8 * BLOCK as usize]
            .copy_from_slice(&pseudo_random(2, BLOCK as usize));
        let alloc = [(0, 3 * BLOCK), (7 * BLOCK, BLOCK)];
        let t = TempDir::new("vadp");
        let mut repo = small_repo(&t);
        let mut st = IngestStats::default();
        let reads = std::sync::atomic::AtomicU64::new(0);
        let img = std::sync::Mutex::new(v1.clone());
        let fetch = |o: u64, l: u64| -> Res<Vec<u8>> {
            reads.fetch_add(l, std::sync::atomic::Ordering::Relaxed);
            Ok(img.lock().unwrap()[o as usize..(o + l) as usize].to_vec())
        };
        let mut w = repo.writer();
        let blocks = blocks_touched(&alloc, cap);
        let e1 = read_disk(
            &mut w,
            "disk0.raw",
            cap,
            &blocks,
            None,
            &fetcher(&fetch, cap),
            &Cpu,
            &mut st,
        )
        .unwrap();
        assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 4 * BLOCK);
        // Change 10 bytes in block 1 and the tail block.
        let mut v2 = v1.clone();
        v2[BLOCK as usize + 5..BLOCK as usize + 15].copy_from_slice(b"0123456789");
        let tail = cap as usize - 10;
        v2[tail..].copy_from_slice(b"abcdefghij");
        *img.lock().unwrap() = v2.clone();
        reads.store(0, std::sync::atomic::Ordering::Relaxed);
        let changed = [(BLOCK + 5, 10), (cap - 10, 10)];
        let e2 = read_disk(
            &mut w,
            "disk0.raw",
            cap,
            &blocks_touched(&changed, cap),
            Some(&e1),
            &fetcher(&fetch, cap),
            &Cpu,
            &mut st,
        )
        .unwrap();
        assert_eq!(
            reads.load(std::sync::atomic::Ordering::Relaxed),
            BLOCK + 4096
        );
        let s = Snapshot {
            vm: "vm".into(),
            run: "20261116-070000".into(),
            time: "2026-11-16T07:00:00Z".into(),
            meta: json!({}),
            files: vec![e2.clone()],
        };
        w.commit(&s).unwrap();
        let mut out = Vec::new();
        repo.restore_file(&e2, &mut out).unwrap();
        assert_eq!(out, v2);
        // Against a full read of the new image.
        let mut w = repo.writer();
        let all: Vec<u64> = (0..cap.div_ceil(BLOCK)).collect();
        let full = read_disk(
            &mut w,
            "disk0.raw",
            cap,
            &all,
            None,
            &fetcher(&fetch, cap),
            &Cpu,
            &mut st,
        )
        .unwrap();
        w.abandon();
        assert_eq!(full.chunks, e2.chunks);
    }

    #[test]
    fn rolling_cbt_point_restores_after_its_bases_expire() {
        use crate::store::Repo;
        use crate::store::tests::{pack_of, reopen};

        const DISK: &str = "disk0.raw";
        let cap = 3 * BLOCK;
        let disk = crate::govc::Disk {
            part: "disk0".into(),
            key: 2000,
            label: "Hard disk 1".into(),
            capacity: cap,
            file: "[test] vm/vm.vmdk".into(),
            thin: false,
            controller_key: 1000,
            unit: 0,
            controller: "pvscsi".into(),
        };
        let t = TempDir::new("vadp-rolling");
        let mut repo = small_repo(&t);
        let capture = |repo: &mut Repo,
                       run: &str,
                       change_id: &str,
                       previous: Option<(&Snapshot, &str)>,
                       image: &[u8],
                       area: (u64, u64),
                       expected_read: (u64, u64)| {
            let base = previous.map(|(snapshot, expected_id)| {
                let (entry, base_id) = disk_base(Some(snapshot), &disk, change_id).unwrap();
                assert_eq!(base_id, expected_id);
                entry
            });
            let reads = Mutex::new(Vec::new());
            let fetch = |offset: u64, len: u64| {
                reads.lock().unwrap().push((offset, len));
                Ok(image[offset as usize..(offset + len) as usize].to_vec())
            };
            let mut writer = repo.writer();
            let entry = read_disk(
                &mut writer,
                DISK,
                cap,
                &blocks_touched(&[area], cap),
                base,
                &fetcher(&fetch, cap),
                &Cpu,
                &mut IngestStats::default(),
            )
            .unwrap();
            assert_eq!(reads.into_inner().unwrap(), [expected_read]);
            let snapshot = Snapshot {
                vm: "vm".into(),
                run: run.into(),
                time: "2026-11-16T07:00:00Z".into(),
                meta: json!({
                    "hardware": {"disks": [&disk]},
                    "vadp": {"disks": {"disk0": {"change_id": change_id}}},
                }),
                files: vec![entry],
            };
            writer.commit(&snapshot).unwrap();
            repo.load_snapshot(&snapshot.name()).unwrap()
        };

        let mut image = pseudo_random(31, cap as usize);
        let full = capture(
            &mut repo,
            "20261116-070001",
            "instance/1",
            None,
            &image,
            (0, cap),
            (0, cap),
        );
        image[BLOCK as usize + 11] ^= 0xff;
        let first = capture(
            &mut repo,
            "20261116-070002",
            "instance/2",
            Some((&full, "instance/1")),
            &image,
            (BLOCK + 11, 1),
            (BLOCK, BLOCK),
        );
        image[2 * BLOCK as usize + 23] ^= 0xff;
        let last = capture(
            &mut repo,
            "20261116-070003",
            "instance/3",
            Some((&first, "instance/2")),
            &image,
            (2 * BLOCK + 23, 1),
            (2 * BLOCK, BLOCK),
        );
        let full_chunks = &full.files[0].chunks;
        let first_chunks = &first.files[0].chunks;
        let last_chunks = &last.files[0].chunks;
        assert_eq!(full_chunks[0], last_chunks[0]);
        assert_ne!(full_chunks[1], first_chunks[1]);
        assert_eq!(first_chunks[1], last_chunks[1]);
        assert_eq!(full_chunks[2], first_chunks[2]);
        assert_ne!(first_chunks[2], last_chunks[2]);

        let before = repo.bytes();
        repo.delete_snapshot(&full.name()).unwrap();
        repo.delete_snapshot(&first.name()).unwrap();
        let gc = repo.gc().unwrap();
        assert!(gc.errors.is_empty() && gc.damaged.is_empty(), "{gc:?}");
        assert!(
            gc.dead_packs_deleted >= 2 && repo.bytes() < before,
            "{gc:?}"
        );
        drop(repo);

        let repo = reopen(&t);
        assert_eq!(repo.list_snapshots().unwrap(), [last.name()]);
        let kept = repo.load_snapshot(&last.name()).unwrap();
        let entry = kept.file(DISK).unwrap();
        let mut restored = Vec::new();
        assert_eq!(repo.restore_file(entry, &mut restored).unwrap(), cap);
        assert_eq!(restored, image);
        let verify = repo.verify();
        assert!(verify.errors.is_empty(), "{verify:?}");

        std::fs::remove_file(pack_of(&repo, &kept)).unwrap();
        let repo = reopen(&t);
        let damage = repo.damage();
        assert_eq!(damage.damaged.len(), 1);
        assert_eq!(damage.damaged[0].snapshot, last.name());
        let error = repo.restore_file(entry, &mut Vec::new()).unwrap_err();
        assert!(error.contains("is missing"), "{error}");
    }

    #[test]
    fn a_failed_fetch_fails_the_disk() {
        let t = TempDir::new("vadp-fail");
        let mut repo = small_repo(&t);
        let mut st = IngestStats::default();
        let mut w = repo.writer();
        let fetch = |o: u64, _l: u64| -> Res<Vec<u8>> {
            if o + _l > 40 * BLOCK {
                Err("range failed".into())
            } else {
                Ok(vec![1; BLOCK as usize])
            }
        };
        let all: Vec<u64> = (0..64).collect();
        let r = read_disk(
            &mut w,
            "d",
            64 * BLOCK,
            &all,
            None,
            &fetcher(&fetch, 64 * BLOCK),
            &Cpu,
            &mut st,
        );
        w.abandon();
        assert!(r.unwrap_err().contains("range failed"));
    }

    /// A source that stops without an error must not leave the previous run's blocks in place.
    #[test]
    fn a_block_never_delivered_fails_the_disk() {
        let t = TempDir::new("vadp-short");
        let mut repo = small_repo(&t);
        let mut st = IngestStats::default();
        let mut w = repo.writer();
        let cap = 4 * BLOCK;
        let prev = read_disk(
            &mut w,
            "d",
            cap,
            &[0, 1, 2, 3],
            None,
            &fetcher(&|o, l| Ok(pseudo_random(o, l as usize)), cap),
            &Cpu,
            &mut st,
        )
        .unwrap();
        let lazy = |_: &[(u64, u64)], _: &SyncSender<Res<Arrived>>| {};
        let r = read_disk(&mut w, "d", cap, &[2], Some(&prev), &lazy, &Cpu, &mut st);
        w.abandon();
        assert!(r.unwrap_err().contains("never delivered"));
    }

    /// Frames from a proxy are stored as they came, and a frame whose content does not match
    /// its id is refused.
    #[test]
    fn packed_blocks_are_checked_and_stored() {
        let t = TempDir::new("vadp-packed");
        let mut repo = small_repo(&t);
        let mut st = IngestStats::default();
        let cap = 3 * BLOCK;
        let img = pseudo_random(5, cap as usize);
        let src = |todo: &[(u64, u64)], tx: &SyncSender<Res<Arrived>>| {
            for (first, count) in todo {
                let a = (first * BLOCK) as usize;
                let data = &img[a..a + (count * BLOCK) as usize];
                let p = crate::proxyproto::pack_pieces(data, BLOCK as usize).unwrap();
                let _ = tx.send(Ok(Arrived::Packed(*first, p)));
            }
        };
        let mut w = repo.writer();
        let e = read_disk(&mut w, "d", cap, &[0, 1, 2], None, &src, &Cpu, &mut st).unwrap();
        let s = Snapshot {
            vm: "vm".into(),
            run: "20261116-070000".into(),
            time: "2026-11-16T07:00:00Z".into(),
            meta: json!({}),
            files: vec![e.clone()],
        };
        w.commit(&s).unwrap();
        let mut out = Vec::new();
        repo.restore_file(&e, &mut out).unwrap();
        assert_eq!(out, img);
        let liar = |todo: &[(u64, u64)], tx: &SyncSender<Res<Arrived>>| {
            for (first, _) in todo {
                let mut p =
                    crate::proxyproto::pack_pieces(&img[..BLOCK as usize], BLOCK as usize).unwrap();
                p[0].0 = [7; 32];
                let _ = tx.send(Ok(Arrived::Packed(*first, p)));
            }
        };
        let mut w = repo.writer();
        let r = read_disk(&mut w, "d", cap, &[1], Some(&e), &liar, &Cpu, &mut st);
        w.abandon();
        assert!(r.unwrap_err().contains("does not match"));
    }

    #[test]
    fn a_fix_snapshot_on_the_vm_drops_the_cbt_base() {
        let prev = Snapshot {
            vm: "vm".into(),
            run: "20261115-070000".into(),
            time: String::new(),
            meta: json!({}),
            files: vec![],
        };
        let tree = |child: &str| {
            json!({"snapshot": {"rootSnapshotList": [{"name": "user-snap", "snapshot": {"value": "snapshot-1"},
                "childSnapshotList": [{"name": child, "snapshot": {"value": "snapshot-2"}, "childSnapshotList": []}]}]}})
        };
        let kept = tree("airgap-readyfix-20261116-070000");
        assert!(base_unless_fix_snapshot("vm", Some(&prev), &kept).is_none());
        let other = tree("airgap-engine-20261116-070000");
        assert!(base_unless_fix_snapshot("vm", Some(&prev), &other).is_some());
        assert!(base_unless_fix_snapshot("vm", Some(&prev), &json!({})).is_some());
    }

    #[test]
    fn snapshot_tree_and_slots() {
        let info = json!({
            "snapshot": {"rootSnapshotList": [{"name": "user-snap", "snapshot": {"value": "snapshot-1"},
                "childSnapshotList": [{"name": "airgap-engine-20261116-070000", "snapshot": {"value": "snapshot-2"},
                    "state": "poweredOff", "quiesced": true, "childSnapshotList": []}]}]},
            "config": {"hardware": {"device": [
                {"key": 1000, "deviceInfo": {"label": "SCSI controller 0"}, "busNumber": 0},
                {"key": 31000, "deviceInfo": {"label": "NVME controller 1"}, "busNumber": 1}]}}
        });
        let s = snapshots(&info);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].quiesced, None);
        assert_eq!(s[1].quiesced, Some(true));
        assert_eq!(
            s.iter().filter(|s| s.name.starts_with(SNAP_PREFIX)).count(),
            1
        );
        assert_eq!(disk_slot(&info, 1000, 0).as_deref(), Some("scsi0:0"));
        assert_eq!(disk_slot(&info, 31000, 2).as_deref(), Some("nvme1:2"));
        assert_eq!(disk_slot(&info, 5, 0), None);
    }
}
