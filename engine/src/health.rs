//! The `health` block of `backups.json`: free space on the three disks, how GC is doing, packs in
//! quarantine and damaged snapshots, and `alerts`, plain sentences for the command line and the
//! log (the console derives its own keyed alerts from the fields).

use std::path::Path;

use serde_json::{Value, json};

use crate::paths::STATE_DIR;
use crate::store::{Damage, Repo};
use crate::util::{read_json, unix_now};

/// A GC that has not finished for this long is an alert (it runs every night).
pub const GC_STALE_SECS: u64 = 3 * 86_400;
/// A GC deferred for this long is an alert.
pub const DEFER_ALERT_SECS: u64 = 2 * 86_400;

pub fn report(repo: &Repo) -> Value {
    let gc = read_json(&Path::new(STATE_DIR).join("gc.json"));
    build(
        crate::space::report(),
        gc,
        repo.damage(),
        serde_json::to_value(&repo.bad_packs).unwrap_or(Value::Null),
        repo.quarantined(),
        unix_now(),
    )
}

/// Seconds since the Unix epoch of an RFC 3339 UTC time as `util::rfc3339` writes it.
pub fn parse_rfc3339(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() != 20 || b[4] != b'-' || b[10] != b'T' || b[19] != b'Z' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let (hh, mm, ss) = (n(11..13)?, n(14..16)?, n(17..19)?);
    // Howard Hinnant's days_from_civil.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + hh * 3600 + mm * 60 + ss).ok()
}

fn age(v: &Value, now: u64) -> Option<u64> {
    v.as_str()
        .and_then(parse_rfc3339)
        .map(|t| now.saturating_sub(t))
}

pub fn build(
    space: Value,
    gc: crate::util::Res<Option<Value>>,
    damage: Damage,
    unreadable_packs: Value,
    quarantined: Vec<Value>,
    now: u64,
) -> Value {
    let mut alerts: Vec<String> = Vec::new();
    for (_, d) in space.as_object().into_iter().flatten() {
        match d["level"].as_str() {
            Some("low") | Some("full") => alerts.push(format!(
                "the {} has {} GB free ({}; refused below {} GB)",
                d["label"].as_str().unwrap_or("?"),
                crate::util::gb(d["free_bytes"].as_u64().unwrap_or(0)),
                d["level"].as_str().unwrap_or("?"),
                crate::util::gb(d["floor_bytes"].as_u64().unwrap_or(0)),
            )),
            Some("unmounted") => alerts.push(format!(
                "the {} is not mounted",
                d["label"].as_str().unwrap_or("?")
            )),
            Some("unreadable") => alerts.push(format!(
                "the free space of the {} could not be read: {}",
                d["label"].as_str().unwrap_or("?"),
                d["error"].as_str().unwrap_or("?")
            )),
            _ => {}
        }
    }
    let gc_block = match gc {
        Err(e) => {
            alerts.push(e.clone());
            json!({"error": e})
        }
        Ok(None) => json!({"last_finished": null}),
        Ok(Some(g)) => {
            let finished_age = age(&g["last_finished"], now);
            let deferred_age = age(&g["deferred_since"], now);
            if let Some(a) = finished_age.filter(|a| *a > GC_STALE_SECS) {
                alerts.push(format!(
                    "garbage collection has not finished for {} days",
                    a / 86_400
                ));
            }
            if let Some(a) = deferred_age.filter(|a| *a > DEFER_ALERT_SECS) {
                alerts.push(format!(
                    "garbage collection deferred for {} days: {}",
                    a / 86_400,
                    g["deferred_reason"].as_str().unwrap_or("?")
                ));
            }
            if let Some(s) = g["blocked"]["snapshot"].as_str() {
                alerts.push(format!(
                    "garbage collection blocked by snapshot {s}: {}",
                    g["blocked"]["error"].as_str().unwrap_or("?")
                ));
            }
            if g["failing_since"].is_string() {
                alerts.push(format!(
                    "garbage collection fails: {}",
                    g["last_error"].as_str().unwrap_or("?")
                ));
            }
            json!({
                "last_finished": g["last_finished"], "age_seconds": finished_age,
                "deferred_since": g["deferred_since"], "deferred_seconds": deferred_age,
                "deferred_reason": g["deferred_reason"], "failing_since": g["failing_since"],
                "last_error": g["last_error"], "mounted": g["mounted"],
                "blocked": g["blocked"], "blocked_since": g["blocked_since"],
                "compaction_skipped": g["last"]["gc"]["compaction_skipped"],
                "last": g["last"],
            })
        }
    };
    if !quarantined.is_empty() {
        alerts.push(format!(
            "{} pack(s) in quarantine: {}",
            quarantined.len(),
            quarantined
                .iter()
                .filter_map(|q| q["name"].as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let n_bad = unreadable_packs.as_array().map_or(0, Vec::len);
    if n_bad > 0 {
        alerts.push(format!("{n_bad} pack(s) could not be loaded"));
    }
    for d in &damage.damaged {
        alerts.push(format!(
            "snapshot {} is damaged: {} chunk(s) missing",
            d.snapshot, d.missing_chunks
        ));
    }
    for u in &damage.unreadable {
        alerts.push(format!(
            "snapshot {} cannot be read: {}",
            u.snapshot, u.error
        ));
    }
    json!({
        "space": space,
        "gc": gc_block,
        "quarantined_packs": quarantined,
        "unreadable_packs": unreadable_packs,
        "damaged_snapshots": damage.damaged,
        "unreadable_snapshots": damage.unreadable,
        "alerts": alerts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::rfc3339;

    /// Every key of `fixture` is in `engine`, recursively (the first element of arrays).
    fn assert_keys_written(fixture: &Value, engine: &Value, path: &str) {
        match (fixture, engine) {
            (Value::Object(f), Value::Object(e)) => {
                for (k, v) in f {
                    let Some(x) = e.get(k) else {
                        panic!(
                            "the console's fixture has {path}.{k}, which the engine never writes; the engine has {:?}",
                            e.keys().collect::<Vec<_>>()
                        );
                    };
                    assert_keys_written(v, x, &format!("{path}.{k}"));
                }
            }
            (Value::Array(f), Value::Array(e)) if !f.is_empty() => {
                assert!(!e.is_empty(), "{path}: the engine wrote an empty list");
                assert_keys_written(&f[0], &e[0], &format!("{path}[0]"));
            }
            (Value::Null, _) | (_, Value::Null) => {}
            (f, e) => assert_eq!(
                std::mem::discriminant(f),
                std::mem::discriminant(e),
                "{path}: the fixture has {f}, the engine writes {e}"
            ),
        }
    }

    /// The console's alert tests read console/tests/samples/engine-robust/backups.json. Its
    /// `health` and `leftovers` are held here to what this engine writes, built through the real
    /// code: a damaged pack quarantined by GC, a damaged and an unreadable snapshot, gc.json from
    /// `gc_record`, the disks from `disk_report`, and a leftover from a journal.
    #[test]
    fn the_console_fixture_holds_only_fields_the_engine_writes() {
        use crate::store::tests::{backup, pack_of, reopen, small_repo};
        use crate::testdir::TempDir;
        let fixture: Value = serde_json::from_slice(
            &std::fs::read(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../console/tests/samples/engine-robust/backups.json"),
            )
            .unwrap(),
        )
        .unwrap();
        let t = TempDir::new("console-contract");
        let mut repo = small_repo(&t);
        let a = backup(
            &mut repo,
            "vm",
            "20261115-070000",
            &[("disk0.raw", &crate::hash::pseudo_random(40, 600 * 1024))],
        );
        let gone = backup(
            &mut repo,
            "other",
            "20261115-070000",
            &[("disk0.raw", &crate::hash::pseudo_random(41, 300 * 1024))],
        );
        let bad = pack_of(&repo, &a);
        let f = std::fs::OpenOptions::new().write(true).open(&bad).unwrap();
        f.set_len(f.metadata().unwrap().len() / 2).unwrap();
        drop(f);
        let mut repo = reopen(&t);
        let unreadable_packs = serde_json::to_value(&repo.bad_packs).unwrap();
        repo.delete_snapshot(&a.name()).unwrap();
        repo.gc().unwrap();
        repo.save_snapshot(&a).unwrap();
        std::fs::write(
            t.0.join("snapshots").join(format!("{}.snap", gone.name())),
            b"not a manifest",
        )
        .unwrap();
        let now = 1_800_000_000;
        let deferred = Ok(json!({"gc": {"deferred": "x is mounted but its manifest is gone"}}));
        let gc = crate::backup::gc_record(None, &deferred, &["x".into()], now - 3 * 86_400);
        let gc = crate::backup::gc_record(Some(gc), &Err("gc stopped".into()), &["x".into()], now);
        let space = json!({
            "store": crate::space::disk_report(&crate::space::STORE, Ok((20_000_000_000, 300_000_000_000))),
            "root": crate::space::disk_report(&crate::space::ROOT, Ok((5_000_000_000, 19_700_000_000))),
            "scratch": crate::space::unmounted_report(&crate::space::SCRATCH),
        });
        let h = build(
            space,
            Ok(Some(gc)),
            repo.damage(),
            unreadable_packs,
            repo.quarantined(),
            now,
        );
        for k in [
            "quarantined_packs",
            "unreadable_packs",
            "damaged_snapshots",
            "unreadable_snapshots",
        ] {
            assert!(!h[k].as_array().unwrap().is_empty(), "{k} not exercised");
        }
        assert_keys_written(&fixture["health"], &h, "health");

        let j = crate::journal::Journal::at(&t.0.join("journal"));
        let mut r = crate::journal::Row::new("started", "backup-20261115-120000-4242");
        r.cmd = Some("backup".into());
        r.pid = Some(1);
        r.pid_start = Some(1);
        r.boot = Some("another boot".into());
        j.append(&r).unwrap();
        let mut r = crate::journal::Row::new("acquired", "backup-20261115-120000-4242");
        r.id = Some(1);
        r.res = Some(crate::journal::Resource::ProxyDisk {
            proxy: "airgap-proxy-192.0.2.12".into(),
            file: "[ds1] secrets/secrets.vmdk".into(),
            link: false,
        });
        j.append(&r).unwrap();
        let mut r = crate::journal::Row::new("cleanup-failed", "backup-20261115-120000-4242");
        r.id = Some(1);
        r.error = Some("[unknown] device.remove: connection reset".into());
        j.append(&r).unwrap();
        let left = json!(crate::journal::leftovers(&j).unwrap());
        assert_keys_written(&fixture["leftovers"], &left, "leftovers");
    }

    #[test]
    fn times_parse_back() {
        for t in [0, 951_782_400, 1_794_706_200, 1_800_000_123] {
            assert_eq!(parse_rfc3339(&rfc3339(t)), Some(t));
        }
        assert_eq!(parse_rfc3339("2026-11-16"), None);
    }

    #[test]
    fn alerts_name_what_needs_attention() {
        let now = 1_800_000_000;
        let space = json!({
            "store": {"label": "store disk /var/backups/vmimages", "level": "full", "free_bytes": 9_000_000_000u64, "floor_bytes": 15_000_000_000u64},
            "root": {"label": "root disk /", "level": "ok", "free_bytes": 11_000_000_000u64},
        });
        let last = json!({"gc":{"bytes_freed":0}, "rollup":{
            "obsolete_points":0,"shared_chunks_kept":9,"authenticated_pack_indexes":2
        }});
        let gc = Ok(Some(json!({
            "last_finished": rfc3339(now - 4 * 86_400),
            "deferred_since": rfc3339(now - 3 * 86_400),
            "deferred_reason": "x is mounted but its manifest is gone",
            "last": last,
        })));
        let damage = Damage {
            damaged: vec![crate::store::Damaged {
                snapshot: "20261116-070000_secrets".into(),
                missing_chunks: 3,
            }],
            unreadable: vec![],
        };
        let h = build(
            space,
            gc,
            damage,
            json!([]),
            vec![json!({"name": "ab12"})],
            now,
        );
        let a: Vec<&str> = h["alerts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap())
            .collect();
        assert_eq!(a.len(), 5, "{a:?}");
        assert!(a[0].contains("store disk") && a[0].contains("full"));
        assert!(a.iter().any(|x| x.contains("not finished for 4 days")));
        assert!(a.iter().any(|x| x.contains("deferred for 3 days")));
        assert!(a.iter().any(|x| x.contains("quarantine: ab12")));
        assert!(a.iter().any(|x| x.contains("20261116-070000_secrets")));
        assert_eq!(h["gc"]["deferred_seconds"], 3 * 86_400);
        assert_eq!(h["gc"]["last"], last);
        // Healthy: no alert.
        let ok = build(
            json!({"store": {"level": "ok"}}),
            Ok(Some(json!({"last_finished": rfc3339(now - 3600)}))),
            Damage::default(),
            json!([]),
            vec![],
            now,
        );
        assert!(ok["alerts"].as_array().unwrap().is_empty());
        // An unreadable gc.json is itself an alert.
        let bad = build(
            json!({}),
            Err("state file gc.json is unreadable".into()),
            Damage::default(),
            json!([]),
            vec![],
            now,
        );
        assert_eq!(bad["alerts"][0], "state file gc.json is unreadable");
    }
}
