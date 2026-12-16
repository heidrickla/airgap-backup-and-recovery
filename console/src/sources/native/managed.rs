//! The same job can protect encrypted exports and provider-retained snapshots.
//! A receipt is proof of a snapshot only while the provider still confirms it.
use super::*;
use crate::native_point::Origin;
use std::io::Write;

const MAX_RECEIPT: u64 = 1 << 20;

impl Target {
    pub(super) fn subject(&self) -> Object {
        Object {
            id: self.object.clone(),
            identity: Some(self.identity.clone()),
            name: self.name.clone(),
            kind: self.kind.clone(),
            ..Object::default()
        }
    }

    pub(super) fn cloud(&self) -> Res<&cloud::Config> {
        self.profile
            .native
            .as_ref()
            .and_then(|s| s.cloud.as_ref())
            .filter(|cfg| Some(cfg.scope()) == self.instance)
            .ok_or_else(|| "Cloud account no longer matches the original point".into())
    }

    pub(super) fn export(&self) -> Res<&export::Config> {
        self.profile
            .native
            .as_ref()
            .and_then(|s| s.export.as_ref())
            .filter(|cfg| Some(cfg.scope()) == self.instance)
            .ok_or_else(|| "Export scope no longer matches the original point".into())
    }

    pub(super) fn capture_managed(
        &self,
        log: &mut Log,
        request: &str,
        earliest_capture: Option<i64>,
    ) -> Res<Point> {
        let _lock = local_lock()?;
        let stage = wire::Stage::new(Path::new(RESTORE))?;
        let path = stage.path().join(BUNDLE);
        let mut workload = self.workload();
        let object = self.subject();
        let mut recovery = None;
        let (origin, consistency) = match self.profile.platform {
            Platform::Cloud => {
                if !object_id(request) {
                    return Err("Missing cloud run identifier".into());
                }
                stage.require(MAX_RECEIPT)?;
                log.line("Confirm the account and create or resume the provider snapshot");
                let data = self.cloud()?.backup(&object, request)?;
                let origin = cloud_origin(&data, &self.kind, now())?;
                recovery = cloud::recovery_hint(&data);
                let bytes = serde_json::to_vec(&data).map_err(|_| "Invalid cloud receipt")?;
                if bytes.len() as u64 > MAX_RECEIPT {
                    return Err("Cloud receipt exceeds size limit".into());
                }
                wire::new_file(&path)?
                    .write_all(&bytes)
                    .map_err(|_| "Cannot stage cloud receipt")?;
                log.line(
                    "Provider snapshot verified. Only the receipt goes to the Airgap repository.",
                );
                (origin, Some(Consistency::ProviderSnapshot))
            }
            Platform::Export => {
                log.line("Check the workload identity and read the export into private staging");
                self.export()?
                    .capture(&object, &path, stage.capacity()?, earliest_capture)?
            }
            _ => return Err("Unknown managed backup type".into()),
        };
        workload.origin = Some(origin);
        workload.consistency = consistency;
        let point = Self::seal(&stage, workload, log)?;
        if point.workload.lineage.platform == "cloud" {
            remember(&point, true, recovery)?;
        }
        Ok(point)
    }
}

pub(super) fn receipt(bundle: &Path) -> Res<Value> {
    if fs::metadata(bundle)
        .map_err(|_| "Cannot stat provider receipt")?
        .len()
        > MAX_RECEIPT
    {
        return Err("Provider receipt exceeds size limit".into());
    }
    serde_json::from_slice(&fs::read(bundle).map_err(|_| "Cannot read provider receipt")?)
        .map_err(|_| "Cannot decode provider receipt".into())
}

// A provider check expires independently of local repository verification.
// Key it by the entire sealed descriptor, never by a mutable display name.
fn proof_file(p: &Point) -> Res<String> {
    let key =
        crate::repository::checksum(&serde_json::to_vec(p).map_err(|_| "Invalid cloud point")?);
    Ok(format!("{STATE_DIR}/provider-{key}.json"))
}

#[derive(Deserialize, Serialize)]
pub(super) struct ProviderObservation {
    #[serde(flatten)]
    check: ProviderCheck,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery: Option<cloud::RecoveryHint>,
}

fn remember(point: &Point, passed: bool, recovery: Option<cloud::RecoveryHint>) -> Res<()> {
    let bytes = serde_json::to_vec(&ProviderObservation {
        check: ProviderCheck { at: now(), passed },
        recovery,
    })
    .map_err(|_| "Invalid provider observation")?;
    sys::write_atomic(&proof_file(point)?, &bytes, 0o640, sys::gid_of(GROUP))
}

pub(crate) fn provider_check(p: &Point) -> Option<ProviderCheck> {
    observation(p).map(|o| o.check)
}

pub(super) fn observation(p: &Point) -> Option<ProviderObservation> {
    if p.workload.lineage.platform != "cloud" {
        return None;
    }
    let file = fs::File::open(proof_file(p).ok()?).ok()?;
    if file.metadata().ok()?.len() > 512 {
        return None;
    }
    serde_json::from_reader(file).ok()
}

#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq)]
pub(crate) struct ProviderCheck {
    pub at: i64,
    pub passed: bool,
}

pub(super) fn verify_provider(point: &Point) -> Res<String> {
    match check_provider(point) {
        Ok((message, recovery)) => {
            remember(point, true, recovery)?;
            Ok(message)
        }
        Err(error) => {
            remember(point, false, None)?;
            Err(error)
        }
    }
}

fn check_provider(point: &Point) -> Res<(String, Option<cloud::RecoveryHint>)> {
    let catalog = load(Path::new(CATALOG))?;
    let profiles = connections(&catalog)?;
    let source = catalog.get(&point.workload.lineage.source)?;
    let target = historic(point, source, &profiles)?;
    with_verified_bundle(point, |path| {
        let data = receipt(path)?;
        target.cloud()?.verify(&target.subject(), &data)?;
        if point.workload.origin != Some(cloud_origin(&data, &target.kind, now())?) {
            return Err("Provider snapshot capture times changed".into());
        }
        Ok((
            format!(
                "Verified the encrypted receipt and provider snapshot for {}",
                target.name
            ),
            cloud::recovery_hint(&data),
        ))
    })
}

// A copy may have a newer timestamp than its source. Always measure from
// the oldest member of the verified provider set, including the source.
fn cloud_origin(data: &Value, kind: &str, t: i64) -> Res<Origin> {
    let rows = data["points"]
        .as_array()
        .filter(|r| !r.is_empty())
        .ok_or("No cloud snapshots")?;
    let mut captured = t;
    for row in rows {
        let stamp = row["captured_at"]
            .as_str()
            .and_then(crate::timefmt::provider_time)
            .filter(|v| *v > 0 && *v <= t)
            .ok_or("Cloud capture time is invalid or ahead of this server")?;
        captured = captured.min(stamp);
    }
    Ok(Origin {
        kind: kind.into(),
        captured,
        format: "Provider snapshot receipt".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn copy_time_cannot_refresh_old_data() -> Res<()> {
        let data = json!({"points":[{"captured_at":"2026-01-02T07:10:00Z"},{"captured_at":"2026-01-01T19:00:00-05:00"}]});
        assert_eq!(
            crate::timefmt::iso(cloud_origin(&data, "database", 1_800_000_000)?.captured),
            "2026-01-02T00:00:00Z"
        );
        for s in [
            "",
            "2026-01-01",
            "2026-02-29T03:00:00Z",
            "2026-01-01T00:00:00+2400",
            "2098-05-01T10:00:00Z",
            "2026-01-01T20:01:02.14Z+06:00",
        ] {
            assert!(
                cloud_origin(&json!({"points":[{"captured_at":s}]}), "vm", 1_800_000_000).is_err()
            );
        }
        Ok(())
    }
}
