use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rayon::prelude::*;

use serde::{Deserialize, Serialize};

use super::{
    b2::{Access, Publisher},
    collect,
    commit_point::{self, Object},
    key::{self, StoreKey},
    manifest::{Chunk, Entry, Kind, Manifest, PackRef},
    pack_storage::{PackStore, PackVersion, SubmittedPack},
    progress::Meter,
    staging::{Journal, Owner},
    tuning::{CpuBudget, UploadBudget, UploadMode, UploadSample},
    zfs,
};
use crate::hash::{HashBackend, Id, cpu_hash};
use crate::store::{
    crypto::{Keys, from_hex, random, to_hex},
    pack::PackWriter,
};
use crate::util::{Res, rfc3339, unix_now};
use crate::workstation_progress::Phase;

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Root {
    pub name: String,
    pub dataset: String,
    pub path: PathBuf,
    /// Live paths copied under `path` before each new run's snapshot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<PathBuf>,
    /// Absolute paths, or names that match at any depth.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<PathBuf>,
}

impl Root {
    /// What binds a name to its files, without the choice of live paths copied there.
    pub fn mapping(&self) -> Self {
        Self {
            include: vec![],
            exclude: vec![],
            ..self.clone()
        }
    }

    fn check_collection(&self, roots: &[Root]) -> Res<()> {
        let name = &self.name;
        if self.include.is_empty() && !self.exclude.is_empty() {
            return Err(format!("workstation root {name}: exclude needs include"));
        }
        if let Some(bad) = self.include.iter().find(|path| !plain_absolute(path)) {
            return Err(format!(
                "workstation root {name}: include {} is not a plain absolute path",
                bad.display()
            ));
        }
        if let Some(bad) = self
            .exclude
            .iter()
            .find(|path| !plain_absolute(path) && path.file_name() != Some(path.as_os_str()))
        {
            return Err(format!(
                "workstation root {name}: exclude {} is neither an absolute path nor a name",
                bad.display()
            ));
        }
        for mirror in roots.iter().filter(|root| !root.include.is_empty()) {
            if let Some(path) = self
                .include
                .iter()
                .find(|path| path.starts_with(&mirror.path) || mirror.path.starts_with(path))
            {
                return Err(format!(
                    "workstation root {name}: include {} overlaps the copy kept in {}",
                    path.display(),
                    mirror.path.display()
                ));
            }
        }
        Ok(())
    }
}

fn plain_absolute(path: &Path) -> bool {
    path.is_absolute()
        && !path.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub repository: String,
    pub bucket: String,
    pub prefix: String,
    /// Empty for the one that Backblaze names for the key.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub endpoint: String,
    #[serde(default)]
    pub app_key_file: PathBuf,
    #[serde(default)]
    pub store_key_file: PathBuf,
    #[serde(default = "default_staging")]
    pub staging: PathBuf,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub zfs_incremental: bool,
    pub roots: Vec<Root>,
    pub retention_days: u64,
    #[serde(default = "crate::store::pack::default_pack_target")]
    pub pack_target: u64,
}

fn default_staging() -> PathBuf {
    PathBuf::from("/var/lib/airgap-engine/workstation-staging")
}

impl Config {
    pub fn load(path: &Path) -> Res<Self> {
        let b = fs::read(path).map_err(|e| format!("workstation config: {e}"))?;
        let c: Self = serde_json::from_slice(&b).map_err(|e| format!("workstation config: {e}"))?;
        if c.staging != default_staging() {
            return Err("workstation staging is fixed at its persistent state path".into());
        }
        if c.repository.is_empty()
            || c.roots.is_empty()
            || c.retention_days != 14
            || c.pack_target < (1 << 20)
            || c.roots.iter().any(|r| {
                r.name.is_empty()
                    || r.name.contains('/')
                    || !plain_absolute(&r.path)
                    || r.dataset.is_empty()
            })
            || c.roots
                .iter()
                .map(|r| &r.name)
                .collect::<HashSet<_>>()
                .len()
                != c.roots.len()
            || c.roots.iter().enumerate().any(|(index, root)| {
                c.roots[..index].iter().any(|prior| {
                    root.dataset == prior.dataset
                        && (root.path.starts_with(&prior.path)
                            || prior.path.starts_with(&root.path))
                })
            })
        {
            return Err("invalid workstation configuration".into());
        }
        for root in &c.roots {
            root.check_collection(&c.roots)?;
        }
        Ok(c)
    }

    fn datasets(&self) -> Vec<String> {
        self.roots
            .iter()
            .map(|root| root.dataset.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    fn app_key_path(&self) -> PathBuf {
        key::credential_path(&self.app_key_file, key::APP_CREDENTIAL)
    }

    fn store_key_path(&self) -> PathBuf {
        key::credential_path(&self.store_key_file, key::STORE_CREDENTIAL)
    }

    pub fn store_key(&self) -> Res<StoreKey> {
        StoreKey::load(&self.store_key_path())
    }

    pub fn publisher(&self, access: Access) -> Res<Publisher> {
        let contents = key::read_private(&self.app_key_path(), "B2 application key", 8192)?;
        #[derive(Deserialize)]
        struct Creds {
            key_id: String,
            secret: String,
        }
        let c: Creds = serde_json::from_str(&contents)
            .map_err(|_| "workstation B2 application key must contain key_id and secret strings")?;
        Publisher::new(
            &self.endpoint,
            &self.bucket,
            &self.prefix,
            &c.key_id,
            &c.secret,
            access,
        )
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct Receipt {
    pack: PackRef,
    chunks: Vec<Chunk>,
}

#[derive(Serialize, Deserialize, Clone)]
struct Pending {
    kind: String,
    rel: String,
    staged_name: String,
    size: u64,
    sha256: String,
    chunks: Vec<Chunk>,
}

#[derive(Serialize, Deserialize)]
struct Checkpoint {
    schema: u32,
    plan: Config,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    full_after: Option<String>,
    run: String,
    snapshot: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sources: Option<zfs::Sources>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_sources: Option<zfs::Sources>,
    deadline: String,
    phase: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    receipts: Vec<Receipt>,
    #[serde(default)]
    receipt_bytes: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    verification_bytes: u64,
    owned_names: Vec<String>,
    pending: Option<Pending>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_packs: Vec<Pending>,
    descriptor: Option<Object>,
    manifest: Option<Object>,
    terminal: Option<TerminalIntent>,
}

#[derive(Serialize, Deserialize)]
struct TerminalIntent {
    rel: String,
    staged_name: String,
    size: u64,
    sha256: String,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

pub(super) struct VerificationJournal<'a> {
    stage: &'a Owner,
    checkpoint: &'a mut Checkpoint,
}

impl VerificationJournal<'_> {
    pub(super) fn load(
        &self,
        visit: impl FnMut(commit_point::VerificationBatch) -> Res<()>,
    ) -> Res<()> {
        self.stage.visit_records(
            Journal::Verification,
            self.checkpoint.verification_bytes,
            visit,
        )
    }

    pub(super) fn save(&mut self, batch: &commit_point::VerificationBatch) -> Res<()> {
        let bytes = serde_json::to_vec(batch).map_err(|e| e.to_string())?;
        self.checkpoint.verification_bytes = self.stage.append_record(
            Journal::Verification,
            self.checkpoint.verification_bytes,
            &bytes,
        )?;
        self.checkpoint.save(self.stage)
    }
}

impl Checkpoint {
    fn load(stage: &Owner) -> Res<Option<Self>> {
        let Some(bytes) = stage.checkpoint_bytes()? else {
            return Ok(None);
        };
        let checkpoint: Self =
            serde_json::from_slice(&bytes).map_err(|e| format!("checkpoint: {e}"))?;
        let idle = checkpoint.pending_packs.is_empty();
        let queued = !idle
            && checkpoint.pending.is_none()
            && checkpoint.pending_packs.len() <= MAX_UPLOAD_JOBS
            && checkpoint.pending_packs.iter().all(|p| p.kind == "pack");
        // Schema 5 prevents an older writer silently resuming an independent run as incremental.
        let supported = match (checkpoint.schema, &checkpoint.full_after) {
            (2, None) => checkpoint.receipt_bytes == 0 && idle,
            (3, None) => checkpoint.receipts.is_empty() && idle,
            (4, None) => checkpoint.receipts.is_empty() && queued,
            (5, Some(prev)) => {
                checkpoint.receipts.is_empty()
                    && (idle || queued)
                    && valid_run(prev)
                    && valid_run(&checkpoint.run)
                    && prev < &checkpoint.run
            }
            _ => false,
        };
        if !supported || (checkpoint.verification_bytes != 0 && checkpoint.manifest.is_none()) {
            return Err("unsupported receipt checkpoint".into());
        }
        Ok(Some(checkpoint))
    }

    fn save(&self, stage: &Owner) -> Res<()> {
        stage.checkpoint(&serde_json::to_vec(self).map_err(|e| e.to_string())?)
    }

    fn migrate_receipts(&mut self, stage: &Owner) -> Res<()> {
        if self.schema == 2 {
            for receipt in std::mem::take(&mut self.receipts) {
                self.record_receipt(stage, &receipt)?;
            }
            self.schema = 3;
            self.save(stage)?;
        }
        Ok(())
    }

    fn record_receipt(&mut self, stage: &Owner, receipt: &Receipt) -> Res<()> {
        let bytes = serde_json::to_vec(receipt).map_err(|e| e.to_string())?;
        self.receipt_bytes = stage.append_record(Journal::Receipts, self.receipt_bytes, &bytes)?;
        Ok(())
    }

    fn queue_pack(&mut self, stage: &Owner, pack: Pending) -> Res<()> {
        self.pending_packs.push(pack);
        if self.full_after.is_none() {
            self.schema = 4;
        }
        self.save(stage)
    }

    fn acknowledge_pack(&mut self, stage: &Owner, receipt: &Receipt) -> Res<()> {
        let rel = format!("packs/{}.pack", receipt.pack.name);
        let index = self
            .pending_packs
            .iter()
            .position(|pending| {
                pending.rel == rel
                    && pending.size == receipt.pack.size
                    && pending.sha256 == receipt.pack.sha256
            })
            .ok_or("pack receipt has no matching queued object")?;
        let pending = self.pending_packs.remove(index);
        self.record_receipt(stage, receipt)?;
        if self.pending_packs.is_empty() && self.full_after.is_none() {
            self.schema = 3;
        }
        self.save(stage)?;
        self.remove_staged(stage, &pending.staged_name)
    }

    fn visit_receipts(&self, stage: &Owner, mut visit: impl FnMut(Receipt)) -> Res<()> {
        stage.visit_records(Journal::Receipts, self.receipt_bytes, |receipt| {
            visit(receipt);
            Ok(())
        })
    }

    fn remove_staged(&mut self, stage: &Owner, name: &str) -> Res<()> {
        stage.remove(name)?;
        self.owned_names.retain(|owned| owned != name);
        Ok(())
    }

    fn cleanup(&self, stage: &Owner) -> Res<()> {
        stage.sweep_recorded(&self.owned_names, &[])?;
        stage.remove_journal(Journal::Verification)?;
        stage.remove_journal(Journal::Receipts)?;
        stage.remove("checkpoint")
    }
}

pub(super) fn valid_run(run: &str) -> bool {
    run.rsplit_once('-').is_some_and(|(stamp, suffix)| {
        crate::util::valid_stamp(stamp)
            && suffix.len() == 8
            && suffix.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

/// A normal invocation resumes the saved mode. A requested baseline cannot take over another run.
pub(super) fn check_request(stage: &Owner, after: Option<&str>) -> Res<()> {
    if let Some(run) = after {
        if !valid_run(run) {
            return Err("--full-after requires a workstation run ID".into());
        }
        if let Some(cp) = Checkpoint::load(stage)?
            && cp.full_after.as_deref() != Some(run)
        {
            return Err(
                "finish the existing workstation checkpoint before starting a full backup".into(),
            );
        }
    }
    Ok(())
}

pub fn planned_config(stage: &Owner, current: &Config) -> Res<Config> {
    Ok(Checkpoint::load(stage)?.map_or_else(|| current.clone(), |cp| cp.plan))
}

pub fn retire_expired(zfs: &zfs::Owner, stage: &Owner) -> Res<bool> {
    let Some(cp) = Checkpoint::load(stage)? else {
        return Ok(false);
    };
    if cp.phase == "done"
        || unix_now()
            < crate::offsite::parse_rfc3339(&cp.deadline).ok_or("invalid planned deadline")?
    {
        return Ok(false);
    }
    finish_snapshots(zfs, &cp.plan, &cp)?;
    cp.cleanup(stage)?;
    Ok(true)
}

pub fn finish_done(zfs: &zfs::Owner, stage: &Owner) -> Res<Option<String>> {
    let Some(cp) = Checkpoint::load(stage)? else {
        return Ok(None);
    };
    if cp.phase != "done" {
        return Ok(None);
    }
    finish_snapshots(zfs, &cp.plan, &cp)?;
    cp.cleanup(stage)?;
    Ok(Some(cp.run))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Descriptor {
    schema: u32,
    repository: String,
    key_check: String,
}

const KEY_CHECK: &[u8] = b"airgap-store key check";

/// Cleanup can check the descriptor's shape and identity without the store key.
/// The workstation also authenticates the sealed value before using the store.
pub(crate) fn descriptor_check(data: &[u8], repo: &str) -> Res<Vec<u8>> {
    use crate::store::crypto::{NONCE, TAG};
    let d: Descriptor = serde_json::from_slice(data).map_err(|e| e.to_string())?;
    if d.schema != 1 || d.repository != repo {
        return Err("wrong workstation store key or repository".into());
    }
    from_hex(&d.key_check)
        .filter(|b| b.len() == NONCE + TAG + KEY_CHECK.len())
        .ok_or_else(|| "bad repository key check".into())
}

pub(super) fn check_descriptor(data: &[u8], keys: &Keys, repo: &str) -> Res<()> {
    if keys.open(&descriptor_check(data, repo)?, repo.as_bytes())? != KEY_CHECK {
        return Err("wrong workstation store key or repository".into());
    }
    Ok(())
}

fn descriptor(
    publisher: &Publisher,
    stage: &Owner,
    keys: &Keys,
    repo: &str,
    until: &str,
    cp: &mut Checkpoint,
) -> Res<super::b2::Verified> {
    let rel = "repository.json";
    if let Some(version) = publisher.list_versions(rel)?.first() {
        let data = publisher.read(rel, version)?;
        check_descriptor(&data, keys, repo)?;
        let digest = to_hex(ring::digest::digest(&ring::digest::SHA256, &data).as_ref());
        let v = publisher.verify(rel, version, data.len() as u64, &digest, until)?;
        cp.descriptor = Some((&v).into());
        cp.save(stage)?;
        return Ok(v);
    }
    let d = Descriptor {
        schema: 1,
        repository: repo.to_string(),
        key_check: to_hex(&keys.seal(KEY_CHECK, repo.as_bytes())),
    };
    let bytes = serde_json::to_vec(&d).map_err(|e| e.to_string())?;
    let v = upload_bytes(publisher, stage, cp, "descriptor", rel, &bytes, until)?;
    cp.descriptor = Some((&v).into());
    cp.save(stage)?;
    Ok(v)
}

fn upload_bytes(
    publisher: &Publisher,
    stage: &Owner,
    cp: &mut Checkpoint,
    kind: &str,
    rel: &str,
    bytes: &[u8],
    until: &str,
) -> Res<super::b2::Verified> {
    upload_object(publisher, stage, cp, kind, rel, until, |file| {
        file.write_all(bytes).map_err(|e| e.to_string())
    })
}

fn upload_object(
    publisher: &Publisher,
    stage: &Owner,
    cp: &mut Checkpoint,
    kind: &str,
    rel: &str,
    until: &str,
    write: impl FnOnce(&mut File) -> Res<()>,
) -> Res<super::b2::Verified> {
    let name = stage.reserve(kind);
    cp.owned_names.push(name.clone());
    cp.save(stage)?;
    let mut f = stage.create_named(&name)?;
    write(&mut f)?;
    f.sync_all().map_err(|e| e.to_string())?;
    drop(f);
    let sealed = stage.seal(name)?;
    let (size, digest) = sealed.sha256()?;
    cp.pending = Some(Pending {
        kind: kind.to_string(),
        rel: rel.to_string(),
        staged_name: sealed.name().to_string(),
        size,
        sha256: digest.clone(),
        chunks: vec![],
    });
    cp.save(stage)?;
    let v = publisher
        .reconcile(rel, size, &digest, until)?
        .map(Ok)
        .unwrap_or_else(|| publisher.put(rel, &sealed, until))?;
    if kind == "manifest" {
        cp.manifest = Some((&v).into());
    }
    cp.pending = None;
    cp.save(stage)?;
    cp.remove_staged(stage, sealed.name())?;
    Ok(v)
}

fn recover_pending(
    publisher: &Publisher,
    stage: &Owner,
    cp: &mut Checkpoint,
    until: &str,
) -> Res<()> {
    let Some(p) = cp.pending.clone() else {
        return Ok(());
    };
    let pack_until = if p.kind == "pack" {
        pack_deadline(until)?
    } else {
        until.to_string()
    };
    let found = publisher.reconcile(&p.rel, p.size, &p.sha256, &pack_until)?;
    let v = if let Some(v) = found {
        v
    } else {
        let sealed = match stage.lookup(&p.staged_name)? {
            Some(s) => s,
            None => {
                cp.pending = None;
                cp.save(stage)?;
                return Ok(());
            }
        };
        let (size, digest) = sealed.sha256()?;
        if size != p.size || digest != p.sha256 {
            return Err("in-flight staging digest mismatch".into());
        }
        publisher.put(&p.rel, &sealed, &pack_until)?
    };
    match p.kind.as_str() {
        "pack" => cp.record_receipt(
            stage,
            &Receipt {
                pack: v.pack_ref(
                    p.rel
                        .trim_start_matches("packs/")
                        .trim_end_matches(".pack")
                        .to_string(),
                ),
                chunks: p.chunks,
            },
        )?,
        "manifest" => cp.manifest = Some((&v).into()),
        "descriptor" => cp.descriptor = Some((&v).into()),
        "start" => {}
        _ => return Err("unknown in-flight object".into()),
    }
    cp.pending = None;
    cp.save(stage)?;
    cp.remove_staged(stage, &p.staged_name)?;
    Ok(())
}

struct Ingest<'a> {
    cfg: &'a Config,
    storage: &'a dyn PackStore,
    stage: &'a Owner,
    keys: &'a Keys,
    cp: &'a mut Checkpoint,
    known: HashMap<Id, Chunk>,
    packs: BTreeMap<String, PackRef>,
    pack_receipts: usize,
    reuse: zfs::Reuse,
    pipeline: Pipeline<'a>,
    open: Option<(PackWriter, String, Vec<Chunk>)>,
}

const VERIFY_JOBS: usize = 2;

enum PackJob {
    Send(Pending),
    Verify(Pending, SubmittedPack),
}

enum PackEvent {
    Sent(Pending, SubmittedPack, Duration),
    Verified(Receipt, Duration),
    Failed(String),
}

#[derive(Default)]
struct StageTiming {
    packs: u64,
    bytes: u64,
    duration: Duration,
}

impl StageTiming {
    fn record(&mut self, bytes: u64, duration: Duration) {
        self.packs += 1;
        self.bytes += bytes;
        self.duration += duration;
    }
}

struct Pipeline<'a> {
    dispatch: &'a dyn Fn(PackJob, Sender<PackEvent>),
    tx: Sender<PackEvent>,
    rx: Receiver<PackEvent>,
    sending: usize,
    verifying: usize,
    sent: VecDeque<(Pending, SubmittedPack)>,
    budget: UploadBudget,
    sample: Option<(UploadSample, usize, u64)>,
    upload_timing: StageTiming,
    verify_timing: StageTiming,
}

impl<'a> Pipeline<'a> {
    fn new(dispatch: &'a dyn Fn(PackJob, Sender<PackEvent>), budget: UploadBudget) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            dispatch,
            tx,
            rx,
            sending: 0,
            verifying: 0,
            sent: VecDeque::new(),
            budget,
            sample: None,
            upload_timing: StageTiming::default(),
            verify_timing: StageTiming::default(),
        }
    }

    fn submit(&mut self, pending: Pending, retries: u64) {
        if self.sample.is_none() {
            self.sample = self
                .budget
                .start(retries)
                .map(|sample| (sample, self.budget.current(), 0));
        }
        self.sending += 1;
        (self.dispatch)(PackJob::Send(pending), self.tx.clone());
    }

    fn verify_next(&mut self) {
        while self.verifying < VERIFY_JOBS {
            let Some((pending, uploaded)) = self.sent.pop_front() else {
                break;
            };
            self.verifying += 1;
            (self.dispatch)(PackJob::Verify(pending, uploaded), self.tx.clone());
        }
    }

    fn observe_receipt(&mut self, bytes: u64, retries: u64) -> Option<&'static str> {
        let (_, remaining, total) = self.sample.as_mut()?;
        *total += bytes;
        *remaining -= 1;
        if *remaining > 0 {
            return None;
        }
        let (sample, _, total) = self.sample.take()?;
        self.budget.finish(sample, total, retries)
    }
}

fn do_pack_job(
    job: PackJob,
    stage: &Owner,
    storage: &dyn PackStore,
    until: &str,
) -> Res<PackEvent> {
    let start = Instant::now();
    match job {
        PackJob::Send(pending) => {
            let sealed = stage
                .lookup(&pending.staged_name)?
                .ok_or("queued pack staging is absent")?;
            let upload = storage.send_pack(&pending.rel, &sealed, until)?;
            Ok(PackEvent::Sent(pending, upload, start.elapsed()))
        }
        PackJob::Verify(pending, upload) => {
            let verified = storage.verify_pack(&pending.rel, upload, until)?;
            Ok(PackEvent::Verified(
                pack_receipt(&pending, verified)?,
                start.elapsed(),
            ))
        }
    }
}

fn pack_receipt(pending: &Pending, verified: PackVersion) -> Res<Receipt> {
    let name = pending
        .rel
        .strip_prefix("packs/")
        .and_then(|s| s.strip_suffix(".pack"))
        .ok_or("queued pack path is invalid")?;
    Ok(Receipt {
        pack: PackRef {
            name: name.to_string(),
            version: verified.version,
            size: verified.size,
            sha256: verified.sha256,
        },
        chunks: pending.chunks.clone(),
    })
}

pub(super) fn progress(run: &str, message: std::fmt::Arguments<'_>) {
    let _ = writeln!(
        std::io::stderr().lock(),
        "workstation backup {run}: {message}"
    );
}

impl Ingest<'_> {
    fn chunk(&mut self, data: &[u8], id: Id) -> Res<Chunk> {
        self.poll_receipts()?;
        if let Some(c) = self.known.get(&id) {
            return Ok(c.clone());
        }
        if self.open.is_none() {
            let name = to_hex(&random::<16>());
            let staged = self.stage.reserve("pack");
            self.cp.owned_names.push(staged.clone());
            self.cp.save(self.stage)?;
            let f = self.stage.create_named(&staged)?;
            self.open = Some((PackWriter::on_file(name, f)?, staged, Vec::new()));
        }
        let (writer, _, chunks) = self.open.as_mut().ok_or("open pack")?;
        let sealed = self
            .keys
            .seal_compressed(data, &id, crate::store::ZSTD_LEVEL)?;
        writer.append(id, data.len() as u32, &sealed)?;
        let entry = writer.last_entry().ok_or("missing pack entry")?;
        let c = Chunk {
            id,
            len: entry.plain_len,
            pack: writer.name().to_string(),
            offset: entry.offset,
            sealed_len: entry.sealed_len,
        };
        chunks.push(c.clone());
        self.known.insert(id, c.clone());
        if writer.full(self.cfg.pack_target) {
            self.flush()?;
        }
        Ok(c)
    }

    fn flush(&mut self) -> Res<()> {
        let Some((writer, staged, chunks)) = self.open.take() else {
            return Ok(());
        };
        let (name, f, _, size) = writer.seal(self.keys)?;
        drop(f);
        let sealed = self.stage.seal(staged)?;
        let (_, sha256) = sealed.sha256()?;
        self.poll_receipts()?;
        while self.cp.pending_packs.len() == MAX_UPLOAD_JOBS
            || self.pipeline.sending >= self.pipeline.budget.current()
        {
            self.wait_for_pack_event()?;
        }
        let pending = Pending {
            kind: "pack".into(),
            rel: format!("packs/{name}.pack"),
            staged_name: sealed.name().to_string(),
            size,
            sha256,
            chunks,
        };
        self.cp.queue_pack(self.stage, pending.clone())?;
        self.pipeline.submit(pending, self.storage.retry_events());
        Ok(())
    }

    fn poll_receipts(&mut self) -> Res<()> {
        while let Ok(event) = self.pipeline.rx.try_recv() {
            self.accept_pack_event(event)?;
        }
        Ok(())
    }

    fn wait_for_pack_event(&mut self) -> Res<()> {
        let event = self.pipeline.rx.recv().map_err(|e| e.to_string())?;
        self.accept_pack_event(event)
    }

    fn drain(&mut self) -> Res<()> {
        self.flush()?;
        while !self.cp.pending_packs.is_empty() {
            self.wait_for_pack_event()?;
        }
        Ok(())
    }

    fn accept_pack_event(&mut self, event: PackEvent) -> Res<()> {
        match event {
            PackEvent::Sent(pending, uploaded, duration) => {
                self.pipeline.upload_timing.record(pending.size, duration);
                self.pipeline.sending -= 1;
                self.pipeline.sent.push_back((pending, uploaded));
                self.pipeline.verify_next();
            }
            PackEvent::Verified(receipt, duration) => {
                let bytes = receipt.pack.size;
                self.pipeline.verify_timing.record(bytes, duration);
                self.pipeline.verifying -= 1;
                self.cp.acknowledge_pack(self.stage, &receipt)?;
                if let Some(reason) = self
                    .pipeline
                    .observe_receipt(bytes, self.storage.retry_events())
                {
                    progress(
                        &self.cp.run,
                        format_args!(
                            "upload workers={} ({reason})",
                            self.pipeline.budget.current()
                        ),
                    );
                }
                self.packs.insert(receipt.pack.name.clone(), receipt.pack);
                self.pack_receipts += 1;
                if self.pack_receipts == 1 || self.pack_receipts.is_multiple_of(16) {
                    let upload = std::mem::take(&mut self.pipeline.upload_timing);
                    let verify = std::mem::take(&mut self.pipeline.verify_timing);
                    progress(
                        &self.cp.run,
                        format_args!(
                            "pack receipts saved={} upload_count={} upload_bytes={} upload_ms={} verify_count={} verify_bytes={} verify_ms={} sending={} verifying={} awaiting_verification={}",
                            self.pack_receipts,
                            upload.packs,
                            upload.bytes,
                            upload.duration.as_millis(),
                            verify.packs,
                            verify.bytes,
                            verify.duration.as_millis(),
                            self.pipeline.sending,
                            self.pipeline.verifying,
                            self.pipeline.sent.len(),
                        ),
                    );
                }
                self.pipeline.verify_next();
            }
            PackEvent::Failed(error) => return Err(error),
        }
        Ok(())
    }
}

pub(super) const MAX_UPLOAD_JOBS: usize = 4;

fn recover_queued(
    publisher: &Publisher,
    stage: &Owner,
    cp: &mut Checkpoint,
    jobs: usize,
) -> Res<()> {
    if cp.pending_packs.is_empty() {
        return Ok(());
    }
    let until = pack_deadline(&cp.deadline)?;
    let upload = |p: &Pending| -> Res<Receipt> {
        let verified = publisher.reconcile(&p.rel, p.size, &p.sha256, &until)?;
        let verified = match verified {
            Some(verified) => verified,
            None => {
                let sealed = stage
                    .lookup(&p.staged_name)?
                    .ok_or("queued pack staging is absent")?;
                if sealed.sha256()? != (p.size, p.sha256.clone()) {
                    return Err("queued pack staging digest mismatch".into());
                }
                publisher.put(&p.rel, &sealed, &until)?
            }
        };
        pack_receipt(p, verified.into())
    };
    while !cp.pending_packs.is_empty() {
        let count = cp.pending_packs.len().min(jobs);
        let batch = &cp.pending_packs[..count];
        let results: Vec<_> = if count == 1 {
            batch.iter().map(upload).collect()
        } else {
            std::thread::scope(|scope| {
                let workers: Vec<_> = batch.iter().map(|p| scope.spawn(|| upload(p))).collect();
                workers
                    .into_iter()
                    .map(|worker| {
                        worker
                            .join()
                            .unwrap_or_else(|_| Err("pack upload worker panicked".into()))
                    })
                    .collect()
            })
        };
        for result in results {
            let receipt = result?;
            cp.acknowledge_pack(stage, &receipt)?;
        }
    }
    Ok(())
}

pub(crate) const PACK_GRACE_SECS: u64 = 7 * 86_400;

pub(super) fn pack_deadline(point: &str) -> Res<String> {
    let time = crate::offsite::parse_rfc3339(point).ok_or("invalid point deadline")?;
    Ok(rfc3339(
        time.checked_add(PACK_GRACE_SECS)
            .ok_or("pack deadline overflow")?,
    ))
}

#[derive(Debug)]
pub(super) struct Protected {
    pub(super) name: &'static str,
    pub(super) path: PathBuf,
    pub(super) dev: u64,
    pub(super) ino: u64,
}

pub(super) fn protected_sources(cfg: &Config) -> Res<Vec<Protected>> {
    let paths = [
        ("store key", cfg.store_key_path()),
        ("B2 key", cfg.app_key_path()),
        ("engine config", PathBuf::from("/etc/airgap-engine")),
        ("engine staging", cfg.staging.clone()),
    ];
    let mut protected = Vec::new();
    for (name, path) in paths {
        if path.as_os_str().is_empty() {
            continue;
        }
        match fs::metadata(&path) {
            Ok(m) => protected.push(Protected {
                name,
                path,
                dev: m.dev(),
                ino: m.ino(),
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && cfg!(test) => {}
            Err(e) => return Err(format!("protected {name}: {e}")),
        }
    }
    for root in &cfg.roots {
        for item in &protected {
            if item.path.starts_with(&root.path) {
                return Err(format!(
                    "source {} contains managed {}",
                    root.name, item.name
                ));
            }
        }
    }
    Ok(protected)
}

fn at(parent: &File, name: &std::ffi::OsStr, flags: i32) -> std::io::Result<File> {
    let c = CString::new(name.as_bytes())?;
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            c.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub(super) fn children(dir: &File) -> Res<Vec<OsString>> {
    let fd = unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let stream = unsafe { libc::fdopendir(fd) };
    if stream.is_null() {
        unsafe { libc::close(fd) };
        return Err(std::io::Error::last_os_error().to_string());
    }
    unsafe { libc::rewinddir(stream) };
    let mut names = Vec::new();
    loop {
        unsafe { *libc::__errno_location() = 0 };
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            if unsafe { *libc::__errno_location() } != 0 {
                let e = std::io::Error::last_os_error().to_string();
                unsafe { libc::closedir(stream) };
                return Err(e);
            }
            break;
        }
        let bytes = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if bytes != b"." && bytes != b".." {
            names.push(OsString::from_vec(bytes.to_vec()));
        }
    }
    unsafe { libc::closedir(stream) };
    names.sort();
    Ok(names)
}

pub(super) fn link_target(parent: &File, name: &std::ffi::OsStr) -> Res<Vec<u8>> {
    let c = CString::new(name.as_bytes()).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 4096];
    let n = unsafe {
        libc::readlinkat(
            parent.as_raw_fd(),
            c.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if n < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    if n as usize == buf.len() {
        return Err("source symlink target exceeds 4096 bytes".into());
    }
    buf.truncate(n as usize);
    Ok(buf)
}

pub(super) enum SourceKind {
    Directory,
    Symlink,
    File,
    Hardlink(Vec<u8>),
}

pub(super) struct SourceEntry {
    pub(super) directory: Arc<File>,
    pub(super) name: Option<OsString>,
    pub(super) metadata: libc::stat,
    pub(super) path: Vec<u8>,
    pub(super) kind: SourceKind,
}

impl SourceEntry {
    pub(super) fn child(&self) -> Option<(&File, &OsStr)> {
        self.name
            .as_deref()
            .map(|name| (self.directory.as_ref(), name))
    }

    fn size(&self) -> u64 {
        self.metadata.st_size as u64
    }

    pub(super) fn open(&self, flags: i32) -> Res<File> {
        let file = match self.child() {
            Some((directory, name)) => at(directory, name, flags).map_err(|e| e.to_string())?,
            None => self.directory.try_clone().map_err(|e| e.to_string())?,
        };
        let actual = file.metadata().map_err(|e| e.to_string())?;
        if (actual.dev(), actual.ino()) != (self.metadata.st_dev, self.metadata.st_ino) {
            return Err("source changed during scan".into());
        }
        Ok(file)
    }
}

pub(super) fn source_stat(directory: &File, name: Option<&OsStr>) -> std::io::Result<libc::stat> {
    let mut metadata = std::mem::MaybeUninit::uninit();
    let fd = directory.as_raw_fd();
    let status = match name {
        Some(name) => {
            let name = CString::new(name.as_bytes())?;
            unsafe {
                libc::fstatat(
                    fd,
                    name.as_ptr(),
                    metadata.as_mut_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            }
        }
        None => unsafe { libc::fstat(fd, metadata.as_mut_ptr()) },
    };
    if status != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { metadata.assume_init() })
}

/// The inventory and ingest use the same snapshot traversal, exclusions, and hardlink order.
fn walk_source(
    root: &Root,
    source: &File,
    protected: &[Protected],
    mut use_entry: impl FnMut(SourceEntry) -> Res<()>,
) -> Res<usize> {
    struct Walk<'a> {
        root: &'a Root,
        protected: &'a [Protected],
        skipped_sockets: usize,
        links: HashMap<(u64, u64), Vec<u8>>,
    }

    fn visit(
        walk: &mut Walk<'_>,
        directory: Arc<File>,
        name: Option<OsString>,
        path: Vec<u8>,
        use_entry: &mut impl FnMut(SourceEntry) -> Res<()>,
    ) -> Res<()> {
        let m = source_stat(&directory, name.as_deref())
            .map_err(|e| format!("source {}: {e}", walk.root.name))?;
        let identity = (m.st_dev, m.st_ino);
        if let Some(item) = walk.protected.iter().find(|p| (p.dev, p.ino) == identity) {
            return Err(format!(
                "source {} contains managed {}",
                walk.root.name, item.name
            ));
        }
        let ty = m.st_mode & libc::S_IFMT;
        if ty == libc::S_IFSOCK {
            // The owning process recreates its endpoint after a restore.
            walk.skipped_sockets += 1;
            return Ok(());
        }
        if ty == libc::S_IFDIR {
            let entry = SourceEntry {
                directory,
                name,
                metadata: m,
                path: path.clone(),
                kind: SourceKind::Directory,
            };
            let directory =
                Arc::new(entry.open(libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOATIME)?);
            use_entry(entry)?;
            for child in children(&directory)? {
                let mut child_path = path.clone();
                if !child_path.is_empty() {
                    child_path.push(b'/');
                }
                child_path.extend_from_slice(child.as_bytes());
                visit(
                    walk,
                    Arc::clone(&directory),
                    Some(child),
                    child_path,
                    use_entry,
                )?;
            }
            return Ok(());
        }
        let kind = if ty == libc::S_IFLNK {
            SourceKind::Symlink
        } else if ty == libc::S_IFREG {
            if m.st_nlink > 1 {
                match walk.links.entry(identity) {
                    std::collections::hash_map::Entry::Occupied(first) => {
                        SourceKind::Hardlink(first.get().clone())
                    }
                    std::collections::hash_map::Entry::Vacant(first) => {
                        first.insert(path.clone());
                        SourceKind::File
                    }
                }
            } else {
                SourceKind::File
            }
        } else {
            return Err(format!(
                "unsupported source entry {} in {}",
                String::from_utf8_lossy(&path),
                walk.root.name
            ));
        };
        use_entry(SourceEntry {
            directory,
            name,
            metadata: m,
            path,
            kind,
        })
    }

    let mut walk = Walk {
        root,
        protected,
        skipped_sockets: 0,
        links: HashMap::new(),
    };
    let root_node = Arc::new(source.try_clone().map_err(|e| e.to_string())?);
    visit(&mut walk, root_node, None, Vec::new(), &mut use_entry)?;
    Ok(walk.skipped_sockets)
}

fn count_source(root: &Root, source: &File, protected: &[Protected], meter: &mut Meter) -> Res<()> {
    walk_source(root, source, protected, |entry| {
        if matches!(entry.kind, SourceKind::File) {
            meter.total_bytes = meter
                .total_bytes
                .checked_add(entry.size())
                .ok_or("snapshot logical byte total overflow")?;
        }
        meter.total_entries += 1;
        meter.report(Phase::Counting);
        Ok(())
    })?;
    Ok(())
}

const MIN_CHUNK: usize = 256 << 10;
const PREPARE_BATCH: usize = 32;
const PREPARE_WORKERS: usize = 12;
const LARGE_BATCH: usize = 8;

pub(super) struct Preparation {
    pub(super) full_after: Option<String>,
    /// The directory that included live paths start from.
    pub(super) live: PathBuf,
    pub(super) workers: rayon::ThreadPool,
    gpu: Option<Box<dyn HashBackend>>,
    cpu_budget: Mutex<CpuBudget>,
    upload_mode: UploadMode,
}

impl Preparation {
    pub(super) fn new(jobs: Option<&str>, backend: &str, adapter: Option<&str>) -> Res<Self> {
        let threads = match jobs {
            Some(value) => value
                .parse::<usize>()
                .ok()
                .filter(|count| (1..=PREPARE_WORKERS).contains(count))
                .ok_or("tree-backup --jobs must be between 1 and 12")?,
            None => std::thread::available_parallelism()
                .map_or(1, |count| count.get().min(PREPARE_WORKERS)),
        };
        let workers = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|index| format!("airgap-prep-{index}"))
            .build()
            .map_err(|e| format!("workstation preparation workers: {e}"))?;
        let gpu = match backend {
            "cpu" => None,
            "gpu" => {
                let (gpu, measurements) =
                    workers.install(|| crate::hashsel::worker_backend("gpu", adapter, true))?;
                eprintln!("workstation GPU {} {measurements}", gpu.name());
                Some(gpu)
            }
            _ => return Err("tree-backup --backend must be cpu or gpu".into()),
        };
        eprintln!("workstation preparation using {threads} CPU threads");
        Ok(Self {
            workers,
            gpu,
            cpu_budget: Mutex::new(CpuBudget::new(threads)),
            upload_mode: UploadMode::Auto,
            full_after: None,
            live: PathBuf::from("/"),
        })
    }

    pub(super) fn set_upload_jobs(&mut self, value: &str) -> Res<()> {
        self.upload_mode = if value == "auto" {
            UploadMode::Auto
        } else {
            UploadMode::Fixed(
                value
                    .parse::<usize>()
                    .ok()
                    .filter(|count| (1..=MAX_UPLOAD_JOBS).contains(count))
                    .ok_or("tree-backup --upload-jobs must be auto or between 1 and 4")?,
            )
        };
        Ok(())
    }

    fn cpu_jobs(&self) -> usize {
        self.cpu_budget
            .lock()
            .expect("CPU budget is only polled by the writer")
            .current()
    }

    fn hash_large(&self, batch: &[Vec<u8>], file_hash: &mut blake3::Hasher) -> Res<Vec<Id>> {
        let refs: Vec<_> = batch.iter().map(Vec::as_slice).collect();
        let jobs = self.cpu_jobs();
        if jobs == 1 && self.gpu.is_none() {
            return Ok(refs
                .iter()
                .map(|data| {
                    file_hash.update(data);
                    cpu_hash(data)
                })
                .collect());
        }
        let min_len = if jobs == self.workers.current_num_threads() {
            1
        } else {
            refs.len().div_ceil(jobs.saturating_sub(1).max(1))
        };
        let ((), hashes) = self.workers.install(|| {
            rayon::join(
                || {
                    for data in &refs {
                        file_hash.update(data);
                    }
                },
                || {
                    let Some(gpu) = &self.gpu else {
                        return Ok(refs
                            .par_iter()
                            .with_min_len(min_len)
                            .map(|data| cpu_hash(data))
                            .collect());
                    };
                    let hashes = gpu.hash_batch(&refs)?;
                    let sample = usize::from(random::<1>()[0]) % refs.len();
                    crate::remote::sample_check(&refs, &hashes, &[sample])?;
                    Ok(hashes)
                },
            )
        });
        hashes
    }
}

pub(super) fn entry_metadata(root: &Root, entry: &SourceEntry) -> Res<Entry> {
    let m = &entry.metadata;
    Ok(Entry {
        dataset: root.name.clone(),
        path: entry.path.clone(),
        uid: m.st_uid,
        gid: m.st_gid,
        mode: m.st_mode,
        atime_sec: m.st_atime,
        atime_nsec: m.st_atime_nsec,
        mtime_sec: m.st_mtime,
        mtime_nsec: m.st_mtime_nsec,
        xattrs: super::xattrs::read(&entry.directory, entry.child())?,
        kind: Kind::Directory,
    })
}

enum PreparedEntry {
    Metadata(Entry),
    SmallFile {
        entry: Entry,
        data: Vec<u8>,
        hash: Id,
    },
}

fn prepare_entry(root: &Root, source: SourceEntry) -> Res<PreparedEntry> {
    let mut entry = entry_metadata(root, &source)?;
    entry.kind = match source.kind {
        SourceKind::Directory => Kind::Directory,
        SourceKind::Symlink => {
            let (parent, name) = source.child().ok_or("source root is a symlink")?;
            Kind::Symlink {
                target: link_target(parent, name)?,
            }
        }
        SourceKind::Hardlink(first) => Kind::Hardlink { first },
        SourceKind::File => {
            // FastCDC emits one chunk for a nonempty file no larger than its minimum.
            let size = source.size();
            debug_assert!(size <= MIN_CHUNK as u64);
            let mut data = Vec::with_capacity(size as usize + 1);
            source
                .open(libc::O_RDONLY | libc::O_NOATIME)?
                .take(size + 1)
                .read_to_end(&mut data)
                .map_err(|e| e.to_string())?;
            if data.len() as u64 != size {
                return Err("source size changed during scan".into());
            }
            let hash = cpu_hash(&data);
            return Ok(PreparedEntry::SmallFile { entry, data, hash });
        }
    };
    Ok(PreparedEntry::Metadata(entry))
}

fn scan_large(
    root: &Root,
    source: SourceEntry,
    preparation: &Preparation,
    ingest: &mut Ingest<'_>,
    meter: &mut Meter,
) -> Res<Entry> {
    let mut entry = entry_metadata(root, &source)?;
    let file = source.open(libc::O_RDONLY | libc::O_NOATIME)?;
    let mut cdc = fastcdc::v2020::StreamCDC::new(file, MIN_CHUNK, 1 << 20, 4 << 20);
    let mut hash = blake3::Hasher::new();
    let mut chunks = Vec::new();
    let mut size = 0u64;
    let mut ingest_batch = |batch: Vec<Vec<u8>>| -> Res<()> {
        let hashes = preparation.hash_large(&batch, &mut hash)?;
        for (data, id) in batch.into_iter().zip(hashes) {
            chunks.push(ingest.chunk(&data, id)?);
            size += data.len() as u64;
            meter.done_bytes += data.len() as u64;
            meter.report(Phase::Processing);
        }
        Ok(())
    };
    let next_batch = move || {
        cdc.by_ref()
            .take(LARGE_BATCH)
            .map(|chunk| chunk.map(|chunk| chunk.data).map_err(|e| e.to_string()))
            .collect::<Res<Vec<_>>>()
    };
    if source.size() <= (LARGE_BATCH * MIN_CHUNK) as u64 || preparation.cpu_jobs() == 1 {
        let mut next_batch = next_batch;
        loop {
            let batch = next_batch()?;
            if batch.is_empty() {
                break;
            }
            ingest_batch(batch)?;
        }
    } else {
        // Read one batch ahead while the writer hashes and seals the current one.
        std::thread::scope(|scope| {
            let (send, receive) = std::sync::mpsc::sync_channel(1);
            let reader = scope.spawn(move || {
                let mut next_batch = next_batch;
                loop {
                    let batch = next_batch()?;
                    if batch.is_empty() || std::sync::mpsc::SyncSender::send(&send, batch).is_err()
                    {
                        return Ok(());
                    }
                }
            });
            let result = receive.into_iter().try_for_each(ingest_batch);
            let reading: Res<()> = reader.join().map_err(|_| "source reader panicked")?;
            result.and(reading)
        })?;
    }
    if size != source.size() {
        return Err("source size changed during scan".into());
    }
    entry.kind = Kind::File {
        size,
        hash: *hash.finalize().as_bytes(),
        chunks,
    };
    Ok(entry)
}

struct SourceScan<'a, 'store> {
    root: &'a Root,
    preparation: &'a Preparation,
    ingest: &'a mut Ingest<'store>,
    entries: &'a mut Vec<Entry>,
    meter: &'a mut Meter,
    batch: Vec<SourceEntry>,
}

impl SourceScan<'_, '_> {
    fn add(&mut self, entry: Entry) {
        self.entries.push(entry);
        self.meter.done_entries += 1;
        self.meter.report(Phase::Processing);
    }

    fn flush(&mut self) -> Res<()> {
        self.ingest.poll_receipts()?;
        if self.batch.is_empty() {
            return Ok(());
        }
        // Only preparation runs on workers. The ordered results feed the one writer that
        // owns chunk deduplication, receipts, progress counters and checkpoint updates.
        let batch = std::mem::replace(&mut self.batch, Vec::with_capacity(PREPARE_BATCH));
        let root = self.root;
        let jobs = self.preparation.cpu_jobs();
        let min_len = if jobs == self.preparation.workers.current_num_threads() {
            1
        } else {
            batch.len().div_ceil(jobs)
        };
        let prepared: Res<Vec<_>> = self.preparation.workers.install(|| {
            batch
                .into_par_iter()
                .with_min_len(min_len)
                .map(|source| prepare_entry(root, source))
                .collect()
        });
        for item in prepared? {
            let entry = match item {
                PreparedEntry::Metadata(entry) => entry,
                PreparedEntry::SmallFile {
                    mut entry,
                    data,
                    hash,
                } => {
                    let chunks = if data.is_empty() {
                        Vec::new()
                    } else {
                        vec![self.ingest.chunk(&data, hash)?]
                    };
                    let size = data.len() as u64;
                    self.meter.done_bytes += size;
                    entry.kind = Kind::File { size, hash, chunks };
                    entry
                }
            };
            self.add(entry);
        }
        Ok(())
    }

    fn visit(&mut self, entry: SourceEntry) -> Res<()> {
        if matches!(entry.kind, SourceKind::File) && entry.size() > MIN_CHUNK as u64 {
            self.flush()?;
            let item = if let Some(kind) =
                self.ingest
                    .reuse
                    .unchanged(self.root, &entry.path, &entry.metadata)
            {
                let mut metadata = entry_metadata(self.root, &entry)?;
                metadata.kind = kind;
                self.meter.done_bytes += entry.size();
                metadata
            } else {
                scan_large(self.root, entry, self.preparation, self.ingest, self.meter)?
            };
            self.add(item);
        } else {
            self.batch.push(entry);
            if self.batch.len() == PREPARE_BATCH {
                self.flush()?;
            }
        }
        Ok(())
    }
}

fn scan(
    root: &Root,
    source: &File,
    protected: &[Protected],
    preparation: &Preparation,
    ingest: &mut Ingest<'_>,
    entries: &mut Vec<Entry>,
    meter: &mut Meter,
) -> Res<()> {
    let mut scan = SourceScan {
        root,
        preparation,
        ingest,
        entries,
        meter,
        batch: Vec::with_capacity(PREPARE_BATCH),
    };
    let sockets = walk_source(root, source, protected, |entry| scan.visit(entry))?;
    scan.flush()?;
    if sockets > 0 {
        eprintln!("skipped {sockets} Unix sockets in {}", root.name);
    }
    Ok(())
}

fn check_full_parent(expected: &str, run: &str, latest: Option<&str>, publishing: bool) -> Res<()> {
    if latest == Some(expected) || (publishing && latest == Some(run)) {
        return Ok(());
    }
    Err("latest recovery point changed during the independent backup".into())
}

fn latest_run(publisher: &Publisher) -> Res<Option<String>> {
    Ok(publisher
        .list_keys("runs/")?
        .into_iter()
        .filter_map(|k| {
            k.strip_suffix("/success.json")
                .and_then(|s| s.strip_prefix("runs/"))
                .map(str::to_string)
        })
        .max())
}

pub(super) fn previous(
    publisher: &Publisher,
    keys: &Keys,
    repository: &str,
) -> Res<Option<Manifest>> {
    let Some(run) = latest_run(publisher)? else {
        return Ok(None);
    };
    let (record, _) = commit_point::read(publisher, repository, &run)?;
    let tree = commit_point::read_restore_manifest(publisher, &record, keys)?;
    if tree.packs != record.packs {
        return Err("previous point pack identity differs from manifest".into());
    }
    Ok(Some(tree))
}

fn finish_snapshots(zfs: &zfs::Owner, cfg: &Config, cp: &Checkpoint) -> Res<()> {
    let done = cp.phase == "done";
    if done && cfg.zfs_incremental && cp.sources.is_none() {
        return Err("committed ZFS source binding missing".into());
    }
    zfs::Sources::finish(zfs, cp.sources.as_ref(), cp.previous_sources.as_ref(), done)?;
    if cfg.zfs_incremental {
        return Ok(());
    }
    for dataset in cfg.datasets() {
        zfs.release_owned(&dataset, &cp.snapshot)?;
        zfs.destroy_owned(&dataset, &cp.snapshot)?;
    }
    Ok(())
}

pub fn backup(
    cfg: &Config,
    zfs: &zfs::Owner,
    publisher: &Publisher,
    key: &StoreKey,
    stage: &Owner,
    preparation: &Preparation,
) -> Res<(String, Option<String>)> {
    check_request(stage, preparation.full_after.as_deref())?;
    if let Some(run) = finish_done(zfs, stage)? {
        return Ok((run, None));
    }
    if retire_expired(zfs, stage)? {
        return backup(cfg, zfs, publisher, key, stage, preparation);
    }
    let mut meter = Meter::default();
    meter.report(Phase::Counting);
    let saved = Checkpoint::load(stage)?;
    // Recover older checkpoints as before. A later request cannot claim their point, even
    // when this invocation is the first to complete their publication or cleanup.
    let fresh_run = saved.is_none();
    let mut cp = if let Some(cp) = saved {
        if cp.plan.staging != cfg.staging
            || cp.snapshot != format!("airgap-{}", cp.run)
            || !cp
                .run
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err("checkpoint identity mismatch".into());
        }
        cp
    } else {
        let run = format!(
            "{}-{}",
            crate::util::stamp(unix_now()),
            to_hex(&random::<4>())
        );
        if let Some(expected) = &preparation.full_after {
            if expected >= &run || latest_run(publisher)?.as_ref() != Some(expected) {
                return Err(
                    "--full-after must name the latest committed run, earlier than this run".into(),
                );
            }
            commit_point::read(publisher, &cfg.repository, expected)?;
        }
        // The saved run is what a restart resumes, so the copies are complete before it exists.
        // A failed copy leaves no run, and the next attempt reads the current configuration.
        collect::refresh(cfg, zfs, &preparation.live)?;
        let cp = Checkpoint {
            schema: if preparation.full_after.is_some() {
                5
            } else {
                3
            },
            full_after: preparation.full_after.clone(),
            plan: cfg.clone(),
            snapshot: format!("airgap-{run}"),
            source_owner: cfg.zfs_incremental.then(|| to_hex(&random::<16>())),
            sources: None,
            previous_sources: None,
            run,
            deadline: rfc3339(unix_now() + cfg.retention_days * 86_400),
            phase: "planned".into(),
            receipts: vec![],
            receipt_bytes: 0,
            verification_bytes: 0,
            owned_names: vec![],
            pending: None,
            pending_packs: vec![],
            descriptor: None,
            manifest: None,
            terminal: None,
        };
        cp.save(stage)?;
        cp
    };
    progress(
        &cp.run,
        format_args!(
            "pack target bytes={} independent={} resumed={}",
            cp.plan.pack_target,
            cp.full_after.is_some(),
            !fresh_run
        ),
    );
    let plan = cp.plan.clone();
    let other_publisher = (cfg != &plan)
        .then(|| plan.publisher(Access::Backup))
        .transpose()?;
    let other_key = (cfg != &plan).then(|| plan.store_key()).transpose()?;
    let publisher = other_publisher.as_ref().unwrap_or(publisher);
    let key = other_key.as_ref().unwrap_or(key);
    let cfg = &plan;
    let keys = key.keys();
    let mut keep = Vec::new();
    if let Some(p) = &cp.pending {
        keep.push(p.staged_name.as_str());
    }
    keep.extend(
        cp.pending_packs
            .iter()
            .map(|pack| pack.staged_name.as_str()),
    );
    if let Some(t) = &cp.terminal {
        keep.push(t.staged_name.as_str());
    }
    stage.sweep_recorded(&cp.owned_names, &keep)?;
    cp.owned_names.retain(|name| keep.contains(&name.as_str()));
    cp.migrate_receipts(stage)?;
    let datasets = cfg.datasets();
    if cfg.zfs_incremental {
        cp.sources = Some(zfs.prepare(
            &datasets,
            &cp.snapshot,
            cp.source_owner.as_deref().ok_or("missing ZFS owner")?,
            &cfg.roots,
            cp.sources.as_ref(),
        )?);
    } else {
        zfs.ensure_snapshots(&datasets, &cp.snapshot)?;
        for d in &datasets {
            zfs.ensure_hold(d, &cp.snapshot)?;
        }
    }
    cp.phase = "held".into();
    cp.save(stage)?;
    let deadline = cp.deadline.clone();
    recover_pending(publisher, stage, &mut cp, &deadline)?;
    let uploads = UploadBudget::new(preparation.upload_mode);
    if !cp.pending_packs.is_empty() {
        recover_queued(publisher, stage, &mut cp, uploads.current())?;
    }
    let descriptor = descriptor(
        publisher,
        stage,
        &keys,
        &cfg.repository,
        &cp.deadline.clone(),
        &mut cp,
    )?;
    let start = serde_json::to_vec(
        &serde_json::json!({"schema":1,"repository":cfg.repository,"run":cp.run,"state":"started"}),
    )
    .map_err(|e| e.to_string())?;
    let start_rel = format!("runs/{}/start.json", cp.run);
    if publisher.list_versions(&start_rel)?.is_empty() {
        let deadline = cp.deadline.clone();
        upload_bytes(
            publisher, stage, &mut cp, "start", &start_rel, &start, &deadline,
        )?;
    }
    let needs_source_scan = cp.manifest.is_none();
    let mut known = HashMap::new();
    let mut packs = BTreeMap::new();
    // Release the previous tree before building or reopening the current manifest.
    let mut reuse = zfs::Reuse::default();
    let mut prior_checks = BTreeMap::new();
    let previous = match previous(publisher, &keys, &cfg.repository) {
        Err(_) if needs_source_scan && cfg.zfs_incremental && cp.full_after.is_none() => {
            progress(
                &cp.run,
                format_args!("prior manifest unavailable, reading all files"),
            );
            None
        }
        result => result?,
    };
    if let Some(expected) = &cp.full_after {
        check_full_parent(
            expected,
            &cp.run,
            previous.as_ref().map(|prev| prev.run.as_str()),
            cp.terminal.is_some(),
        )?;
    }
    // Only a prior generation counts as inherited. If publication succeeded but
    // its acknowledgement was lost, its own map cannot establish that split.
    let same_run = previous.as_ref().is_some_and(|prev| prev.run == cp.run);
    if let Some(mut prev) = previous {
        if needs_source_scan {
            cp.previous_sources = prev
                .sources
                .take()
                .filter(|s| prev.run != cp.run && s.belongs_to(&prev.run));
            cp.save(stage)?;
        }
        // Keep only the ownership information for eventual ZFS cleanup on a new baseline.
        // Same-run receipts below are the sole source of pack and chunk identities in that case.
        if cp.full_after.is_none() {
            prior_checks = commit_point::proofs(&prev)?;
            for p in prev.packs {
                packs.insert(p.name.clone(), p);
            }
        }
        if needs_source_scan && cp.full_after.is_none() {
            if let (Some(old), Some(current)) = (&cp.previous_sources, &cp.sources) {
                match zfs::Reuse::between(zfs, old, current) {
                    Ok(base) => reuse = base,
                    Err(_) => progress(
                        &cp.run,
                        format_args!("ZFS change list unavailable, reading all files"),
                    ),
                }
            }
            for e in prev.entries {
                if let Kind::File { size, chunks, .. } = &e.kind
                    && *size > MIN_CHUNK as u64
                    && cp.sources.is_some()
                {
                    for c in chunks {
                        known.entry(c.id).or_insert_with(|| c.clone());
                    }
                    reuse.remember(e.dataset, e.path, e.kind);
                } else if let Kind::File { chunks, .. } = e.kind {
                    for c in chunks {
                        known.entry(c.id).or_insert(c);
                    }
                }
            }
        }
    }
    let inherited = (!same_run).then(|| packs.clone());
    let mut pack_receipts = 0;
    cp.visit_receipts(stage, |rec| {
        pack_receipts += 1;
        packs.insert(rec.pack.name.clone(), rec.pack);
        if needs_source_scan {
            for c in rec.chunks {
                known.entry(c.id).or_insert(c);
            }
        }
    })?;
    progress(
        &cp.run,
        format_args!("pack receipts loaded={pack_receipts}"),
    );
    let manifest_rel = format!("runs/{}/tree.manifest", cp.run);
    let (manifest, manifest_receipt, verified_packs) = if let Some(o) = &cp.manifest {
        let receipt =
            publisher.verify(&manifest_rel, &o.version, o.size, &o.sha256, &cp.deadline)?;
        let manifest =
            commit_point::read_manifest(publisher, &receipt, &keys, &cfg.repository, &cp.run)?;
        meter.total_entries = manifest.entries.len() as u64;
        meter.done_entries = meter.total_entries;
        meter.total_bytes = manifest.entries.iter().try_fold(0u64, |bytes, entry| {
            let Kind::File { size, .. } = &entry.kind else {
                return Ok(bytes);
            };
            bytes
                .checked_add(*size)
                .ok_or("manifest source byte count overflow")
        })?;
        meter.done_bytes = meter.total_bytes;
        meter.report(Phase::PreparingVerification);
        progress(
            &cp.run,
            format_args!("resuming from the published manifest"),
        );
        (manifest, receipt, packs)
    } else {
        let protected = protected_sources(cfg)?;
        let until = pack_deadline(&cp.deadline)?;
        let until = until.as_str();
        let storage: &dyn PackStore = publisher;
        let (entries, verified_packs) = std::thread::scope(|scope| {
            let dispatch = |job, completion: Sender<PackEvent>| {
                #[cfg(test)]
                let fault = super::fault::context();
                scope.spawn(move || {
                    #[cfg(test)]
                    super::fault::attach(fault);
                    let event = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        do_pack_job(job, stage, storage, until)
                    }))
                    .unwrap_or_else(|_| Err("pack worker panicked".into()))
                    .unwrap_or_else(PackEvent::Failed);
                    let _ = Sender::send(&completion, event);
                });
            };
            let mut ingest = Ingest {
                cfg,
                storage,
                stage,
                keys: &keys,
                cp: &mut cp,
                known,
                packs,
                pack_receipts,
                reuse,
                pipeline: Pipeline::new(&dispatch, uploads),
                open: None,
            };
            // Hold each immutable root across both walks. The first pass only reads directory entries
            // and stat metadata, so it need not reopen or hash file contents.
            let sources = cfg
                .roots
                .iter()
                .map(|r| zfs.snapshot_root(&r.dataset, &ingest.cp.snapshot, &r.path))
                .collect::<Res<Vec<_>>>()?;
            for (root, source) in cfg.roots.iter().zip(&sources) {
                count_source(root, source, &protected, &mut meter)?;
            }
            meter.report(Phase::Processing);
            let mut entries = Vec::new();
            for (root, source) in cfg.roots.iter().zip(&sources) {
                scan(
                    root,
                    source,
                    &protected,
                    preparation,
                    &mut ingest,
                    &mut entries,
                    &mut meter,
                )?;
            }
            if let Some(current) = &ingest.cp.sources {
                current.validate(zfs)?;
                progress(
                    &ingest.cp.run,
                    format_args!("ZFS reused bytes={}", ingest.reuse.saved),
                );
            }
            drop(sources); // Close the snapshot roots before the transaction can tear them down.
            ingest.drain()?;
            Ok::<_, String>((entries, ingest.packs))
        })?;
        meter.report(Phase::PreparingVerification);
        let used: HashSet<&str> = entries
            .iter()
            .flat_map(|e| match &e.kind {
                Kind::File { chunks, .. } => chunks.as_slice(),
                _ => &[],
            })
            .map(|chunk| chunk.pack.as_str())
            .collect();
        let mut refs = used
            .into_iter()
            .map(|name| {
                verified_packs
                    .get(name)
                    .cloned()
                    .ok_or_else(|| "used pack has no verified receipt".to_string())
            })
            .collect::<Res<Vec<_>>>()?;
        refs.sort_by(|a, b| a.name.cmp(&b.name));
        let manifest = Manifest {
            schema: 1,
            repository: cfg.repository.clone(),
            run: cp.run.clone(),
            sources: cp.sources.clone(),
            packs: refs,
            entries,
        };
        manifest.validate()?;
        let deadline = cp.deadline.clone();
        let receipt = upload_object(
            publisher,
            stage,
            &mut cp,
            "manifest",
            &manifest_rel,
            &deadline,
            |file| manifest.write(&keys, file),
        )?;
        (manifest, receipt, verified_packs)
    };
    if manifest.sources != cp.sources {
        return Err("manifest does not match the held snapshot set".into());
    }
    let cp = &mut cp;
    progress(
        &cp.run,
        format_args!(
            "checking the recovery point, referenced packs={}",
            manifest.packs.len()
        ),
    );
    meter.total_packs = manifest.packs.len() as u64;
    let deadline = cp.deadline.clone();
    let proof = commit_point::build(
        publisher,
        &manifest,
        &keys,
        &deadline,
        commit_point::Evidence {
            descriptor: &descriptor,
            manifest: &manifest_receipt,
            packs: &verified_packs,
            prior_checks: &prior_checks,
            verification: Some(VerificationJournal {
                stage,
                checkpoint: cp,
            }),
        },
        &preparation.workers,
        |done| meter.packs_verified(done as u64),
    )?;
    if let Some(expected) = &cp.full_after {
        check_full_parent(
            expected,
            &cp.run,
            latest_run(publisher)?.as_deref(),
            cp.terminal.is_some(),
        )?;
    }
    meter.report(Phase::Publishing);
    let success_rel = format!("runs/{}/success.json", cp.run);
    if cp.terminal.is_none() {
        let bytes = proof.bytes()?;
        if bytes.len() > 16 << 20 {
            return Err("terminal record exceeds 16 MiB".into());
        }
        let name = stage.reserve("terminal");
        cp.owned_names.push(name.clone());
        cp.save(stage)?;
        let mut f = stage.create_named(&name)?;
        f.write_all(&bytes).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        drop(f);
        cp.terminal = Some(TerminalIntent {
            rel: success_rel.clone(),
            staged_name: name,
            size: bytes.len() as u64,
            sha256: to_hex(ring::digest::digest(&ring::digest::SHA256, &bytes).as_ref()),
        });
        cp.save(stage)?;
    }
    let intent = cp.terminal.as_ref().ok_or("terminal intent absent")?;
    if intent.rel != success_rel {
        return Err("terminal intent names another run".into());
    }
    if publisher
        .terminal_version(&intent.rel, intent.size, &intent.sha256)?
        .is_none()
    {
        let sealed = stage
            .lookup(&intent.staged_name)?
            .ok_or("terminal staging is absent")?;
        let (size, sha256) = sealed.sha256()?;
        if size != intent.size || sha256 != intent.sha256 {
            return Err("terminal staging differs from intent".into());
        }
        super::fault::hit("commit_before")?;
        publisher.put(&intent.rel, &sealed, &cp.deadline)?;
        super::fault::hit("commit_after")?;
    }
    let (published, _, observed) =
        commit_point::read_with_lock(publisher, &cfg.repository, &cp.run)?;
    if published.packs != manifest.packs || published.deadline != cp.deadline {
        return Err("published workstation dependencies differ from the verified set".into());
    }
    let confirmed = rfc3339(observed);
    if crate::offsite::parse_rfc3339(&cp.deadline) != Some(observed) {
        // A recovered terminal can carry a longer provider lock. Bring its
        // complete dependency set forward before reporting a verified point.
        super::rollup::protect(publisher, &keys, &cfg.repository, &cp.run, observed)?;
    }
    let rollup = super::rollup::Report::new(&published, inherited.as_ref(), &confirmed)?;
    let terminal_sha256 = fresh_run.then(|| intent.sha256.clone());
    cp.phase = "done".into();
    cp.save(stage)?;
    finish_snapshots(zfs, cfg, cp)?;
    cp.cleanup(stage)?;
    meter.report(Phase::Committed);
    rollup.publish()?;
    Ok((cp.run.clone(), terminal_sha256))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::pack;
    use crate::testdir::TempDir;
    use std::ffi::OsStr;
    use std::io::{Read, Seek};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn descriptor_shape_and_repository_are_checked_before_authentication() {
        let keys = Keys::new(&[7; 32]);
        let data = |schema, repo: &str, key_check: String| {
            serde_json::to_vec(&Descriptor {
                schema,
                repository: repo.into(),
                key_check,
            })
            .unwrap()
        };
        let valid = to_hex(&keys.seal(KEY_CHECK, b"desk"));
        let good = data(1, "desk", valid.clone());
        check_descriptor(&good, &keys, "desk").unwrap();
        assert!(descriptor_check(&data(0, "desk", valid.clone()), "desk").is_err());
        assert!(descriptor_check(&good, "other").is_err());
        for n in [valid.len() - 2, valid.len() + 2] {
            let wrong = data(1, "desk", "0".repeat(n));
            assert!(descriptor_check(&wrong, "desk").is_err());
        }
        let other = data(
            1,
            "desk",
            to_hex(&keys.seal(b"airgap-store key checX", b"desk")),
        );
        descriptor_check(&other, "desk").unwrap();
        assert!(check_descriptor(&other, &keys, "desk").is_err());
    }

    fn at(path: &Path, sec: i64, ns: i64, link: bool) {
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let t = [
            libc::timespec {
                tv_sec: sec,
                tv_nsec: ns,
            },
            libc::timespec {
                tv_sec: sec + 1,
                tv_nsec: ns + 1,
            },
        ];
        let flags = if link { libc::AT_SYMLINK_NOFOLLOW } else { 0 };
        assert_eq!(
            unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), t.as_ptr(), flags) },
            0
        );
    }

    #[test]
    fn small_file_shortcut_matches_fastcdc_at_the_cutoff() {
        for size in [0, 1, MIN_CHUNK - 1, MIN_CHUNK] {
            let bytes = crate::hash::pseudo_random(9, size);
            let chunks: Vec<_> =
                fastcdc::v2020::StreamCDC::new(bytes.as_slice(), MIN_CHUNK, 1 << 20, 4 << 20)
                    .collect::<Result<_, _>>()
                    .unwrap();
            assert_eq!(chunks.len(), usize::from(size > 0));
            if let Some(chunk) = chunks.first() {
                assert_eq!(chunk.data, bytes);
            }
        }
    }

    #[test]
    fn private_restore_publication_preserves_content_metadata_and_links() {
        let t = TempDir::new("tree-round-trip");
        let source = t.join("source");
        fs::create_dir(&source).unwrap();
        fs::create_dir(source.join("emptydir")).unwrap();
        fs::write(source.join("empty"), b"").unwrap();
        fs::write(source.join("secret"), b"owned content").unwrap();
        let attribute = super::super::xattrs::Attribute {
            name: b"user.airgap_fixture".to_vec(),
            value: vec![0, 128, 255],
        };
        for path in [&source, &source.join("secret"), &source.join("emptydir")] {
            super::super::xattrs::write(path, std::slice::from_ref(&attribute)).unwrap();
        }
        fs::set_permissions(source.join("secret"), fs::Permissions::from_mode(0o600)).unwrap();
        fs::hard_link(source.join("secret"), source.join("secret2")).unwrap();
        fs::write(source.join("exec"), b"#!/bin/sh\n").unwrap();
        fs::set_permissions(source.join("exec"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink("secret", source.join("link")).unwrap();
        let raw = OsStr::from_bytes(b"raw-\xff");
        fs::write(source.join(raw), b"raw name").unwrap();
        let batch_dir = source.join("batch");
        fs::create_dir(&batch_dir).unwrap();
        for index in 0..=PREPARE_BATCH {
            let path = batch_dir.join(format!("small-{index:03}"));
            fs::write(path, [index as u8]).unwrap();
        }
        let big: Vec<u8> = (0..9 * 1024 * 1024)
            .map(|i| ((i * 73 + i / 113) % 251) as u8)
            .collect();
        fs::write(source.join("big"), &big).unwrap();
        for (i, name) in ["empty", "secret", "exec", "big", "emptydir", "link"]
            .iter()
            .enumerate()
        {
            at(
                &source.join(name),
                1_700_000_000 + i as i64,
                123_456_789 + i as i64,
                *name == "link",
            );
        }
        let stage = Owner::open(&t.join("stage"), "fixture").unwrap();
        let keys = Keys::new(&[7; 32]);
        let publisher =
            Publisher::fixture_unchecked("http://127.0.0.1:1", "test", "workstation/").unwrap();
        let cfg = Config {
            repository: "fixture".into(),
            bucket: "test".into(),
            prefix: "workstation/".into(),
            endpoint: "http://127.0.0.1:1".into(),
            app_key_file: PathBuf::new(),
            store_key_file: PathBuf::new(),
            staging: t.join("stage"),
            zfs_incremental: false,
            roots: vec![],
            retention_days: 10,
            pack_target: 32 << 20,
        };
        let mut cp = Checkpoint {
            schema: 2,
            full_after: None,
            plan: cfg.clone(),
            run: "run".into(),
            source_owner: None,
            sources: None,
            previous_sources: None,
            snapshot: "snap".into(),
            deadline: "2099-01-01T00:00:00Z".into(),
            phase: "held".into(),
            receipts: vec![],
            receipt_bytes: 0,
            verification_bytes: 0,
            owned_names: vec![],
            pending: None,
            pending_packs: vec![],
            descriptor: None,
            manifest: None,
            terminal: None,
        };
        let mut ingest = Ingest {
            cfg: &cfg,
            storage: &publisher,
            stage: &stage,
            keys: &keys,
            cp: &mut cp,
            known: HashMap::new(),
            packs: BTreeMap::new(),
            pack_receipts: 0,
            reuse: zfs::Reuse::default(),
            pipeline: Pipeline::new(
                &|_, _| panic!("unexpected upload"),
                UploadBudget::new(UploadMode::Fixed(1)),
            ),
            open: None,
        };
        let root = Root {
            name: "files".into(),
            dataset: "pool/files".into(),
            path: source.clone(),
            ..Root::default()
        };
        let mut entries = vec![];
        let root_file = File::open(&source).unwrap();
        let preparation = Preparation::new(Some("2"), "cpu", None).unwrap();
        let mut meter = Meter::default();
        count_source(&root, &root_file, &[], &mut meter).unwrap();
        scan(
            &root,
            &root_file,
            &[],
            &preparation,
            &mut ingest,
            &mut entries,
            &mut meter,
        )
        .unwrap();
        let file_bytes: u64 = entries
            .iter()
            .filter_map(|entry| match entry.kind {
                Kind::File { size, .. } => Some(size),
                _ => None,
            })
            .sum();
        assert!(
            entries
                .iter()
                .any(|entry| matches!(entry.kind, Kind::Hardlink { .. }))
        );
        assert_eq!(meter.total_entries, entries.len() as u64);
        assert_eq!(meter.done_entries, meter.total_entries);
        assert_eq!(meter.total_bytes, file_bytes);
        assert_eq!(meter.done_bytes, meter.total_bytes);
        let (writer, staged, _) = ingest.open.take().unwrap();
        let (name, file, _, _) = writer.seal(&keys).unwrap();
        drop(file);
        let sealed = stage.seal(staged).unwrap();
        let mut file = sealed.file().try_clone().unwrap();
        let (index, size) = pack::read_index_from(&mut file, &name, &keys).unwrap();
        assert!(index.len() > 1);
        let mut bytes = Vec::new();
        file.rewind().unwrap();
        file.read_to_end(&mut bytes).unwrap();
        let manifest = Manifest {
            schema: 1,
            repository: "fixture".into(),
            run: "run".into(),
            sources: None,
            packs: vec![PackRef {
                name,
                version: "v1".into(),
                size,
                sha256: "a".repeat(64),
            }],
            entries,
        };
        manifest.validate().unwrap();
        let mut encoded = Vec::new();
        manifest.write(&keys, &mut encoded).unwrap();
        let opened = Manifest::read(encoded.as_slice(), &keys, "fixture", "run").unwrap();
        assert!(!super::super::manifest::safe_path(b"../escape"));
        assert!(!super::super::manifest::safe_path(b"/absolute"));
        let mut missing = manifest.clone();
        for e in &mut missing.entries {
            if let Kind::File { chunks, .. } = &mut e.kind {
                for c in chunks {
                    c.pack = "missing".into();
                }
            }
        }
        assert!(missing.validate().is_err());
        let dest = t.join("restored");
        super::super::restore::restore(&opened, OsStr::new("files"), &dest, &keys, |c, _| {
            Ok(bytes[c.offset as usize..(c.offset + u64::from(c.sealed_len)) as usize].to_vec())
        })
        .unwrap();
        for path in [&dest, &dest.join("secret"), &dest.join("emptydir")] {
            let node = File::open(path).unwrap();
            assert!(super::super::xattrs::read(&node, None).unwrap() == vec![attribute.clone()]);
        }
        for e in &opened.entries {
            let p = dest.join(OsStr::from_bytes(&e.path));
            let m = fs::symlink_metadata(&p).unwrap();
            assert_eq!(
                (
                    m.uid(),
                    m.gid(),
                    m.mode() & 0o7777,
                    m.atime(),
                    m.atime_nsec(),
                    m.mtime(),
                    m.mtime_nsec()
                ),
                (
                    e.uid,
                    e.gid,
                    e.mode & 0o7777,
                    e.atime_sec,
                    e.atime_nsec,
                    e.mtime_sec,
                    e.mtime_nsec
                )
            );
        }
        for e in &opened.entries {
            let p = dest.join(OsStr::from_bytes(&e.path));
            match &e.kind {
                Kind::File { .. } => assert_eq!(
                    fs::read(&p).unwrap(),
                    fs::read(source.join(OsStr::from_bytes(&e.path))).unwrap()
                ),
                Kind::Symlink { target } => {
                    assert_eq!(fs::read_link(&p).unwrap().as_os_str().as_bytes(), target)
                }
                _ => {}
            }
        }
        assert_eq!(
            fs::metadata(dest.join("secret")).unwrap().ino(),
            fs::metadata(dest.join("secret2")).unwrap().ino()
        );
        assert_eq!(fs::read(dest.join("big")).unwrap(), big);
        assert!(!fs::read_dir(&*t).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".airgap-restore-")
        }));
        assert!(
            super::super::restore::restore(
                &opened,
                OsStr::new("files"),
                &dest,
                &keys,
                |_, _| unreachable!()
            )
            .is_err()
        );
        assert_eq!(fs::read(dest.join("secret")).unwrap(), b"owned content");
        let raced_dest = t.join("raced-restore");
        let mut raced = false;
        let error = super::super::restore::restore(
            &opened,
            OsStr::new("files"),
            &raced_dest,
            &keys,
            |c, _| {
                if !raced {
                    fs::create_dir(&raced_dest).unwrap();
                    raced = true;
                }
                Ok(
                    bytes[c.offset as usize..(c.offset + u64::from(c.sealed_len)) as usize]
                        .to_vec(),
                )
            },
        )
        .unwrap_err();
        assert!(error.starts_with("publish restore:"), "{error}");
        assert!(fs::read_dir(raced_dest).unwrap().next().is_none());
        let mut unsafe_manifest = opened;
        unsafe_manifest.entries[1].path = b"../escape".to_vec();
        assert!(unsafe_manifest.validate().is_err());
        let fifo = source.join("fifo");
        let c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let mut more = vec![];
        assert!(
            scan(
                &root,
                &File::open(&source).unwrap(),
                &[],
                &preparation,
                &mut ingest,
                &mut more,
                &mut Meter::default(),
            )
            .unwrap_err()
            .contains("unsupported")
        );
    }

    #[test]
    fn source_boundary_refuses_a_root_containing_the_store_key() {
        let t = TempDir::new("source-key-exclusion");
        let source = t.join("source");
        fs::create_dir(&source).unwrap();
        let key_file = source.join("store.key");
        fs::write(&key_file, b"secret").unwrap();
        let cfg = Config {
            repository: "fixture".into(),
            bucket: "bucket".into(),
            prefix: "prefix/".into(),
            endpoint: "http://127.0.0.1:1".into(),
            app_key_file: PathBuf::new(),
            store_key_file: key_file,
            staging: t.join("stage"),
            zfs_incremental: false,
            roots: vec![Root {
                name: "sensitive-root".into(),
                dataset: "pool/a".into(),
                path: source,
                ..Root::default()
            }],
            retention_days: 14,
            pack_target: 1 << 20,
        };
        assert!(
            protected_sources(&cfg)
                .unwrap_err()
                .contains("sensitive-root contains managed store key")
        );
    }

    #[test]
    fn independent_parent_accepts_only_the_bound_point_or_its_own_published_retry() {
        for invalid in [
            "",
            "-",
            "../20261213-002714-00000000",
            "20261213-002714-0000000",
            "20261213-002714-1234567z",
        ] {
            assert!(!valid_run(invalid));
        }
        let expected = "20261213-002714-54ed2ce3";
        let run = "20261214-002714-12345678";
        assert!(valid_run(expected));
        for publishing in [true, false] {
            assert!(check_full_parent(expected, run, None, publishing).is_err());
            assert!(check_full_parent(expected, run, Some("other"), publishing).is_err());
            assert!(check_full_parent(expected, run, Some(expected), publishing).is_ok());
            assert_eq!(
                check_full_parent(expected, run, Some(run), publishing).is_ok(),
                publishing
            );
        }
    }

    #[test]
    fn a_configuration_without_live_paths_keeps_its_exact_text() {
        let t = TempDir::new("collect-old-config");
        let text = r#"{"repository":"demo","bucket":"b","prefix":"p/","endpoint":"https://s3.example","app_key_file":"","store_key_file":"","staging":"/var/lib/airgap-engine/workstation-staging","zfs_incremental":true,"roots":[{"name":"files","dataset":"tank/files","path":"/srv/files"}],"retention_days":14,"pack_target":268435456}"#;
        let path = t.join("workstation.json");
        fs::write(&path, text).unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(serde_json::to_string(&cfg).unwrap(), text);
        let mut collecting = cfg.roots[0].clone();
        collecting.include = vec!["/etc".into()];
        collecting.exclude = vec!["cache".into()];
        assert!(collecting.mapping() == cfg.roots[0]);
    }

    #[test]
    fn the_configuration_the_console_writes_needs_no_endpoint() {
        let t = TempDir::new("console-config");
        let path = t.join("workstation.json");
        fs::write(
            &path,
            r#"{"repository":"sys-0000000a","bucket":"b","prefix":"airgap-computers/sys-0000000a/","roots":[{"name":"tank+my files","dataset":"tank/my files","path":"/tank/my files"}],"retention_days":14}"#,
        )
        .unwrap();
        let cfg = Config::load(&path).unwrap();
        assert!(cfg.endpoint.is_empty());
        assert!(!serde_json::to_string(&cfg).unwrap().contains("endpoint"));
    }

    #[test]
    fn live_paths_are_checked_against_every_copy_before_a_run() {
        let t = TempDir::new("collect-config");
        let path = t.join("workstation.json");
        let load = |include: &[&str], exclude: &[&str]| {
            let text = serde_json::json!({
                "repository": "demo", "bucket": "b", "prefix": "p/", "endpoint": "https://s3.example",
                "retention_days": 14,
                "roots": [
                    {"name": "system", "dataset": "tank", "path": "/tank/system", "include": include, "exclude": exclude},
                    {"name": "other", "dataset": "tank", "path": "/tank/other", "include": ["/opt/app"]},
                    {"name": "files", "dataset": "tank", "path": "/tank/files"},
                ],
            });
            fs::write(&path, text.to_string()).unwrap();
            Config::load(&path).map(|_| ())
        };
        load(
            &["/etc", "/home/me/.ssh"],
            &["node_modules", "/etc/alternatives"],
        )
        .unwrap();
        for overlap in [
            "/",
            "/tank",
            "/tank/system",
            "/tank/system/etc",
            "/tank/other/x",
        ] {
            let error = load(&[overlap], &[]).unwrap_err();
            assert!(error.contains("overlaps"), "{overlap}: {error}");
        }
        // Only whole path components count as an overlap.
        load(&["/tank/system-2"], &[]).unwrap();
        for bad in ["etc", "/etc/../root", ""] {
            assert!(load(&[bad], &[]).unwrap_err().contains("absolute"), "{bad}");
        }
        for bad in ["a/b", "..", ".", ""] {
            assert!(
                load(&["/etc"], &[bad]).unwrap_err().contains("exclude"),
                "{bad}"
            );
        }
        assert!(load(&[], &["cache"]).unwrap_err().contains("needs include"));
    }

    #[test]
    fn run_plan_survives_a_configuration_change() {
        let t = TempDir::new("durable-run-plan");
        let stage = Owner::open(&t.join("stage"), "fixture").unwrap();
        let original = Config {
            repository: "fixture".into(),
            bucket: "old-bucket".into(),
            prefix: "old-prefix/".into(),
            endpoint: "http://127.0.0.1:1".into(),
            app_key_file: t.join("old-app-key"),
            store_key_file: t.join("old-store-key"),
            staging: t.join("stage"),
            zfs_incremental: false,
            roots: vec![Root {
                name: "original".into(),
                dataset: "pool/old".into(),
                path: t.join("original"),
                ..Root::default()
            }],
            retention_days: 14,
            pack_target: 1 << 20,
        };
        let cp = Checkpoint {
            schema: 2,
            full_after: None,
            plan: original.clone(),
            run: "run".into(),
            source_owner: None,
            sources: None,
            previous_sources: None,
            snapshot: "airgap-run".into(),
            deadline: "2099-01-01T00:00:00Z".into(),
            phase: "planned".into(),
            receipts: vec![],
            receipt_bytes: 0,
            verification_bytes: 0,
            owned_names: vec![],
            pending: None,
            pending_packs: vec![],
            descriptor: None,
            manifest: None,
            terminal: None,
        };
        let parent = "20261213-002714-54ed2ce3";
        assert!(check_request(&stage, Some(parent)).is_ok());
        assert!(check_request(&stage, Some("invalid")).is_err());
        cp.save(&stage).unwrap();
        let mut current = original.clone();
        current.pack_target = 256 << 20;
        assert!(check_request(&stage, Some("20261213-002714-54ed2ce3")).is_err());
        assert!(check_request(&stage, None).is_ok());
        current.bucket = "new-bucket".into();
        current.roots[0].path = t.join("new-root");
        assert!(planned_config(&stage, &current).unwrap() == original);
        let mut cp = cp;
        cp.run = "20261214-002714-12345678".into();
        cp.snapshot = format!("airgap-{}", cp.run);
        cp.full_after = Some(parent.into());
        cp.save(&stage).unwrap();
        assert!(Checkpoint::load(&stage).is_err());
        cp.schema = 5;
        cp.save(&stage).unwrap();
        assert!(check_request(&stage, Some(parent)).is_ok());
        assert!(check_request(&stage, None).is_ok());
        assert!(check_request(&stage, Some("20261213-002714-12345678")).is_err());
        for invalid in [
            None,
            Some("bad"),
            Some(cp.run.as_str()),
            Some("20261215-002714-12345678"),
        ] {
            cp.full_after = invalid.map(str::to_owned);
            cp.save(&stage).unwrap();
            assert!(Checkpoint::load(&stage).is_err());
        }
    }

    #[test]
    fn receipt_checkpoint_replays_only_committed_records_and_scales_linearly() {
        let scratch = TempDir::new("receipt-checkpoint");
        let stage = Owner::open(&scratch.join("stage"), "fixture").unwrap();
        let cfg = Config {
            repository: "fixture".into(),
            bucket: "bucket".into(),
            prefix: "prefix/".into(),
            endpoint: "http://127.0.0.1:1".into(),
            app_key_file: scratch.join("app-key"),
            store_key_file: scratch.join("store-key"),
            staging: scratch.join("stage"),
            zfs_incremental: false,
            roots: vec![],
            retention_days: 14,
            pack_target: 32 << 20,
        };
        let receipt = |index: u64| {
            let name = format!("{index:032x}");
            let len = 4 << 20;
            let sealed_len = len + 40;
            Receipt {
                pack: PackRef {
                    name: name.clone(),
                    version: format!("{index:060x}"),
                    size: 8 * u64::from(sealed_len) + 80,
                    sha256: "0".repeat(64),
                },
                chunks: (0..8)
                    .map(|chunk| Chunk {
                        id: *blake3::hash(&(index * 8 + chunk).to_be_bytes()).as_bytes(),
                        len,
                        pack: name.clone(),
                        offset: 8 + chunk * u64::from(sealed_len),
                        sealed_len,
                    })
                    .collect(),
            }
        };
        let mut checkpoint = Checkpoint {
            schema: 2,
            full_after: None,
            plan: cfg,
            run: "fixture-run".into(),
            source_owner: None,
            sources: None,
            previous_sources: None,
            snapshot: "airgap-fixture-run".into(),
            deadline: "2099-01-01T00:00:00Z".into(),
            phase: "held".into(),
            receipts: vec![receipt(0)],
            receipt_bytes: 0,
            verification_bytes: 0,
            owned_names: vec![],
            pending: None,
            pending_packs: vec![],
            descriptor: None,
            manifest: None,
            terminal: None,
        };
        checkpoint.save(&stage).unwrap();
        checkpoint.migrate_receipts(&stage).unwrap();
        let mut interrupted = Checkpoint::load(&stage).unwrap().unwrap();
        interrupted.record_receipt(&stage, &receipt(999)).unwrap();
        let mut checkpoint = Checkpoint::load(&stage).unwrap().unwrap();
        let mut seen = Vec::new();
        checkpoint
            .visit_receipts(&stage, |r| seen.push(r.pack.name))
            .unwrap();
        assert_eq!(seen, vec![receipt(0).pack.name]);

        let mut legacy_receipt_bytes = checkpoint.receipt_bytes;
        let mut legacy_total = legacy_receipt_bytes;
        let mut compact_total = checkpoint.receipt_bytes;
        for index in 1..128 {
            let record = receipt(index);
            legacy_receipt_bytes += serde_json::to_vec(&record).unwrap().len() as u64 + 1;
            legacy_total += legacy_receipt_bytes;
            let before = checkpoint.receipt_bytes;
            checkpoint.record_receipt(&stage, &record).unwrap();
            checkpoint.save(&stage).unwrap();
            let bytes = stage.checkpoint_bytes().unwrap().unwrap();
            assert!(bytes.len() < 1024);
            compact_total += checkpoint.receipt_bytes - before + bytes.len() as u64;
        }
        let persisted = Checkpoint::load(&stage).unwrap().unwrap();
        let mut seen = Vec::new();
        persisted
            .visit_receipts(&stage, |r| seen.push(r.pack.name))
            .unwrap();
        assert_eq!(
            seen,
            (0..128).map(|i| receipt(i).pack.name).collect::<Vec<_>>()
        );
        assert!(legacy_total > compact_total * 30);
        println!(
            "128 packs: legacy_receipt_bytes={legacy_total} compact_checkpoint_and_receipt_bytes={compact_total}"
        );
        persisted.cleanup(&stage).unwrap();
    }

    #[test]
    fn run_plan_retires_an_expired_attempt_before_starting_a_new_one() {
        use crate::testdir::stub;
        let t = TempDir::new("expired-run-plan");
        let stage = Owner::open(&t.join("stage"), "fixture").unwrap();
        let cfg = Config {
            repository: "fixture".into(),
            bucket: "bucket".into(),
            prefix: "prefix/".into(),
            endpoint: "http://127.0.0.1:1".into(),
            app_key_file: PathBuf::new(),
            store_key_file: PathBuf::new(),
            staging: t.join("stage"),
            zfs_incremental: false,
            roots: vec![Root {
                name: "files".into(),
                dataset: "pool/files".into(),
                path: t.join("source"),
                ..Root::default()
            }],
            retention_days: 14,
            pack_target: 1 << 20,
        };
        let name = stage.reserve("pack");
        drop(stage.create_named(&name).unwrap());
        let old = Checkpoint {
            schema: 2,
            full_after: None,
            plan: cfg.clone(),
            run: "old".into(),
            source_owner: None,
            sources: None,
            previous_sources: None,
            snapshot: "airgap-old".into(),
            deadline: "2020-01-01T00:00:00Z".into(),
            phase: "held".into(),
            receipts: vec![],
            receipt_bytes: 0,
            verification_bytes: 0,
            owned_names: vec![name.clone()],
            pending: None,
            pending_packs: vec![],
            descriptor: None,
            manifest: None,
            terminal: None,
        };
        old.save(&stage).unwrap();
        let script = t.join("zfs");
        stub(
            &script,
            "#!/bin/sh\ncase \"$1\" in list) exit 0 ;; *) exit 1 ;; esac\n",
        );
        let zfs = zfs::Owner::stub(&script);
        let publisher =
            Publisher::fixture_unchecked("http://127.0.0.1:1", "bucket", "prefix/").unwrap();
        let key = StoreKey::fixture([3; 32]);
        let preparation = Preparation::new(Some("2"), "cpu", None).unwrap();
        assert!(backup(&cfg, &zfs, &publisher, &key, &stage, &preparation).is_err());
        let current: Checkpoint =
            serde_json::from_slice(&stage.checkpoint_bytes().unwrap().unwrap()).unwrap();
        assert_ne!(current.run, "old");
        assert!(crate::offsite::parse_rfc3339(&current.deadline).unwrap() > unix_now());
        assert!(stage.lookup(&name).unwrap().is_none());
    }
}
