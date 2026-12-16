use super::*;
use crate::{engine::EngineView, model::Inventory, serve::api::UnitInfo};
use ring::digest::{Context, SHA256};
use serde_json::{Value, json};

const LABEL: usize = 120;
const MAX_MEMBERS: usize = 24;
const MAX_REPOS: usize = 128;

pub(super) fn key(parts: &[&str]) -> String {
    let mut digest = Context::new(&SHA256);
    for part in parts {
        digest.update(&(part.len() as u64).to_be_bytes());
        digest.update(part.as_bytes());
    }
    digest.finish().as_ref()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(super) fn key_ok(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Deliberately collect selected display labels only. No command lines, messages, paths or settings.
fn label(text: &str) -> String {
    text.char_indices()
        .take_while(|(at, c)| at + c.len_utf8() <= LABEL)
        .map(|(_, c)| c)
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .into()
}

fn text(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.trim().is_empty())
}

fn name(value: &Value, default: &str) -> String {
    text(value)
        .map(label)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.into())
}

fn values(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn values_on(value: &Value, max: usize) -> impl Iterator<Item = &Value> {
    values(value).take(max)
}

fn at(value: &Value, now: i64) -> Option<i64> {
    value.as_i64().filter(|v| (1..=now).contains(v))
}

fn valid_time(value: Option<i64>, now: i64) -> Option<i64> {
    value.filter(|v| (1..=now).contains(v))
}

fn fresh(value: i64, t: i64, ttl: i64) -> bool {
    (1..=t).contains(&value) && t - value <= ttl
}

fn point_id(value: &Value) -> Option<String> {
    text(value)
        .filter(|s| s.len() <= 256 && !s.contains(['/', '\\']) && !s.chars().any(char::is_control))
        .map(str::to_owned)
}

fn boot_check(value: &Value) -> Option<String> {
    match value.as_str()? {
        s @ ("ok" | "pass" | "passed" | "fail" | "failed" | "success" | "unverified") => {
            Some(s.into())
        }
        _ => None,
    }
}

fn workload_status(value: &Value) -> String {
    match value.as_str() {
        Some(s @ ("current" | "overdue" | "missing" | "not_observed")) => s.into(),
        _ => "unknown".into(),
    }
}

fn workload(
    row: &Value,
    t: i64,
    identities: &BTreeMap<(&str, &str), String>,
    policy_evidence: bool,
) -> Option<Workload> {
    let source = text(&row["source"])?;
    let object = text(&row["object"])?;
    let id = identities
        .get(&(source, object))
        .cloned()
        .unwrap_or_else(|| key(&["workload", source, object]));
    let point = &row["latest"];
    let status = match row["status"].as_str() {
        Some("current" | "overdue") if !policy_evidence => "unknown".into(),
        _ => workload_status(&row["status"]),
    };
    let policy = policy_evidence.then_some(&row["policy"]);
    Some(Workload {
        id,
        name: name(&row["name"], "Unnamed workload"),
        source: name(&row["source_label"], "Source"),
        platform: name(&row["platform"], "Unknown platform"),
        status,
        configuration_only: row["configuration_only"] == true,
        jobs: values_on(&row["jobs"], 12)
            .filter_map(|job| text(&job["name"]).map(label))
            .collect(),
        job_ids: values_on(&row["jobs"], 12)
            .filter_map(|job| text(&job["id"]).map(|id| key(&["job", id])))
            .collect(),
        automatic: values(&row["jobs"]).any(|job| job["automatic_active"] == true),
        max_age_hours: policy.and_then(|p| p["max_age_hours"].as_u64()),
        retention_days: policy.and_then(|p| p["retention_days"].as_u64()),
        retention_met: policy.and_then(|_| row["retention_met"].as_bool()),
        retained: row["retained_points"].as_u64(),
        latest: at(&point["time"], t),
        point: point_id(&point["id"]),
        boot_check: boot_check(&point["boot_check"]),
        controller: row["domain_controller"] == true,
        source_valid_until: row["source_valid_until"]
            .as_i64()
            .filter(|until| *until >= t),
        provider_checked_at: (point["provider_check"]["passed"] == true)
            .then(|| at(&point["provider_check"]["at"], t))
            .flatten(),
    })
}

fn forest(row: &Value, t: i64, controller_budget: &mut usize) -> Option<Forest> {
    let id = key(&["forest", text(&row["id"])?]);
    let status = text(&row["backup_compliance"])
        .filter(|s| matches!(*s, "compliant" | "backup_gap" | "evidence_unknown"))
        .unwrap_or("inventory_unknown");
    let controllers: Vec<_> = values(&row["domains"])
        .flat_map(|domain| {
            let domain_name = name(&domain["dns_name"], "Unknown domain");
            values(&domain["controllers"]).map(move |dc| Controller {
                name: name(&dc["name"], "Unnamed controller"),
                domain: domain_name.clone(),
                status: workload_status(&dc["status"]),
                latest: at(&dc["latest"]["time"], t),
                mapped: dc["mapped"] == true,
                read_only: dc["read_only"] == true,
                retention_met: dc["retention_met"].as_bool(),
                boot_check: boot_check(&dc["latest"]["boot_check"]),
                enrollment: text(&dc["automatic_enrollment"]).map(label),
                source_valid_until: dc["source_valid_until"].as_i64(),
            })
        })
        .take(*controller_budget)
        .collect();
    *controller_budget -= controllers.len();
    let recovery = &row["ad_recovery"];
    Some(Forest {
        id,
        name: name(&row["dns_name"], "Unnamed forest"),
        status: status.into(),
        seen: at(&row["observed_at"], t),
        complete: row["inventory_complete"] == true,
        total: row["total"].as_u64().unwrap_or_default(),
        mapped: row["mapped"].as_u64().unwrap_or_default(),
        compliant: row["compliant"].as_u64().unwrap_or_default(),
        job: text(&row["job"]).map(label),
        max_age_hours: row["policy"]["max_age_hours"].as_u64(),
        retention_days: row["policy"]["retention_days"].as_u64(),
        controllers,
        valid_until: row["discovery_valid_until"]
            .as_i64()
            .filter(|until| *until >= t),
        job_id: text(&row["job"]).map(|id| key(&["job", id])),
        recovery: text(&recovery["plan"]).map(|plan| DirectoryReview {
            state: match recovery["state"].as_str() {
                Some(state @ ("forest_reviewed" | "selected_scope_reviewed")) => state.into(),
                _ => "unverified".into(),
            },
            plan: label(plan),
            domains: values_on(&recovery["domains"], 128)
                .filter_map(text)
                .map(label)
                .collect(),
            checked_at: at(&recovery["checked_at"], t),
            plan_expires_at: recovery["plan_expires_at"].as_i64(),
        }),
    })
}

fn unit_outcome(outcome: &str) -> Option<Outcome> {
    match outcome {
        "" | "unknown" => Some(Outcome::Unknown),
        "running" => None,
        "skipped" | "condition" => Some(Outcome::Skipped),
        "success" | "done" | "ok" => Some(Outcome::Succeeded),
        "failure" | "failed" | "exit-code" | "timeout" | "signal" | "core-dump" | "watchdog"
        | "start-limit-hit" | "resources" | "oom-kill" | "protocol" | "assert" | "dependency" => {
            Some(Outcome::Failed)
        }
        _ => Some(Outcome::Unknown),
    }
}

fn measured_duration(value: Option<f64>) -> Option<f64> {
    value.filter(|d| d.is_finite() && *d >= 0.0 && *d <= 30.0 * DAY as f64)
}

fn outcome(ok: Option<bool>) -> Outcome {
    match ok {
        Some(true) => Outcome::Succeeded,
        Some(false) => Outcome::Failed,
        None => Outcome::Unknown,
    }
}

fn unit_sessions(g: &Gathered) -> Vec<Session> {
    let mut rows = BTreeMap::new();
    for unit in g
        .units
        .iter()
        .chain(&g.engine_units)
        .chain(&g.extra_backup_units)
    {
        let UnitInfo {
            job,
            description,
            started: Some(start),
            exited: Some(exit),
            result,
            ..
        } = unit
        else {
            continue;
        };
        if exit < start || *start <= 0 || *exit > g.t || result.is_empty() {
            continue;
        }
        if let Some(outcome) = unit_outcome(result) {
            let id = key(&["service", job, &start.to_string()]);
            let display = if description.trim().is_empty() {
                job
            } else {
                description
            };
            rows.insert(
                id.clone(),
                Session {
                    id,
                    job_id: key(&["job", job]),
                    job: label(display),
                    source: "service".into(),
                    began: *start,
                    duration: measured_duration(Some((*exit - *start) as f64)),
                    outcome,
                    read: None,
                    stored: None,
                    scheduled: None,
                    members: vec![],
                    members_omitted: 0,
                    missed: None,
                    unconfirmed: None,
                    pending: None,
                },
            );
        }
    }
    for history in &g.inv.runs {
        let job = &history.job;
        let display = g
            .units
            .iter()
            .find(|unit| &unit.job == job)
            .map(|unit| unit.description.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(job);
        for run in &history.runs {
            if let Some(outcome) = unit_outcome(&run.result) {
                let id = key(&["service", job, &run.started.to_string()]);
                let duration = measured_duration(run.duration_s.map(|d| d as f64));
                let new = Session {
                    id: id.clone(),
                    job_id: key(&["job", job]),
                    job: label(display),
                    source: "service".into(),
                    began: run.started,
                    duration,
                    outcome,
                    read: None,
                    stored: None,
                    scheduled: None,
                    members: vec![],
                    members_omitted: 0,
                    missed: None,
                    unconfirmed: None,
                    pending: None,
                };
                rows.entry(id)
                    .and_modify(|old| {
                        if old.outcome == Outcome::Unknown && outcome != Outcome::Unknown {
                            old.outcome = outcome;
                        }
                        if old.duration.is_none() {
                            old.duration = duration;
                        }
                    })
                    .or_insert(new);
            }
        }
    }
    rows.into_values().collect()
}

fn engine_sessions(ev: &EngineView) -> Vec<Session> {
    let points: BTreeMap<_, _> = ev
        .points
        .iter()
        .map(|p| {
            (
                (p.run.as_str(), p.snapshot.as_str(), p.vm.as_str()),
                p.read_bytes,
            )
        })
        .collect();
    let backups = ev.runs.iter().filter_map(|run| {
        let began = run.started?;
        if run.run.is_empty() {
            return None;
        }
        let read = (!run.vms.is_empty())
            .then(|| {
                let mut seen = BTreeSet::new();
                run.vms.iter().try_fold(0u64, |sum, vm| {
                    let snapshot = vm.snapshot.as_deref()?;
                    if vm.ok != Some(true) || !seen.insert(snapshot) {
                        return None;
                    }
                    sum.checked_add(
                        *points
                            .get(&(run.run.as_str(), snapshot, vm.vm.as_str()))?
                            .as_ref()?,
                    )
                })
            })
            .flatten();
        let done = run.vms.iter().filter(|vm| vm.ok == Some(true)).count();
        let failed = run.vms.iter().filter(|vm| vm.ok == Some(false)).count();
        let status = if done > 0 && (done < run.vms.len() || run.ok == Some(false)) {
            Outcome::Partial
        } else if failed > 0 || run.ok == Some(false) {
            Outcome::Failed
        } else if run.ok == Some(true) && done > 0 {
            Outcome::Succeeded
        } else {
            Outcome::Unknown
        };
        Some(Session {
            id: key(&["engine", &run.run]),
            job_id: key(&["job", "engine-backup-observed"]),
            job: "Engine backup".into(),
            source: "engine".into(),
            began,
            duration: measured_duration(run.seconds),
            outcome: status,
            read,
            stored: run.stored_bytes,
            scheduled: None,
            members: run
                .vms
                .iter()
                .take(MAX_MEMBERS)
                .map(|vm| Member {
                    name: label(&vm.vm),
                    outcome: outcome(vm.ok).name().into(),
                })
                .collect(),
            members_omitted: run.vms.len().saturating_sub(MAX_MEMBERS) as u64,
            missed: None,
            unconfirmed: Some((run.vms.len() - done - failed) as u64),
            pending: None,
        })
    });
    let offsite = ev.offsite_runs.iter().filter_map(|run| {
        let began = run.started?;
        if run.run.is_empty() || run.scope != "production" {
            return None;
        }
        let copy_progress =
            run.uploaded.unwrap_or_default() > 0 || run.verified.unwrap_or_default() > 0;
        let status = match (run.ok, run.pending, run.errors) {
            (Some(true), Some(0), 0) => Outcome::Succeeded,
            (ok, pending, errors)
                if errors > 0 || pending.is_some_and(|n| n > 0) || ok == Some(false) =>
            {
                if copy_progress || ok == Some(true) {
                    Outcome::Partial
                } else {
                    Outcome::Failed
                }
            }
            _ => Outcome::Unknown,
        };
        Some(Session {
            id: key(&["engine-offsite", &run.run]),
            job_id: key(&["job", "engine-offsite-observed"]),
            job: "Engine production offsite copy".into(),
            source: "engine_offsite".into(),
            began,
            duration: measured_duration(run.seconds),
            outcome: status,
            read: None,
            stored: run.uploaded_bytes,
            scheduled: None,
            members: vec![],
            members_omitted: 0,
            missed: None,
            unconfirmed: None,
            pending: run.pending,
        })
    });
    backups.chain(offsite).collect()
}

fn managed_session(row: &Value, t: i64) -> Option<Session> {
    let last = &row["last"];
    let id = text(&row["id"])?;
    if row["running"] != false || !last["results"].is_array() {
        return None;
    }
    let began = at(&last["started"], t)?;
    let finished = at(&last["time"], t).filter(|v| *v >= began)?;
    let results = last["results"].as_array()?;
    let missed = |entry: &Value| entry["missed"] == true || entry["state"] == "missing";
    let member_outcome = |entry: &Value| {
        if missed(entry) {
            "missed"
        } else {
            match entry["state"].as_str() {
                Some("done") => "succeeded",
                Some("failed") => "failed",
                Some("queued") => "awaiting_confirmation",
                _ => "unknown",
            }
        }
    };
    let done = results
        .iter()
        .filter(|entry| member_outcome(entry) == "succeeded")
        .count();
    let missed = results.iter().filter(|entry| missed(entry)).count();
    let failed = results
        .iter()
        .filter(|entry| member_outcome(entry) == "failed")
        .count();
    let unconfirmed = results.len() - done - missed - failed;
    let settled = last["partial"] != true
        && last["submitted"] != true
        && last["pending_membership"].is_null()
        && last["issue"].is_null()
        && last["completed"].as_u64().is_none_or(|n| n == done as u64);
    let status = if last["ok"] == true && settled && done > 0 && done == results.len() {
        Outcome::Succeeded
    } else if done > 0 {
        Outcome::Partial
    } else if missed > 0 || failed > 0 || !last["issue"].is_null() {
        Outcome::Failed
    } else {
        Outcome::Unknown
    };
    let members: Vec<_> = results
        .iter()
        .take(MAX_MEMBERS)
        .map(|entry| Member {
            name: name(&entry["member"]["name"], "Unnamed member"),
            outcome: member_outcome(entry).into(),
        })
        .collect();
    Some(Session {
        id: key(&[
            "managed",
            id,
            text(&last["run_id"]).unwrap_or_default(),
            &began.to_string(),
        ]),
        job_id: key(&["job", id]),
        job: name(&row["name"], id),
        source: "protection_job".into(),
        began,
        duration: measured_duration(Some((finished - began) as f64)),
        outcome: status,
        read: None,
        stored: None,
        scheduled: last["scheduled"].as_bool(),
        members_omitted: (results.len() - members.len()) as u64,
        members,
        missed: Some(missed as u64),
        unconfirmed: Some(unconfirmed as u64),
        pending: None,
    })
}

fn filesystem(
    at: i64,
    free: Option<u64>,
    total: Option<u64>,
    reserve: Option<u64>,
) -> Option<Capacity> {
    let total = total.filter(|n| *n > 0)?;
    let free = free.filter(|n| *n <= total)?;
    Some(Capacity {
        at,
        used: total - free,
        total: Some(total),
        free: Some(free),
        reserve,
    })
}

fn bytes(at: i64, used: u64) -> Capacity {
    Capacity {
        at,
        used,
        total: None,
        free: None,
        reserve: None,
    }
}

fn repositories(g: &Gathered) -> Vec<Repository> {
    let mut repos = Vec::new();
    let t = g.t;
    let network = &g.destinations["network"];
    let current = text(&network["current"]);
    let targets = &network["targets"];
    let capacity = &network["capacity"];
    let live = current.and_then(|id| values(targets).find(|row| row["id"] == id));
    let volume_rows: Vec<_> = values(&capacity["volumes"])
        .filter(|row| matches!(row["role"].as_str(), Some("primary" | "active" | "paused")))
        .collect();
    if live.is_some() {
        let mut seen = BTreeSet::new();
        for row in volume_rows.iter().take(MAX_REPOS) {
            let Some(id) = text(&row["id"]).filter(|id| seen.insert(*id)) else {
                continue;
            };
            let role = name(&row["role"], "volume");
            let kind = values(targets)
                .find(|target| target["id"] == id)
                .map(|target| name(&target["kind"], "volume"))
                .unwrap_or_else(|| "volume".into());
            let sample = if row["available"] == true && capacity["error"].is_null() {
                filesystem(
                    t,
                    row["free_bytes"].as_u64(),
                    row["total_bytes"].as_u64(),
                    row["reserve_bytes"].as_u64(),
                )
            } else {
                None
            };
            repos.push(Repository {
                id: key(&["repository-volume", id]),
                name: format!("Working {role} · {}", &key(&[id])[..8]),
                kind,
                role,
                quantity: "Filesystem use".into(),
                sample,
                available: row["available"].as_bool(),
                last_copy: None,
                copy_ok: None,
                write_pack: matches!(row["role"].as_str(), Some("primary" | "active"))
                    .then(|| capacity["pack_bytes"].as_u64())
                    .flatten(),
            });
        }
    }
    if repos.is_empty()
        && let Some(id) = current
    {
        let available = live.and_then(|row| row["available"].as_bool());
        let sample = if available == Some(true)
            && volume_rows.is_empty()
            && network["error"].is_null()
            && capacity["error"].is_null()
        {
            g.ev.health
                .space
                .iter()
                .find(|row| {
                    row.name == "store"
                        && row.mounted == Some(true)
                        && row.source == "inventory"
                        && live.and_then(|target| target["path"].as_str())
                            == Some(row.path.as_str())
                        && fresh(g.inv.generated, t, 2 * 3_600)
                })
                .and_then(|row| filesystem(g.inv.generated, row.free, row.size, Some(row.floor)))
        } else {
            None
        };
        repos.push(Repository {
            id: key(&["repository-volume", id]),
            name: "Working primary".into(),
            kind: live.map_or("repository".into(), |row| name(&row["kind"], "repository")),
            role: "primary".into(),
            quantity: "Filesystem use".into(),
            sample,
            available,
            last_copy: None,
            copy_ok: None,
            write_pack: None,
        });
    }
    if let Some((id, target)) = current
        .zip(live)
        .filter(|(_, target)| target["available"] == true)
        && let Some(store) = &g.ev.store
        && target["path"].as_str() == Some(store.path.as_str())
    {
        let sample = store
            .bytes
            .zip(valid_time(store.bytes_at, t))
            .map(|(used, at)| bytes(at, used));
        repos.push(Repository {
            id: key(&["engine-store", id]),
            name: "Working repository data".into(),
            kind: "engine".into(),
            role: "working data".into(),
            quantity: "Stored backup data".into(),
            sample,
            available: Some(true),
            last_copy: None,
            copy_ok: None,
            write_pack: None,
        });
    }
    if let Some(bucket) = g.inv.b2.bucket.as_deref() {
        repos.push(Repository {
            id: key(&["b2-export", bucket]),
            name: "Backblaze B2 export listing".into(),
            kind: "b2".into(),
            role: "offsite export".into(),
            quantity: "Listed export data".into(),
            sample: valid_time(g.inv.b2.listed_at, t).map(|at| bytes(at, g.inv.b2.total_bytes)),
            available: Some(g.inv.b2.listed),
            last_copy: None,
            copy_ok: None,
            write_pack: None,
        });
    }
    let primary = text(&g.destinations["primary"]);
    for row in values_on(&g.destinations["profiles"], MAX_REPOS) {
        let Some(id) = text(&row["id"]) else { continue };
        let last = &row["last_copy"];
        repos.push(Repository {
            id: key(&["archive-profile", id]),
            name: name(&row["name"], "Archive profile"),
            kind: name(&row["provider"], "archive"),
            role: if Some(id) == primary {
                "primary archive"
            } else {
                "archive copy"
            }
            .into(),
            quantity: "No capacity metric".into(),
            sample: None,
            available: at(&row["last"]["time"], t).and_then(|_| row["last"]["ok"].as_bool()),
            last_copy: at(&last["time"], t),
            copy_ok: last["ok"].as_bool(),
            write_pack: None,
        });
    }
    repos
}

fn job(row: &Value) -> Option<Job> {
    let id = text(&row["id"])?;
    let timer = &row["timer"];
    Some(Job {
        id: key(&["job", id]),
        name: name(&row["name"], id),
        kind: name(&row["kind"], "job"),
        enabled: timer["enabled"].as_bool(),
        active: timer["active"].as_bool(),
        running: row["running"].as_bool(),
        next: text(&timer["next"]).filter(|s| *s != "n/a").map(label),
        members: row["membership_error"]
            .is_null()
            .then(|| {
                row["effective_members"]
                    .as_array()
                    .or_else(|| row["members"].as_array())
                    .map(|rows| rows.len() as u64)
            })
            .flatten(),
    })
}

fn replica(
    row: &Value,
    sources: &Value,
    identities: &BTreeMap<(&str, &str), String>,
    policies: &BTreeMap<&str, Option<u64>>,
    t: i64,
) -> Option<Replica> {
    let id = key(&["replica", text(&row["id"])?]);
    let origin = &row["origin"];
    let recovery = &row["recovery"];
    let active = &row["active"];
    let serving = match active["side"].as_str() {
        Some("origin") => "origin",
        Some("recovery") => "recovery",
        _ => "unknown",
    };
    let site_current = |site: &Value| {
        let mut found = values(sources).filter(|source| {
            source["id"] == site["source"] && source["instance"] == site["instance"]
        });
        let matching = found.next()?;
        (found.next().is_none() && matching["current"] == true)
            .then(|| matching["valid_until"].as_i64())
            .flatten()
            .filter(|until| *until >= t)
    };
    let active_guest = &active["guest"];
    let platform = origin["platform"].as_str().unwrap_or("proxmox");
    let object = if platform == "proxmox" {
        text(&active_guest["vmid"]).map(|id| format!("qemu:{id}"))
    } else {
        text(&active_guest["vmware"]["object"]).map(str::to_owned)
    };
    let exact_live = object.as_deref().is_some_and(|id| {
        values(sources).any(|source| {
            source["id"] == origin["source"]
                && source["instance"] == origin["instance"]
                && source["current"] == true
                && values(&source["objects"])
                    .any(|row| row["id"] == id && row["identity"] == active_guest["uid"])
        })
    });
    let workload = if serving == "origin" && exact_live {
        text(&origin["source"])
            .zip(object.as_deref())
            .and_then(|pair| identities.get(&pair))
            .cloned()
    } else {
        None
    };
    let latest = row["copies"].as_array().and_then(|copies| copies.last());
    let copy = latest.filter(|copy| {
        let lineage = &copy["point"]["workload"]["lineage"];
        serving == "origin"
            && exact_live
            && copy["location"]["side"] == "recovery"
            && lineage["platform"] == platform
            && lineage["source"] == origin["source"]
            && lineage["instance"] == origin["instance"]
            && lineage["identity"] == active_guest["uid"]
            && object.as_deref().is_some_and(|id| lineage["object"] == id)
    });
    let recorded = copy.and_then(|copy| {
        serde_json::from_value::<crate::native_point::Point>(copy["point"].clone()).ok()
    });
    let point = recorded
        .as_ref()
        .map(|p| p.snapshot.clone())
        .filter(|id| crate::validate::snapshot_ok(id));
    let point_at = recorded.as_ref().and_then(|p| {
        valid_time(
            p.workload
                .origin
                .as_ref()
                .map(|o| o.captured)
                .or_else(|| crate::timefmt::parse_iso(&p.time)),
            t,
        )
    });
    let pending = &row["pending"];
    Some(Replica {
        id,
        name: name(&row["label"], "Replica plan"),
        origin: name(&origin["label"], "Origin"),
        recovery: name(&recovery["label"], "Recovery site"),
        serving: serving.into(),
        source_valid_until: site_current(origin),
        recovery_valid_until: site_current(recovery),
        point_at,
        point,
        prepared_at: copy.and_then(|copy| at(&copy["created"], t)),
        max_age_hours: workload
            .as_deref()
            .and_then(|id| policies.get(id).copied().flatten()),
        workload,
        operation: text(&pending["step"]["op"]).map(label),
        interrupted: !pending["error"].is_null(),
    })
}

fn definition(label: &str, data: Value) -> Definition {
    Definition {
        label: label.into(),
        fingerprint: key(&[&data.to_string()]),
        status: None,
    }
}

fn definitions(
    infra: &Value,
    jobs: &Value,
    destinations: &Value,
    observation: &Observation,
) -> BTreeMap<String, BTreeMap<String, Definition>> {
    let mut out = BTreeMap::new();
    if infra["error"].is_null() && infra["sources"].is_array() {
        let configs: Vec<_> = values(&infra["sources"]).collect();
        if configs.len() <= MAX_SCOPE_ROWS {
            out.insert(
                "source".into(),
                configs
                    .into_iter()
                    .filter_map(|row| {
                        let id = text(&row["id"])?;
                        let label = name(&row["label"], "Source");
                        Some((
                            key(&["source", id]),
                            definition(
                                &label,
                                json!([label, row["platform"], row["instance"], row["primary"]]),
                            ),
                        ))
                    })
                    .collect(),
            );
        }
    }
    if observation.job_evidence && values(&jobs["jobs"]).count() <= MAX_SCOPE_ROWS {
        out.insert(
            "job".into(),
            values(&jobs["jobs"])
                .filter_map(|row| {
                    let id = text(&row["id"])?;
                    let label = name(&row["name"], "Job");
                    Some((
                        key(&["job", id]),
                        definition(
                            &label,
                            json!([
                                label,
                                row["kind"],
                                row["coverage"],
                                row["revision"],
                                row["timer"]["enabled"]
                            ]),
                        ),
                    ))
                })
                .collect(),
        );
    }
    if destinations["error"].is_null()
        && destinations["network"]["error"].is_null()
        && destinations["network"]["capacity"]["error"].is_null()
        && destinations["network"]["targets"].is_array()
        && destinations["profiles"].is_array()
    {
        out.insert(
            "repository".into(),
            observation
                .repos
                .iter()
                .filter(|row| {
                    matches!(
                        row.role.as_str(),
                        "primary" | "active" | "paused" | "primary archive" | "archive copy"
                    )
                })
                .map(|row| {
                    (
                        row.id.clone(),
                        definition(&row.name, json!([row.name, row.kind, row.role])),
                    )
                })
                .collect(),
        );
    }
    if observation.forest_evidence {
        out.insert(
            "forest".into(),
            observation
                .forests
                .iter()
                .map(|row| {
                    let mut config = definition(
                        &row.name,
                        json!([row.name, row.job, row.max_age_hours, row.retention_days]),
                    );
                    config.status = Some(row.status.clone());
                    (row.id.clone(), config)
                })
                .collect(),
        );
    }
    if observation.workload_evidence {
        out.insert(
            "workload_protection".into(),
            observation
                .workloads
                .iter()
                .map(|row| {
                    let mut config = definition(
                        &row.name,
                        json!([
                            row.max_age_hours,
                            row.retention_days,
                            row.automatic,
                            row.jobs
                        ]),
                    );
                    config.status = Some(
                        if row.status == "current" && row.retention_met == Some(false) {
                            "retention_gap".into()
                        } else {
                            row.status.clone()
                        },
                    );
                    (row.id.clone(), config)
                })
                .collect(),
        );
    }
    out
}

pub(super) fn console_changes(actions: &[ActResult]) -> Vec<Change> {
    actions
        .iter()
        .filter_map(|row| {
            let at = row.finished?;
            let result = if row.refused {
                "refused"
            } else {
                match row.state.as_str() {
                    "ok" => "succeeded",
                    "failed" => "failed",
                    _ => return None,
                }
            };
            if matches!(
                row.kind.as_str(),
                "ha-diff" | "engine-browse" | "staged-vm-browse"
            ) || !crate::validate::id_ok(&row.id)
            {
                return None;
            }
            Some(Change {
                id: key(&["action", &row.id]),
                at,
                subject: label(&row.kind),
                event: "completed".into(),
                class: "console_action".into(),
                actor: (!row.requested_by.is_empty()).then(|| label(&row.requested_by)),
                outcome: Some(result.into()),
                subject_key: None,
                previous: None,
                current: None,
            })
        })
        .collect()
}

pub(super) fn project(g: &Gathered, actions: Vec<Change>) -> Inputs {
    let inv: &Inventory = &g.inv;
    let coverage = &g.workload_protection;
    let t = g.t;
    let job_evidence = g.job_view["error"].is_null() && g.job_view["jobs"].is_array();
    // An unresolved assignment can hide a stricter age or retention objective.
    let policy_evidence = job_evidence
        && !values(&g.job_view["jobs"]).any(|job| {
            matches!(job["kind"].as_str(), Some("engine" | "managed"))
                && !job["membership_error"].is_null()
        });
    let scope_count = values(&coverage["rows"]).count();
    let forest_count = values(&coverage["forests"]).count();
    let controller_count = values(&coverage["forests"])
        .flat_map(|f| values(&f["domains"]))
        .map(|d| values(&d["controllers"]).count())
        .sum::<usize>();
    let mut controller_budget = MAX_SCOPE_ROWS;
    let identities: BTreeMap<_, _> = values(&g.infrastructure["sources"])
        .flat_map(|s| {
            values(&s["objects"]).filter_map(move |row| {
                let source = text(&s["id"])?;
                let object = text(&row["id"])?;
                let platform = text(&s["platform"]).unwrap_or_default();
                let instance = text(&s["instance"]).unwrap_or_default();
                let identity = text(&row["identity"]).unwrap_or_default();
                Some((
                    (source, object),
                    key(&["workload", platform, source, instance, object, identity]),
                ))
            })
        })
        .collect();
    let forest_evidence =
        coverage["forest_error"].is_null() && coverage["forests"].is_array() && forest_count <= 64;
    let mut observation = Observation {
        at: t,
        inventory_at: valid_time(Some(inv.generated), t),
        job_evidence,
        forest_evidence,
        storage_evidence: g.destinations["error"].is_null()
            && g.destinations["network"]["error"].is_null()
            && g.destinations["network"]["targets"].is_array(),
        workload_evidence: policy_evidence
            && coverage["source_error"].is_null()
            && coverage["roles_error"].is_null()
            && coverage["repository_available"] == true
            && coverage["rows"].is_array()
            && scope_count <= MAX_SCOPE_ROWS
            && g.infrastructure["sources"].as_array().is_some_and(|rows| {
                rows.iter()
                    .all(|source| source["current"] == true && source["objects"].is_array())
            }),
        incomplete: scope_count > MAX_SCOPE_ROWS
            || forest_count > 64
            || controller_count > MAX_SCOPE_ROWS
            || values(&g.job_view["jobs"]).count() > MAX_SCOPE_ROWS,
        jobs: values_on(&g.job_view["jobs"], MAX_SCOPE_ROWS)
            .filter_map(job)
            .collect(),
        workloads: values_on(&coverage["rows"], MAX_SCOPE_ROWS)
            .filter_map(|row| workload(row, t, &identities, policy_evidence))
            .collect(),
        forests: values_on(&coverage["forests"], 64)
            .filter_map(|row| forest(row, t, &mut controller_budget))
            .collect(),
        repos: repositories(g),
        replicas: vec![],
        replica_evidence: false,
    };
    observation.workload_evidence &= observation.workloads.len() == scope_count
        && observation
            .workloads
            .iter()
            .map(|row| &row.id)
            .collect::<BTreeSet<_>>()
            .len()
            == scope_count;
    let newest_policies = observation
        .workloads
        .iter()
        .map(|row| (row.id.as_str(), row.max_age_hours))
        .collect();
    let replication = &g.infrastructure["replication"];
    let total_replicas = values(&replication["plans"]).count();
    observation.replicas = values_on(&replication["plans"], MAX_SCOPE_ROWS)
        .filter_map(|row| {
            replica(
                row,
                &g.infrastructure["sources"],
                &identities,
                &newest_policies,
                t,
            )
        })
        .collect();
    observation.replica_evidence = g.infrastructure["error"].is_null()
        && replication["error"].is_null()
        && replication["plans"].is_array()
        && observation.replicas.len() == total_replicas;
    observation.incomplete |= total_replicas > MAX_SCOPE_ROWS;
    let mut sessions = unit_sessions(g);
    sessions.extend(engine_sessions(&g.ev));
    sessions.extend(
        values_on(&g.job_view["jobs"], MAX_SCOPE_ROWS).filter_map(|row| managed_session(row, t)),
    );
    Inputs {
        definitions: definitions(
            &g.infrastructure,
            &g.job_view,
            &g.destinations,
            &observation,
        ),
        observation,
        sessions,
        actions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn coverage_input(job_view: Value, t: i64) -> Gathered {
        let jobs_error = job_view["error"].clone();
        Gathered {
            t,
            inv: Inventory {
                generated: t,
                ..Default::default()
            },
            units: vec![],
            engine_units: vec![],
            extra_backup_units: vec![],
            ev: EngineView::default(),
            infrastructure: json!({"sources":[{"id":"site","current":true,
                "objects":[{"id":"disk","identity":"disk-pinned"}]}]}),
            job_view,
            destinations: Value::Null,
            workload_protection: json!({"repository_available":true,"jobs_error":jobs_error,
                "rows":[{"source":"site","object":"disk","status":"current","retained_points":1,
                    "policy":{"max_age_hours":24,"retention_days":0},
                    "latest":{"id":"point","time":t-20*3600}}]}),
            assets: vec![],
            actions: vec![],
            archive_actions: vec![],
            alerts: vec![],
            resolved: vec![],
            b2: Default::default(),
            retention: crate::recovery::retention(&crate::recovery::Scripts {
                vm: "",
                vcenter: "",
                ca: "",
            }),
        }
    }

    #[test]
    fn unresolved_job_policy_cannot_record_default_age_as_compliance() {
        for jobs in [
            json!({"jobs":[],"error":"Cannot read job settings"}),
            json!({"jobs":[{"kind":"managed","membership_error":"Dynamic selection cache unavailable"}]}),
        ] {
            let g = coverage_input(jobs, NOW);
            let input = project(&g, vec![]);
            let row = &input.observation.workloads[0];
            assert_eq!(row.status, "unknown");
            assert_eq!(row.max_age_hours, None);
            assert_eq!(row.retention_days, None);
            assert_eq!(row.latest, Some(g.t - 20 * 3600));
            assert_eq!(row.retained, Some(1));
            let mut ledger = Ledger::default();
            let previous = coverage_input(json!({"jobs":[]}), NOW - DAY);
            let observed = project(&previous, vec![]);
            assert!(observed.observation.workload_evidence);
            assert_eq!(observed.observation.workloads[0].max_age_hours, Some(24));
            let mut limits = BTreeSet::new();
            ledger.record(observed, &mut limits);
            ledger.record(input, &mut limits);
            let sample = &ledger.coverage[&NOW.div_euclid(DAY)];
            assert!(!sample.evidence);
            assert_eq!(sample.count.current, 0);
            assert_eq!(sample.count.unknown, 1);
            let filter = serde_json::from_value(json!({"kind":"coverage"})).unwrap();
            let report = serde_json::to_value(Report::build(&ledger, filter, NOW)).unwrap();
            assert_eq!(
                report["chart"]["points"],
                json!([[NOW - DAY, 100.0], [NOW, null]])
            );
        }
    }

    #[test]
    fn unavailable_controller_declarations_make_the_coverage_scope_incomplete() {
        let mut g = coverage_input(json!({"jobs":[]}), NOW);
        g.workload_protection["roles_error"] = json!("Cannot read domain controller declarations");
        let input = project(&g, vec![]);
        assert_eq!(input.observation.workloads[0].status, "current");
        assert!(!input.observation.workload_evidence);
    }
}
