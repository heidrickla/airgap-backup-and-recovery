//! Bind additional pack volumes to an existing primary repository.
//! A missing member blocks the whole store, including destructive maintenance.
use super::*;
use std::collections::HashSet;

#[cfg(test)]
#[path = "capacity_tests.rs"]
mod tests;

pub(super) const PRIMARY_RESERVE: u64 = 15_000_000_000;
const MIN_RESERVE: u64 = 15 << 30;
const LIMIT: usize = 16;

/// A store beside other data leaves the larger of the usual reserve and a tenth of the disk.
pub(crate) fn shared_reserve(total: u64) -> u64 {
    PRIMARY_RESERVE.max(total / 10)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Extent {
    pub id: String,
    pub generation: String,
    pub enabled: bool,
    pub reserve_gib: u32,
}

impl Extent {
    pub(crate) fn marker(&self, digest: &str) -> String {
        format!(
            "Airgap capacity v1\n{digest}\n{}\n{}\n",
            self.id, self.generation
        )
    }
    fn reserve(&self) -> u64 {
        u64::from(self.reserve_gib) << 30
    }
}

pub(super) fn valid_members(entry: &Selection) -> bool {
    if entry.version == 1 {
        return entry.extents.is_empty();
    }
    let mut ids = HashSet::from([entry.id.as_str()]);
    let mut generations = HashSet::from([entry.generation.as_str()]);
    entry.version == 2
        && (1..=LIMIT).contains(&entry.extents.len())
        && entry.extents.iter().all(|e| {
            (e.id == LOCAL_ID || safe_hex(&e.id, 64))
                && safe_hex(&e.generation, 32)
                && (15..=65_536).contains(&e.reserve_gib)
                && ids.insert(e.id.as_str())
                && generations.insert(e.generation.as_str())
        })
}

/// Include topology and repository identity. Changes to free space cannot
/// invalidate a review while someone is reading it.
pub(crate) fn revision(entry: Option<&Selection>, digest: &str) -> String {
    let Ok(bytes) = serde_json::to_vec(&(entry, digest)) else {
        return String::new();
    };
    checksum(&bytes)
}

fn private_writes(file: &File) -> Result<()> {
    if file.metadata().map_err(|e| e.to_string())?.mode() & 0o022 != 0 {
        return Err("a capacity directory or marker permits group or public writes".into());
    }
    Ok(())
}

fn descriptor(root: &Pinned) -> Result<&File> {
    root.file
        .as_ref()
        .ok_or_else(|| "capacity needs a pinned mount".into())
}

fn bind(mount: &Pinned, extent: &Extent, digest: &str) -> Result<Pinned> {
    let base = mount.directory(".airgap-capacity")?;
    private_writes(descriptor(&base)?)?;
    let mut root = base.directory(&extent.generation)?;
    private_writes(descriptor(&root)?)?;
    let marker = OpenOptions::new()
        .read(true)
        .custom_flags(NOFOLLOW | NONBLOCK)
        .open(root.io_path().join(".airgap-volume"))
        .map_err(|e| format!("open capacity marker: {e}"))?;
    private_writes(&marker)?;
    if mount_id(marker.as_raw_fd())? != mount_id(descriptor(&root)?.as_raw_fd())?
        || read_small(marker)? != extent.marker(digest).as_bytes()
    {
        return Err("the capacity volume belongs to another repository or generation".into());
    }
    for name in ["packs", "tmp"] {
        private_writes(descriptor(&root.directory(name)?)?)?;
    }
    root.enabled = extent.enabled;
    root.reserve_bytes = extent.reserve();
    Ok(root)
}

fn unique(root: Pinned, devices: &mut HashSet<u64>) -> Result<Pinned> {
    let device = descriptor(&root)?
        .metadata()
        .map_err(|e| e.to_string())?
        .dev();
    if !devices.insert(device) {
        return Err("capacity volumes must use distinct filesystems".into());
    }
    Ok(root)
}

fn member(e: &Extent, digest: &str, devices: &mut HashSet<u64>) -> Result<Pinned> {
    let mount = find_for(&e.id, Purpose::Enrolled)?.pin_mount()?;
    unique(bind(&mount, e, digest)?, devices)
}

pub(crate) fn pins(entry: Option<&Selection>) -> Result<Vec<Pinned>> {
    let primary = pin_primary(entry)?;
    // Preserve the original initialization path before a repository exists.
    let Some(entry) = entry else {
        return Ok(vec![primary]);
    };
    let mut devices = HashSet::new();
    let mut result = vec![unique(primary, &mut devices)?];
    for e in &entry.extents {
        result.push(member(e, &entry.config_digest, &mut devices)?);
    }
    Ok(result)
}

fn config(primary: &Pinned) -> Result<(String, u64)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(NOFOLLOW | NONBLOCK)
        .open(primary.io_path().join("config.json"))
        .map_err(|e| format!("read working repository: {e}"))?;
    let bytes = read_small(file)?;
    let config: Value =
        serde_json::from_slice(&bytes).map_err(|_| "invalid repository configuration")?;
    let pack = config["pack_target"]
        .as_u64()
        .filter(|size| *size > 0)
        .ok_or("invalid repository pack size")?;
    Ok((checksum(&bytes), pack))
}

pub(crate) fn space(root: &Pinned) -> Result<(u64, u64)> {
    space_of(descriptor(root)?)
}

/// Free and total bytes of the filesystem that holds an open file.
pub(crate) fn space_of(file: &File) -> Result<(u64, u64)> {
    let fd = file.as_raw_fd();
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the file remains open during the call. On success fstatvfs
    // initializes the provided structure, otherwise no field is read.
    let stats = unsafe {
        if libc::fstatvfs(fd, stats.as_mut_ptr()) != 0 {
            return Err("cannot read volume capacity".into());
        }
        stats.assume_init()
    };
    Ok((
        stats.f_bavail.saturating_mul(stats.f_frsize),
        stats.f_blocks.saturating_mul(stats.f_frsize),
    ))
}

struct Report {
    volumes: Vec<Value>,
    usable: u64,
    error: Option<String>,
    pack: Option<u64>,
    revision: String,
}

pub(super) fn label(target: &Target) -> String {
    if target.id == LOCAL_ID {
        "Local backup disk".into()
    } else if target.shared {
        format!("This server's own disk at {}", target.mount.display())
    } else {
        format!(
            "{} at {}",
            target.kind.to_uppercase(),
            target.mount.display()
        )
    }
}

impl Report {
    fn row(&mut self, id: &str, label: &str, role: &str, reserve: u64, pinned: Result<Pinned>) {
        self.record(
            id,
            label,
            role,
            reserve,
            pinned.and_then(|root| space(&root)),
        );
    }

    fn record(
        &mut self,
        id: &str,
        label: &str,
        role: &str,
        reserve: u64,
        measured: Result<(u64, u64)>,
    ) {
        let candidate = role == "candidate";
        let mut reason = measured.as_ref().err().cloned();
        if !candidate && let Some(ref message) = reason {
            self.error
                .get_or_insert_with(|| format!("{label}: {message}"));
        }
        let mut usable = 0;
        if let Ok((free, _)) = measured {
            let remaining = free.saturating_sub(reserve);
            if let Some(size) = self.pack
                && remaining < size
                && role != "paused"
            {
                reason = Some("not enough free space for a pack above the reserve".into());
            } else if matches!(role, "primary" | "active") {
                usable = remaining;
                self.usable = self.usable.saturating_add(usable);
            }
        }
        self.volumes.push(json!({
            "id": id, "label": label, "role": role,
            "available": measured.is_ok() && (!candidate || reason.is_none()),
            "reason": reason, "free_bytes": measured.as_ref().ok().map(|x| x.0),
            "total_bytes": measured.as_ref().ok().map(|x| x.1),
            "reserve_bytes": reserve, "usable_bytes": usable,
        }));
    }
}

pub(super) fn view(entry: Option<&Selection>) -> Value {
    let mut report = Report {
        volumes: vec![],
        usable: 0,
        error: None,
        pack: None,
        revision: String::new(),
    };
    let mut devices = HashSet::new();
    let current = entry.map_or(LOCAL_ID, |s| &s.id);
    let mut listed = HashSet::from([current.to_owned()]);
    let targets = mounts(Purpose::Setup);
    if let Err(ref error) = targets {
        report.error = Some(error.clone());
    }
    let targets = targets.unwrap_or_default();
    let title = |id: &str, fallback: &str| {
        targets
            .iter()
            .find(|t| t.id == id)
            .map(label)
            .or_else(|| find_for(id, Purpose::Enrolled).ok().as_ref().map(label))
            .unwrap_or_else(|| fallback.to_owned())
    };
    let primary = (|| {
        let pin = match entry {
            Some(_) => pin_primary(entry)?,
            None => find_for(LOCAL_ID, Purpose::ExistingPrimary)?
                .pin_mount()?
                .directory("airgap-store")?,
        };
        let pin = unique(pin, &mut devices)?;
        let (digest, size) = config(&pin)?;
        if entry.is_some_and(|s| s.config_digest != digest) {
            return Err("the working repository changed during inspection".into());
        }
        report.pack = Some(size);
        report.revision = revision(entry, &digest);
        Ok(pin)
    })();
    report.row(
        current,
        &title(current, "Working primary"),
        "primary",
        primary
            .as_ref()
            .map_or(PRIMARY_RESERVE, |pin| pin.reserve_bytes),
        primary,
    );
    if let Some(entry) = entry {
        for e in &entry.extents {
            listed.insert(e.id.clone());
            let state = if e.enabled { "active" } else { "paused" };
            report.row(
                &e.id,
                &title(&e.id, "Missing capacity volume"),
                state,
                e.reserve(),
                member(e, &entry.config_digest, &mut devices),
            );
        }
    }
    for target in &targets {
        if !listed.insert(target.id.clone()) {
            continue;
        }
        let pin = if entry.is_some_and(|s| s.extents.len() >= LIMIT) {
            Err("the repository already has 16 extra volumes".into())
        } else if targets.iter().filter(|other| other.id == target.id).count() != 1 {
            Err("overlapping candidate mounts".into())
        } else {
            target.pin_mount().and_then(|p| unique(p, &mut devices))
        };
        report.row(&target.id, &label(target), "candidate", MIN_RESERVE, pin);
    }
    json!({"revision":report.revision,"pack_bytes":report.pack,"volumes":report.volumes,
        "usable_bytes":if report.error.is_none() {report.usable} else {0},"error":report.error})
}
