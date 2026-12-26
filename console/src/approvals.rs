//! Root-owned approval state for sensitive Console actions.
use crate::operation_lock::OperationLock;
use crate::{
    paths,
    repository::checksum,
    sys,
    validate::{Action, Request, id_ok},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, chown},
    path::{Path, PathBuf},
};

type Res<T> = Result<T, String>;
const POLICY: &str = "/etc/airgap-console/approvals.json";
const DIRECTORY: &str = "/var/lib/airgap-console/approvals";
const CONNECT_REFUSED: &str = "This site needs a second administrator to approve storage changes, and a password cannot wait for an approval. Add the system or destination in a terminal on the backup server: enter it in /etc/airgap/site.json and its login in /etc/backups/creds.env.";
const MAX_FILE: u64 = 256 * 1024;
const MAX_PENDING: usize = 128;

#[cfg(test)]
#[path = "approvals_tests.rs"]
mod tests;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Category {
    Repository,
    Retention,
    LiveRecovery,
    Cleanroom,
}

#[derive(Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Policy {
    require: BTreeSet<Category>,
    window_minutes: u16,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            require: BTreeSet::new(),
            window_minutes: 30,
        }
    }
}

impl Policy {
    fn load() -> Res<Self> {
        let policy: Self = read(Path::new(POLICY), 0)?.unwrap_or_default();
        if !(5..=120).contains(&policy.window_minutes) {
            return Err("Approval windows must be between 5 and 120 minutes.".into());
        }
        Ok(policy)
    }

    fn fingerprint(&self) -> Res<String> {
        fingerprint(self)
    }

    fn allow_connect(&self, action: &Action) -> Res<()> {
        match category(action) {
            Some(category) if self.enforces(category) => Err(CONNECT_REFUSED.into()),
            _ => Ok(()),
        }
    }

    fn enforces(&self, category: Category) -> bool {
        category == Category::Cleanroom || self.require.contains(&category)
    }
}

fn category(action: &Action) -> Option<Category> {
    use crate::cleanup_plan::Task as Clean;
    use crate::{destinations::Task as Storage, jobs::Task as Job, maintenance::Task as Maintain};
    Some(match action {
        Action::Destination {
            task:
                Storage::Add { .. }
                | Storage::Primary { .. }
                | Storage::Capacity { .. }
                | Storage::Remove { .. },
        }
        | Action::StorageAdd { .. }
        | Action::Connect { .. }
        | Action::Maintenance {
            task: Maintain::StoreInit {} | Maintain::UpdateNow {} | Maintain::UpdateSchedule { .. },
            ..
        }
        | Action::RepositorySetup { prepare: true, .. } => Category::Repository,
        Action::StorageChange { change } if change.changes_identity() => Category::Repository,
        Action::Destination {
            task: Storage::Schedule { .. },
        }
        | Action::Protection {
            task: Job::Remove { .. } | Job::Toggle { .. } | Job::Save { .. },
        }
        | Action::ReportSchedule { .. }
        | Action::Cleanup {
            task: Clean::Remove { .. } | Clean::Rule { .. },
        }
        | Action::InventoryRemove { .. }
        | Action::InventoryHide { .. }
        | Action::Protect(_)
        | Action::EngineRollup { .. }
        | Action::Workstation {
            task: crate::workstation_ops::Task::Rollup { .. },
            ..
        }
        | Action::Maintenance {
            task: Maintain::StoreGc {},
            ..
        } => Category::Retention,
        Action::DeployVm { .. }
        | Action::PushForge { .. }
        | Action::HaRollback { .. }
        | Action::Replica { .. }
        | Action::EngineRestore { .. }
        | Action::EngineRestoreOci { .. }
        | Action::NativeRecovery {
            task: crate::sources::native::Task::Restore { .. },
            ..
        }
        | Action::EngineInstant { .. }
        | Action::EngineInstantKeep { .. }
        | Action::EngineInstantStop { .. }
        | Action::EngineReadyFix { .. }
        | Action::Media {
            task: crate::media::Task::RestoreKvm { .. },
            ..
        }
        | Action::Workstation {
            task: crate::workstation_ops::Task::Restore { .. },
            ..
        } => Category::LiveRecovery,
        Action::Cleanroom { task, .. } if task.approval_required() => Category::Cleanroom,
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Decision {
    Approve,
    Reject,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Pending,
    Approved,
    Rejected,
    Expired,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    request: Request,
    digest: String,
    policy: String,
    created_at: i64,
    expires_at: i64,
    decision: Option<Audit>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Audit {
    decision: Decision,
    decided_by: String,
    actor: String,
    decided_at: i64,
    receipt: String,
}

#[derive(Serialize)]
pub struct Queue {
    policy: Policy,
    records: Vec<Row>,
}

#[derive(Serialize)]
struct Row {
    id: String,
    summary: String,
    action: Action,
    requested_by: String,
    created_at: i64,
    expires_at: i64,
    digest: String,
    status: Status,
    can_approve: bool,
    can_reject: bool,
    decided_by: Option<String>,
    decided_at: Option<i64>,
    receipt: Option<String>,
}

impl Record {
    fn status(&self, now: i64) -> Status {
        match self.decision.as_ref().map(|d| d.decision) {
            Some(Decision::Approve) => Status::Approved,
            Some(Decision::Reject) => Status::Rejected,
            None if now < self.created_at || now >= self.expires_at => Status::Expired,
            None => Status::Pending,
        }
    }

    fn row(self, now: i64, actor: &str, current_policy: &str) -> Row {
        let status = self.status(now);
        let owner = self.request.actor.as_deref() == Some(actor);
        let active = status == Status::Pending;
        let (decided_by, decided_at, receipt) = match self.decision {
            Some(audit) => (
                Some(audit.decided_by),
                Some(audit.decided_at),
                Some(audit.receipt),
            ),
            None => (None, None, None),
        };
        Row {
            id: self.request.id,
            summary: self.request.action.summary(),
            action: self.request.action,
            requested_by: self.request.requested_by,
            created_at: self.created_at,
            expires_at: self.expires_at,
            digest: self.digest,
            status,
            can_approve: active && !owner && self.policy == current_policy,
            can_reject: active,
            decided_by,
            decided_at,
            receipt,
        }
    }
}

fn fingerprint(value: &impl Serialize) -> Res<String> {
    serde_json::to_vec(value)
        .map(|bytes| checksum(&bytes))
        .map_err(|_| "Cannot encode approval data.".into())
}

pub(crate) fn digest_ok(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn principal(request: &Request) -> Res<&str> {
    request
        .actor
        .as_deref()
        .filter(|actor| digest_ok(actor))
        .ok_or_else(|| {
            "Sign in again to authorize this request with a verified administrator account.".into()
        })
}

fn read<T: DeserializeOwned>(path: &Path, owner: u32) -> Res<Option<T>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Cannot read approval data.".into()),
    };
    let metadata = file
        .metadata()
        .map_err(|_| "Cannot inspect approval data.")?;
    if !metadata.is_file()
        || metadata.uid() != owner
        || metadata.mode() & 0o027 != 0
        || metadata.len() > MAX_FILE
    {
        return Err(
            "Approval files require administrator ownership and private write access.".into(),
        );
    }
    let mut raw = Vec::new();
    file.take(MAX_FILE + 1)
        .read_to_end(&mut raw)
        .map_err(|_| "Cannot read approval data.")?;
    if raw.len() as u64 > MAX_FILE {
        return Err("Approval data exceeds its size limit.".into());
    }
    serde_json::from_slice(&raw)
        .map(Some)
        .map_err(|_| "Invalid approval data.".into())
}

struct Store {
    path: PathBuf,
    owner: u32,
    group: Option<u32>,
}

impl Store {
    fn system() -> Self {
        Self {
            path: DIRECTORY.into(),
            owner: 0,
            group: sys::gid_of(paths::GROUP),
        }
    }

    fn directory(&self) -> Res<Option<fs::ReadDir>> {
        let metadata = match fs::symlink_metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("Cannot inspect the approval directory.".into()),
        };
        if !metadata.is_dir() || metadata.uid() != self.owner || metadata.mode() & 0o027 != 0 {
            return Err(
                "The approval directory requires administrator ownership and private write access."
                    .into(),
            );
        }
        fs::read_dir(&self.path)
            .map(Some)
            .map_err(|_| "Cannot list approvals.".into())
    }

    fn lock(&self) -> Res<OperationLock> {
        use std::os::unix::fs::DirBuilderExt;
        match fs::DirBuilder::new().mode(0o700).create(&self.path) {
            Ok(()) => chown(&self.path, Some(self.owner), self.group)
                .and_then(|()| fs::set_permissions(&self.path, fs::Permissions::from_mode(0o750)))
                .map_err(|_| "Cannot set approval directory ownership and permissions.")?,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(_) => return Err("Cannot create the approval directory.".into()),
        }
        self.directory()?
            .ok_or("The approval directory disappeared.")?;
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.path.join(".lock"))
            .map_err(|_| "Cannot open the approval lock.")?;
        if !file
            .metadata()
            .is_ok_and(|m| m.is_file() && m.uid() == self.owner && m.mode() & 0o077 == 0)
        {
            return Err("Invalid approval lock.".into());
        }
        let file = OperationLock::of(file);
        file.lock().map_err(|_| "Cannot lock approval state.")?;
        Ok(file)
    }

    fn record(&self, id: &str) -> Res<Option<Record>> {
        if !id_ok(id) {
            return Err("Invalid approval request ID.".into());
        }
        let record: Option<Record> = read(&self.path.join(format!("{id}.json")), self.owner)?;
        if let Some(record) = &record
            && (record.request.id != id || record.digest != fingerprint(&record.request)?)
        {
            return Err("The queued request changed. Request a new approval.".into());
        }
        Ok(record)
    }

    fn records(&self) -> Res<Vec<Record>> {
        let Some(dir) = self.directory()? else {
            return Ok(vec![]);
        };
        let mut records = Vec::new();
        for entry in dir {
            let entry = entry.map_err(|_| "Cannot list approvals.")?;
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            if let Some(id) = path
                .file_stem()
                .and_then(|id| id.to_str())
                .filter(|id| id_ok(id))
                && let Some(record) = self.record(id)?
            {
                records.push(record);
            }
        }
        Ok(records)
    }

    fn save(&self, record: &Record) -> Res<()> {
        let path = self.path.join(format!("{}.json", record.request.id));
        let mut bytes = [0; 16];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
            .map_err(|_| "Cannot reserve a random approval record name.")?;
        let nonce = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let temp = self.path.join(format!(".write-{nonce}"));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
            .map_err(|_| "Cannot reserve a new approval record.")?;
        let result = (|| {
            chown(&temp, Some(self.owner), self.group)?;
            let record = serde_json::to_vec(record)?;
            file.write_all(&record)?;
            file.set_permissions(fs::Permissions::from_mode(0o640))?;
            file.sync_all()?;
            fs::rename(&temp, &path)?;
            File::open(&self.path)?.sync_all()
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result.map_err(|_| "Cannot commit approval state.".into())
    }

    fn queue(&self, request: &Request, policy: &Policy, now: i64) -> Res<()> {
        principal(request)?;
        let _guard = self.lock()?;
        if self.record(&request.id)?.is_some() {
            return Err("An approval already used this request ID.".into());
        }
        if self
            .records()?
            .iter()
            .filter(|r| r.status(now) == Status::Pending)
            .count()
            >= MAX_PENDING
        {
            return Err("The approval queue is full.".into());
        }
        self.save(&Record {
            request: request.clone(),
            digest: fingerprint(request)?,
            policy: policy.fingerprint()?,
            created_at: now,
            expires_at: now + i64::from(policy.window_minutes) * 60,
            decision: None,
        })
    }

    fn decide(
        &self,
        policy: &Policy,
        request: &Request,
        id: &str,
        digest: &str,
        decision: Decision,
        now: i64,
    ) -> Res<Option<Request>> {
        let actor = principal(request)?;
        let _guard = self.lock()?;
        let mut record = self.record(id)?.ok_or("No such approval request.")?;
        if record.status(now) != Status::Pending {
            return Err("This approval is expired or already decided.".into());
        }
        if record.digest != digest {
            return Err("The reviewed request changed. Refresh the approvals list.".into());
        }
        if decision == Decision::Approve {
            if principal(&record.request)? == actor {
                return Err("A different administrator must approve this request.".into());
            }
            if record.policy != policy.fingerprint()?
                || category(&record.request.action)
                    .is_none_or(|category| !policy.enforces(category))
            {
                return Err("Approval policy changed. Submit the operation again.".into());
            }
        }
        record.decision = Some(Audit {
            decision,
            decided_by: request.requested_by.clone(),
            actor: actor.into(),
            decided_at: now,
            receipt: request.id.clone(),
        });
        // Persist consumption before handing any executable action back to the caller.
        self.save(&record)?;
        Ok((decision == Decision::Approve).then_some(record.request))
    }
}

/// A login is typed while its action runs, and an approved request runs later under another id,
/// so a site that wants a second administrator for storage changes cannot connect from the page.
pub fn refuse_connect(action: &Action) -> Res<()> {
    if matches!(action, Action::Connect { .. }) {
        Policy::load()?.allow_connect(action)?;
    }
    Ok(())
}

pub fn required(action: &Action) -> Res<bool> {
    category(action).map_or(Ok(false), |c| Ok(Policy::load()?.enforces(c)))
}

pub fn queue(request: &Request, now: i64) -> Res<bool> {
    refuse_connect(&request.action)?;
    let Some(category) = category(&request.action) else {
        return Ok(false);
    };
    let policy = Policy::load()?;
    let store = Store::system();
    if !policy.enforces(category) {
        if store.record(&request.id)?.is_some() {
            return Err("An approval already used this request ID.".into());
        }
        return Ok(false);
    }
    store.queue(request, &policy, now)?;
    Ok(true)
}

pub fn decide(
    request: &Request,
    id: &str,
    digest: &str,
    decision: Decision,
    now: i64,
) -> Res<Option<Request>> {
    Store::system().decide(&Policy::load()?, request, id, digest, decision, now)
}

pub fn list(actor: &str, now: i64) -> Res<Queue> {
    let policy = Policy::load()?;
    let current_policy = policy.fingerprint()?;
    let mut records = Store::system().records()?;
    records.sort_unstable_by_key(|r| {
        (
            r.status(now) != Status::Pending,
            std::cmp::Reverse(r.created_at),
        )
    });
    Ok(Queue {
        policy,
        records: records
            .into_iter()
            .take(MAX_PENDING + 50)
            .map(|r| r.row(now, actor, &current_policy))
            .collect(),
    })
}
