//! What may still go later, asked again of a fresh list: queued backups, standing rules, and
//! which packs anything still needs.

use std::collections::{BTreeMap, BTreeSet};

use crate::cleanup_plan::*;

/// What a rule deletes now: copies only in B2, older than its days, whose own lock has ended.
/// Copies on this server follow the backup schedule, and the newest good one of any system
/// stays even when no job covers it. A system that is no longer retired is left alone.
pub fn due_by_rule(e: &Evidence, f: &Facts, now: i64, rule: &Rule) -> BTreeSet<String> {
    let ctx = Ctx::new(e, f, now);
    let group = ctx.group(&rule.scope);
    let mine = |at: At| {
        system_id(ctx.key(at)) == rule.scope && matches!(ctx.cover(at), Cover::Retired { .. })
    };
    let old = now - i64::from(rule.days.max(*RULE_DAYS.start())) * DAY;
    ctx.all()
        .filter(|at| {
            let u = ctx.unit(*at);
            (group.contains(at) || mine(*at))
                && u.local.is_none()
                && u.time < old
                && ctx.free_at(u) == 0
                && !ctx.last_good.contains(at)
                && ctx.blocked(*at).is_none()
        })
        .map(|at| ctx.unit(at).id.clone())
        .take(MAX_CHOICES)
        .collect()
}

/// Why a backup queued earlier must not be deleted any more, on a fresh list. `None` for one
/// already gone.
pub fn recheck(ctx: &Ctx<'_>, c: &Choice) -> Option<Block> {
    let at = ctx.all().find(|at| ctx.unit(*at).id == c.id)?;
    if let Some(b) = ctx.blocked(at) {
        return Some(b);
    }
    let retired = |c: &Cover| matches!(c, Cover::Retired { .. });
    (retired(&c.cover) != retired(ctx.cover(at))).then(|| Block {
        why: format!("{} is being backed up again.", c.system),
        passing: false,
    })
}

/// Packs in `repo` some backup still listed there, or this server, needs.
pub fn needed(repo: &Repo) -> BTreeSet<&str> {
    let units = repo.units.iter().filter(|u| u.kind != Kind::Loose);
    units
        .flat_map(|u| u.packs.iter().chain(u.local.iter().flat_map(|l| &l.packs)))
        .filter_map(|p| repo.packs.get(*p as usize))
        .chain(repo.packs.iter().filter(|p| p.local.is_some()))
        .map(|p| p.name.as_str())
        .collect()
}

/// Who needs each pack of `repo`, by unit id. Leftover data counts as nobody.
pub fn users(repo: &Repo) -> BTreeMap<&str, BTreeSet<&str>> {
    let mut out: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for u in repo.units.iter().filter(|u| u.kind != Kind::Loose) {
        for p in u.packs.iter().chain(u.local.iter().flat_map(|l| &l.packs)) {
            if let Some(p) = repo.packs.get(*p as usize) {
                out.entry(&p.name).or_default().insert(&u.id);
            }
        }
    }
    out
}

/// When each file the choices lead to may go, on a fresh list.
pub fn dates(
    e: &Evidence,
    f: &Facts,
    now: i64,
    ids: &BTreeSet<String>,
) -> BTreeMap<(String, String), i64> {
    let ctx = Ctx::new(e, f, now);
    let chosen = ctx
        .all()
        .filter(|at| ids.contains(&ctx.unit(*at).id))
        .collect();
    let steps = ctx.build(&chosen).0;
    steps
        .into_iter()
        .map(|s| ((s.file.bucket, s.file.key), s.at))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cleanup_plan::tests::{NOW, first, fixture, ids, member};

    #[test]
    fn a_standing_rule_leaves_new_locked_local_and_newest_copies() {
        let (mut e, f) = fixture();
        // Retired, with nothing here: its newest good copy is the last one there is.
        e.repos[0].units[0].local = None;
        let rule = |scope: &str, days| Rule {
            scope: scope.into(),
            name: String::new(),
            days,
            by: "sam".into(),
            at: NOW,
        };
        let due = |e: &Evidence, r: &Rule| due_by_rule(e, &f, NOW, r);
        let scope = |system: &str| system_id(&(0, system.into()));
        let old = rule(&scope("old"), 10);
        assert_eq!(due(&e, &old), ids(&e, &[1]), "the newest good copy stays");
        assert!(due(&e, &rule(&old.scope, 60)).is_empty(), "too young");
        assert_eq!(due(&e, &rule("old-points", 10)), ids(&e, &[2]));
        assert!(due(&e, &rule("nothing", 10)).is_empty());
        assert!(due(&e, &rule(&scope("web"), 10)).is_empty(), "in a job");
        let name = |s: &str| Ctx::new(&e, &f, NOW).rule_name(s);
        assert_eq!(name(&scope("old")).unwrap(), "old");
        assert!(
            name(&scope("web"))
                .unwrap_err()
                .contains("backed up by Nightly")
        );
        assert!(name("old-points").is_ok() && name("nothing").is_err());
        // Nobody can tell whether a workstation is still in use.
        for u in &mut e.repos[0].units[..2] {
            u.kind = Kind::Workstation;
        }
        let desk = system_id(&(1, "old".into()));
        let refused = Ctx::new(&e, &f, NOW).rule_name(&desk).unwrap_err();
        assert!(refused.contains("cannot tell whether old is still in use"));
        assert!(due(&e, &rule(&desk, 10)).is_empty());
        for u in &mut e.repos[0].units[..2] {
            u.kind = Kind::Engine;
        }
        first(&mut e, 1).lock = Lock::Until(NOW + DAY);
        assert!(due(&e, &old).is_empty(), "locked");
        first(&mut e, 1).lock = Lock::Free;
        e.repos[0].units[0].good = false;
        assert_eq!(
            due(&e, &old),
            ids(&e, &[0]),
            "a damaged newer copy protects nothing"
        );
        let (e, _) = fixture();
        assert_eq!(
            due(&e, &rule(&old.scope, 1)),
            ids(&e, &[1]),
            "the one here follows the schedule"
        );
    }

    #[test]
    fn a_queued_backup_is_checked_again() {
        let (e, mut f) = fixture();
        let choice = plan(&e, &f, NOW, &ids(&e, &[1])).unwrap().choices.remove(0);
        assert_eq!(recheck(&Ctx::new(&e, &f, NOW), &choice), None);
        f.members.push(member("old", None, "Weekly"));
        assert!(
            recheck(&Ctx::new(&e, &f, NOW), &choice)
                .unwrap()
                .why
                .contains("backed up again")
        );
    }

    #[test]
    fn needed_packs_are_those_kept_backups_or_this_server_hold() {
        let (mut e, _) = fixture();
        assert_eq!(needed(&e.repos[0]).len(), 5);
        e.repos[0].units.remove(1);
        assert!(!needed(&e.repos[0]).contains("p2"));
        e.repos[0].units.remove(0);
        assert!(needed(&e.repos[0]).contains("p1"), "still on this server");
    }
}
