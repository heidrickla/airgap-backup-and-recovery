//! A full map already names the exact versions that survive a roll-up.
//! Promote those versions in place. Only the terminal lock can advertise the
//! longer lifetime, so extend it last. No new source point is invented.
use super::{
    b2::Publisher,
    commit_point::{self, Record},
    manifest::PackRef,
    txn,
};
use crate::{
    offsite::parse_rfc3339,
    store::crypto::{Keys, to_hex},
    util::{Res, rfc3339, stamp},
};
use rayon::prelude::*;
use std::collections::BTreeMap;

#[derive(Debug, serde::Serialize)]
pub(super) struct Report<'a> {
    run: &'a str,
    packs: usize,
    bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    inherited: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inherited_bytes: Option<u64>,
    until: u64,
    pack_until: u64,
}

impl<'a> Report<'a> {
    pub(super) fn new(
        point: &'a Record,
        previous: Option<&BTreeMap<String, PackRef>>,
        until: &str,
    ) -> Res<Self> {
        let mut bytes = 0u64;
        let mut inherited = 0;
        let mut inherited_bytes = 0;
        for pack in &point.packs {
            bytes = bytes
                .checked_add(pack.size)
                .ok_or("pack byte count overflow")?;
            if previous.and_then(|map| map.get(&pack.name)) == Some(pack) {
                inherited += 1;
                inherited_bytes += pack.size;
            }
        }
        let pack_until = txn::pack_deadline(until)?;
        Ok(Self {
            run: &point.run,
            packs: point.packs.len(),
            bytes,
            inherited: previous.map(|_| inherited),
            inherited_bytes: previous.map(|_| inherited_bytes),
            until: parse_rfc3339(until).ok_or("invalid roll-up deadline")?,
            pack_until: parse_rfc3339(&pack_until).ok_or("invalid pack deadline")?,
        })
    }

    pub(super) fn verified_line(&self) -> Res<String> {
        let report = serde_json::to_string(self).map_err(|e| e.to_string())?;
        Ok(format!("tree rollup verified: {report}"))
    }

    pub(super) fn publish(&self) -> Res<()> {
        println!("{}", self.verified_line()?);
        Ok(())
    }
}

pub(super) fn target(run: &str, days: &str, now: u64) -> Res<u64> {
    if !txn::valid_run(run) || !matches!(days, "30" | "90" | "365") {
        return Err("tree-rollup requires an exact run ID and 30, 90 or 365 days".into());
    }
    let captured = parse_rfc3339(&format!(
        "{}-{}-{}T{}:{}:{}Z",
        &run[..4],
        &run[4..6],
        &run[6..8],
        &run[9..11],
        &run[11..13],
        &run[13..15],
    ))
    .ok_or("invalid recovery point date")?;
    if stamp(captured) != run[..15] || captured > now {
        return Err("invalid or future recovery point date".into());
    }
    let until = captured + days.parse::<u64>().map_err(|e| e.to_string())? * 86_400;
    if until <= now {
        return Err("that retention window has already elapsed since capture".into());
    }
    Ok(until)
}

/// Authenticate the captured map once without changing any object.
pub(super) fn check_map(
    publisher: &Publisher,
    keys: &Keys,
    point: &Record,
    workers: &rayon::ThreadPool,
) -> Res<usize> {
    let desc = &point.descriptor;
    let data = publisher.read("repository.json", &desc.version)?;
    if data.len() as u64 != desc.size
        || to_hex(ring::digest::digest(&ring::digest::SHA256, &data).as_ref()) != desc.sha256
    {
        return Err("repository descriptor differs from the committed version".into());
    }
    txn::check_descriptor(&data, keys, &point.repository)?;
    let tree = commit_point::open_manifest(publisher, point, keys)?;
    if tree.packs != point.packs {
        return Err("roll-up pack closure differs from the authenticated manifest".into());
    }
    let needed = commit_point::extents(&tree);
    workers.install(|| {
        tree.packs
            .par_iter()
            .map(|pack| {
                let chunks = needed
                    .get(pack.name.as_str())
                    .ok_or("unused roll-up pack")?;
                commit_point::check_extents(publisher, keys, pack, chunks)
            })
            .try_reduce(|| 0usize, |a, b| Ok(a.max(b)))
    })
}

/// Check the authenticated source map, every referenced extent and the exact
/// terminal before changing any deadline. Retrying repeats only missing writes.
pub(super) fn protect(
    publisher: &Publisher,
    keys: &Keys,
    repository: &str,
    run: &str,
    requested: u64,
) -> Res<()> {
    let (point, version, actual) = commit_point::read_with_lock(publisher, repository, run)?;
    let terminal = format!("runs/{run}/success.json");
    let until = rfc3339(requested.max(actual));
    let pack_until = txn::pack_deadline(&until)?;

    let workers = rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .build()
        .map_err(|e| e.to_string())?;
    check_map(publisher, keys, &point, &workers)?;
    let report = Report::new(&point, None, &until)?;
    let desc = &point.descriptor;
    workers.install(|| {
        point.packs.par_iter().try_for_each(|pack| {
            publisher
                .verify_existing(&format!("packs/{}.pack", pack.name), pack, &pack_until)
                .map(|_| ())
        })
    })?;
    publisher.ensure_retention("repository.json", &desc.version, &until)?;
    publisher.ensure_retention(
        &format!("runs/{run}/tree.manifest"),
        &point.manifest.version,
        &until,
    )?;
    super::fault::hit("rollup_before_terminal")?;
    // A conflicting terminal would also make the normal restore path refuse this point.
    let (_, current) = commit_point::read(publisher, repository, run)?;
    if version != current {
        return Err("the terminal version changed during roll-up".into());
    }
    let held = publisher.ensure_retention(&terminal, &version, &until)?;
    super::fault::hit("rollup_after_terminal")?;
    let (_, latest, observed) = commit_point::read_with_lock(publisher, repository, run)?;
    if latest != version
        || parse_rfc3339(&held) != Some(requested.max(actual))
        || observed != requested.max(actual)
    {
        return Err(
            "terminal version or deadline changed during roll-up, retry to check all dependencies"
                .into(),
        );
    }
    report.publish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollup_deadlines_are_bound_to_capture_and_do_not_slide_on_retry() {
        let run = "20240229-120001-01234567";
        let t = parse_rfc3339("2024-02-29T12:00:01Z").unwrap();
        for days in [30, 90, 365] {
            let end = t + days * 86_400;
            let days = days.to_string();
            assert_eq!(target(run, &days, t).unwrap(), end);
            assert_eq!(target(run, &days, end - 1).unwrap(), end);
            assert!(target(run, &days, end).is_err());
        }
        assert!(target(run, "30", t - 1).is_err());
        for invalid in [
            "20240231-120001-01234567",
            "20240229-110099-01234567",
            "../point",
            "",
        ] {
            assert!(target(invalid, "30", t + 10 * 86_400).is_err());
        }
        for days in ["0", "030", "31", "-1", "366", "30.0", "30 "] {
            assert!(target(run, days, t).is_err());
        }
    }
}
