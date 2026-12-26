//! What the clean-up page shows before anything is chosen. It names systems, dates, sizes and
//! reasons, never a path, a version or a pack.

use crate::cleanup_plan::*;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Point {
    pub id: String,
    pub time: i64,
    pub kind: Kind,
    pub label: String,
    pub places: Vec<String>,
    /// What deleting only this one frees. The rest of its data is shared.
    pub alone: u64,
    pub until: Option<i64>,
    pub blocked: Option<String>,
    pub note: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct System {
    pub id: String,
    pub name: String,
    pub cover: Cover,
    pub last: i64,
    pub places: Vec<String>,
    pub points: Vec<Point>,
    /// What deleting every point that may go frees.
    pub sums: Sums,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Group {
    pub id: String,
    pub title: String,
    pub why: String,
    pub points: Vec<String>,
    pub sums: Sums,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Survey {
    pub at: i64,
    pub stale: Option<String>,
    pub systems: Vec<System>,
    pub groups: Vec<Group>,
    pub managed: Vec<Managed>,
}

fn total(s: &Sums) -> u64 {
    s.local + s.now + s.later.iter().map(|l| l.bytes).sum::<u64>()
}

fn places_of(ctx: &Ctx<'_>, at: At) -> Vec<String> {
    let u = ctx.unit(at);
    let mut out = Vec::new();
    if u.local.is_some() {
        out.push("This server".into());
    }
    if !u.lead.is_empty() || u.kind == Kind::Loose {
        out.extend(
            ctx.e.repos[at.0]
                .bucket
                .iter()
                .map(|b| format!("B2 bucket {b}")),
        );
    }
    out
}

/// Everything the page shows before a person chooses, the most reclaimable first.
pub fn survey(e: &Evidence, f: &Facts, now: i64) -> Survey {
    let ctx = Ctx::new(e, f, now);
    let mut by_system = BTreeMap::<SystemKey, Vec<At>>::new();
    for at in ctx.all() {
        by_system.entry(ctx.key(at).clone()).or_default().push(at);
    }
    let mut systems: Vec<System> = by_system
        .into_iter()
        .map(|(key, mut units)| {
            units.sort_by_key(|at| std::cmp::Reverse(ctx.unit(*at).time));
            let mut places = BTreeSet::new();
            let mut open = BTreeSet::new();
            let points = units
                .iter()
                .map(|at| {
                    let u = ctx.unit(*at);
                    let blocked = ctx.blocked(*at).map(|b| b.why);
                    if blocked.is_none() {
                        open.insert(*at);
                    }
                    places.extend(places_of(&ctx, *at));
                    let sums = ctx.build(&BTreeSet::from([*at])).1;
                    Point {
                        id: u.id.clone(),
                        time: u.time,
                        kind: u.kind,
                        label: u.label.clone(),
                        places: places_of(&ctx, *at),
                        alone: total(&sums),
                        until: Some(ctx.free_at(u)).filter(|t| *t > 0),
                        blocked,
                        note: u.problem.clone(),
                    }
                })
                .collect();
            let sums = ctx.build(&open).1;
            let first = ctx.unit(units[0]);
            System {
                id: system_id(&key),
                name: ctx.systems[&key].name.clone(),
                cover: ctx.systems[&key].cover.clone(),
                last: first.time,
                places: places.into_iter().collect(),
                points,
                sums,
            }
        })
        .collect();
    systems.sort_by_key(|s| {
        (
            !matches!(s.cover, Cover::Retired { .. }),
            std::cmp::Reverse(total(&s.sums)),
            s.name.clone(),
        )
    });
    let groups = GROUPS
        .iter()
        .filter_map(|(id, title, why)| {
            let points = ctx.group(id);
            (!points.is_empty()).then(|| Group {
                id: (*id).into(),
                title: (*title).into(),
                why: (*why).into(),
                points: points.iter().map(|at| ctx.unit(*at).id.clone()).collect(),
                sums: ctx.build(&points).1,
            })
        })
        .collect();
    Survey {
        at: e.at,
        stale: ctx.stale(),
        systems,
        groups,
        managed: e.managed.clone(),
    }
}
