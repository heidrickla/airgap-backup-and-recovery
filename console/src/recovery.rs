//! The recovery points page's summary: per backup type its count, size, oldest and newest
//! point, retention, last 30 days and state, and the ring's arcs sized by the bytes each type
//! takes. Count and size are measurements (`measure::Measured`): a value or unknown with the
//! time it was read, so a source that failed shows as unknown rather than as zero, a figure
//! kept from an earlier read keeps that read's time, and whether it is current is judged
//! against `t` here and again by the page, never stored. A size that is not known is never made
//! up: engine snapshots share deduplicated chunks, so the engine's figure is the store's, and
//! HA versions share one `.git`.

use crate::engine::{EngineView, native::STORE};
use crate::measure::Measured;
use crate::model::{Asset, Inventory};
use crate::timefmt;
use serde::Serialize;

const DAY: i64 = 86_400;
/// The one 30-day window every type's "last 30 days" is cut with.
const WINDOW: i64 = 30 * DAY;
/// The inventory runs every 15 minutes; a reading older than four runs is stale.
const INVENTORY_EVERY: i64 = 3_600;
/// The engine backup runs daily and writes the store size after each run.
const ENGINE_EVERY: i64 = 2 * DAY;

/// The type of the connected systems' backups.
const SYSTEMS: &str = "system";

#[derive(Serialize, Debug, Clone, PartialEq, Default)]
pub struct TypeSummary {
    /// vm, engine, system, vcenter, repo, ha, ca: the page's colors and the timeline's key.
    pub id: &'static str,
    pub label: &'static str,
    pub count: Measured<usize>,
    /// Bytes the type takes on its target; unknown when any part of it is.
    pub bytes: Measured<u64>,
    pub bytes_note: String,
    /// The points share their bytes (deduplicated chunks or one repository), so no point has a
    /// size of its own.
    pub shared: bool,
    pub oldest: Option<i64>,
    pub newest: Option<i64>,
    /// The retention in a few words, and in full with where it comes from.
    pub retention: String,
    pub retention_note: String,
    /// `effective` (the job records the policy it applies), `script default` (the job's own
    /// default; the value it ran with is not recorded), `fixed` (the type keeps everything by
    /// design) or `unknown`.
    pub retention_basis: &'static str,
    pub added_points_30d: Option<usize>,
    /// What the 30-day count counts, in a few words and in full.
    pub added_short: String,
    pub added_note: String,
    /// Growth over 30 days; None when the points do not say.
    pub growth_bytes_30d: Option<i64>,
    pub growth_note: String,
    /// The worst state of the type's assets against their objective: ok, warn, bad or off.
    pub state: String,
    /// The assets behind a warn or bad state.
    pub stale: Vec<String>,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Arc {
    pub id: &'static str,
    /// The share of the known total; the page lays the arcs out.
    pub frac: f64,
}

#[derive(Serialize, Debug, Clone, PartialEq, Default)]
pub struct RecoveryView {
    pub types: Vec<TypeSummary>,
    pub arcs: Vec<Arc>,
    /// The sum of every known size: the figure in the ring's middle.
    pub total_bytes: u64,
    /// Each size the total leaves out (unknown) or that was not current at `t` (stale).
    pub left_out: Vec<String>,
    /// The start of the 30-day window, shared by every type.
    pub since: i64,
}

/// The number written literally right after `marker`, on the one code line that contains it:
/// `KEEP = 3`, `default=2,`, `${UCM_KEEP:-14}`. An expression, a second such line or a
/// commented line gives None rather than a guess.
fn literal_after(source: &str, marker: &str) -> Option<u64> {
    let mut found = source
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| l.find(marker).map(|i| &l[i + marker.len()..]));
    let rest = found.next()?;
    if found.next().is_some() {
        return None;
    }
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let (digits, after) = rest.split_at(end);
    let tail = after.trim_start();
    let terminated = after.starts_with([',', ')', '}']) || tail.is_empty() || tail.starts_with('#');
    if digits.is_empty() || !terminated {
        return None;
    }
    digits.parse().ok()
}

/// One job's retention as the page states it.
#[derive(Debug, Clone, PartialEq)]
pub struct Keep {
    pub n: Option<u64>,
    pub basis: &'static str,
    pub short: String,
    pub text: String,
}

/// The installed script's default, labelled as such: no job records the value it ran with. A
/// script that is absent, unreadable or has no such literal gives an unknown retention.
fn keep(n: Option<u64>, what: &str, script: &str) -> Keep {
    match n {
        None => Keep {
            n: None,
            basis: "unknown",
            short: "not known".into(),
            text: format!("not readable from the installed {script}"),
        },
        Some(n) => Keep {
            n: Some(n),
            basis: "script default",
            short: format!("newest {n} {what}"),
            text: format!(
                "the script default, read from the installed {script}; the effective value is not recorded, since the job does not record the value it ran with"
            ),
        },
    }
}

/// The retention each job's script defaults to, as read from the scripts installed on the VM.
pub struct Retention {
    pub vm: Keep,
    pub vcenter: Keep,
    pub ca: Keep,
}

/// Where each job's script is installed.
pub struct Scripts<'a> {
    pub vm: &'a str,
    pub vcenter: &'a str,
    pub ca: &'a str,
}

pub const INSTALLED: Scripts<'static> = Scripts {
    vm: crate::paths::VM_IMAGE_BACKUP,
    vcenter: crate::paths::VCSA_OFFSITE,
    ca: crate::paths::UCM_BACKUP_PULL,
};

/// The literal after `marker` in the script at `path`; None when it cannot be read.
fn installed_literal(path: &str, marker: &str) -> Option<u64> {
    literal_after(&std::fs::read_to_string(path).ok()?, marker)
}

pub fn retention(s: &Scripts) -> Retention {
    Retention {
        vm: keep(
            installed_literal(s.vm, "add_argument(\"--keep\", type=int, default="),
            "complete exports per VM",
            s.vm,
        ),
        vcenter: keep(
            installed_literal(s.vcenter, "KEEP = "),
            "archives in B2",
            s.vcenter,
        ),
        ca: keep(
            installed_literal(s.ca, "KEEP=\"${UCM_KEEP:-"),
            "backups",
            s.ca,
        ),
    }
}

fn span(times: impl Iterator<Item = i64>) -> (Option<i64>, Option<i64>) {
    let v: Vec<i64> = times.filter(|t| *t > 0).collect();
    (v.iter().min().copied(), v.iter().max().copied())
}

fn state_of(assets: &[Asset], of: impl Fn(&Asset) -> bool) -> (String, Vec<String>) {
    let mine: Vec<&Asset> = assets.iter().filter(|a| of(a)).collect();
    let rank = |s: &str| match s {
        "bad" => 4,
        "warn" => 3,
        "pending" => 2,
        "ok" => 1,
        _ => 0,
    };
    let worst = mine
        .iter()
        .map(|a| a.state.as_str())
        .max_by_key(|s| rank(s))
        .unwrap_or("off");
    let stale = mine
        .iter()
        .filter(|a| matches!(a.state.as_str(), "bad" | "warn"))
        .map(|a| a.name.clone())
        .collect();
    (worst.to_string(), stale)
}

/// The read of one inventory source: its time, or unknown when it was never read.
fn read(at: Option<i64>, by: &str, every: i64, never: &str) -> Measured<()> {
    match at {
        Some(at) => Measured::known((), at, by, every),
        None => Measured::unknown(by, never),
    }
}

const RETAINED_30D: &str =
    "retained points made in the last 30 days; points pruned since are not seen";

pub fn summary(
    inv: &Inventory,
    ev: &EngineView,
    assets: &[Asset],
    t: i64,
    r: &Retention,
) -> RecoveryView {
    let since = t - WINDOW;
    let mut types = Vec::new();
    let unlisted = "never listed";
    let partly = "a part could not be read";

    let b2 = read(inv.b2.listed_at, "B2 listing", INVENTORY_EVERY, unlisted);
    // Partial files consume capacity but cannot contribute a recovery date.
    let images: Vec<_> = inv.b2.vms.iter().flat_map(|v| &v.points).collect();
    let vm: Vec<_> = images.iter().filter(|p| p.complete == Some(true)).collect();
    let recent: Vec<_> = vm.iter().filter(|p| p.time >= since).collect();
    let (oldest, newest) = span(vm.iter().map(|p| p.time));
    let (state, stale) = state_of(assets, |a| a.kind == "VM image");
    types.push(TypeSummary {
        id: "vm",
        label: "VM images in B2",
        count: b2.and(Some(vm.len()), ""),
        bytes: b2.and(Some(images.iter().map(|p| p.bytes).sum()), ""),
        bytes_note:
            "Size includes all listed OVF files. Dates and counts include only complete images"
                .into(),
        oldest,
        newest,
        retention: r.vm.short.clone(),
        retention_note: r.vm.text.clone(),
        retention_basis: r.vm.basis,
        added_points_30d: Some(recent.len()),
        added_short: "retained".into(),
        added_note: RETAINED_30D.into(),
        growth_bytes_30d: Some(recent.iter().map(|p| p.bytes as i64).sum()),
        growth_note: "bytes of the retained points made in the last 30 days".into(),
        state,
        stale,
        ..Default::default()
    });

    // Membership comes from the store's listing; without it the state files only infer it.
    let eng: Vec<_> = ev.points.iter().filter(|p| p.in_store).collect();
    let count = if !ev.present {
        Measured::unknown("engine state files", "no engine state file was found")
    } else if inv.engine.listed && inv.generated > 0 {
        Measured::known(
            eng.len(),
            inv.generated,
            "engine store listing",
            INVENTORY_EVERY,
        )
    } else {
        Measured::unknown(
            "engine store listing",
            format!("store not listed; {} inferred from state files", eng.len()),
        )
    };
    let (oldest, newest) = span(eng.iter().filter_map(|p| p.time));
    let store = ev.store.as_ref();
    let bytes = match store.map(|s| (s.bytes, s.bytes_at)) {
        Some((Some(b), Some(at))) => Measured::known(b, at, "engine store size", ENGINE_EVERY),
        Some((Some(_), None)) => Measured::unknown(
            "engine store size",
            "backups.json does not say when it was read",
        ),
        _ => Measured::unknown("engine store size", "the store size is not written yet"),
    };
    // Net change of the store over the window, from the store size after each run over every
    // backup row of runs.jsonl.
    let sizes: Vec<&(i64, u64)> = ev.store_sizes.iter().filter(|(s, _)| *s >= since).collect();
    let (growth, growth_note) = match (sizes.first(), sizes.last()) {
        (Some(a), Some(b)) if sizes.len() >= 2 => (
            Some(b.1 as i64 - a.1 as i64),
            format!(
                "store size after the newest run against the oldest run in 30 days ({} runs, {} days observed)",
                sizes.len(),
                (b.0 - a.0) / DAY
            ),
        ),
        _ => (
            None,
            "fewer than two runs with a store size in 30 days".to_string(),
        ),
    };
    let (state, stale) = state_of(assets, |a| a.kind == "engine snapshot");
    types.push(TypeSummary {
        id: "engine",
        label: "Engine snapshots",
        count,
        bytes,
        bytes_note: "the store's stored bytes: snapshots share deduplicated chunks, so no snapshot has a size of its own".into(),
        shared: true,
        oldest,
        newest,
        retention: store
            .filter(|s| !s.policy.is_empty())
            .map(|s| s.policy.clone())
            .unwrap_or_else(|| "not written yet".into()),
        retention_note: "the policy the engine records in backups.json and applies".into(),
        retention_basis: if store.is_some_and(|s| !s.policy.is_empty()) {
            "effective"
        } else {
            "unknown"
        },
        added_points_30d: Some(
            eng.iter()
                .filter(|p| p.time.is_some_and(|x| x >= since))
                .count(),
        ),
        added_short: "retained".into(),
        added_note: RETAINED_30D.into(),
        growth_bytes_30d: growth,
        growth_note,
        state,
        stale,
    });

    // Only a server that backs up connected systems has this type.
    if !ev.systems.is_empty() {
        let (oldest, newest) = span(ev.systems.iter().filter_map(|p| p.time));
        let (state, stale) = state_of(assets, |a| a.target == STORE);
        types.push(TypeSummary {
            id: SYSTEMS,
            label: "Servers and other systems",
            count: read(
                Some(inv.generated).filter(|at| inv.engine.listed && *at > 0),
                "engine store listing",
                INVENTORY_EVERY,
                "store not listed",
            )
            .and(Some(ev.systems.len()), ""),
            bytes: Measured::unknown("engine store size", "counted with the engine snapshots"),
            bytes_note:
                "these backups are in the same store as the engine snapshots and share its size"
                    .into(),
            shared: true,
            oldest,
            newest,
            retention: store
                .filter(|s| !s.policy.is_empty())
                .map(|s| s.policy.clone())
                .unwrap_or_else(|| "not written yet".into()),
            retention_note: "the policy the engine records in backups.json and applies".into(),
            retention_basis: if store.is_some_and(|s| !s.policy.is_empty()) {
                "effective"
            } else {
                "unknown"
            },
            added_points_30d: Some(
                ev.systems
                    .iter()
                    .filter(|p| p.time.is_some_and(|x| x >= since))
                    .count(),
            ),
            added_short: "retained".into(),
            added_note: RETAINED_30D.into(),
            growth_note: "counted with the engine snapshots".into(),
            state,
            stale,
            ..Default::default()
        });
    }

    let vc = &inv.b2.vcenter;
    let (oldest, newest) = span(vc.iter().map(|a| a.time));
    let recent: Vec<_> = vc.iter().filter(|a| a.time >= since).collect();
    let (state, stale) = state_of(assets, |a| a.kind == "VAMI archive");
    types.push(TypeSummary {
        id: "vcenter",
        label: "vCenter archives",
        count: b2.and(Some(vc.len()), ""),
        bytes: b2.and(Some(vc.iter().map(|a| a.bytes).sum()), ""),
        bytes_note: "encrypted VAMI archives in B2".into(),
        oldest,
        newest,
        retention: r.vcenter.short.clone(),
        retention_note: r.vcenter.text.clone(),
        retention_basis: r.vcenter.basis,
        added_points_30d: Some(recent.len()),
        added_short: "retained".into(),
        added_note: RETAINED_30D.into(),
        growth_bytes_30d: Some(recent.iter().map(|a| a.bytes as i64).sum()),
        growth_note: "bytes of the retained archives made in the last 30 days".into(),
        state,
        stale,
        ..Default::default()
    });

    let m = read(
        inv.mirrors.listed_at,
        "/srv/git-mirrors",
        INVENTORY_EVERY,
        unlisted,
    );
    let repos: Vec<_> = inv.mirrors.groups.iter().flat_map(|g| &g.repos).collect();
    let (oldest, newest) = span(repos.iter().filter_map(|m| m.fetched));
    let (state, stale) = state_of(assets, |a| a.kind == "git mirror");
    types.push(TypeSummary {
        id: "repo",
        label: "Repository mirrors",
        count: m.and(Some(repos.len()), ""),
        bytes: m.and(
            repos.iter().map(|m| m.stored_bytes).sum::<Option<u64>>(),
            "a mirror's size could not be read",
        ),
        bytes_note: "pack and loose objects of each bare mirror".into(),
        oldest,
        newest,
        retention: "one mirror per repository, full history".into(),
        retention_note:
            "each mirror is updated in place with every ref (git remote update --prune)".into(),
        retention_basis: "fixed",
        added_points_30d: Some(
            repos
                .iter()
                .filter(|m| m.fetched.is_some_and(|x| x >= since))
                .count(),
        ),
        added_short: "fetched".into(),
        added_note: "mirrors fetched in the last 30 days".into(),
        growth_bytes_30d: None,
        growth_note: "a mirror is updated in place, so its earlier size is not recorded".into(),
        state,
        stale,
        ..Default::default()
    });

    // Count, span and window all come from the one scan of the whole history.
    let ha = &inv.ha;
    let h = read(
        ha.at,
        "/opt/ha-config history",
        INVENTORY_EVERY,
        "the whole history was not scanned",
    );
    let (state, stale) = state_of(assets, |a| a.kind == "git history");
    let known = h.value.is_some();
    types.push(TypeSummary {
        id: "ha",
        label: "HA config versions",
        count: h.and(Some(ha.count), ""),
        bytes: h.and(ha.git_bytes, "the .git size was not read"),
        bytes_note: "the .git of /opt/ha-config: every version shares it, so no version has a size of its own".into(),
        shared: true,
        oldest: ha.oldest.filter(|_| known),
        newest: ha.newest.filter(|_| known),
        retention: "every version".into(),
        retention_note: "the git history of /opt/ha-config is never pruned".into(),
        retention_basis: "fixed",
        added_points_30d: known.then(|| ha.recent.iter().filter(|x| **x >= since).count()),
        added_short: "versions".into(),
        added_note: "versions in the last 30 days, over the whole history".into(),
        growth_bytes_30d: None,
        growth_note: "versions share one .git, whose earlier size is not recorded".into(),
        state,
        stale,
    });

    let c = read(
        inv.ca_listed_at,
        "/var/backups/ucm",
        INVENTORY_EVERY,
        unlisted,
    );
    let (oldest, newest) = span(inv.ca.iter().map(|c| c.time));
    let recent: Vec<_> = inv.ca.iter().filter(|c| c.time >= since).collect();
    let (state, stale) = state_of(assets, |a| a.kind == "UCM backup");
    types.push(TypeSummary {
        id: "ca",
        label: "CA backups",
        count: c.and(Some(inv.ca.len()), ""),
        bytes: c.and(inv.ca.iter().map(|c| c.bytes).sum::<Option<u64>>(), partly),
        bytes_note: "certificate manager backups in /var/backups/ucm".into(),
        oldest,
        newest,
        retention: r.ca.short.clone(),
        retention_note: r.ca.text.clone(),
        retention_basis: r.ca.basis,
        added_points_30d: Some(recent.len()),
        added_short: "retained".into(),
        added_note: RETAINED_30D.into(),
        growth_bytes_30d: recent
            .iter()
            .map(|c| c.bytes.map(|b| b as i64))
            .sum::<Option<i64>>(),
        growth_note: "bytes of the retained backups made in the last 30 days".into(),
        state,
        stale,
        ..Default::default()
    });

    // A type whose count is unknown has no points to date or count either.
    for x in &mut types {
        if x.count.value.is_none() {
            (x.oldest, x.newest, x.added_points_30d, x.growth_bytes_30d) = (None, None, None, None);
        }
    }
    let total_bytes: u64 = types.iter().filter_map(|x| x.bytes.value).sum();
    let arcs = types
        .iter()
        .filter_map(|x| {
            let b = x.bytes.value.filter(|b| *b > 0)?;
            Some(Arc {
                id: x.id,
                frac: b as f64 / total_bytes as f64,
            })
        })
        .collect();
    let left_out = types
        .iter()
        // The engine's size has these backups in it already.
        .filter(|x| x.id != SYSTEMS && !x.bytes.fresh(t))
        .map(|x| match x.bytes.at.filter(|_| x.bytes.value.is_some()) {
            Some(at) => format!("{}: stale, read {}", x.label, timefmt::iso(at)),
            None => format!("{}: unknown ({})", x.label, x.bytes.why),
        })
        .collect();
    RecoveryView {
        types,
        arcs,
        total_bytes,
        left_out,
        since,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{PointView, StoreView};
    use crate::model::*;

    const T: i64 = 1_795_600_000;

    fn asset(kind: &str, name: &str, state: &str) -> Asset {
        Asset {
            address: None,
            name: name.into(),
            kind: kind.into(),
            last_good: None,
            points: 0,
            target: String::new(),
            objective_s: None,
            state: state.into(),
            note: String::new(),
            compression: String::new(),
            compression_note: String::new(),
        }
    }

    fn fixture() -> (Inventory, EngineView) {
        let mut inv = Inventory {
            generated: T - 600,
            ca_listed_at: Some(T - 600),
            ..Default::default()
        };
        inv.b2.listed_at = Some(T - 600);
        inv.mirrors.listed_at = Some(T - 600);
        inv.engine.listed = true;
        inv.b2.vms.push(VmAsset {
            name: "Netbox".into(),
            points: vec![
                VmPoint {
                    stamp: "a".into(),
                    time: T - 40 * DAY,
                    bytes: 3_000,
                    complete: Some(true),
                    ..Default::default()
                },
                VmPoint {
                    stamp: "b".into(),
                    time: T - DAY,
                    bytes: 1_000,
                    complete: Some(true),
                    ..Default::default()
                },
            ],
        });
        inv.b2.vcenter.push(VcArchive {
            name: "v".into(),
            version: "8".into(),
            time: T - 2 * DAY,
            bytes: 2_000,
        });
        inv.mirrors.groups.push(MirrorGroup {
            key: "gitea/x".into(),
            source: "gitea".into(),
            repos: vec![Mirror {
                path: "gitea/x/a.git".into(),
                name: "a".into(),
                stored_bytes: Some(1_000),
                fetched: Some(T - 3600),
                ..Default::default()
            }],
            newest_fetch: Some(T - 3600),
        });
        inv.ha = HaConfig {
            commits: vec![HaCommit {
                rev: "r1".into(),
                time: T - 5 * DAY,
                subject: "s".into(),
            }],
            count: 1,
            at: Some(T - 600),
            oldest: Some(T - 5 * DAY),
            newest: Some(T - 5 * DAY),
            recent: vec![T - 5 * DAY],
            tree_bytes: Some(10),
            ..Default::default()
        };
        inv.ca.push(CaBackup {
            file: "c.ucmbkp".into(),
            time: T - DAY,
            bytes: Some(0),
        });
        let ev = EngineView {
            present: true,
            store: Some(StoreView {
                bytes: Some(4_000),
                // Read by a GC an hour after the last run, not when that run started.
                bytes_at: Some(T - DAY + 3600),
                policy: "7 daily".into(),
                ..Default::default()
            }),
            points: vec![
                PointView {
                    vm: "Netbox".into(),
                    snapshot: "s1".into(),
                    time: Some(T - DAY),
                    in_store: true,
                    stored_bytes: Some(77),
                    ..Default::default()
                },
                PointView {
                    vm: "Netbox".into(),
                    snapshot: "gone".into(),
                    time: Some(T - DAY),
                    in_store: false,
                    ..Default::default()
                },
            ],
            store_sizes: vec![(T - 50 * DAY, 1), (T - 10 * DAY, 3_000), (T - DAY, 4_000)],
            ..Default::default()
        };
        (inv, ev)
    }

    fn by<'a>(v: &'a RecoveryView, id: &str) -> &'a TypeSummary {
        v.types.iter().find(|x| x.id == id).unwrap()
    }

    #[test]
    fn the_ring_is_sized_by_known_bytes_and_names_what_it_leaves_out() {
        let (inv, ev) = fixture();
        let v = summary(&inv, &ev, &[], T, &fixed());
        // VM 4000, engine store 4000, vCenter 2000, mirror 1000; HA unknown, CA zero.
        assert_eq!(v.total_bytes, 11_000);
        assert_eq!(
            v.arcs.iter().map(|a| a.id).collect::<Vec<_>>(),
            ["vm", "engine", "vcenter", "repo"]
        );
        let sum: f64 = v.arcs.iter().map(|a| a.frac).sum();
        assert!((sum - 1.0).abs() < 1e-9, "{sum}");
        assert!((v.arcs[0].frac - 4.0 / 11.0).abs() < 1e-9);
        assert_eq!(by(&v, "ha").bytes.value, None);
        assert_eq!(
            v.left_out,
            ["HA config versions: unknown (the .git size was not read)"]
        );
        assert_eq!(v.since, T - WINDOW);
    }

    #[test]
    fn engine_sizes_are_the_stores_and_marked_shared() {
        let (inv, ev) = fixture();
        let v = summary(&inv, &ev, &[], T, &fixed());
        let e = by(&v, "engine");
        assert_eq!(
            (e.count.value, e.bytes.value, e.bytes.at, e.shared),
            (Some(1), Some(4_000), Some(T - DAY + 3600), true)
        );
        assert!(e.bytes_note.contains("share deduplicated chunks"));
        // Growth is the store's size across the runs inside 30 days, not the 50-day-old one.
        assert_eq!(e.growth_bytes_30d, Some(1_000));
        assert!(
            e.growth_note.contains("2 runs, 9 days observed"),
            "{}",
            e.growth_note
        );
        assert_eq!(e.retention_basis, "effective");
    }

    #[test]
    fn incomplete_images_only_count_toward_capacity() {
        let (mut inv, ev) = fixture();
        for complete in [None, Some(false)] {
            inv.b2.vms[0].points[1].complete = complete;
            let v = summary(&inv, &ev, &[], T, &fixed());
            let vm = by(&v, "vm");
            assert_eq!(vm.bytes.value, Some(4000));
            assert_eq!(vm.count.value, Some(1));
            assert_eq!(vm.newest, Some(T - 40 * DAY));
            assert_eq!(vm.growth_bytes_30d, Some(0));
        }
    }

    #[test]
    fn counts_spans_and_last_thirty_days() {
        let (inv, ev) = fixture();
        let v = summary(&inv, &ev, &[], T, &fixed());
        let vm = by(&v, "vm");
        assert_eq!(
            (vm.count.value, vm.oldest, vm.newest),
            (Some(2), Some(T - 40 * DAY), Some(T - DAY))
        );
        assert_eq!(
            (vm.added_points_30d, vm.growth_bytes_30d),
            (Some(1), Some(1_000))
        );
        assert!(vm.added_note.starts_with("retained points"));
        assert_eq!(by(&v, "repo").growth_bytes_30d, None);
        assert_eq!(by(&v, "ha").added_points_30d, Some(1));
    }

    /// The HA count, span and 30-day count come from the scan of the whole history, cut with
    /// the same window as every type, not from the 400 versions listed.
    #[test]
    fn ha_figures_come_from_the_whole_history_and_the_shared_window() {
        let (mut inv, ev) = fixture();
        inv.ha.count = 900;
        inv.ha.oldest = Some(T - 700 * DAY);
        inv.ha.newest = Some(T - 3600);
        // One just inside the window, one just outside it.
        inv.ha.recent = vec![T - WINDOW, T - WINDOW - 1, T - 3600];
        let v = summary(&inv, &ev, &[], T, &fixed());
        let h = by(&v, "ha");
        assert_eq!(
            (h.count.value, h.oldest, h.newest, h.added_points_30d),
            (Some(900), Some(T - 700 * DAY), Some(T - 3600), Some(2))
        );
        // An inventory written before the scan existed has no HA figures, not the list's.
        inv.ha.at = None;
        let v = summary(&inv, &ev, &[], T, &fixed());
        let h = by(&v, "ha");
        assert_eq!(
            (h.count.value, h.newest, h.added_points_30d),
            (None, None, None)
        );
    }

    /// A failed part of a source makes that figure unknown, never zero, and the ring names it.
    #[test]
    fn a_failed_part_makes_its_figure_unknown_and_named() {
        let (mut inv, mut ev) = fixture();
        inv.mirrors.groups[0].repos.push(Mirror {
            path: "gitea/x/b.git".into(),
            stored_bytes: None,
            ..Default::default()
        });
        inv.ca[0].bytes = None;
        ev.store.as_mut().unwrap().bytes = None;
        let v = summary(&inv, &ev, &[], T, &fixed());
        for id in ["repo", "ca", "engine"] {
            assert_eq!(by(&v, id).bytes.value, None, "{id}");
        }
        assert_eq!(by(&v, "repo").count.value, Some(2));
        assert_eq!(v.total_bytes, 6_000);
        let left = v.left_out.join("\n");
        for want in [
            "Repository mirrors: unknown (a mirror's size could not be read)",
            "CA backups: unknown (a part could not be read)",
            "Engine snapshots: unknown (the store size is not written yet)",
        ] {
            assert!(left.contains(want), "{left}");
        }
    }

    /// A figure read longer ago than its source's interval is stale when the view is made,
    /// though nothing was stored about it.
    #[test]
    fn a_figure_turns_stale_by_its_own_interval() {
        let (mut inv, ev) = fixture();
        inv.ha.git_bytes = Some(5);
        assert!(summary(&inv, &ev, &[], T, &fixed()).left_out.is_empty());
        inv.b2.listed_at = Some(T - INVENTORY_EVERY - 1);
        let v = summary(&inv, &ev, &[], T, &fixed());
        assert_eq!(by(&v, "vm").count.value, Some(2));
        assert!(!by(&v, "vm").count.fresh(T));
        assert_eq!(v.left_out.len(), 2, "{:?}", v.left_out);
        assert!(v.left_out[0].starts_with("VM images in B2: stale, read "));
        // The engine store size is current for two days after the run that measured it.
        let v = summary(&inv, &ev, &[], T - DAY + 3600 + ENGINE_EVERY + 1, &fixed());
        assert!(
            v.left_out
                .iter()
                .any(|l| l.starts_with("Engine snapshots: stale"))
        );
    }

    /// No inventory at all: nothing from it is a measured zero.
    #[test]
    fn a_source_never_read_is_unknown() {
        let (_, ev) = fixture();
        let v = summary(&Inventory::default(), &ev, &[], T, &fixed());
        for id in ["vm", "vcenter", "repo", "ha", "ca", "engine"] {
            assert_eq!(by(&v, id).count.value, None, "{id}");
        }
        assert_eq!(by(&v, "vm").count.why, "never listed");
        assert_eq!(by(&v, "vm").added_points_30d, None);
        // The engine's membership without a store listing is inferred, so unknown.
        let (mut inv, ev) = fixture();
        inv.engine.listed = false;
        let e = summary(&inv, &ev, &[], T, &fixed()).types[1].count.clone();
        assert_eq!(e.value, None);
        assert!(e.why.contains("1 inferred from state files"), "{}", e.why);
    }

    #[test]
    fn an_empty_inventory_draws_no_arc() {
        let v = summary(
            &Inventory::default(),
            &EngineView::default(),
            &[],
            T,
            &fixed(),
        );
        assert_eq!(v.total_bytes, 0);
        assert!(v.arcs.is_empty());
        assert_eq!(by(&v, "engine").bytes.value, None);
        assert_eq!(v.left_out.len(), 6);
    }

    #[test]
    fn the_worst_asset_state_marks_a_type_stale() {
        let (inv, ev) = fixture();
        let assets = [
            asset("VM image", "Netbox", "ok"),
            asset("VM image", "vault", "bad"),
            asset("git history", "ha", "warn"),
        ];
        let v = summary(&inv, &ev, &assets, T, &fixed());
        assert_eq!(
            (by(&v, "vm").state.as_str(), by(&v, "vm").stale.clone()),
            ("bad", vec!["vault".to_string()])
        );
        assert_eq!(by(&v, "ha").state, "warn");
        assert_eq!(by(&v, "ca").state, "off");
    }

    /// A retention that reads no file, for the tests of the summary.
    fn fixed() -> Retention {
        Retention {
            vm: keep(Some(2), "complete exports per VM", "a"),
            vcenter: keep(Some(3), "archives in B2", "b"),
            ca: keep(Some(14), "backups", "c"),
        }
    }

    /// The retention is read from the installed scripts and labelled as the script default,
    /// whose effective value is not recorded; a script that is absent or holds no literal gives
    /// unknown, never a guess.
    #[test]
    fn retention_is_read_from_the_installed_scripts_and_says_so() {
        let d = crate::testdir::TempDir::new("retention");
        let vm = d.join("vm_image_backup.py");
        let vc = d.join("vcsa_offsite.py");
        let ca = d.join("ucm-backup-pull.sh");
        std::fs::write(
            &vm,
            "p.add_argument(\"--keep\", type=int, default=2, help=\"x\")\n",
        )
        .unwrap();
        std::fs::write(&vc, "# KEEP = 9\nKEEP = 3\n").unwrap();
        std::fs::write(&ca, "KEEP=\"${UCM_KEEP:-14}\"\n").unwrap();
        let paths = [vm, vc, ca].map(|p| p.to_string_lossy().to_string());
        let s = Scripts {
            vm: &paths[0],
            vcenter: &paths[1],
            ca: &paths[2],
        };
        let r = retention(&s);
        assert_eq!((r.vm.n, r.vcenter.n, r.ca.n), (Some(2), Some(3), Some(14)));
        assert_eq!(r.vm.short, "newest 2 complete exports per VM");
        for k in [&r.vm, &r.vcenter, &r.ca] {
            assert_eq!(k.basis, "script default", "{}", k.text);
            assert!(k.text.contains("read from the installed"), "{}", k.text);
            assert!(
                k.text.contains("effective value is not recorded"),
                "{}",
                k.text
            );
        }
        // A script without the literal, and one that is not installed.
        std::fs::write(&paths[1], "KEEP = int(os.environ[\"K\"])\n").unwrap();
        std::fs::remove_file(&paths[2]).unwrap();
        let r = retention(&s);
        assert_eq!((r.vm.n, r.vcenter.n, r.ca.n), (Some(2), None, None));
        for k in [&r.vcenter, &r.ca] {
            assert_eq!((k.basis, k.short.as_str()), ("unknown", "not known"));
            assert!(
                k.text.contains("not readable from the installed"),
                "{}",
                k.text
            );
        }
    }

    /// Only a literal number right after the marker, on one code line, is read.
    #[test]
    fn the_retention_parser_reads_only_a_literal() {
        assert_eq!(
            literal_after("x\n    KEEP = 5  # newest\n", "KEEP = "),
            Some(5)
        );
        assert_eq!(literal_after("a(default=2, help='x')", "default="), Some(2));
        assert_eq!(
            literal_after("K=\"${UCM_KEEP:-14}\"", "${UCM_KEEP:-"),
            Some(14)
        );
        assert_eq!(literal_after("nothing here", "KEEP = "), None);
        assert_eq!(
            literal_after("KEEP = int(os.environ['K'])", "KEEP = "),
            None
        );
        assert_eq!(literal_after("KEEP = 5 + extra", "KEEP = "), None);
        assert_eq!(literal_after("KEEP = 5\nKEEP = 6", "KEEP = "), None);
        assert_eq!(literal_after("# KEEP = 9\nKEEP = 4", "KEEP = "), Some(4));
    }
}
