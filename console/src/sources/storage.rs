//! A live volume is enrolled only after the native driver identifies it.
//! Recovery history stays bound to the original source even after removal.
use super::*;
use std::process::Stdio;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub driver: String,
    pub name: String,
    pub target: String,
}

impl Target {
    pub fn validate(&self) -> Res<()> {
        let part = |s: &str| validate::name_ok(s, 128);
        let v = &self.target;
        let valid = match self.driver.as_str() {
            "rbd" | "lvm" => v.split_once('/').is_some_and(|(a, b)| part(a) && part(b)),
            "zfs" => v.split('/').all(part),
            "cephfs" => v
                .strip_prefix('/')
                .is_some_and(|path| path.split('/').all(part)),
            _ => false,
        };
        if !valid || !bounded(v, 480) || !key(&self.name) || !key(&self.slot()) {
            return Err("Choose a supported volume and a short, unique backup name".into());
        }
        Ok(())
    }
    /// A block volume, rather than a folder of files.
    pub(super) fn is_volume(&self) -> bool {
        matches!(self.driver.as_str(), "rbd" | "lvm")
    }
    pub(super) fn slot(&self) -> String {
        format!("{}-{}", self.driver, self.name)
    }
    pub(super) fn profile(&self) -> Profile {
        Profile {
            platform: Platform::Storage,
            address: format!("{}:{}", self.driver, self.target),
            credential: None,
            ca_bundle: None,
            folder: None,
            ssh: None,
            jobs: BTreeMap::new(),
            native: None,
            report: None,
            primary: false,
            storage: Some(self.clone()),
        }
    }
    pub(super) fn scan(&self) -> Res<collect::Scan> {
        self.validate()?;
        let mut cmd = sys::cmd("timeout")?;
        cmd.args([
            "--kill-after=3s",
            "30s",
            adapter_engine(),
            "storage-probe",
            &self.driver,
            &self.target,
        ])
        .stdin(Stdio::null());
        let out = cmd
            .output()
            .map_err(|_| "Storage adapter could not start")?;
        if !out.status.success() {
            if self.driver == "rbd" {
                return Err(format!(
                    "Cannot open {}. Check the Ceph tools, /etc/ceph/ceph.conf and client.airgap access to the cluster, pool and image.",
                    self.target
                ));
            }
            return Err(format!(
                "Cannot open {}. Check that the storage tools are installed, the target is present and the backup service has access.",
                self.target
            ));
        }
        let result: Value =
            serde_json::from_slice(&out.stdout).map_err(|_| "Unreadable storage response")?;
        let id = result["identity"]
            .as_str()
            .filter(|v| bounded(v, 512))
            .ok_or("No storage identity")?;
        let identity = format!("{}:{id}", self.driver);
        Ok(collect::Scan {
            instance: Some(identity),
            rule_inventory: None,
            objects: vec![Object {
                id: "volume".into(),
                name: self.name.clone(),
                kind: "volume".into(),
                address: Some(self.target.clone()),
                os: Some(self.driver.clone()),
                state: Some("connected".into()),
                identity: Some(id.into()),
                ..Default::default()
            }],
        })
    }
    pub(crate) fn capture(&self, identity: &str, log: &mut Log) -> Res<String> {
        self.capture_point(identity, log)?;
        Ok(format!("Verified storage backup of {}", self.name))
    }
    pub(crate) fn capture_point(&self, identity: &str, log: &mut Log) -> Res<Option<String>> {
        self.validate()?;
        let mut cmd = sys::cmd(adapter_engine())?;
        cmd.args([
            "storage-backup",
            &self.driver,
            &self.name,
            &self.target,
            identity,
        ]);
        crate::jobs::owes_copies(&mut cmd)?;
        let mut point = None;
        let mut ambiguous = false;
        crate::act::stream_observe(&mut cmd, log, &sys::cred_values()?, |line| {
            if let Some(snapshot) = self.receipt_point(line) {
                ambiguous |= point.replace(snapshot).is_some();
            }
        })?;
        // Older adapters only return an exit code. Never infer a point from the time.
        Ok(if ambiguous { None } else { point })
    }
    fn receipt_point(&self, line: &str) -> Option<String> {
        let value: serde_json::Value = serde_json::from_str(line).ok()?;
        let snapshot = value["snapshot"].as_str()?;
        let (_, source) = crate::engine::split_snapshot(snapshot)?;
        (validate::snapshot_ok(snapshot) && source == self.slot()).then(|| snapshot.to_owned())
    }
}

pub fn enroll(id: &str, target: &Target) -> Res<String> {
    target.validate()?;
    let _guard = lock()?;
    let mut c = load(Path::new(CATALOG))?;
    let profile = target.profile();
    if c.sources.len() >= MAX_SOURCES
        || c.sources.iter().any(|s| {
            s.storage
                .as_ref()
                .is_some_and(|old| old.slot() == target.slot())
        })
    {
        return Err("The storage name is already in use or the source limit was reached".into());
    }
    let scan = target.scan()?;
    let instance = scan.instance.as_ref().ok_or("No storage identity")?;
    let slot = target.slot();
    if let Some(old) = c.storage_owners.get(&slot) {
        if old != instance {
            return Err("That name belongs to another volume's recovery history".into());
        }
    } else if crate::media::slot_reserved(&slot)? {
        return Err("That name is in use by another backup. Choose a different name.".into());
    }
    c.storage_owners.insert(slot, instance.clone());
    let msg = c.add(id, &format!("storage-{id}"), &target.name, &profile, || {
        Ok(scan)
    })?;
    save(&c)?;
    Ok(msg)
}
/// Replacing a physical disk under a healthy array requires no change here.
/// Rebinding the logical volume is explicit and preserves the prior lineage.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    source: String,
    revision: String,
    target: String,
    #[serde(default)]
    expected: String,
    #[serde(default)]
    confirm: String,
}

impl Change {
    pub fn summary(&self) -> String {
        format!(
            "{} storage source {}",
            if self.expected.is_empty() {
                "inspect"
            } else {
                "replace"
            },
            self.source
        )
    }
    pub(crate) fn changes_identity(&self) -> bool {
        !self.expected.is_empty()
    }

    fn intent(&self, s: &Source) -> Res<Target> {
        let o = s.objects.first().ok_or("No storage object")?;
        let active = s.storage.as_ref().ok_or("Expected a registered volume")?;
        if token(s, o, "volume") != self.revision {
            return Err("Volume changed. Reopen Inventory.".into());
        }
        if !(self.expected.is_empty() && self.confirm.is_empty())
            && (self.confirm != s.label || !bounded(&self.expected, 512))
        {
            return Err("Inspect the replacement, then type the exact system name".into());
        }
        let mut t = active.clone();
        t.target = self.target.clone();
        t.validate()?;
        Ok(t)
    }
    pub fn validate(&self) -> Res<()> {
        let c = load(Path::new(CATALOG))?;
        self.intent(c.get(&self.source)?)?;
        Ok(())
    }
    pub fn execute(&self) -> Res<String> {
        let _lock = lock()?;
        let mut c = load(Path::new(CATALOG))?;
        let s = c.get(&self.source)?;
        let mut t = self.intent(s)?;
        let scan = t.scan()?;
        let id = scan
            .instance
            .as_deref()
            .ok_or("Replacement identity missing")?;
        if c.sources.iter().any(|other| {
            other.platform == Platform::Storage
                && other.id != self.source
                && other.instance.as_deref() == Some(id)
        }) {
            return Err("This storage system is already registered".into());
        }
        if s.instance.as_deref() == Some(id) && s.storage.as_ref() == Some(&t) {
            return Err(
                "The logical volume is unchanged. Keep its existing backup schedule.".into(),
            );
        }
        if self.expected.is_empty() {
            return Ok(id.into());
        }
        if self.expected != id {
            return Err("Replacement changed after inspection. Inspect it again.".into());
        }
        let old = s.storage.as_ref().ok_or("Missing previous volume")?;
        let changed = s.instance.as_deref() != Some(id);
        if changed {
            let suffix = &crate::repository::checksum(id.as_bytes())[..16];
            if !key(&s.label) {
                return Err("Invalid storage label".into());
            }
            t.name = format!("{}-{suffix}", &s.label[..s.label.len().min(36)]);
            t.validate()?;
            if c.storage_owners.contains_key(&t.slot()) || crate::media::slot_reserved(&t.slot())? {
                return Err(
                    "That replacement already has a backup history. Keep it separate.".into(),
                );
            }
        }
        let previous = old.slot();
        c.storage_owners.insert(t.slot(), id.to_string());
        let s = c
            .sources
            .iter_mut()
            .find(|v| v.id == self.source)
            .ok_or("Source missing")?;
        if s.membership.is_none() {
            s.membership = Some(token(s, &s.objects[0], "system"))
        }
        if changed {
            s.previous_slots.push(previous)
        }
        s.access.clear();
        s.address = t.profile().address;
        s.storage = Some(t);
        s.instance = None;
        s.scan(Ok(scan))?;
        save(&c)?;
        Ok("Updated storage identity and kept the schedules and prior recovery points.".into())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_receipt_belongs_to_the_registered_driver_and_name() {
        let t = Target {
            name: "pool".into(),
            driver: "rbd".into(),
            target: "vm-rbd/image".into(),
        };
        for (name, ok) in [
            ("20261213-011917_rbd-pool", true),
            ("20261213-011917_rbd-other", false),
            ("20261213-011917_lvm-pool", false),
            ("20261213-011917_rbd-pool/..", false),
            ("rbd-pool", false),
        ] {
            let line = serde_json::json!({"snapshot":name,"read_bytes":12}).to_string();
            assert_eq!(t.receipt_point(&line).as_deref(), ok.then_some(name));
        }
        assert_eq!(t.receipt_point("done"), None);
    }
    #[test]
    fn storage_target_is_typed_and_unambiguous() {
        for (driver, target, ok) in [
            ("rbd", "vm-rbd/vm-105-disk-0", true),
            ("lvm", "vg/lv", true),
            ("zfs", "pool/data/a", true),
            ("cephfs", "/mnt/cephfs/templates", true),
            ("cephfs", "/mnt/../etc", false),
            ("rbd", "--other/image", false),
            ("lvm", "vg/lv@snap", false),
            ("zfs", "p/.zfs/snapshot", false),
            ("cephfs", "/", false),
            ("other", "vg/lv", false),
        ] {
            let t = Target {
                driver: driver.into(),
                target: target.into(),
                name: "disks".into(),
            };
            assert_eq!(t.validate().is_ok(), ok, "{target}")
        }
    }
}
