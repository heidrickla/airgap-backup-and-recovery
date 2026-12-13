//! Parsers for what the tools print: rclone listings, OVF descriptors, the run history, systemctl
//! and journal output, git counts and govc's VM info. Pure functions, tested on recorded samples.

use crate::model::{Run, VmRun};
use crate::timefmt;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};

#[derive(Deserialize, Debug, Clone)]
pub struct LsEntry {
    #[serde(rename = "Path")]
    pub path: String,
    #[serde(rename = "Size")]
    pub size: i64,
    #[serde(rename = "IsDir")]
    pub is_dir: bool,
    #[serde(rename = "ModTime", default)]
    pub modified: Option<String>,
    #[serde(rename = "ID", default)]
    pub id: Option<String>,
    #[serde(rename = "OrigID", default)]
    pub original_id: Option<String>,
}

pub fn lsjson(text: &str) -> Result<Vec<LsEntry>, String> {
    serde_json::from_str(text).map_err(|e| format!("rclone lsjson output unreadable: {e}"))
}

/// An export folder is `<8 digits>-<6 digits>`; anything else is not a recovery point.
pub fn is_stamp(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 15
        && b[8] == b'-'
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[9..].iter().all(u8::is_ascii_digit)
}

/// A partial export may have only the descriptor or only a disk.
pub fn vm_points(entries: &[LsEntry]) -> BTreeMap<String, Vec<&LsEntry>> {
    let mut out = BTreeMap::<String, Vec<&LsEntry>>::new();
    for entry in entries.iter().filter(|e| !e.is_dir) {
        if let Some((stamp, _)) = entry.path.split_once('/')
            && is_stamp(stamp)
            && timefmt::parse_stamp(stamp).is_some()
        {
            out.entry(stamp.to_string()).or_default().push(entry);
        }
    }
    out.retain(|_, files| {
        files.iter().any(|e| {
            e.path.ends_with(".ovf")
                || e.path.ends_with(".vmdk")
                || e.path.ends_with(".ovf.uploading")
        })
    });
    out
}

/// OVF references use paths relative to the export folder.
pub fn point_files(entries: &[&LsEntry]) -> Vec<(String, u64)> {
    entries
        .iter()
        .filter_map(|e| {
            let (_, name) = e.path.split_once('/')?;
            Some((name.to_string(), e.size.max(0) as u64))
        })
        .collect()
}

/// The files an OVF descriptor references (`<File ovf:href="...-disk-0.vmdk" .../>`).
pub fn ovf_hrefs(ovf: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = ovf;
    while let Some(i) = rest.find("ovf:href") {
        rest = &rest[i + "ovf:href".len()..];
        let t = rest.trim_start();
        let Some(t) = t.strip_prefix('=') else {
            continue;
        };
        let t = t.trim_start();
        let Some(t) = t.strip_prefix('"') else {
            continue;
        };
        if let Some(end) = t.find('"') {
            out.push(t[..end].to_string());
        }
    }
    out
}

/// The `.ovf` file of a point, when there is exactly one.
pub fn single_ovf(files: &[(String, u64)]) -> Option<&str> {
    let ovfs: Vec<&str> = files
        .iter()
        .map(|(p, _)| p.as_str())
        .filter(|p| p.ends_with(".ovf"))
        .collect();
    if ovfs.len() == 1 { Some(ovfs[0]) } else { None }
}

/// vm_image_backup.export_complete's rule: exactly one `.ovf`, and every file it references is
/// present beside it with a size.
pub fn export_complete(files: &[(String, u64)], ovf_text: &str) -> bool {
    let Some(ovf) = single_ovf(files) else {
        return false;
    };
    let refs = ovf_hrefs(ovf_text);
    if refs.is_empty() {
        return false;
    }
    let sizes: HashMap<&str, u64> = files.iter().map(|(p, s)| (p.as_str(), *s)).collect();
    let folder = ovf.rsplit_once('/').map(|(f, _)| f).unwrap_or("");
    refs.iter().all(|h| {
        let key = if folder.is_empty() {
            h.clone()
        } else {
            format!("{folder}/{h}")
        };
        sizes.get(key.as_str()).copied().unwrap_or(0) > 0
    })
}

/// `vcsa-8.0.3.00900-20261025-130008.tar.enc` -> (version, epoch).
pub fn vcsa_archive(name: &str) -> Option<(String, i64)> {
    let core = name.strip_prefix("vcsa-")?.strip_suffix(".tar.enc")?;
    let (version, stamp) = core.rsplit_once('-').and_then(|(a, time)| {
        let (v, date) = a.rsplit_once('-')?;
        Some((v, format!("{date}-{time}")))
    })?;
    if version.is_empty() || !version.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    Some((version.to_string(), timefmt::parse_stamp(&stamp)?))
}

/// UCM archives carry a UTC timestamp and may append microseconds and a UUID fragment.
pub fn ucm_backup_time(name: &str) -> Option<i64> {
    let core = name.strip_prefix("ucm_backup_")?.strip_suffix(".ucmbkp")?;
    let mut parts = core.splitn(3, '_');
    let date = parts.next()?;
    let time = parts.next()?;
    if let Some(suffix) = parts.next() {
        let (microseconds, archive_id) = suffix.split_once('_')?;
        if microseconds.len() != 6
            || !microseconds.bytes().all(|byte| byte.is_ascii_digit())
            || archive_id.len() != 12
            || !archive_id.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return None;
        }
    }
    timefmt::parse_stamp(&format!("{date}-{time}"))
}

#[derive(Deserialize, Debug, Clone, PartialEq)]
pub struct JobRow {
    pub job: String,
    #[serde(default)]
    pub result: String,
    #[serde(default)]
    pub exit: String,
    pub started_epoch: i64,
    #[serde(default)]
    pub duration_s: Option<i64>,
}

/// runs.jsonl: job rows (with `job`) and per-VM rows (`kind: "vm"`). A torn line is skipped.
pub fn runs_jsonl(text: &str) -> (Vec<JobRow>, Vec<VmRun>) {
    let mut jobs = Vec::new();
    let mut vms = Vec::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        if v.get("kind").and_then(|k| k.as_str()) == Some("vm") {
            let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
            if let Some(run_epoch) = v.get("run_epoch").and_then(|x| x.as_i64()) {
                vms.push(VmRun {
                    vm: s("vm"),
                    run_epoch,
                    outcome: s("outcome"),
                    detail: s("detail"),
                });
            }
        } else if v.get("job").is_some()
            && let Ok(row) = serde_json::from_value::<JobRow>(v)
        {
            jobs.push(row);
        }
    }
    (jobs, vms)
}

/// One run per started_epoch per job (the poller can append the same run again), oldest first.
pub fn history_runs(rows: &[JobRow], job: &str) -> Vec<Run> {
    let mut by_start: BTreeMap<i64, Run> = BTreeMap::new();
    for r in rows.iter().filter(|r| r.job == job) {
        by_start.insert(
            r.started_epoch,
            Run {
                started: r.started_epoch,
                duration_s: r.duration_s,
                result: r.result.clone(),
                exit: r.exit.clone(),
            },
        );
    }
    by_start.into_values().collect()
}

/// Newest outcome per VM: the terminal row of the newest run seen for that VM.
pub fn latest_vm_runs(rows: &[VmRun]) -> Vec<VmRun> {
    let mut best: BTreeMap<String, VmRun> = BTreeMap::new();
    for r in rows {
        let keep = match best.get(&r.vm) {
            None => true,
            Some(b) => {
                r.run_epoch > b.run_epoch || (r.run_epoch == b.run_epoch && r.outcome != "started")
            }
        };
        if keep {
            best.insert(r.vm.clone(), r.clone());
        }
    }
    best.into_values().collect()
}

/// `systemctl show` output for one or more units: blocks separated by blank lines.
pub fn systemctl_show(text: &str) -> Vec<HashMap<String, String>> {
    let mut out = Vec::new();
    let mut cur = HashMap::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            // TimersCalendar can repeat; keep every value.
            cur.entry(k.to_string())
                .and_modify(|e: &mut String| {
                    e.push('\n');
                    e.push_str(v);
                })
                .or_insert_with(|| v.to_string());
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// systemd timestamps: `@1794719845`, or `Mon 2026-11-16 05:26:44 UTC`. Empty and `n/a` are None.
pub fn systemd_time(s: &str) -> Option<i64> {
    let s = s.trim();
    if let Some(n) = s.strip_prefix('@') {
        return n.split('.').next()?.parse().ok();
    }
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() == 4 && parts[3] == "UTC" {
        return timefmt::parse_iso(&format!("{} {}", parts[1], parts[2]));
    }
    None
}

/// `{ OnCalendar=*-*-* 05:15:00 ; next_elapse=@1794806100 }` -> the calendar specs.
pub fn calendars(timers_calendar: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = timers_calendar;
    while let Some(i) = rest.find("OnCalendar=") {
        rest = &rest[i + "OnCalendar=".len()..];
        let end = rest
            .find(" ;")
            .or_else(|| rest.find('}'))
            .unwrap_or(rest.len());
        out.push(rest[..end].trim().to_string());
    }
    out
}

/// `{ OnUnitActiveUSec=30min ; next_elapse=... }` -> `OnUnitActiveUSec=30min`.
pub fn monotonic(timers_monotonic: &str) -> Vec<String> {
    timers_monotonic
        .split('{')
        .filter_map(|b| b.split(';').next())
        .map(|s| s.trim().trim_end_matches('}').trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

const MSG_STARTING: &str = "7d4958e842da4a758f6c1cdc7b36dcc5";
const MSG_JOB_DONE: &str = "39f53479d3a045ac8e11786248231fbf";
const MSG_STOPPED: &str = "be02cf6855d2428ba40df7e9d022f03d";
const MSG_PROCESS_EXIT: &str = "98e322203f7a4ed290d09fe03c09fe15";

/// Runs from systemd's own records in the journal (`journalctl -u X _PID=1 -o json`): each
/// "Starting" paired with the next record that carries a JOB_RESULT. A oneshot that succeeds
/// ends with the job-done record; one that fails ends with "Failed to start", the stopped record.
pub fn journal_runs(text: &str) -> Vec<Run> {
    let mut runs = Vec::new();
    let mut open: Option<i64> = None;
    let mut exit = String::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("");
        let Ok(us) = s("__REALTIME_TIMESTAMP").parse::<i64>() else {
            continue;
        };
        let t = us / 1_000_000;
        match s("MESSAGE_ID") {
            MSG_STARTING => {
                open = Some(t);
                exit.clear();
            }
            MSG_PROCESS_EXIT => exit = s("EXIT_STATUS").to_string(),
            MSG_JOB_DONE | MSG_STOPPED if !s("JOB_RESULT").is_empty() => {
                if let Some(start) = open.take() {
                    let result = match s("JOB_RESULT") {
                        "done" => "success".to_string(),
                        "" => "unknown".to_string(),
                        other => other.to_string(),
                    };
                    runs.push(Run {
                        started: start,
                        duration_s: Some(t - start),
                        result,
                        exit: std::mem::take(&mut exit),
                    });
                }
            }
            _ => {}
        }
    }
    if let Some(start) = open {
        runs.push(Run {
            started: start,
            duration_s: None,
            result: "running".into(),
            exit: String::new(),
        });
    }
    runs
}

/// `git count-objects -v` -> (size-pack bytes, loose size bytes). git prints KiB.
pub fn count_objects(text: &str) -> Option<(u64, u64)> {
    let mut pack = None;
    let mut loose = None;
    for line in text.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let n = v.trim().parse::<u64>().ok();
            match k.trim() {
                "size-pack" => pack = n,
                "size" => loose = n,
                _ => {}
            }
        }
    }
    Some((pack? * 1024, loose? * 1024))
}

/// Sum of `%(objectsize)` lines.
pub fn sum_sizes(text: &str) -> Option<u64> {
    let mut total = 0u64;
    let mut any = false;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        total += line.trim().parse::<u64>().ok()?;
        any = true;
    }
    any.then_some(total)
}

/// govc `vm.info -json` -> name -> (committed, committed + uncommitted).
pub fn vm_storage(text: &str) -> HashMap<String, (u64, u64)> {
    let mut out = HashMap::new();
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
        return out;
    };
    for vm in v
        .get("virtualMachines")
        .and_then(|x| x.as_array())
        .into_iter()
        .flatten()
    {
        let name = vm.get("name").and_then(|x| x.as_str());
        let st = vm.pointer("/summary/storage");
        let committed = st.and_then(|s| s.get("committed")).and_then(|x| x.as_u64());
        let uncommitted = st
            .and_then(|s| s.get("uncommitted"))
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        if let (Some(n), Some(c)) = (name, committed)
            && c > 0
        {
            out.insert(n.to_string(), (c, c + uncommitted));
        }
    }
    out
}

/// Where a VM lives, for deploying a copy beside it.
#[derive(Debug, PartialEq)]
pub struct Placement {
    pub datastore: String,
    pub host_ref: String,
    pub pool_ref: String,
    pub folder_ref: String,
}

pub fn vm_placement(text: &str) -> Option<Placement> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    let vm = v.get("virtualMachines")?.as_array()?.first()?;
    let r = |p: &str| -> Option<String> {
        let x = vm.pointer(p)?;
        Some(
            x.get("value")
                .and_then(|y| y.as_str())
                .or(x.as_str())?
                .to_string(),
        )
    };
    let vmx = vm.pointer("/config/files/vmPathName")?.as_str()?;
    let ds = vmx.strip_prefix('[')?.split_once(']')?.0.trim().to_string();
    Some(Placement {
        datastore: ds,
        host_ref: r("/runtime/host")?,
        pool_ref: r("/resourcePool")?,
        folder_ref: r("/parent")?,
    })
}

/// govc `vm.info -json <name>` names no VM.
pub fn vm_absent(text: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .map(|v| {
            v.get("virtualMachines")
                .map(|x| x.is_null() || x.as_array().is_some_and(|a| a.is_empty()))
                .unwrap_or(false)
        })
        .unwrap_or(false)
}

/// The networks an OVF names (`<Network ovf:name="IoT-VLAN52">`).
pub fn ovf_networks(ovf: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = ovf;
    while let Some(i) = rest.find("<Network ovf:name=\"") {
        rest = &rest[i + "<Network ovf:name=\"".len()..];
        if let Some(end) = rest.find('"') {
            out.push(rest[..end].to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const CERTMANAGER: &str = include_str!("../tests/samples/lsjson-certmanager.json");
    const OVF: &str = include_str!("../tests/samples/certmanager.ovf");
    const VCENTER: &str = include_str!("../tests/samples/lsjson-vcenter-dr.json");
    const RUNS: &str = include_str!("../tests/samples/runs.jsonl");
    const JOURNAL: &str = include_str!("../tests/samples/journal-vcsa-offsite.json");
    const SHOW: &str = include_str!("../tests/samples/systemctl-show.txt");
    const VMINFO: &str = include_str!("../tests/samples/vminfo.json");

    #[test]
    fn certmanager_points_are_complete() {
        let entries = lsjson(CERTMANAGER).unwrap();
        let pts = vm_points(&entries);
        assert_eq!(
            pts.keys().cloned().collect::<Vec<_>>(),
            ["20261108-231112", "20261115-110005"]
        );
        for files in pts.values() {
            assert_eq!(files.len(), 2);
            assert!(export_complete(&point_files(files), OVF));
        }
        let size: i64 = pts["20261115-110005"].iter().map(|f| f.size).sum();
        assert_eq!(size, 3_254_297_088 + 10_716);
    }

    #[test]
    fn completeness_rule() {
        let ok = vec![
            (
                "zz-imgexport-CertManager/zz-imgexport-CertManager.ovf".to_string(),
                10716,
            ),
            (
                "zz-imgexport-CertManager/zz-imgexport-CertManager-disk-0.vmdk".to_string(),
                5,
            ),
        ];
        assert!(export_complete(&ok, OVF));
        // A killed upload leaves the .ovf and no disk.
        assert!(!export_complete(&ok[..1], OVF));
        // A zero-length disk is not a disk.
        let zero = vec![ok[0].clone(), (ok[1].0.clone(), 0)];
        assert!(!export_complete(&zero, OVF));
        // Two descriptors, or none, is not one export.
        let two = vec![ok[0].clone(), ok[1].clone(), ("x/y.ovf".to_string(), 3)];
        assert!(!export_complete(&two, OVF));
        assert!(!export_complete(&ok[1..], OVF));
        // A descriptor naming no files proves nothing.
        assert!(!export_complete(&ok, "<Envelope/>"));
    }

    #[test]
    fn noise_is_not_a_point() {
        let e = lsjson(r#"[{"Path":"2026/07/24 03:45:30 NOTICE","Size":-1,"IsDir":true},{"Path":"nkp","Size":-1,"IsDir":true}]"#).unwrap();
        assert!(vm_points(&e).is_empty());
    }

    #[test]
    fn dated_folders_need_evidence_of_a_vm_export() {
        let mut entries = lsjson(
            r#"[
            {"Path":"20261201-000000","Size":-1,"IsDir":true},
            {"Path":"20261202-000000","Size":44,"IsDir":false},
            {"Path":"20261203-000000/photo.jpg","Size":44,"IsDir":false},
            {"Path":"20261204-000000/some.ovf","Size":-1,"IsDir":true},
            {"Path":"20261205-000000/guest/disk.vmdk","Size":0,"IsDir":false},
            {"Path":"20261206-000000/guest.ovf","Size":9,"IsDir":false},
            {"Path":"20261207-000000/guest.ovf.uploading","Size":9,"IsDir":false}
        ]"#,
        )
        .unwrap();
        for _ in 0..entries.len() {
            let pts = vm_points(&entries);
            assert_eq!(
                pts.keys().collect::<Vec<_>>(),
                ["20261205-000000", "20261206-000000", "20261207-000000"]
            );
            entries.rotate_left(1);
        }
    }

    #[test]
    fn hrefs_and_networks() {
        assert_eq!(ovf_hrefs(OVF), ["zz-imgexport-CertManager-disk-0.vmdk"]);
        assert_eq!(
            ovf_hrefs(r#"<File ovf:href = "a.vmdk"/><File ovf:href="b.nvram"/>"#),
            ["a.vmdk", "b.nvram"]
        );
        assert_eq!(ovf_networks(OVF), ["IoT-VLAN52"]);
    }

    #[test]
    fn vcenter_archives() {
        let e = lsjson(VCENTER).unwrap();
        let a: Vec<_> = e
            .iter()
            .filter(|x| !x.is_dir)
            .filter_map(|x| vcsa_archive(&x.path))
            .collect();
        assert_eq!(a.len(), 3);
        assert_eq!(a[0].0, "8.0.3.00900");
        assert_eq!(timefmt::iso(a[2].1), "2026-11-08T14:00:09Z");
        assert_eq!(vcsa_archive("vcsa-x-20261108-140009.tar.enc"), None);
    }

    #[test]
    fn ucm_archives_keep_legacy_and_current_timestamps() {
        for name in [
            "ucm_backup_20261210_154432.ucmbkp",
            "ucm_backup_20261210_154432_228743_a4178d057988.ucmbkp",
        ] {
            assert_eq!(
                ucm_backup_time(name).map(timefmt::iso),
                Some("2026-12-10T15:44:32Z".into())
            );
        }
        for name in [
            "ucm_backup_20261210_154432_228743.ucmbkp",
            "ucm_backup_20261210_154432_22874x_a4178d057988.ucmbkp",
            "ucm_backup_20261210_154432_228743_a4178d05798z.ucmbkp",
            "ucm_backup_20261210_154432_228743_a4178d057988.ucmbkp.tmp",
        ] {
            assert_eq!(ucm_backup_time(name), None, "{name}");
        }
    }

    #[test]
    fn run_history() {
        let (jobs, vms) = runs_jsonl(RUNS);
        let mirror = history_runs(&jobs, "git-mirror-backup");
        assert!(mirror.len() >= 3);
        assert!(mirror.windows(2).all(|w| w[0].started < w[1].started));
        assert_eq!(mirror.last().unwrap().exit, "2");
        let latest = latest_vm_runs(&vms);
        let auth = latest.iter().find(|r| r.vm == "authentik").unwrap();
        assert_eq!(auth.outcome, "success");
        // A torn final line is skipped, not fatal.
        let (j, _) = runs_jsonl(&format!("{RUNS}\n{{\"job\": \"x\", \"start"));
        assert_eq!(j.len(), jobs.len());
    }

    #[test]
    fn journal_pairs() {
        let runs = journal_runs(JOURNAL);
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].result, "success");
        assert_eq!(runs[0].duration_s, Some(31));
        assert_eq!(runs[1].duration_s, Some(761));
    }

    #[test]
    fn journal_failed_oneshot_is_not_running() {
        let rec = |us: i64, id: &str, extra: &str| {
            format!("{{\"__REALTIME_TIMESTAMP\":\"{us}\",\"MESSAGE_ID\":\"{id}\"{extra}}}\n")
        };
        let text = [
            rec(1_000_000, MSG_STARTING, ""),
            rec(2_000_000, MSG_PROCESS_EXIT, ",\"EXIT_STATUS\":\"1\""),
            rec(
                2_000_100,
                "d9b373ed55a64feb8242e02dbe79a49c",
                ",\"UNIT_RESULT\":\"exit-code\"",
            ),
            rec(2_000_200, MSG_STOPPED, ",\"JOB_RESULT\":\"failed\""),
        ]
        .concat();
        let runs = journal_runs(&text);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].result, "failed");
        assert_eq!(runs[0].exit, "1");
        assert_eq!(runs[0].duration_s, Some(1));
    }

    #[test]
    fn systemctl_blocks() {
        let b = systemctl_show(SHOW);
        let timer = b
            .iter()
            .find(|m| m.get("Id").map(String::as_str) == Some("git-mirror-backup.timer"))
            .unwrap();
        assert_eq!(calendars(&timer["TimersCalendar"]), ["*-*-* 05:15:00"]);
        assert_eq!(
            systemd_time(&timer["NextElapseUSecRealtime"]).map(timefmt::iso),
            Some("2026-11-16T05:26:44Z".into())
        );
        let svc = b
            .iter()
            .find(|m| m.get("Id").map(String::as_str) == Some("git-mirror-backup.service"))
            .unwrap();
        assert_eq!(
            systemd_time(&svc["ExecMainStartTimestamp"]),
            Some(1794719845)
        );
        assert_eq!(systemd_time("n/a"), None);
        let retry = b
            .iter()
            .find(|m| m.get("Id").map(String::as_str) == Some("job-retry.timer"))
            .unwrap();
        assert_eq!(
            monotonic(&retry["TimersMonotonic"]),
            ["OnUnitActiveUSec=30min", "OnBootUSec=5min"]
        );
        assert_eq!(
            calendars("{ OnCalendar=Sun *-*-* 05:00:00 America/Chicago ; next_elapse=@1 }"),
            ["Sun *-*-* 05:00:00 America/Chicago"]
        );
    }

    #[test]
    fn git_counts() {
        let t = "count: 2\nsize: 8\nin-pack: 1115\npacks: 1\nsize-pack: 677\nprune-packable: 0\n";
        assert_eq!(count_objects(t), Some((677 * 1024, 8 * 1024)));
        assert_eq!(count_objects("garbage"), None);
        assert_eq!(sum_sizes("10\n20\n"), Some(30));
        assert_eq!(sum_sizes(""), None);
        assert_eq!(sum_sizes("10\nx\n"), None);
    }

    #[test]
    fn govc_info() {
        let s = vm_storage(VMINFO);
        assert_eq!(
            s["CertManager"],
            (11_371_742_736, 11_371_742_736 + 35_959_865_344)
        );
        let p = vm_placement(VMINFO).unwrap();
        assert_eq!(p.datastore, "esxi-3");
        assert_eq!(p.host_ref, "host-1017");
        assert!(vm_absent(r#"{"virtualMachines":null}"#));
        assert!(!vm_absent(VMINFO));
    }
}
